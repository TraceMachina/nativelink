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

//! Ignored by default; run with
//! `cargo test --release -p nativelink-store --test eviction_cost_test -- --ignored --nocapture`.
//! The writer's wait and a concurrent reader's slowest call while an upload
//! sets off a sweep of a tenth of a 100,000-file store.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::time::Instant;

use nativelink_config::stores::{EvictionPolicy, FilesystemSpec};
use nativelink_error::Error;
use nativelink_store::filesystem_store::FilesystemStore;
use nativelink_util::background_spawn;
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::{DigestInfo, make_temp_path};
use nativelink_util::store_trait::{Store, StoreLike};

const FILES: u64 = 100_000;
const BLOCK: u64 = 4096;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[expect(
    clippy::disallowed_methods,
    reason = "the test harness's log capture would slow every eviction it measures"
)]
#[ignore = "a measurement, not a check"]
async fn eviction_sweep_cost() -> Result<(), Error> {
    let content = make_temp_path("content");
    let temp = make_temp_path("temp");
    std::fs::create_dir_all(format!("{content}/d2"))?;
    std::fs::create_dir_all(format!("{temp}/d2"))?;
    for n in 0..FILES {
        std::fs::write(format!("{content}/d2/{n:064x}-1-{}", n + 1), b"x")?;
    }
    let filesystem = FilesystemStore::<nativelink_store::filesystem_store::FileEntryImpl>::new(
        &FilesystemSpec {
            content_path: content.clone(),
            temp_path: temp.clone(),
            eviction_policy: Some(EvictionPolicy {
                max_bytes: usize::try_from(FILES * BLOCK + 1).unwrap(),
                evict_bytes: usize::try_from(FILES * BLOCK / 10).unwrap(),
                ..Default::default()
            }),
            block_size: BLOCK,
            ..Default::default()
        },
    )
    .await?;
    let store = Store::new(filesystem.clone());

    let resident = DigestInfo::try_new(&format!("{:064x}", FILES - 1), 1)?;
    let stop = Arc::new(AtomicBool::new(false));
    let slowest = Arc::new(AtomicU64::new(0));
    let reader = {
        let (store, stop, slowest) = (store.clone(), stop.clone(), slowest.clone());
        background_spawn!("eviction_sweep_cost_reader", async move {
            while !stop.load(Ordering::Relaxed) {
                let start = Instant::now();
                drop(store.has(resident).await);
                let (tx, mut rx) = make_buf_channel_pair();
                drop(tokio::join!(store.get(resident, tx), rx.consume(None)));
                slowest.fetch_max(
                    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
                tokio::task::yield_now().await;
            }
        })
    };
    let start = Instant::now();
    store
        .update_oneshot(
            DigestInfo::try_new(&format!("{:064x}", u64::MAX), 1)?,
            "y".into(),
        )
        .await?;
    let writer = start.elapsed();
    filesystem.get_evicting_map().settled().await;
    let swept = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    reader.await.unwrap();
    let millis = |duration: Duration| duration.as_secs_f64() * 1000.0;
    eprintln!(
        "{FILES} files, sweep of {}: the upload waited {:.1} ms; the sweep finished after {:.1} ms; slowest concurrent has plus read {:.1} ms",
        FILES / 10,
        millis(writer),
        millis(swept),
        millis(Duration::from_nanos(slowest.load(Ordering::Relaxed)))
    );
    drop(store);
    drop(filesystem);
    drop(std::fs::remove_dir_all(&content));
    drop(std::fs::remove_dir_all(&temp));
    Ok(())
}
