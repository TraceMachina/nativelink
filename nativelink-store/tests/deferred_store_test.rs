// Copyright 2026 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Functional Source License, Version 1.1, Apache 2.0 Future License (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    See LICENSE file for details
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Arc;

use nativelink_config::stores::MemorySpec;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_store::deferred_store::DeferredStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::redis_store::segment_pointers;
use nativelink_util::store_trait::{Store, StoreLike};
use nativelink_util::telemetry_spool::SegmentPointer;
use pretty_assertions::assert_eq;

/// A store whose build fails `failing` times, then makes a memory store.
fn deferred(failing: usize) -> (Store, Arc<AtomicUsize>) {
    let builds = Arc::new(AtomicUsize::new(0));
    let counted = builds.clone();
    let store = DeferredStore::new(
        "segments".to_string(),
        Box::new(move || {
            let attempt = counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if attempt < failing {
                    return Err(make_err!(Code::Unauthenticated, "no credentials yet"));
                }
                Ok(Store::new(MemoryStore::new(&MemorySpec::default())))
            })
        }),
        &make_err!(Code::Unauthenticated, "no credentials at startup"),
    );
    (Store::new(store), builds)
}

// A store that could not be built at startup answers unavailable and is
// built again only once its backoff has passed, then serves every call.
#[nativelink_test(start_paused = true)]
async fn a_store_that_could_not_be_built_is_built_when_it_can_be() -> Result<(), Error> {
    let (store, builds) = deferred(1);

    let err = store.update_oneshot("key", "a".into()).await.unwrap_err();
    assert_eq!(err.code, Code::Unavailable, "{err}");
    assert!(
        err.to_string().contains("no credentials at startup"),
        "{err}"
    );
    assert_eq!(builds.load(Ordering::SeqCst), 0, "tried before its backoff");

    tokio::time::sleep(Duration::from_secs(1)).await;
    let err = store.update_oneshot("key", "a".into()).await.unwrap_err();
    assert_eq!(err.code, Code::Unavailable, "{err}");
    assert!(err.to_string().contains("no credentials yet"), "{err}");
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    // The second failure waits twice as long.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(store.update_oneshot("key", "a".into()).await.is_err());
    assert_eq!(builds.load(Ordering::SeqCst), 1);

    tokio::time::sleep(Duration::from_secs(1)).await;
    store.update_oneshot("key", "a".into()).await?;
    assert_eq!(builds.load(Ordering::SeqCst), 2);
    assert_eq!(&store.get_part_unchunked("key", 0, None).await?[..], b"a");
    assert_eq!(builds.load(Ordering::SeqCst), 2, "built once");
    Ok(())
}

// However long it fails, it is tried at most once a minute.
#[nativelink_test(start_paused = true)]
async fn the_wait_between_builds_stops_growing() -> Result<(), Error> {
    let (store, builds) = deferred(usize::MAX);
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_mins(1)).await;
        assert!(store.has("key").await.is_err());
    }
    assert_eq!(builds.load(Ordering::SeqCst), 20);
    Ok(())
}

// A pointer store that could not be built at startup is built when an
// announcement finds its backoff passed, and asked to announce: it is not
// given up for the life of the process.
#[nativelink_test(start_paused = true)]
async fn a_pointer_store_that_could_not_be_built_is_tried_again() -> Result<(), Error> {
    let (store, builds) = deferred(1);
    let pointers = segment_pointers(store).expect("a deferred store announces");
    let pointer = SegmentPointer {
        key: "telemetry/v1/2026-11-25/gw-1.seg".to_string(),
        bytes: 1,
        records: 1,
        first_ms: 1,
        last_ms: 1,
    };
    let err = pointers.announce(&pointer).await.unwrap_err();
    assert_eq!(err.code, Code::Unavailable, "{err}");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let err = pointers.announce(&pointer).await.unwrap_err();
    assert_eq!(err.code, Code::Unavailable, "{err}");
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    // Built now; a memory store cannot hold pointers, and says so.
    let err = pointers.announce(&pointer).await.unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument, "{err}");
    assert_eq!(builds.load(Ordering::SeqCst), 2);
    Ok(())
}
