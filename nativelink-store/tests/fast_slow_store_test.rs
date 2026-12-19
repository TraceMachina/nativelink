// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::join_all;
use mock_instant::thread_local::MockClock;
use nativelink_config::stores::{
    CommonObjectSpec, CompressionAlgorithm, CompressionSpec, ExperimentalCloudObjectSpec,
    ExperimentalGcsSpec, FastSlowSpec, FilesystemSpec, Lz4Config, MemorySpec, NoopSpec,
    StoreDirection, StoreSpec,
};
use nativelink_error::{Code, Error, ErrorContext, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_store::ac_utils::compute_buf_digest;
use nativelink_store::compression_store::CompressionStore;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::filesystem_store::{FileEntry, FileEntryImpl, FilesystemStore};
use nativelink_store::gcs_client::mocks::MockGcsOperations;
use nativelink_store::gcs_client::types::ObjectPath;
use nativelink_store::gcs_store::GcsStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::noop_store::NoopStore;
use nativelink_util::buf_channel::{
    DropCloserReadHalf, DropCloserWriteHalf, make_buf_channel_pair,
};
use nativelink_util::common::{DigestInfo, fs, make_temp_path};
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, StoreOptimizations, UploadSizeInfo,
};
use pretty_assertions::assert_eq;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

const MEGABYTE_SZ: usize = 1024 * 1024;

fn make_stores_direction(
    fast_direction: StoreDirection,
    slow_direction: StoreDirection,
) -> (Store, Store, Store) {
    let fast_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let slow_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction,
            slow_direction,
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_store.clone(),
        slow_store.clone(),
    ));
    (fast_slow_store, fast_store, slow_store)
}

fn make_stores() -> (Store, Store, Store) {
    make_stores_direction(StoreDirection::default(), StoreDirection::default())
}

fn make_random_data(sz: usize) -> Vec<u8> {
    let mut value = vec![0u8; sz];
    let mut rng = SmallRng::seed_from_u64(1);
    rng.fill(&mut value[..]);
    value
}

async fn check_data(
    check_store: &Store,
    digest: DigestInfo,
    original_data: &Vec<u8>,
    debug_name: &str,
) -> Result<(), Error> {
    assert!(
        check_store.has(digest).await?.is_some(),
        "Expected data to exist in {debug_name} store"
    );

    let store_data = check_store.get_part_unchunked(digest, 0, None).await?;
    assert_eq!(
        store_data, original_data,
        "Expected data to match in {debug_name} store"
    );
    Ok(())
}

const VALID_HASH: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";

#[nativelink_test]
async fn filesystem_fast_tier_recovers_missing_files_on_upload_and_read() -> Result<(), Error> {
    let filesystem_spec = FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        block_size: 1,
        ..Default::default()
    };
    let filesystem = FilesystemStore::<FileEntryImpl>::new(&filesystem_spec).await?;
    let fast = Store::new(filesystem.clone());
    let slow = Store::new(MemoryStore::new(&MemorySpec::default()));
    let store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Filesystem(filesystem_spec),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast.clone(),
        slow.clone(),
    ));
    let content = Bytes::from_static(b"recover the missing fast-tier file");
    let digest = DigestInfo::try_new(VALID_HASH, content.len())?;
    store.update_oneshot(digest, content.clone()).await?;

    for recover_by_read in [false, true] {
        filesystem
            .get_file_entry_for_digest(&digest)
            .await?
            .get_file_path_locked(|path| async move { fs::remove_file(path).await })
            .await?;
        assert_eq!(fast.has(digest).await?, Some(content.len() as u64));
        if recover_by_read {
            assert_eq!(store.get_part_unchunked(digest, 0, None).await?, content);
        } else {
            store.update_oneshot(digest, content.clone()).await?;
        }
        assert_eq!(fast.get_part_unchunked(digest, 0, None).await?, content);
        assert_eq!(slow.get_part_unchunked(digest, 0, None).await?, content);
    }
    Ok(())
}

/// A filesystem slow tier fills the fast tier with the blob's content length,
/// not its block-rounded size on disk, for CAS digest and string keys alike.
#[nativelink_test]
async fn filesystem_slow_tier_fills_fast_tier_with_content_length() -> Result<(), Error> {
    let filesystem_spec = FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        // The default block size (4 KiB): the tier rounds sizes up to it.
        ..Default::default()
    };
    let slow_store = Store::new(FilesystemStore::<FileEntryImpl>::new(&filesystem_spec).await?);
    let fast_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Filesystem(filesystem_spec),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_store.clone(),
        slow_store.clone(),
    ));

    // 4097 bytes spans a second block: the bug is not limited to small blobs.
    for (key, size) in [
        (StoreKey::Digest(DigestInfo::try_new(VALID_HASH, 206)?), 206),
        (StoreKey::new_str("action_cache_entry"), 538),
        (
            StoreKey::Digest(DigestInfo::try_new(VALID_HASH, 4097)?),
            4097,
        ),
    ] {
        let data = Bytes::from(make_random_data(size));
        slow_store
            .update_oneshot(key.borrow(), data.clone())
            .await?;
        assert_eq!(
            fast_store.has(key.borrow()).await?,
            None,
            "{key:?}: the blob starts out only in the slow tier"
        );

        assert_eq!(
            fast_slow_store
                .get_part_unchunked(key.borrow(), 0, None)
                .await?,
            data,
            "{key:?}: reading through fast_slow fills the fast tier from the slow tier"
        );
        assert_eq!(
            slow_store.has(key.borrow()).await?,
            Some(size as u64),
            "{key:?}: the filesystem tier reports content length, not size on disk"
        );
        assert_eq!(
            fast_store.get_part_unchunked(key.borrow(), 0, None).await?,
            data,
            "{key:?}: the fast tier holds the filled copy"
        );
    }
    Ok(())
}

#[nativelink_test]
async fn write_large_amount_to_both_stores_test() -> Result<(), Error> {
    let (store, fast_store, slow_store) = make_stores();

    let original_data = make_random_data(20 * MEGABYTE_SZ);
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    store
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    check_data(&store, digest, &original_data, "fast_slow").await?;
    check_data(&fast_store, digest, &original_data, "fast").await?;
    check_data(&slow_store, digest, &original_data, "slow").await?;

    Ok(())
}

#[nativelink_test]
async fn fetch_slow_store_puts_in_fast_store_test() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) = make_stores();

    let original_data = make_random_data(MEGABYTE_SZ);
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    slow_store
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    assert_eq!(
        fast_slow_store.has(digest).await,
        Ok(Some(original_data.len() as u64))
    );
    assert_eq!(fast_store.has(digest).await, Ok(None));
    assert_eq!(
        slow_store.has(digest).await,
        Ok(Some(original_data.len() as u64))
    );

    // This get() request should place the data in fast_store too.
    fast_slow_store.get_part_unchunked(digest, 0, None).await?;

    // Now the data should exist in all the stores.
    check_data(&fast_store, digest, &original_data, "fast_store").await?;
    check_data(&slow_store, digest, &original_data, "slow_store").await?;

    Ok(())
}

#[nativelink_test]
async fn partial_reads_copy_full_to_fast_store_test() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) = make_stores();

    let original_data = make_random_data(MEGABYTE_SZ);
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    slow_store
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    // This get() request should place the data in fast_store too.
    assert_eq!(
        original_data[10..60],
        fast_slow_store
            .get_part_unchunked(digest, 10, Some(50))
            .await?
    );

    // Full data should exist in the fast store even though only partially
    // read.
    check_data(&slow_store, digest, &original_data, "slow_store").await?;
    check_data(&fast_store, digest, &original_data, "fast_store").await?;

    Ok(())
}

#[test]
fn calculate_range_test() {
    let test =
        |start_range, end_range| FastSlowStore::calculate_range(&start_range, &end_range).unwrap();
    {
        // Exact match.
        let received_range = 0..1;
        let send_range = 0..1;
        let expected_results = Some(0..1);
        assert_eq!(test(received_range, send_range), expected_results);
    }
    {
        // Minus one on received_range.
        let received_range = 1..4;
        let send_range = 1..5;
        let expected_results = Some(0..3);
        assert_eq!(test(received_range, send_range), expected_results);
    }
    {
        // Minus one on send_range.
        let received_range = 1..5;
        let send_range = 1..4;
        let expected_results = Some(0..3);
        assert_eq!(test(received_range, send_range), expected_results);
    }
    {
        // Should have already sent all data (start fence post).
        let received_range = 1..2;
        let send_range = 0..1;
        let expected_results = None;
        assert_eq!(test(received_range, send_range), expected_results);
    }
    {
        // Definiltly already sent data.
        let received_range = 2..3;
        let send_range = 0..1;
        let expected_results = None;
        assert_eq!(test(received_range, send_range), expected_results);
    }
    {
        // All data should be sent (inside range).
        let received_range = 3..4;
        let send_range = 0..100;
        let expected_results = Some(0..1); // Note: This is relative received_range.start.
        assert_eq!(test(received_range, send_range), expected_results);
    }
    {
        // Subset of received data should be sent.
        let received_range = 1..100;
        let send_range = 3..4;
        let expected_results = Some(2..3); // Note: This is relative received_range.start.
        assert_eq!(test(received_range, send_range), expected_results);
    }
    {
        // We are clearly not at the offset yet.
        let received_range = 0..1;
        let send_range = 3..4;
        let expected_results = None;
        assert_eq!(test(received_range, send_range), expected_results);
    }
    {
        // Not at offset yet (fence post).
        let received_range = 0..1;
        let send_range = 1..2;
        let expected_results = None;
        assert_eq!(test(received_range, send_range), expected_results);
    }
    {
        // Head part of the received data should be sent.
        let received_range = 1..3;
        let send_range = 2..5;
        let expected_results = Some(1..2);
        assert_eq!(test(received_range, send_range), expected_results);
    }
}

#[nativelink_test]
async fn drop_on_eof_completes_store_futures() -> Result<(), Error> {
    #[derive(MetricsComponent)]
    struct DropCheckStore {
        drop_flag: Arc<AtomicBool>,
        read_rx: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        eof_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        digest: Option<DigestInfo>,
    }

    #[async_trait]
    impl StoreDriver for DropCheckStore {
        async fn post_init(self: Arc<Self>) -> Result<(), Error> {
            Ok(())
        }

        async fn has_with_results(
            self: Pin<&Self>,
            digests: &[StoreKey<'_>],
            results: &mut [Option<u64>],
        ) -> Result<(), Error> {
            if let Some(has_digest) = self.digest {
                for (digest, result) in digests.iter().zip(results.iter_mut()) {
                    if *digest == has_digest.into() {
                        *result = Some(has_digest.size_bytes());
                    }
                }
            }
            Ok(())
        }

        async fn update(
            self: Pin<&Self>,
            _digest: StoreKey<'_>,
            mut reader: DropCloserReadHalf,
            _size_info: UploadSizeInfo,
        ) -> Result<u64, Error> {
            // Gets called in the fast store and we don't need to do
            // anything.  Should only complete when drain has finished.
            let size = reader.drain().await?;
            let eof_tx = self.eof_tx.lock().unwrap().take();
            if let Some(tx) = eof_tx {
                tx.send(())
                    .map_err(|e| make_err!(Code::Internal, "{:?}", e))?;
            }
            let read_rx = self.read_rx.lock().unwrap().take();
            if let Some(rx) = read_rx {
                rx.await.map_err(|e| make_err!(Code::Internal, "{:?}", e))?;
            }
            Ok(size)
        }

        async fn get_part(
            self: Pin<&Self>,
            key: StoreKey<'_>,
            writer: &mut DropCloserWriteHalf,
            offset: u64,
            length: Option<u64>,
        ) -> Result<(), Error> {
            // Gets called in the slow store and we provide the data that's
            // sent to the upstream and the fast store.
            let bytes = length.unwrap_or_else(|| key.into_digest().size_bytes()) - offset;
            let data = vec![0_u8; usize::try_from(bytes).unwrap_or(usize::MAX)];
            writer.send(Bytes::copy_from_slice(&data)).await?;
            writer.send_eof()
        }

        fn inner_store(&self, _digest: Option<StoreKey>) -> &'_ dyn StoreDriver {
            self
        }

        fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
            self
        }

        fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
            self
        }

        fn register_remove_callback(
            self: Arc<Self>,
            _callback: RemoveCallback,
        ) -> Result<(), Error> {
            Ok(())
        }
    }

    impl Drop for DropCheckStore {
        fn drop(&mut self) {
            self.drop_flag.store(true, Ordering::Release);
        }
    }

    default_health_status_indicator!(DropCheckStore);

    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    let (fast_store_read_tx, fast_store_read_rx) = tokio::sync::oneshot::channel();
    let (fast_store_eof_tx, fast_store_eof_rx) = tokio::sync::oneshot::channel();
    let fast_store_dropped = Arc::new(AtomicBool::new(false));
    let fast_store = Store::new(Arc::new(DropCheckStore {
        drop_flag: fast_store_dropped.clone(),
        eof_tx: Mutex::new(Some(fast_store_eof_tx)),
        read_rx: Mutex::new(Some(fast_store_read_rx)),
        digest: None,
    }));
    let slow_store_dropped = Arc::new(AtomicBool::new(false));
    let slow_store = Store::new(Arc::new(DropCheckStore {
        drop_flag: slow_store_dropped,
        eof_tx: Mutex::new(None),
        read_rx: Mutex::new(None),
        digest: Some(digest),
    }));

    let fast_slow_store = FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_store,
        slow_store,
    );

    let (tx, mut rx) = make_buf_channel_pair();
    let (get_res, read_res) = tokio::join!(
        async move {
            // Drop get_part as soon as rx.drain() completes
            tokio::select!(
                res = rx.drain() => res,
                res = fast_slow_store.get_part(digest, tx, 0, Some(digest.size_bytes())) => res.map(|()| digest.size_bytes()),
            )
        },
        async move {
            fast_store_eof_rx
                .await
                .map_err(|e| make_err!(Code::Internal, "{:?}", e))?;
            // Give a couple of cycles for dropping to occur if it's going to.
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            if fast_store_dropped.load(Ordering::Acquire) {
                return Err(make_err!(Code::Internal, "Fast store was dropped!"));
            }
            fast_store_read_tx
                .send(())
                .map_err(|e| make_err!(Code::Internal, "{:?}", e))?;
            Ok::<_, Error>(())
        }
    );
    get_res.merge(read_res)
}

#[nativelink_test]
async fn ignore_value_in_fast_store() -> Result<(), Error> {
    let fast_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let slow_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow_store = Arc::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_store.clone(),
        slow_store,
    ));
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    fast_store
        .update_oneshot(digest, make_random_data(100).into())
        .await?;
    assert!(
        fast_slow_store.has(digest).await?.is_none(),
        "Expected data to not exist in store"
    );
    Ok(())
}

// Regression test for https://github.com/TraceMachina/nativelink/issues/665
#[nativelink_test]
async fn has_checks_fast_store_when_noop() -> Result<(), Error> {
    let fast_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let slow_store = Store::new(NoopStore::new());
    let fast_slow_store_config = FastSlowSpec {
        fast: StoreSpec::Memory(MemorySpec::default()),
        slow: StoreSpec::Noop(NoopSpec::default()),
        fast_direction: StoreDirection::default(),
        slow_direction: StoreDirection::default(),
        bypass_dedup_threshold_bytes: 0,
        has_slow_write_wait_timeout_s: 0,
        leader_inactivity_timeout_s: 0,
    };
    let fast_slow_store = Arc::new(FastSlowStore::new(
        &fast_slow_store_config,
        fast_store.clone(),
        slow_store.clone(),
    ));

    let data = make_random_data(100);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();

    assert_eq!(
        fast_slow_store.has(digest).await,
        Ok(None),
        "Expected data to not exist in store"
    );

    // Upload some dummy data.
    fast_store
        .update_oneshot(digest, data.clone().into())
        .await?;

    assert_eq!(
        fast_slow_store.has(digest).await,
        Ok(Some(data.len() as u64)),
        "Expected data to exist in store"
    );

    assert_eq!(
        fast_slow_store.get_part_unchunked(digest, 0, None).await,
        Ok(data.into()),
        "Data read from store is not correct"
    );
    Ok(())
}

#[nativelink_test]
async fn fast_get_only_not_updated() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) =
        make_stores_direction(StoreDirection::Get, StoreDirection::Both);
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    fast_slow_store
        .update_oneshot(digest, make_random_data(100).into())
        .await?;
    assert!(
        fast_store.has(digest).await?.is_none(),
        "Expected data to not be in the fast store"
    );
    assert!(
        slow_store.has(digest).await?.is_some(),
        "Expected data in the slow store"
    );
    Ok(())
}

#[nativelink_test]
async fn fast_readonly_only_not_updated() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) =
        make_stores_direction(StoreDirection::ReadOnly, StoreDirection::Both);
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    fast_slow_store
        .update_oneshot(digest, make_random_data(100).into())
        .await?;
    assert!(
        fast_store.has(digest).await?.is_none(),
        "Expected data to not be in the fast store"
    );
    assert!(
        slow_store.has(digest).await?.is_some(),
        "Expected data in the slow store"
    );
    Ok(())
}

#[nativelink_test]
async fn slow_readonly_only_not_updated() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) =
        make_stores_direction(StoreDirection::Both, StoreDirection::ReadOnly);
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    fast_slow_store
        .update_oneshot(digest, make_random_data(100).into())
        .await?;
    assert!(
        fast_store.has(digest).await?.is_some(),
        "Expected data to be in the fast store"
    );
    assert!(
        slow_store.has(digest).await?.is_none(),
        "Expected data to not be in the slow store"
    );
    Ok(())
}

#[nativelink_test]
async fn slow_get_only_not_updated() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) =
        make_stores_direction(StoreDirection::Both, StoreDirection::Get);
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    fast_slow_store
        .update_oneshot(digest, make_random_data(100).into())
        .await?;
    assert!(
        fast_store.has(digest).await?.is_some(),
        "Expected data to be in the fast store"
    );
    assert!(
        slow_store.has(digest).await?.is_none(),
        "Expected data to not be in the slow store"
    );
    Ok(())
}

#[nativelink_test]
async fn fast_put_only_not_updated() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) =
        make_stores_direction(StoreDirection::Update, StoreDirection::Both);
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    slow_store
        .update_oneshot(digest, make_random_data(100).into())
        .await?;
    fast_slow_store.get_part_unchunked(digest, 0, None).await?;
    assert!(
        fast_store.has(digest).await?.is_none(),
        "Expected data to not be in the fast store"
    );
    Ok(())
}

#[nativelink_test]
async fn fast_readonly_only_not_updated_on_get() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) =
        make_stores_direction(StoreDirection::ReadOnly, StoreDirection::Both);
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();
    slow_store
        .update_oneshot(digest, make_random_data(100).into())
        .await?;
    assert!(
        !fast_slow_store
            .get_part_unchunked(digest, 0, None)
            .await?
            .is_empty(),
        "Data not found in slow store"
    );
    assert!(
        fast_store.has(digest).await?.is_none(),
        "Expected data to not be in the fast store"
    );
    assert!(
        slow_store.has(digest).await?.is_some(),
        "Expected data in the slow store"
    );
    Ok(())
}

fn make_stores_with_lazy_slow() -> (Store, Store, Store) {
    make_stores_with_lazy_slow_over(Store::new(MemoryStore::new(&MemorySpec::default())))
}

/// The object size limit the lazy slow store below advertises.
const LAZY_SLOW_MAX_UPLOAD_SIZE: u64 = 4 * MEGABYTE_SZ as u64;

fn make_stores_with_lazy_slow_over(fast_store: Store) -> (Store, Store, Store) {
    #[derive(MetricsComponent)]
    struct LazyStore {
        inner: Arc<MemoryStore>,
    }

    #[async_trait]
    impl StoreDriver for LazyStore {
        async fn post_init(self: Arc<Self>) -> Result<(), Error> {
            Ok(())
        }

        async fn has_with_results(
            self: Pin<&Self>,
            digests: &[StoreKey<'_>],
            results: &mut [Option<u64>],
        ) -> Result<(), Error> {
            Pin::new(self.inner.as_ref())
                .has_with_results(digests, results)
                .await
        }

        async fn update(
            self: Pin<&Self>,
            digest: StoreKey<'_>,
            reader: DropCloserReadHalf,
            size_info: UploadSizeInfo,
        ) -> Result<u64, Error> {
            Pin::new(self.inner.as_ref())
                .update(digest, reader, size_info)
                .await
        }

        async fn get_part(
            self: Pin<&Self>,
            key: StoreKey<'_>,
            writer: &mut DropCloserWriteHalf,
            offset: u64,
            length: Option<u64>,
        ) -> Result<(), Error> {
            Pin::new(self.inner.as_ref())
                .get_part(key, writer, offset, length)
                .await
        }

        fn optimized_for(&self, optimization: StoreOptimizations) -> bool {
            matches!(optimization, StoreOptimizations::LazyExistenceOnSync)
        }

        fn max_upload_size(&self) -> u64 {
            LAZY_SLOW_MAX_UPLOAD_SIZE
        }

        fn inner_store(&self, _digest: Option<StoreKey>) -> &'_ dyn StoreDriver {
            self
        }

        fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
            self
        }

        fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
            self
        }

        fn register_remove_callback(
            self: Arc<Self>,
            _callback: RemoveCallback,
        ) -> Result<(), Error> {
            Ok(())
        }
    }

    default_health_status_indicator!(LazyStore);

    let slow_store = Store::new(Arc::new(LazyStore {
        inner: MemoryStore::new(&MemorySpec::default()),
    }));
    let fast_slow_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_store.clone(),
        slow_store.clone(),
    ));
    (fast_slow_store, fast_store, slow_store)
}

fn make_compression_store() -> Result<Store, Error> {
    Ok(Store::new(CompressionStore::new(
        &CompressionSpec {
            backend: StoreSpec::Memory(MemorySpec::default()),
            compression_algorithm: CompressionAlgorithm::Lz4(Lz4Config {
                block_size: 10,
                ..Default::default()
            }),
        },
        Store::new(MemoryStore::new(&MemorySpec::default())),
    )?))
}

#[nativelink_test]
async fn lazy_slow_read_fills_a_compression_fast_tier() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) =
        make_stores_with_lazy_slow_over(make_compression_store()?);
    let original_data = make_random_data(100);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();
    slow_store
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    let retrieved_data = fast_slow_store.get_part_unchunked(digest, 0, None).await?;
    assert_eq!(retrieved_data.as_ref(), original_data.as_slice());

    let from_fast = fast_store.get_part_unchunked(digest, 0, None).await?;
    assert_eq!(from_fast.as_ref(), original_data.as_slice());
    Ok(())
}

// An action cache entry's stored length differs from the size in its key.
#[nativelink_test]
async fn lazy_slow_read_fills_a_compression_fast_tier_with_an_ac_entry() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) =
        make_stores_with_lazy_slow_over(make_compression_store()?);
    let original_data = make_random_data(100);
    let digest = DigestInfo::try_new(VALID_HASH, 10).unwrap();
    slow_store
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    let retrieved_data = fast_slow_store.get_part_unchunked(digest, 0, None).await?;
    assert_eq!(retrieved_data.as_ref(), original_data.as_slice());

    let from_fast = fast_store.get_part_unchunked(digest, 0, None).await?;
    assert_eq!(from_fast.as_ref(), original_data.as_slice());
    Ok(())
}

#[nativelink_test]
async fn lazy_not_found_returns_error_when_missing() -> Result<(), Error> {
    let (fast_slow_store, _fast_store, _slow_store) = make_stores_with_lazy_slow();
    let digest = DigestInfo::try_new(VALID_HASH, 100).unwrap();

    let result = fast_slow_store.get_part_unchunked(digest, 0, None).await;

    assert!(result.is_err(), "Expected error when key doesn't exist");
    assert_eq!(
        result.unwrap_err().code,
        Code::NotFound,
        "Expected NotFound error code"
    );
    Ok(())
}

#[nativelink_test]
async fn lazy_not_found_syncs_to_fast_store() -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) = make_stores_with_lazy_slow();
    let original_data = make_random_data(100);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();

    slow_store
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    assert!(
        fast_store.has(digest).await?.is_none(),
        "Expected data to not be in fast store initially"
    );

    let retrieved_data = fast_slow_store.get_part_unchunked(digest, 0, None).await?;

    assert_eq!(
        retrieved_data.as_ref(),
        original_data.as_slice(),
        "Retrieved data should match"
    );
    assert!(
        fast_store.has(digest).await?.is_some(),
        "Expected data to be synced to fast store"
    );
    Ok(())
}

/// Fast store that records the size each `update` was announced with.
#[derive(MetricsComponent)]
struct SizeRecordingStore {
    inner: Arc<MemoryStore>,
    announced_sizes: Arc<Mutex<Vec<UploadSizeInfo>>>,
}

#[async_trait]
impl StoreDriver for SizeRecordingStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        digests: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Pin::new(self.inner.as_ref())
            .has_with_results(digests, results)
            .await
    }

    async fn update(
        self: Pin<&Self>,
        digest: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.announced_sizes.lock().unwrap().push(size_info);
        Pin::new(self.inner.as_ref())
            .update(digest, reader, size_info)
            .await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        Pin::new(self.inner.as_ref())
            .get_part(key, writer, offset, length)
            .await
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(SizeRecordingStore);

// With the `.has()` skipped the length is unknown, so the fast store is told
// the most it could receive: the slow store's limit, not `u64::MAX`.
#[nativelink_test]
async fn lazy_slow_read_announces_the_slow_store_limit_to_the_fast_store() -> Result<(), Error> {
    let announced_sizes = Arc::new(Mutex::new(Vec::new()));
    let (fast_slow_store, _fast_store, slow_store) =
        make_stores_with_lazy_slow_over(Store::new(Arc::new(SizeRecordingStore {
            inner: MemoryStore::new(&MemorySpec::default()),
            announced_sizes: announced_sizes.clone(),
        })));
    let original_data = make_random_data(100);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();
    slow_store
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    let retrieved_data = fast_slow_store.get_part_unchunked(digest, 0, None).await?;
    assert_eq!(retrieved_data.as_ref(), original_data.as_slice());

    assert_eq!(
        *announced_sizes.lock().unwrap(),
        vec![UploadSizeInfo::MaxSize(LAZY_SLOW_MAX_UPLOAD_SIZE)],
    );
    Ok(())
}

// A fast_slow store whose slow tier is a lazy fast_slow store announces the
// innermost slow store's limit too, not `u64::MAX`.
#[nativelink_test]
async fn nested_lazy_slow_read_announces_the_slow_store_limit() -> Result<(), Error> {
    let (inner, _inner_fast, inner_slow) =
        make_stores_with_lazy_slow_over(Store::new(MemoryStore::new(&MemorySpec::default())));
    let announced_sizes = Arc::new(Mutex::new(Vec::new()));
    let outer = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(Arc::new(SizeRecordingStore {
            inner: MemoryStore::new(&MemorySpec::default()),
            announced_sizes: announced_sizes.clone(),
        })),
        inner,
    ));
    let original_data = make_random_data(100);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();
    inner_slow
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    assert_eq!(
        outer.get_part_unchunked(digest, 0, None).await?.as_ref(),
        original_data.as_slice()
    );
    assert_eq!(
        *announced_sizes.lock().unwrap(),
        vec![UploadSizeInfo::MaxSize(LAZY_SLOW_MAX_UPLOAD_SIZE)],
    );
    Ok(())
}

#[derive(MetricsComponent)]
struct InstrumentedSlowStore {
    digest: DigestInfo,
    data: Vec<u8>,
    get_part_count: AtomicU64,
    /// If set, awaited at the start of `get_part` before any data flows.
    gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// If set, awaited at the start of `has_with_results`: a backend that
    /// wedges the existence check rather than the read.
    has_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[async_trait]
impl StoreDriver for InstrumentedSlowStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        let has_gate = self.has_gate.lock().unwrap().take();
        if let Some(rx) = has_gate {
            let _ = rx.await;
        }
        for (key, result) in keys.iter().zip(results.iter_mut()) {
            if *key == self.digest.into() {
                *result = Some(self.digest.size_bytes());
            }
        }
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        // Drain anything sent so the writer side does not deadlock.
        reader.drain().await
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        self.get_part_count.fetch_add(1, Ordering::Acquire);
        // If a gate is configured, wait for the test to release it so the
        // populate can be held in flight long enough to exercise the
        // dedup paths.
        let gate = self.gate.lock().unwrap().take();
        if let Some(rx) = gate {
            let _ = rx.await;
        }
        if !self.data.is_empty() {
            writer.send(Bytes::copy_from_slice(&self.data)).await?;
        }
        writer.send_eof()
    }

    fn inner_store(&self, _key: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(InstrumentedSlowStore);

fn make_fast_slow_with_instrumented_slow(
    digest: DigestInfo,
    data: Vec<u8>,
    gate: Option<tokio::sync::oneshot::Receiver<()>>,
    bypass_dedup_threshold_bytes: u64,
    leader_inactivity_timeout_s: usize,
) -> (Store, Arc<InstrumentedSlowStore>) {
    let slow = Arc::new(InstrumentedSlowStore {
        digest,
        data,
        get_part_count: AtomicU64::new(0),
        gate: Mutex::new(gate),
        has_gate: Mutex::new(None),
    });
    let fast = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s,
        },
        fast,
        Store::new(slow.clone()),
    ));
    (fast_slow, slow)
}

/// Many concurrent reads of the same digest must dedup down to a single
/// `slow_store.get_part` call.
#[nativelink_test]
async fn concurrent_reads_dedup_to_a_single_slow_store_call() -> Result<(), Error> {
    const N_CONCURRENT: usize = 16;
    let original_data = make_random_data(2048);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();

    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
    let (fast_slow_store, slow) =
        make_fast_slow_with_instrumented_slow(digest, original_data.clone(), Some(gate_rx), 0, 0);

    let mut handles = Vec::with_capacity(N_CONCURRENT);
    for _ in 0..N_CONCURRENT {
        let store = fast_slow_store.clone();
        handles.push(tokio::spawn(async move {
            store.get_part_unchunked(digest, 0, None).await
        }));
    }

    // Give the spawned tasks a chance to register as followers on the
    // OnceCell before we let the leader's slow read complete.
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }

    gate_tx
        .send(())
        .map_err(|()| make_err!(Code::Internal, "Failed to release slow-store gate"))?;

    let results = join_all(handles).await;
    for r in results {
        let bytes = r
            .map_err(|e| make_err!(Code::Internal, "join error: {e:?}"))?
            .err_tip(|| "Concurrent get_part_unchunked failed")?;
        assert_eq!(
            bytes.as_ref(),
            original_data.as_slice(),
            "Every concurrent reader must observe the full, correct payload"
        );
    }

    let slow_calls = slow.get_part_count.load(Ordering::Acquire);
    assert_eq!(
        slow_calls, 1,
        "Expected the LoaderGuard dedup to collapse {N_CONCURRENT} concurrent reads to a single slow_store.get_part call, got {slow_calls}",
    );

    Ok(())
}

/// With an opt-in threshold set, reads of blobs at or above it skip the
/// dedup map and hit the slow store on every concurrent read. This is the
/// counterpart to `concurrent_reads_dedup_to_a_single_slow_store_call`,
/// which leaves the threshold at 0 (disabled) and therefore dedups.
#[nativelink_test]
async fn concurrent_reads_bypass_dedup_above_threshold() -> Result<(), Error> {
    const N_CONCURRENT: usize = 8;
    let original_data = make_random_data(4096);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();
    let blob_size = u64::try_from(original_data.len()).unwrap();

    // Threshold == blob size, so every read is at-or-above and bypasses
    // dedup. No gate: each reader hits the slow store directly.
    let (fast_slow_store, slow) =
        make_fast_slow_with_instrumented_slow(digest, original_data.clone(), None, blob_size, 0);

    let mut handles = Vec::with_capacity(N_CONCURRENT);
    for _ in 0..N_CONCURRENT {
        let store = fast_slow_store.clone();
        handles.push(tokio::spawn(async move {
            store.get_part_unchunked(digest, 0, None).await
        }));
    }

    let results = join_all(handles).await;
    for r in results {
        let bytes = r
            .map_err(|e| make_err!(Code::Internal, "join error: {e:?}"))?
            .err_tip(|| "Concurrent bypass get_part_unchunked failed")?;
        assert_eq!(
            bytes.as_ref(),
            original_data.as_slice(),
            "Every bypassed reader must still observe the full, correct payload"
        );
    }

    let slow_calls = slow.get_part_count.load(Ordering::Acquire);
    assert_eq!(
        slow_calls, N_CONCURRENT as u64,
        "With the bypass threshold set, each of {N_CONCURRENT} reads must hit the slow store directly (no dedup), got {slow_calls}",
    );

    Ok(())
}

/// Dropping a follower's outer future must not cancel the leader's
/// populate.
#[nativelink_test]
async fn dropping_a_follower_does_not_cancel_the_leader() -> Result<(), Error> {
    let original_data = make_random_data(1024);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();

    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
    let (fast_slow_store, slow) =
        make_fast_slow_with_instrumented_slow(digest, original_data.clone(), Some(gate_rx), 0, 0);

    let store_for_a = fast_slow_store.clone();
    let leader_handle =
        tokio::spawn(async move { store_for_a.get_part_unchunked(digest, 0, None).await });

    for _ in 0..16 {
        tokio::task::yield_now().await;
    }

    let store_for_b = fast_slow_store.clone();
    let b_result = tokio::time::timeout(
        Duration::from_millis(50),
        store_for_b.get_part_unchunked(digest, 0, None),
    )
    .await;
    assert!(
        b_result.is_err(),
        "Follower should still be waiting on the leader at this point",
    );

    gate_tx
        .send(())
        .map_err(|()| make_err!(Code::Internal, "Failed to release slow-store gate"))?;

    let leader_bytes = leader_handle
        .await
        .map_err(|e| make_err!(Code::Internal, "leader join error: {e:?}"))?
        .err_tip(|| "Leader's get_part_unchunked failed after follower drop")?;
    assert_eq!(
        leader_bytes.as_ref(),
        original_data.as_slice(),
        "Leader must observe the full, correct payload after a follower drop",
    );

    let slow_calls = slow.get_part_count.load(Ordering::Acquire);
    assert_eq!(
        slow_calls, 1,
        "Leader's populate must complete exactly once, got {slow_calls} slow_store.get_part calls",
    );

    Ok(())
}

/// While one writer's slow-store write is in flight, a concurrent `has()`
/// must report the blob as present so the second writer does not race and
/// re-upload the same data.
#[nativelink_test]
async fn has_sees_in_flight_slow_writes() -> Result<(), Error> {
    #[derive(MetricsComponent)]
    struct GatedSlowStore {
        /// Released by the test to let the in-flight slow write complete.
        gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        /// Signalled once the slow-store `update` has begun draining.
        started_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl StoreDriver for GatedSlowStore {
        async fn post_init(self: Arc<Self>) -> Result<(), Error> {
            Ok(())
        }

        async fn has_with_results(
            self: Pin<&Self>,
            _keys: &[StoreKey<'_>],
            _results: &mut [Option<u64>],
        ) -> Result<(), Error> {
            // Slow store reports nothing — the in-flight tracking is what
            // should fill the result in.
            Ok(())
        }

        async fn update(
            self: Pin<&Self>,
            _key: StoreKey<'_>,
            mut reader: DropCloserReadHalf,
            _size_info: UploadSizeInfo,
        ) -> Result<u64, Error> {
            let started_tx = self.started_tx.lock().unwrap().take();
            if let Some(tx) = started_tx {
                let _ = tx.send(());
            }
            let gate = self.gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            reader.drain().await
        }

        async fn get_part(
            self: Pin<&Self>,
            _key: StoreKey<'_>,
            writer: &mut DropCloserWriteHalf,
            _offset: u64,
            _length: Option<u64>,
        ) -> Result<(), Error> {
            writer.send_eof()
        }

        fn inner_store(&self, _key: Option<StoreKey>) -> &'_ dyn StoreDriver {
            self
        }

        fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
            self
        }

        fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
            self
        }

        fn register_remove_callback(
            self: Arc<Self>,
            _callback: RemoveCallback,
        ) -> Result<(), Error> {
            Ok(())
        }
    }

    default_health_status_indicator!(GatedSlowStore);

    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let slow = Arc::new(GatedSlowStore {
        gate: Mutex::new(Some(gate_rx)),
        started_tx: Mutex::new(Some(started_tx)),
    });
    let fast = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow = Arc::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast,
        Store::new(slow.clone()),
    ));

    let data = make_random_data(256);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();

    // Sanity: nothing in flight, slow store has nothing, fast store has
    // nothing -> NotFound.
    assert_eq!(
        fast_slow.has(digest).await?,
        None,
        "Pre-condition: blob should be absent before any writer starts",
    );

    let writer_store = fast_slow.clone();
    let writer_data = data.clone();
    let writer = tokio::spawn(async move {
        writer_store
            .update_oneshot(digest, writer_data.into())
            .await
    });

    // Wait until the slow store's update is actually being driven, which
    // proves the in-flight registration is live.
    started_rx
        .await
        .map_err(|e| make_err!(Code::Internal, "started signal lost: {e:?}"))?;

    // Concurrent observer: the slow store will return None (its
    // has_with_results above), so the only way this can be Some is via
    // the in-flight map wait.
    let observer_store = fast_slow.clone();
    let mut observer = tokio::spawn(async move { observer_store.has(digest).await });

    // Prove that the observer is blocked waiting for the in-flight write.
    // It should not resolve before the gate is released.
    tokio::select! {
        _ = &mut observer => panic!("Observer resolved before writer completed"),
        () = tokio::time::sleep(Duration::from_millis(10)) => {}
    }

    // Release the writer and confirm the in-flight tracker is cleaned up.
    gate_tx
        .send(())
        .map_err(|()| make_err!(Code::Internal, "Failed to release slow-store gate"))?;
    writer
        .await
        .map_err(|e| make_err!(Code::Internal, "writer join error: {e:?}"))??;

    let has_result = observer
        .await
        .map_err(|e| make_err!(Code::Internal, "observer join error: {e:?}"))??;

    assert_eq!(
        has_result,
        Some(data.len() as u64),
        "Concurrent has() must wait for and see in-flight slow write",
    );

    // After completion the fast store still has the blob, but has() should
    // return None since we never fallback to checking the fast store.
    assert_eq!(
        fast_slow.has(digest).await?,
        None,
        "Post-write has() should not see the blob via fast-store fallback",
    );

    Ok(())
}

/// A wedged slow write must not hang `has()` with it: past the in-flight
/// wait timeout the key is reported missing, so `FindMissingBlobs` and
/// reads of a just-uploaded blob degrade to a re-upload instead of
/// blocking for as long as the stuck writer lives.
#[nativelink_test(start_paused = true)]
async fn has_stops_waiting_on_wedged_in_flight_write() -> Result<(), Error> {
    #[derive(MetricsComponent)]
    struct WedgedSlowStore {
        /// Held open for the whole test, so the slow write never finishes.
        _gate_tx: tokio::sync::oneshot::Sender<()>,
        gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        started_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl StoreDriver for WedgedSlowStore {
        async fn post_init(self: Arc<Self>) -> Result<(), Error> {
            Ok(())
        }

        async fn has_with_results(
            self: Pin<&Self>,
            _keys: &[StoreKey<'_>],
            _results: &mut [Option<u64>],
        ) -> Result<(), Error> {
            Ok(())
        }

        async fn update(
            self: Pin<&Self>,
            _key: StoreKey<'_>,
            mut reader: DropCloserReadHalf,
            _size_info: UploadSizeInfo,
        ) -> Result<u64, Error> {
            let started_tx = self.started_tx.lock().unwrap().take();
            if let Some(tx) = started_tx {
                let _ = tx.send(());
            }
            // Wait on a sender the test never drops or fires: the write is
            // wedged, holding its in-flight entry's lock.
            let gate = self.gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            reader.drain().await
        }

        async fn get_part(
            self: Pin<&Self>,
            _key: StoreKey<'_>,
            writer: &mut DropCloserWriteHalf,
            _offset: u64,
            _length: Option<u64>,
        ) -> Result<(), Error> {
            writer.send_eof()
        }

        fn inner_store(&self, _key: Option<StoreKey>) -> &'_ dyn StoreDriver {
            self
        }

        fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
            self
        }

        fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
            self
        }

        fn register_remove_callback(
            self: Arc<Self>,
            _callback: RemoveCallback,
        ) -> Result<(), Error> {
            Ok(())
        }
    }

    default_health_status_indicator!(WedgedSlowStore);

    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let slow = Arc::new(WedgedSlowStore {
        _gate_tx: gate_tx,
        gate: Mutex::new(Some(gate_rx)),
        started_tx: Mutex::new(Some(started_tx)),
    });
    let fast = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow = Arc::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 30,
            leader_inactivity_timeout_s: 0,
        },
        fast,
        Store::new(slow),
    ));

    let data = make_random_data(256);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();

    let writer_store = fast_slow.clone();
    let writer =
        tokio::spawn(async move { writer_store.update_oneshot(digest, data.into()).await });
    started_rx
        .await
        .map_err(|e| make_err!(Code::Internal, "started signal lost: {e:?}"))?;

    // The observer must come back on its own, reporting the key missing,
    // once the in-flight wait timeout elapses (paused time auto-advances).
    assert_eq!(
        fast_slow.has(digest).await?,
        None,
        "has() must report a key missing once its wedged in-flight write exceeds the wait timeout",
    );

    // The write is now older than the deadline, so later checks must not
    // pay the wait again: this resolves without the clock advancing.
    let second = fast_slow.has(digest);
    tokio::select! {
        biased;
        res = second => assert_eq!(
            res?,
            None,
            "a stale in-flight entry must be reported missing",
        ),
        () = tokio::time::sleep(Duration::from_millis(1)) => {
            panic!("has() on a stale in-flight entry waited on the clock again")
        }
    }

    writer.abort();
    Ok(())
}

/// The timeout above invites a re-upload while the wedged writer still
/// exists, so two writers of one key overlap. The first writer's guard must
/// not remove the second writer's in-flight entry when it is dropped: an
/// observer that starts after the wedged writer dies must still see the
/// live writer's result.
#[nativelink_test(start_paused = true)]
async fn dropped_writer_does_not_remove_successors_in_flight_entry() -> Result<(), Error> {
    #[derive(MetricsComponent)]
    struct QueuedGatesSlowStore {
        /// One (started, gate) pair per expected `update` call, in order.
        calls: Mutex<
            Vec<(
                tokio::sync::oneshot::Sender<()>,
                tokio::sync::oneshot::Receiver<()>,
            )>,
        >,
    }

    #[async_trait]
    impl StoreDriver for QueuedGatesSlowStore {
        async fn post_init(self: Arc<Self>) -> Result<(), Error> {
            Ok(())
        }

        async fn has_with_results(
            self: Pin<&Self>,
            _keys: &[StoreKey<'_>],
            _results: &mut [Option<u64>],
        ) -> Result<(), Error> {
            Ok(())
        }

        async fn update(
            self: Pin<&Self>,
            _key: StoreKey<'_>,
            mut reader: DropCloserReadHalf,
            _size_info: UploadSizeInfo,
        ) -> Result<u64, Error> {
            let maybe_call = {
                let mut calls = self.calls.lock().unwrap();
                if calls.is_empty() {
                    None
                } else {
                    Some(calls.remove(0))
                }
            };
            if let Some((started_tx, gate_rx)) = maybe_call {
                let _ = started_tx.send(());
                let _ = gate_rx.await;
            }
            reader.drain().await
        }

        async fn get_part(
            self: Pin<&Self>,
            _key: StoreKey<'_>,
            writer: &mut DropCloserWriteHalf,
            _offset: u64,
            _length: Option<u64>,
        ) -> Result<(), Error> {
            writer.send_eof()
        }

        fn inner_store(&self, _key: Option<StoreKey>) -> &'_ dyn StoreDriver {
            self
        }

        fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
            self
        }

        fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
            self
        }

        fn register_remove_callback(
            self: Arc<Self>,
            _callback: RemoveCallback,
        ) -> Result<(), Error> {
            Ok(())
        }
    }

    default_health_status_indicator!(QueuedGatesSlowStore);

    let (started_a_tx, started_a_rx) = tokio::sync::oneshot::channel::<()>();
    let (_gate_a_tx, gate_a_rx) = tokio::sync::oneshot::channel::<()>();
    let (started_b_tx, started_b_rx) = tokio::sync::oneshot::channel::<()>();
    let (gate_b_tx, gate_b_rx) = tokio::sync::oneshot::channel::<()>();
    let slow = Arc::new(QueuedGatesSlowStore {
        calls: Mutex::new(vec![(started_a_tx, gate_a_rx), (started_b_tx, gate_b_rx)]),
    });
    let fast = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow = Arc::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast,
        Store::new(slow),
    ));

    let data = make_random_data(256);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();

    // Writer A wedges (its gate sender is kept but never fired).
    let store_a = fast_slow.clone();
    let data_a = data.clone();
    let writer_a = tokio::spawn(async move { store_a.update_oneshot(digest, data_a.into()).await });
    started_a_rx
        .await
        .map_err(|e| make_err!(Code::Internal, "writer A started signal lost: {e:?}"))?;

    // Writer B re-uploads the same key, replacing A's in-flight entry.
    let store_b = fast_slow.clone();
    let data_b = data.clone();
    let writer_b = tokio::spawn(async move { store_b.update_oneshot(digest, data_b.into()).await });
    started_b_rx
        .await
        .map_err(|e| make_err!(Code::Internal, "writer B started signal lost: {e:?}"))?;

    // The wedged writer dies. Its guard must leave B's entry alone.
    writer_a.abort();
    drop(writer_a.await);

    // An observer must still see B's in-flight write...
    let observer_store = fast_slow.clone();
    let observer = tokio::spawn(async move { observer_store.has(digest).await });

    // ...so once B completes, the observer reports the size instead of the
    // immediate "missing" a removed entry would give.
    gate_b_tx
        .send(())
        .map_err(|()| make_err!(Code::Internal, "Failed to release writer B's gate"))?;
    writer_b
        .await
        .map_err(|e| make_err!(Code::Internal, "writer B join error: {e:?}"))??;
    let has_result = observer
        .await
        .map_err(|e| make_err!(Code::Internal, "observer join error: {e:?}"))??;
    assert_eq!(
        has_result,
        Some(data.len() as u64),
        "Observer must see writer B's in-flight write after writer A's guard dropped",
    );

    Ok(())
}

/// `has()` consults the fast store after the slow store reports `NotFound`.
/// This is asserted indirectly above by `fast_store_only_value_is_reported_by_has`;
/// here we additionally assert that when the slow store DOES have the blob,
/// the fast store is NOT consulted (avoiding the extra round trip).
#[nativelink_test]
async fn has_does_not_consult_fast_store_when_slow_store_hits() -> Result<(), Error> {
    #[derive(MetricsComponent)]
    struct CountingFastStore {
        inner: Arc<MemoryStore>,
        has_calls: Arc<AtomicU64>,
    }

    #[async_trait]
    impl StoreDriver for CountingFastStore {
        async fn post_init(self: Arc<Self>) -> Result<(), Error> {
            Ok(())
        }

        async fn has_with_results(
            self: Pin<&Self>,
            keys: &[StoreKey<'_>],
            results: &mut [Option<u64>],
        ) -> Result<(), Error> {
            self.has_calls.fetch_add(1, Ordering::Acquire);
            Pin::new(self.inner.as_ref())
                .has_with_results(keys, results)
                .await
        }

        async fn update(
            self: Pin<&Self>,
            key: StoreKey<'_>,
            reader: DropCloserReadHalf,
            size_info: UploadSizeInfo,
        ) -> Result<u64, Error> {
            Pin::new(self.inner.as_ref())
                .update(key, reader, size_info)
                .await
        }

        async fn get_part(
            self: Pin<&Self>,
            key: StoreKey<'_>,
            writer: &mut DropCloserWriteHalf,
            offset: u64,
            length: Option<u64>,
        ) -> Result<(), Error> {
            Pin::new(self.inner.as_ref())
                .get_part(key, writer, offset, length)
                .await
        }

        fn inner_store(&self, _key: Option<StoreKey>) -> &'_ dyn StoreDriver {
            self
        }

        fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
            self
        }

        fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
            self
        }

        fn register_remove_callback(
            self: Arc<Self>,
            _callback: RemoveCallback,
        ) -> Result<(), Error> {
            Ok(())
        }
    }

    default_health_status_indicator!(CountingFastStore);

    let has_calls = Arc::new(AtomicU64::new(0));
    let fast_inner = MemoryStore::new(&MemorySpec::default());
    let fast = Store::new(Arc::new(CountingFastStore {
        inner: fast_inner,
        has_calls: has_calls.clone(),
    }));
    let slow = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow = Arc::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast,
        slow.clone(),
    ));

    let data = make_random_data(128);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();
    slow.update_oneshot(digest, data.clone().into()).await?;

    let before = has_calls.load(Ordering::Acquire);
    assert_eq!(
        fast_slow.has(digest).await?,
        Some(data.len() as u64),
        "Slow-store-only blob must be reported via slow lookup",
    );
    let after = has_calls.load(Ordering::Acquire);
    assert_eq!(
        after, before,
        "Fast store has() must not be consulted when the slow store already reports the blob",
    );

    Ok(())
}

// Helpers for the gated-slow-store tests below. A `GatedSlowStore2` that
// blocks `update()` on a oneshot gate and signals when it starts, with
// `has_with_results` always returning all-None so the in-flight map is the
// only thing that can satisfy a concurrent `has()`.
#[derive(MetricsComponent)]
struct GatedSlowStore2 {
    gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    started_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[async_trait]
impl StoreDriver for GatedSlowStore2 {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _keys: &[StoreKey<'_>],
        _results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        let started_tx = self.started_tx.lock().unwrap().take();
        if let Some(tx) = started_tx {
            let _ = tx.send(());
        }
        let gate = self.gate.lock().unwrap().take();
        if let Some(rx) = gate {
            let _ = rx.await;
        }
        reader.drain().await
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        writer.send_eof()
    }

    fn inner_store(&self, _key: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }
    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }
    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(GatedSlowStore2);

/// Cancel-safety: if the surrounding `update()` future is dropped before the
/// slow-store write completes, the `InFlightSlowWriteGuard` must remove the
/// key from `in_flight_slow_writes`. Otherwise the map would leak entries on
/// every cancelled upload and `has()` would falsely report cancelled blobs as
/// present forever.
///
/// This test fails against the pre-fix code (which had no guard at all) and
/// would also fail if the guard's `Drop` impl were removed/broken.
#[nativelink_test]
async fn dropping_update_future_cleans_up_in_flight_entry() -> Result<(), Error> {
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let slow = Arc::new(GatedSlowStore2 {
        gate: Mutex::new(Some(gate_rx)),
        started_tx: Mutex::new(Some(started_tx)),
    });
    // Use a fast store that holds nothing (NoopStore) AND set fast_direction
    // to ReadOnly so the update path is `ignore_fast` -> single slow call,
    // and so the fast-store fallback in `has` returns None. This isolates
    // the in-flight map as the only signal of presence during the upload.
    let fast = Store::new(NoopStore::new());
    let fast_slow = Arc::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Noop(NoopSpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::ReadOnly,
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast,
        Store::new(slow.clone()),
    ));

    let data = make_random_data(64);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();

    let writer_store = fast_slow.clone();
    let writer_data = data.clone();
    let writer = tokio::spawn(async move {
        writer_store
            .update_oneshot(digest, writer_data.into())
            .await
    });

    // Confirm the writer is parked inside slow_store.update() — at this
    // point the in-flight guard is alive.
    started_rx
        .await
        .map_err(|e| make_err!(Code::Internal, "started signal lost: {e:?}"))?;

    let observer_store = fast_slow.clone();
    let mut observer = tokio::spawn(async move { observer_store.has(digest).await });

    // Prove that the observer is blocked waiting for the in-flight write.
    // It should not resolve before the gate is released.
    tokio::select! {
        _ = &mut observer => panic!("Observer resolved before writer completed"),
        () = tokio::time::sleep(Duration::from_millis(10)) => {}
    }

    // Cancel the writer. The guard's Drop should remove the entry.
    writer.abort();
    // Awaiting a cancelled JoinHandle resolves; ignore the JoinError.
    drop(writer.await);

    // The gate is now stale (writer is gone) — drop the receiver explicitly
    // by releasing the sender to avoid any hang in unrelated code paths.
    drop(gate_tx);

    let has_result = observer
        .await
        .map_err(|e| make_err!(Code::Internal, "observer join error: {e:?}"))??;

    assert_eq!(
        has_result, None,
        "Pre-cancel: in-flight slow write must be aborted and return None",
    );

    assert_eq!(
        fast_slow.has(digest).await?,
        None,
        "Post-cancel: in-flight entry must be removed; \
         has() must NOT see the cancelled upload",
    );

    Ok(())
}

// Two more valid 64-hex-char digests for the multi-key mixed test below.
const VALID_HASH_B: &str = "0123456789abcdef000000000000000000020000000000000123456789abcdef";
const VALID_HASH_C: &str = "0123456789abcdef000000000000000000030000000000000123456789abcdef";
const VALID_HASH_D: &str = "0123456789abcdef000000000000000000040000000000000123456789abcdef";

/// Wraps a `GatedSlowStore2` so `has_with_results` returns `Some` for any
/// digest pre-populated in `known` and `None` otherwise, while still
/// delegating writes through the gated inner so timing is controllable.
#[derive(MetricsComponent)]
struct MapBackedSlow {
    inner: Arc<GatedSlowStore2>,
    known: std::collections::HashMap<DigestInfo, u64>,
}
#[async_trait]
impl StoreDriver for MapBackedSlow {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        for (k, r) in keys.iter().zip(results.iter_mut()) {
            if let StoreKey::Digest(d) = k
                && let Some(sz) = self.known.get(d)
            {
                *r = Some(*sz);
            }
        }
        Ok(())
    }
    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        // Delegate to the gated inner so timing is controllable.
        Pin::new(self.inner.as_ref())
            .update(key, reader, size_info)
            .await
    }
    async fn get_part(
        self: Pin<&Self>,
        _k: StoreKey<'_>,
        w: &mut DropCloserWriteHalf,
        _o: u64,
        _l: Option<u64>,
    ) -> Result<(), Error> {
        w.send_eof()
    }
    fn inner_store(&self, _k: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }
    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }
    fn register_remove_callback(self: Arc<Self>, _cb: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}
default_health_status_indicator!(MapBackedSlow);

/// `has_with_results` must independently classify each requested key. With
/// four keys — one only in the slow store, one with an in-flight slow write,
/// one only in the fast store, and one absent everywhere — the returned
/// slice must reflect each key's true state and not e.g. report the
/// in-flight size for unrelated keys.
#[nativelink_test]
async fn has_with_results_handles_mixed_key_sources() -> Result<(), Error> {
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let slow_inner = Arc::new(GatedSlowStore2 {
        gate: Mutex::new(Some(gate_rx)),
        started_tx: Mutex::new(Some(started_tx)),
    });

    // Populate the wrapper so `has_with_results` reports the slow-only key.
    let slow_only_size: u64 = 11;
    let in_flight_size: u64 = 22;
    let fast_only_size: u64 = 33;

    let slow_only_digest = DigestInfo::try_new(VALID_HASH, slow_only_size).unwrap();
    let in_flight_digest = DigestInfo::try_new(VALID_HASH_B, in_flight_size).unwrap();
    let fast_only_digest = DigestInfo::try_new(VALID_HASH_C, fast_only_size).unwrap();
    let missing_digest = DigestInfo::try_new(VALID_HASH_D, 44).unwrap();

    let mut known = std::collections::HashMap::new();
    known.insert(slow_only_digest, slow_only_size);
    let slow = Arc::new(MapBackedSlow {
        inner: slow_inner.clone(),
        known,
    });

    let fast = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow = Arc::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::ReadOnly,
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast.clone(),
        Store::new(slow.clone()),
    ));

    // Seed the fast store with the fast-only blob directly.
    fast.update_oneshot(
        fast_only_digest,
        make_random_data(usize::try_from(fast_only_size).unwrap()).into(),
    )
    .await?;

    // Kick off the in-flight slow write and wait until it's parked.
    let writer_store = fast_slow.clone();
    let writer = tokio::spawn(async move {
        writer_store
            .update_oneshot(
                in_flight_digest,
                make_random_data(usize::try_from(in_flight_size).unwrap()).into(),
            )
            .await
    });
    started_rx
        .await
        .map_err(|e| make_err!(Code::Internal, "started signal lost: {e:?}"))?;

    // Now query all four keys in one call.
    let keys: [StoreKey<'static>; 4] = [
        StoreKey::Digest(slow_only_digest),
        StoreKey::Digest(in_flight_digest),
        StoreKey::Digest(fast_only_digest),
        StoreKey::Digest(missing_digest),
    ];

    let observer_store = fast_slow.clone();
    let mut observer = tokio::spawn(async move {
        let mut results: [Option<u64>; 4] = [None; 4];
        observer_store
            .as_store_driver_pin()
            .has_with_results(&keys, &mut results)
            .await?;
        Ok::<_, Error>(results)
    });

    // Prove that the observer is blocked waiting for the in-flight write.
    // It should not resolve before the gate is released.
    tokio::select! {
        _ = &mut observer => panic!("Observer resolved before writer completed"),
        () = tokio::time::sleep(Duration::from_millis(10)) => {}
    }

    // Cleanup: release the gated writer.
    gate_tx
        .send(())
        .map_err(|()| make_err!(Code::Internal, "Failed to release slow-store gate"))?;
    writer
        .await
        .map_err(|e| make_err!(Code::Internal, "writer join error: {e:?}"))??;

    let results = observer
        .await
        .map_err(|e| make_err!(Code::Internal, "observer join error: {e:?}"))??;

    assert_eq!(results[0], Some(slow_only_size), "slow-only key");
    assert_eq!(results[1], Some(in_flight_size), "in-flight key");
    assert_eq!(
        results[2], None,
        "fast-only key should be None because we do not check fast store"
    );
    assert_eq!(results[3], None, "missing key must stay None");

    Ok(())
}

// Huge-blob dedup bypass: a `CountingSlowStore` counts get_part calls.
// Under dedup all readers collapse to one call; under bypass each reader
// drives its own and the fast tier stays empty.

/// `MemoryStore` wrapper that counts `get_part` invocations.
#[derive(MetricsComponent)]
struct CountingSlowStore {
    inner: Arc<MemoryStore>,
    get_part_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl StoreDriver for CountingSlowStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Pin::new(self.inner.as_ref())
            .has_with_results(keys, results)
            .await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        Pin::new(self.inner.as_ref())
            .update(key, reader, size_info)
            .await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        self.get_part_calls.fetch_add(1, Ordering::AcqRel);
        Pin::new(self.inner.as_ref())
            .get_part(key, writer, offset, length)
            .await
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }
    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }
    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(CountingSlowStore);

#[nativelink_test]
async fn huge_blob_bypasses_dedup_and_skips_populate() -> Result<(), Error> {
    // 1 KiB threshold so a 2 KiB blob trips the bypass.
    const THRESHOLD: u64 = 1024;
    const BLOB_SIZE: usize = 2 * 1024;
    const READERS: usize = 8;

    let original_data = make_random_data(BLOB_SIZE);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();

    // Seed the slow tier directly so the fast tier starts empty.
    let inner_slow = MemoryStore::new(&MemorySpec::default());
    inner_slow
        .update_oneshot(digest, original_data.clone().into())
        .await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let counting = Arc::new(CountingSlowStore {
        inner: inner_slow,
        get_part_calls: calls.clone(),
    });
    let fast_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let slow_store = Store::new(counting);
    let fast_slow_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: THRESHOLD,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_store.clone(),
        slow_store,
    ));

    // Fan out READERS concurrent get_part calls.
    let mut joins = Vec::with_capacity(READERS);
    for _ in 0..READERS {
        let store = fast_slow_store.clone();
        let expected = original_data.clone();
        joins.push(tokio::spawn(async move {
            let got = store.get_part_unchunked(digest, 0, None).await?;
            assert_eq!(got.as_ref(), expected.as_slice(), "data mismatch");
            Ok::<_, Error>(())
        }));
    }
    for j in joins {
        j.await
            .map_err(|e| make_err!(Code::Internal, "join failed: {e}"))??;
    }

    // Bypass: one slow-store call per reader.
    assert_eq!(
        calls.load(Ordering::Acquire),
        READERS,
        "expected {READERS} slow-store get_part calls under bypass, observed dedup"
    );

    // Fast tier must stay empty.
    assert!(
        fast_store.has(digest).await?.is_none(),
        "huge-blob bypass populated the fast tier; that defeats the point of the bypass"
    );

    Ok(())
}

#[nativelink_test]
async fn small_blob_still_dedups_and_populates() -> Result<(), Error> {
    // 64-byte blob sits below the 1 MiB threshold, so dedup runs.
    const THRESHOLD: u64 = 1024 * 1024;
    const BLOB_SIZE: usize = 64;
    const READERS: usize = 8;

    let original_data = make_random_data(BLOB_SIZE);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();

    let inner_slow = MemoryStore::new(&MemorySpec::default());
    inner_slow
        .update_oneshot(digest, original_data.clone().into())
        .await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let counting = Arc::new(CountingSlowStore {
        inner: inner_slow,
        get_part_calls: calls.clone(),
    });
    let fast_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let slow_store = Store::new(counting);
    let fast_slow_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: THRESHOLD,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_store.clone(),
        slow_store,
    ));

    let mut joins = Vec::with_capacity(READERS);
    for _ in 0..READERS {
        let store = fast_slow_store.clone();
        let expected = original_data.clone();
        joins.push(tokio::spawn(async move {
            let got = store.get_part_unchunked(digest, 0, None).await?;
            assert_eq!(got.as_ref(), expected.as_slice(), "data mismatch");
            Ok::<_, Error>(())
        }));
    }
    for j in joins {
        j.await
            .map_err(|e| make_err!(Code::Internal, "join failed: {e}"))??;
    }

    // Dedup: all readers collapse to one slow-store call.
    assert_eq!(
        calls.load(Ordering::Acquire),
        1,
        "small-blob path lost dedup; observed >1 slow-store call"
    );

    // Fast tier should be populated.
    assert!(
        fast_store.has(digest).await?.is_some(),
        "small-blob path failed to populate the fast tier"
    );

    Ok(())
}

#[nativelink_test]
async fn bypass_threshold_is_inclusive_at_exact_size() -> Result<(), Error> {
    // Bypass is `size >= threshold`, so size == threshold must bypass.
    const SIZE: usize = 4096;
    const READERS: usize = 4;

    let original_data = make_random_data(SIZE);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();

    let inner_slow = MemoryStore::new(&MemorySpec::default());
    inner_slow
        .update_oneshot(digest, original_data.clone().into())
        .await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let counting = Arc::new(CountingSlowStore {
        inner: inner_slow,
        get_part_calls: calls.clone(),
    });
    let fast_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let slow_store = Store::new(counting);
    let fast_slow_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: SIZE as u64,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_store.clone(),
        slow_store,
    ));

    let mut joins = Vec::with_capacity(READERS);
    for _ in 0..READERS {
        let store = fast_slow_store.clone();
        joins.push(tokio::spawn(async move {
            let _ignored = store.get_part_unchunked(digest, 0, None).await?;
            Ok::<_, Error>(())
        }));
    }
    for j in joins {
        j.await
            .map_err(|e| make_err!(Code::Internal, "join failed: {e}"))??;
    }

    assert_eq!(
        calls.load(Ordering::Acquire),
        READERS,
        "size == threshold should bypass dedup but observed dedup",
    );
    Ok(())
}

/// Fast store with a stale map entry: `has()` says present, `get_part`
/// returns `NotFound` (after `bytes_before_error` bytes, if non-zero).
#[derive(MetricsComponent)]
struct StaleFastStore {
    inner: Arc<MemoryStore>,
    reported_size: u64,
    bytes_before_error: u64,
    get_part_calls: Arc<AtomicU64>,
}

#[async_trait]
impl StoreDriver for StaleFastStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _digests: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        // Stale entry: report present regardless of backing data.
        for result in results.iter_mut() {
            *result = Some(self.reported_size);
        }
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        digest: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        // Accept the fall-through repopulate.
        Pin::new(self.inner.as_ref())
            .update(digest, reader, size_info)
            .await
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        self.get_part_calls.fetch_add(1, Ordering::AcqRel);
        if self.bytes_before_error > 0 {
            let partial_len = usize::try_from(self.bytes_before_error)
                .err_tip(|| "bytes_before_error exceeds usize")?;
            writer.send(Bytes::from(vec![0u8; partial_len])).await?;
        }
        Err(make_err!(
            Code::NotFound,
            "stale eviction-map entry: file missing on disk"
        ))
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(StaleFastStore);

fn make_stores_with_stale_fast(
    reported_size: u64,
    bytes_before_error: u64,
) -> (Store, Store, Arc<AtomicU64>) {
    let get_part_calls = Arc::new(AtomicU64::new(0));
    let fast_store = Store::new(Arc::new(StaleFastStore {
        inner: MemoryStore::new(&MemorySpec::default()),
        reported_size,
        bytes_before_error,
        get_part_calls: get_part_calls.clone(),
    }));
    let slow_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_store,
        slow_store.clone(),
    ));
    (fast_slow_store, slow_store, get_part_calls)
}

/// A stale fast-store map entry must fall through to the slow store.
#[nativelink_test]
async fn get_part_falls_through_to_slow_on_stale_fast_map_entry() -> Result<(), Error> {
    let original_data = make_random_data(MEGABYTE_SZ);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();
    let (fast_slow_store, slow_store, fast_get_part_calls) =
        make_stores_with_stale_fast(original_data.len() as u64, 0);

    // Only the slow store holds the data.
    slow_store
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    let served = fast_slow_store
        .get_part_unchunked(digest, 0, None)
        .await
        .err_tip(|| "fast_slow get_part should fall through to slow store")?;

    // Fast store always errors, so bytes can only come from the slow store.
    assert_eq!(served, original_data, "served data must match slow store");
    assert_eq!(
        fast_get_part_calls.load(Ordering::Acquire),
        1,
        "fast store get_part must be attempted exactly once before falling through"
    );

    Ok(())
}

/// `NotFound` after partial bytes of a digest is a resume: the bytes the
/// fast store sent are a correct prefix of an immutable blob, so the slow
/// store serves the rest from where the fast one stopped and the caller
/// sees the whole blob.
#[nativelink_test]
async fn get_part_resumes_from_slow_after_partial_fast_read() -> Result<(), Error> {
    let original_data = make_random_data(MEGABYTE_SZ);
    let digest = DigestInfo::try_new(VALID_HASH, original_data.len()).unwrap();
    let (fast_slow_store, slow_store, fast_get_part_calls) =
        make_stores_with_stale_fast(original_data.len() as u64, 16);

    slow_store
        .update_oneshot(digest, original_data.clone().into())
        .await?;

    let served = fast_slow_store
        .get_part_unchunked(digest, 0, None)
        .await
        .err_tip(|| "a short fast read of a digest must resume from the slow store")?;

    // The stale fast store sends sixteen zero bytes and stops; the slow
    // store has to have served everything after them.
    assert_eq!(served.len(), original_data.len());
    assert_eq!(&served[16..], &original_data[16..]);
    assert_eq!(
        fast_get_part_calls.load(Ordering::Acquire),
        1,
        "fast store get_part must be attempted exactly once"
    );

    // A range read resumes within the range.
    let served = fast_slow_store
        .get_part_unchunked(digest, 100, Some(1000))
        .await?;
    assert_eq!(served.len(), 1000);
    assert_eq!(&served[16..], &original_data[116..1100]);

    Ok(())
}

/// A key that is not a digest could hold different content in each tier,
/// so a short read of one stays an error rather than splicing the tiers.
#[nativelink_test]
async fn get_part_propagates_not_found_after_partial_fast_read_of_a_plain_key() -> Result<(), Error>
{
    let original_data = make_random_data(MEGABYTE_SZ);
    let key = StoreKey::new_str("some-action-cache-entry");
    let (fast_slow_store, slow_store, fast_get_part_calls) =
        make_stores_with_stale_fast(original_data.len() as u64, 16);

    slow_store
        .update_oneshot(key.borrow(), original_data.clone().into())
        .await?;

    let err = fast_slow_store
        .get_part_unchunked(key.borrow(), 0, None)
        .await
        .expect_err("a short fast read of a plain key must not resume");
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    assert_eq!(fast_get_part_calls.load(Ordering::Acquire), 1);

    Ok(())
}

/// A slow store that sends part of a blob and then loses it, the way an
/// evicting tier behind a gRPC store does.
#[derive(MetricsComponent)]
struct PartialThenGoneStore {
    bytes_before_error: usize,
}

#[async_trait]
impl StoreDriver for PartialThenGoneStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        for (key, result) in keys.iter().zip(results.iter_mut()) {
            *result = match key {
                StoreKey::Digest(d) => Some(d.size_bytes()),
                StoreKey::Str(_) => None,
            };
        }
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        reader.drain().await
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        writer
            .send(Bytes::from(vec![1u8; self.bytes_before_error]))
            .await?;
        Err(make_err!(Code::NotFound, "the key is gone under the read"))
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(PartialThenGoneStore);

/// A `NotFound` the slow store raises under the read names the digest, the
/// way one for a blob that was never there does, so the worker reports the
/// missing input and the client re-uploads exactly that blob.
#[nativelink_test]
async fn slow_store_not_found_under_the_read_names_the_digest() -> Result<(), Error> {
    let digest = DigestInfo::try_new(VALID_HASH, 4096).unwrap();
    let fast_slow_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(MemoryStore::new(&MemorySpec::default())),
        Store::new(Arc::new(PartialThenGoneStore {
            bytes_before_error: 1024,
        })),
    ));

    let err = fast_slow_store
        .get_part_unchunked(digest, 0, None)
        .await
        .expect_err("the slow store lost the blob under the read");
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    assert_eq!(
        err.context,
        ErrorContext::MissingDigest {
            hash: digest.packed_hash().to_string(),
            size: 4096,
            digest_function: None,
        },
        "{err:?}"
    );

    Ok(())
}

/// Both directions that keep uploads out of the slow store take the branch.
async fn has_counts_the_fast_store_when_the_slow_store_takes_no_uploads(
    slow_direction: StoreDirection,
) -> Result<(), Error> {
    let (fast_slow_store, fast_store, slow_store) =
        make_stores_direction(StoreDirection::Both, slow_direction);

    // An upload lands in the fast store only: the slow one takes no writes.
    let uploaded = DigestInfo::try_new(VALID_HASH, 3)?;
    fast_slow_store
        .update_oneshot(uploaded, Bytes::from_static(b"new"))
        .await?;
    assert_eq!(slow_store.has(uploaded).await?, None, "{slow_direction:?}");
    assert_eq!(
        fast_store.has(uploaded).await?,
        Some(3),
        "{slow_direction:?}"
    );

    // A blob that predates the fast tier sits in the slow store alone.
    let old = DigestInfo::try_new(VALID_HASH_B, 3)?;
    slow_store
        .update_oneshot(old, Bytes::from_static(b"old"))
        .await?;

    let absent = DigestInfo::try_new(VALID_HASH_C, 3)?;

    let mut results = [None, None, None];
    fast_slow_store
        .has_with_results(&[uploaded.into(), old.into(), absent.into()], &mut results)
        .await?;
    assert_eq!(
        results,
        [Some(3), Some(3), None],
        "{slow_direction:?}: presence covers the fast store, where uploads land, and the slow one, where the old data is"
    );
    Ok(())
}

#[nativelink_test]
async fn has_counts_the_fast_store_when_the_slow_store_is_read_only() -> Result<(), Error> {
    has_counts_the_fast_store_when_the_slow_store_takes_no_uploads(StoreDirection::ReadOnly).await
}

#[nativelink_test]
async fn has_counts_the_fast_store_when_the_slow_store_is_get_only() -> Result<(), Error> {
    has_counts_the_fast_store_when_the_slow_store_takes_no_uploads(StoreDirection::Get).await
}

#[nativelink_test]
async fn has_still_skips_the_fast_store_when_the_slow_store_is_writable() -> Result<(), Error> {
    let (fast_slow_store, fast_store, _slow_store) = make_stores();
    let only_in_fast = DigestInfo::try_new(VALID_HASH, 4)?;
    fast_store
        .update_oneshot(only_in_fast, Bytes::from_static(b"fast"))
        .await?;
    assert_eq!(
        fast_slow_store.has(only_in_fast).await?,
        None,
        "a blob only the fast store holds is reported missing so the client re-uploads it to the slow store"
    );
    Ok(())
}

#[nativelink_test]
async fn incomplete_upload_preserves_memory_and_filesystem_values() -> Result<(), Error> {
    let filesystem = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: make_temp_path("upload_integrity_content"),
        temp_path: make_temp_path("upload_integrity_temp"),
        block_size: 1,
        ..Default::default()
    })
    .await?;
    for store in [
        Store::new(MemoryStore::new(&MemorySpec::default())),
        Store::new(filesystem),
    ] {
        // AC and encoded values need not match the size in their key.
        let key = DigestInfo::try_new(VALID_HASH, 999)?;
        let good = Bytes::from(vec![7; 78]);
        store.update_oneshot(key, good.clone()).await?;
        for (size_info, payload) in [
            (UploadSizeInfo::ExactSize(78), Bytes::new()),
            (UploadSizeInfo::ExactSize(78), Bytes::from_static(b"short")),
            (UploadSizeInfo::ExactSize(78), Bytes::from(vec![9; 79])),
            (UploadSizeInfo::MaxSize(78), Bytes::from(vec![9; 79])),
        ] {
            let (mut tx, rx) = make_buf_channel_pair();
            let send = async move {
                if !payload.is_empty() {
                    tx.send(payload).await?;
                }
                tx.send_eof()
            };
            let (result, _) = tokio::join!(store.update(key, rx, size_info), send);
            assert_eq!(result.unwrap_err().code, Code::InvalidArgument);
            assert_eq!(store.get_part_unchunked(key, 0, None).await?, good);
        }
        // A normal write still uses the payload size rather than the key's size.
        let (mut tx, rx) = make_buf_channel_pair();
        let send = async {
            tx.send(good.clone()).await?;
            tx.send_eof()
        };
        let (result, sent) =
            tokio::join!(store.update(key, rx, UploadSizeInfo::ExactSize(78)), send);
        assert_eq!(result?, 78);
        sent?;
    }
    Ok(())
}

#[nativelink_test]
async fn incomplete_slow_read_never_populates_memory_or_filesystem() -> Result<(), Error> {
    for data in [vec![], b"short".to_vec()] {
        let filesystem = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: make_temp_path("short_read_content"),
            temp_path: make_temp_path("short_read_temp"),
            block_size: 1,
            ..Default::default()
        })
        .await?;
        for fast in [
            Store::new(MemoryStore::new(&MemorySpec::default())),
            Store::new(filesystem),
        ] {
            let digest = DigestInfo::try_new(VALID_HASH, 78)?;
            let slow = Store::new(Arc::new(InstrumentedSlowStore {
                digest,
                data: data.clone(),
                get_part_count: AtomicU64::new(0),
                gate: Mutex::new(None),
                has_gate: Mutex::new(None),
            }));
            let store = FastSlowStore::new(
                &FastSlowSpec {
                    fast: StoreSpec::Memory(MemorySpec::default()),
                    slow: StoreSpec::Memory(MemorySpec::default()),
                    fast_direction: StoreDirection::default(),
                    slow_direction: StoreDirection::default(),
                    bypass_dedup_threshold_bytes: 0,
                    has_slow_write_wait_timeout_s: 0,
                    leader_inactivity_timeout_s: 0,
                },
                fast.clone(),
                slow,
            );
            assert_eq!(
                store
                    .get_part_unchunked(digest, 0, None)
                    .await
                    .unwrap_err()
                    .code,
                Code::DataLoss
            );
            assert_eq!(fast.has(digest).await?, None);
        }
    }
    Ok(())
}

/// A cache fill whose slow store stops producing bytes must fail at the
/// inactivity timeout instead of pinning the fill (and every follower
/// waiting on it) to the wedged read forever. Only the stalled fill fails;
/// its loader entry is removed so the next reader leads a fresh fill.
#[nativelink_test(start_paused = true)]
async fn stalled_fill_fails_at_the_inactivity_timeout() -> Result<(), Error> {
    let data = make_random_data(256);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();

    // The gate is never released: the slow store accepts the read and then
    // produces nothing, forever.
    let (_gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let (fast_slow, _slow) =
        make_fast_slow_with_instrumented_slow(digest, data, Some(gate_rx), 0, 1);

    let err = fast_slow
        .get_part_unchunked(digest, 0, None)
        .await
        .expect_err("a fill that moves no bytes must fail at the inactivity timeout");
    assert_eq!(
        err.code,
        Code::DeadlineExceeded,
        "expected the inactivity deadline, got: {err:?}",
    );

    Ok(())
}

/// A slow store that wedges the sizing `has()` (issued before the transfer
/// and its watchdog exist) must fail the fill at the inactivity timeout:
/// without its own bound, a backend that hangs the existence check instead
/// of the read would pin the fill and its dedup entry until restart.
#[nativelink_test(start_paused = true)]
async fn a_wedged_sizing_has_fails_at_the_inactivity_timeout() -> Result<(), Error> {
    let data = make_random_data(256);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();

    // Never released: the existence check hangs forever.
    let (_has_gate_tx, has_gate_rx) = tokio::sync::oneshot::channel::<()>();
    let slow = Arc::new(InstrumentedSlowStore {
        digest,
        data,
        get_part_count: AtomicU64::new(0),
        gate: Mutex::new(None),
        has_gate: Mutex::new(Some(has_gate_rx)),
    });
    let fast = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast_slow = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 1,
        },
        fast,
        Store::new(slow),
    ));

    let err = fast_slow
        .get_part_unchunked(digest, 0, None)
        .await
        .expect_err("a fill whose sizing has() hangs must fail at the inactivity timeout");
    assert_eq!(
        err.code,
        Code::DeadlineExceeded,
        "expected the inactivity deadline, got: {err:?}",
    );
    Ok(())
}

/// A fast store that accepts the whole fill and then holds its commit open
/// until the test releases it, modeling a slow local finalize (fsync under
/// I/O pressure).
#[derive(MetricsComponent)]
struct GatedCommitFastStore {
    commit_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[async_trait]
impl StoreDriver for GatedCommitFastStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        for result in results.iter_mut() {
            *result = None;
        }
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        // Receive the entire transfer (data and EOF) first, then stall the
        // commit until the test releases it.
        let size = reader.drain().await?;
        let commit_gate = self.commit_gate.lock().unwrap().take();
        if let Some(rx) = commit_gate {
            let _ = rx.await;
        }
        Ok(size)
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        writer.send_eof()
    }

    fn inner_store(&self, _key: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(GatedCommitFastStore);

fn make_fast_slow_with_gated_commit(
    digest: DigestInfo,
    data: Vec<u8>,
    commit_gate: tokio::sync::oneshot::Receiver<()>,
    leader_inactivity_timeout_s: usize,
) -> Store {
    let slow = Arc::new(InstrumentedSlowStore {
        digest,
        data,
        get_part_count: AtomicU64::new(0),
        gate: Mutex::new(None),
        has_gate: Mutex::new(None),
    });
    let fast = Arc::new(GatedCommitFastStore {
        commit_gate: Mutex::new(Some(commit_gate)),
    });
    Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s,
        },
        Store::new(fast),
        Store::new(slow),
    ))
}

/// Once the transfer has fully moved (the slow stream delivered EOF and the
/// reader took every in-range byte), the fast tier's commit gets a grace
/// window instead of tripping the watchdog at the first expiry: a slow
/// local sync is not a wedged transfer, and killing the fill there would
/// discard completed work. The zero-length case also pins that a blob
/// which never ticks the activity clock gets the same grace.
#[nativelink_test(start_paused = true)]
async fn a_slow_commit_within_the_grace_window_survives() -> Result<(), Error> {
    for data_len in [0usize, 2048] {
        let data = make_random_data(data_len);
        let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();
        let (commit_gate_tx, commit_gate_rx) = tokio::sync::oneshot::channel::<()>();
        let fast_slow = make_fast_slow_with_gated_commit(digest, data.clone(), commit_gate_rx, 1);

        let fill_store = fast_slow.clone();
        let fill =
            tokio::spawn(async move { fill_store.get_part_unchunked(digest, 0, None).await });

        // Paused time: the transfer completes instantly, the watchdog's
        // first window expires at 1s (entering the commit grace, deadline
        // 2s), and this sleep releases the commit at 1.5s — inside the
        // grace. Pre-grace code killed the fill at the first expiry.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        commit_gate_tx
            .send(())
            .expect("the fill must still be holding its commit gate");
        let read_back = fill
            .await
            .expect("fill task must not panic")
            .err_tip(|| "fill must succeed once the commit completes within the grace")?;
        assert_eq!(read_back, data, "fill of len {data_len} must round-trip");
    }
    Ok(())
}

/// A commit that never finishes must not hold the fill (and its dedup
/// entry) forever just because the transfer completed first: the fast tier
/// can be a remote store, and a wedged remote commit is the same pinned-key
/// failure the watchdog exists to bound. Past the grace window the fill
/// fails, naming the commit phase.
#[nativelink_test(start_paused = true)]
async fn a_wedged_commit_fails_at_the_grace_deadline() -> Result<(), Error> {
    let data = make_random_data(2048);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();
    // Held open for the whole test: the commit wedges forever.
    let (_commit_gate_tx, commit_gate_rx) = tokio::sync::oneshot::channel::<()>();
    let fast_slow = make_fast_slow_with_gated_commit(digest, data, commit_gate_rx, 1);

    let fill_store = fast_slow.clone();
    let fill = tokio::spawn(async move { fill_store.get_part_unchunked(digest, 0, None).await });

    // Bounded: the fill must fail on its own at the grace deadline (~2
    // virtual seconds), well inside this wait, rather than hang forever.
    let err = tokio::time::timeout(Duration::from_mins(10), fill)
        .await
        .expect("a wedged commit must fail at the grace deadline, not pin the fill")
        .expect("fill task must not panic")
        .expect_err("the fill must fail once the commit exceeds its grace window");
    assert_eq!(
        err.code,
        Code::DeadlineExceeded,
        "expected the grace deadline, got: {err:?}",
    );
    assert!(
        err.to_string().contains("the fast tier's commit"),
        "the error must name the commit phase, got: {err:?}",
    );
    Ok(())
}

/// The reader's EOF belongs to the transfer, not to the fast tier's
/// backfill: once the slow stream has delivered every byte and its size
/// checked out, a commit that has not landed yet must not withhold EOF. With
/// no inactivity bound configured (the default) nothing else bounds that
/// wait, so a wedged commit would hold the read open until the client's own
/// deadline.
#[nativelink_test(start_paused = true)]
async fn reader_eof_does_not_wait_for_the_fast_tier_commit() -> Result<(), Error> {
    let data = make_random_data(2048);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();
    let (commit_gate_tx, commit_gate_rx) = tokio::sync::oneshot::channel::<()>();
    // The production default: no cache-fill inactivity bound.
    let fast_slow = make_fast_slow_with_gated_commit(digest, data.clone(), commit_gate_rx, 0);
    let (mut writer, mut reader) = make_buf_channel_pair();

    let read_store = fast_slow.clone();
    let read = tokio::spawn(async move { read_store.get_part(digest, &mut writer, 0, None).await });

    // The slow tier delivered the whole object.
    assert_eq!(reader.recv().await?, data);

    // The fast tier has every byte and is stuck in its commit. The reader is
    // owed EOF anyway.
    assert!(
        tokio::time::timeout(Duration::from_secs(1), reader.recv())
            .await
            .expect("EOF must not wait for the fast tier's commit")?
            .is_empty(),
        "the read must end with an empty buffer",
    );

    // The fill itself still covers the commit, so it finishes once the commit
    // does.
    commit_gate_tx
        .send(())
        .expect("the fill must still be waiting on the commit gate");
    read.await.expect("read task must not panic")?;
    Ok(())
}

/// The sizing `has()` returns `None` both for a missing object and for one
/// the slow store considers expired, so the error names both.
#[nativelink_test]
async fn missing_object_error_names_expiry() -> Result<(), Error> {
    let (fast_slow_store, _fast_store, _slow_store) = make_stores();
    let digest = DigestInfo::try_new(VALID_HASH, 100)?;

    let err = fast_slow_store
        .get_part_unchunked(digest, 0, None)
        .await
        .expect_err("an object in neither tier is not found");
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    let message = err.to_string();
    assert!(
        message.contains("not found in either fast or slow store"),
        "{message}"
    );
    assert!(
        message.contains("or the slow store considers it expired"),
        "{message}"
    );
    Ok(())
}

/// `consider_expired_after_s` makes the object store's `has()` report an old
/// object as missing so clients upload it again, while the object stays
/// readable. A `FastSlowStore` directly over the object store skips its sizing
/// `has()` (`LazyExistenceOnSync`) and reads it. Nesting that store as the slow
/// tier of another `FastSlowStore` must read it as well.
#[nativelink_test]
async fn nested_fast_slow_reads_object_expired_for_has() -> Result<(), Error> {
    const EXPIRE_AFTER_S: u64 = 7 * 24 * 60 * 60;
    const UPDATED_AT_S: u64 = 1_000;
    const BUCKET: &str = "bucket";

    let data = Bytes::from(make_random_data(100));
    let digest = DigestInfo::try_new(VALID_HASH, data.len())?;
    let ops = Arc::new(MockGcsOperations::new());
    ops.add_object_with_timestamp(
        &ObjectPath::new(BUCKET.to_string(), &StoreKey::from(digest).as_str()),
        data.to_vec(),
        UPDATED_AT_S,
    )
    .await;
    let gcs_spec = ExperimentalGcsSpec {
        bucket: BUCKET.to_string(),
        common: CommonObjectSpec {
            consider_expired_after_s: u32::try_from(EXPIRE_AFTER_S).unwrap(),
            ..Default::default()
        },
        ..Default::default()
    };
    let object_store = Store::new(GcsStore::new_with_ops(
        &gcs_spec,
        ops,
        MockInstantWrapped::default,
    )?);
    MockClock::set_time(Duration::from_secs(UPDATED_AT_S + EXPIRE_AFTER_S + 1));

    let fast_slow_spec = |slow| FastSlowSpec {
        fast: StoreSpec::Memory(MemorySpec::default()),
        slow,
        fast_direction: StoreDirection::default(),
        slow_direction: StoreDirection::default(),
        bypass_dedup_threshold_bytes: 0,
        has_slow_write_wait_timeout_s: 0,
        leader_inactivity_timeout_s: 0,
    };
    let inner = Store::new(FastSlowStore::new(
        &fast_slow_spec(StoreSpec::ExperimentalCloudObjectStore(
            ExperimentalCloudObjectSpec::Gcs(gcs_spec),
        )),
        Store::new(MemoryStore::new(&MemorySpec::default())),
        object_store.clone(),
    ));
    let outer = Store::new(FastSlowStore::new(
        &fast_slow_spec(StoreSpec::Memory(MemorySpec::default())),
        Store::new(MemoryStore::new(&MemorySpec::default())),
        inner.clone(),
    ));

    assert_eq!(
        object_store.has(digest).await?,
        None,
        "the object store reports the object as expired"
    );
    assert_eq!(
        outer.get_part_unchunked(digest, 0, None).await?,
        data,
        "the nested fast_slow store reads the expired object"
    );
    assert_eq!(
        inner.get_part_unchunked(digest, 0, None).await?,
        data,
        "the inner fast_slow store reads the expired object"
    );

    let missing = DigestInfo::try_new(VALID_HASH, data.len() + 1)?;
    assert_eq!(
        outer
            .get_part_unchunked(missing, 0, None)
            .await
            .expect_err("an object that does not exist is not found")
            .code,
        Code::NotFound,
    );
    Ok(())
}

/// A memory store that says whether it is a cache tier, and fails every call
/// while `failing` is set, the way a Redis outage does. With
/// `fail_reads_after`, a read sends that many bytes and then fails.
#[derive(Debug, MetricsComponent)]
struct FailingCache {
    inner: Store,
    cache_tier: bool,
    failing: Arc<AtomicBool>,
    /// Fails only writes, as `OOM command not allowed` does.
    failing_writes: Arc<AtomicBool>,
    fail_reads_after: Option<usize>,
    /// Calls the store was asked to answer.
    calls: Arc<AtomicUsize>,
    /// While set, every call waits, as one waits for a Redis client permit
    /// that slow transfers hold.
    busy: Arc<AtomicBool>,
}

impl FailingCache {
    async fn wait_while_busy(&self) {
        if self.busy.load(Ordering::Acquire) {
            core::future::pending::<()>().await;
        }
    }

    fn check(&self) -> Result<(), Error> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if self.failing.load(Ordering::Acquire) {
            return Err(make_err!(Code::Unavailable, "the cache is down"));
        }
        Ok(())
    }
}

#[async_trait]
impl StoreDriver for FailingCache {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.wait_while_busy().await;
        self.check()?;
        self.inner.has_with_results(keys, results).await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.wait_while_busy().await;
        self.check()?;
        if self.failing_writes.load(Ordering::Acquire) {
            return Err(make_err!(Code::Unavailable, "OOM command not allowed"));
        }
        self.inner.update(key, reader, size_info).await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        self.wait_while_busy().await;
        if let Some(sent) = self.fail_reads_after {
            let data = self.inner.get_part_unchunked(key, offset, length).await?;
            writer.send(data.slice(..sent)).await?;
            return Err(make_err!(Code::Unavailable, "the cache failed mid-read"));
        }
        self.check()?;
        self.inner.get_part(key, writer, offset, length).await
    }

    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        self.check()?;
        self.inner.as_store_driver_pin().remove(key).await
    }

    async fn remove_cached(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        self.inner.as_store_driver_pin().remove_cached(key).await
    }

    fn optimized_for(&self, optimization: StoreOptimizations) -> bool {
        self.cache_tier && optimization == StoreOptimizations::CacheTier
    }

    fn inner_store(&self, _key: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(FailingCache);

struct CacheOverMemory {
    fast_slow: Store,
    cache: Store,
    slow: Store,
    failing: Arc<AtomicBool>,
    failing_writes: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
    busy: Arc<AtomicBool>,
}

fn cache_over_memory(
    cache_tier: bool,
    slow_direction: StoreDirection,
    fail_reads_after: Option<usize>,
) -> CacheOverMemory {
    let cache = Store::new(MemoryStore::new(&MemorySpec::default()));
    let slow = Store::new(MemoryStore::new(&MemorySpec::default()));
    let failing = Arc::new(AtomicBool::new(false));
    let failing_writes = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let busy = Arc::new(AtomicBool::new(false));
    let fast = Store::new(Arc::new(FailingCache {
        inner: cache.clone(),
        cache_tier,
        failing: Arc::clone(&failing),
        failing_writes: Arc::clone(&failing_writes),
        fail_reads_after,
        calls: Arc::clone(&calls),
        busy: Arc::clone(&busy),
    }));
    let fast_slow = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction,
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast,
        slow.clone(),
    ));
    CacheOverMemory {
        fast_slow,
        cache,
        slow,
        failing,
        failing_writes,
        calls,
        busy,
    }
}

const CACHED: &[u8] = b"a blob the cache tier and the slow tier both hold";

fn cached_digest() -> DigestInfo {
    compute_buf_digest(CACHED, &mut DigestHasherFunc::Sha256.hasher())
}

/// Writes a blob through `fast_slow`; whether `cache` took it.
async fn cache_took_a_write(fast_slow: &Store, cache: &Store) -> Result<bool, Error> {
    const BLOB: &[u8] = b"a blob written to see whether the cache tier is skipped";
    let digest = compute_buf_digest(BLOB, &mut DigestHasherFunc::Sha256.hasher());
    fast_slow.update_oneshot(digest, BLOB.into()).await?;
    Ok(cache.has(digest).await?.is_some())
}

/// A cache tier that fails is a miss: the read comes from the slow tier,
/// and the fill the cache cannot take costs the read nothing.
#[nativelink_test]
async fn a_failing_cache_tier_is_a_miss() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    let digest = cached_digest();
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    stores.failing.store(true, Ordering::Release);
    assert_eq!(
        stores.fast_slow.get_part_unchunked(digest, 0, None).await?,
        CACHED
    );
    assert_eq!(
        stores.fast_slow.has(digest).await?,
        Some(CACHED.len() as u64)
    );
    Ok(())
}

/// A cache tier failing after part of a read: the read of a digest resumes
/// from the slow tier at the next byte.
#[nativelink_test]
async fn a_cache_tier_failing_mid_read_resumes_from_the_slow_tier() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), Some(10));
    let digest = cached_digest();
    stores.cache.update_oneshot(digest, CACHED.into()).await?;
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    assert_eq!(
        stores.fast_slow.get_part_unchunked(digest, 0, None).await?,
        CACHED
    );
    Ok(())
}

/// Under a slow tier that takes no writes, the cache tier is asked first;
/// when it fails, the slow tier answers.
#[nativelink_test]
async fn a_read_only_slow_tier_answers_for_a_failing_cache_tier() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::ReadOnly, None);
    let digest = cached_digest();
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    stores.failing.store(true, Ordering::Release);
    assert_eq!(
        stores.fast_slow.has(digest).await?,
        Some(CACHED.len() as u64)
    );
    Ok(())
}

/// A fast tier that is not a cache tier keeps failing the read when it
/// fails, as before.
#[nativelink_test]
async fn a_failing_fast_tier_that_is_not_a_cache_still_fails() -> Result<(), Error> {
    let stores = cache_over_memory(false, StoreDirection::default(), None);
    let digest = cached_digest();
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    stores.failing.store(true, Ordering::Release);
    assert!(
        stores
            .fast_slow
            .get_part_unchunked(digest, 0, None)
            .await
            .is_err()
    );
    Ok(())
}

/// An upload goes on when the cache tier fails, and the slow tier decides
/// its result: it succeeds, and the slow tier holds the blob.
#[nativelink_test]
async fn an_upload_succeeds_when_only_the_cache_tier_fails() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    let digest = cached_digest();
    stores.failing.store(true, Ordering::Release);
    stores
        .fast_slow
        .update_oneshot(digest, CACHED.into())
        .await?;
    assert_eq!(stores.slow.has(digest).await?, Some(CACHED.len() as u64));
    assert_eq!(stores.cache.has(digest).await?, None);
    Ok(())
}

/// A failing slow tier still fails the upload, whatever the cache did.
#[nativelink_test]
async fn an_upload_fails_when_the_slow_tier_fails() -> Result<(), Error> {
    let failing = Arc::new(AtomicBool::new(true));
    let fast = Store::new(MemoryStore::new(&MemorySpec::default()));
    let slow = Store::new(Arc::new(FailingCache {
        inner: Store::new(MemoryStore::new(&MemorySpec::default())),
        cache_tier: false,
        failing: Arc::clone(&failing),
        failing_writes: Arc::new(AtomicBool::new(false)),
        fail_reads_after: None,
        calls: Arc::new(AtomicUsize::new(0)),
        busy: Arc::new(AtomicBool::new(false)),
    }));
    let cache = Store::new(Arc::new(FailingCache {
        inner: fast,
        cache_tier: true,
        failing: Arc::new(AtomicBool::new(false)),
        failing_writes: Arc::new(AtomicBool::new(false)),
        fail_reads_after: None,
        calls: Arc::new(AtomicUsize::new(0)),
        busy: Arc::new(AtomicBool::new(false)),
    }));
    let fast_slow = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        cache,
        slow,
    ));
    assert!(
        fast_slow
            .update_oneshot(cached_digest(), CACHED.into())
            .await
            .is_err()
    );
    Ok(())
}

/// A blob write the cache tier refuses must not leave a short copy it held
/// in place. The key is dropped from the cache, and the next read comes
/// from the slow tier.
#[nativelink_test]
async fn a_write_the_cache_missed_drops_its_older_value() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    let digest = cached_digest();
    stores
        .cache
        .update_oneshot(digest, Bytes::from_static(&CACHED[..10]))
        .await?;
    stores.failing_writes.store(true, Ordering::Release);
    stores
        .fast_slow
        .update_oneshot(digest, CACHED.into())
        .await?;
    for _ in 0..100 {
        if stores.cache.has(digest).await?.is_none() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        stores.cache.has(digest).await?,
        None,
        "the short copy is gone"
    );
    assert_eq!(
        stores.fast_slow.get_part_unchunked(digest, 0, None).await?,
        CACHED
    );
    Ok(())
}

/// Over a slow tier that takes no writes, the cache tier is a write's only
/// home, so the cool-off never skips it: the write fails while the cache
/// does, and lands in it once it answers.
#[nativelink_test(start_paused = true)]
async fn the_cool_off_never_skips_a_write_only_the_cache_tier_takes() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::ReadOnly, None);
    let digest = cached_digest();
    stores.failing.store(true, Ordering::Release);
    assert_eq!(stores.fast_slow.has(digest).await?, None);
    assert!(
        stores
            .fast_slow
            .update_oneshot(digest, CACHED.into())
            .await
            .is_err(),
        "a write stored nowhere succeeded"
    );
    stores.failing.store(false, Ordering::Release);
    stores
        .fast_slow
        .update_oneshot(digest, CACHED.into())
        .await?;
    assert_eq!(stores.cache.has(digest).await?, Some(CACHED.len() as u64));
    Ok(())
}

/// An action result can be replaced under its key, so its write never
/// misses the cache tier: it fails while the cache does, and during the
/// cool-off still replaces the cached result, which is not served after.
#[nativelink_test(start_paused = true)]
async fn an_action_result_write_never_misses_the_cache_tier() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    // Keyed by the action's digest; the result is not that digest's blob.
    let action = cached_digest();
    stores
        .cache
        .update_oneshot(action, "old result".into())
        .await?;
    stores
        .slow
        .update_oneshot(action, "old result".into())
        .await?;
    stores.failing.store(true, Ordering::Release);
    stores.fast_slow.get_part_unchunked(action, 0, None).await?;
    assert!(
        stores
            .fast_slow
            .update_oneshot(action, "new result".into())
            .await
            .is_err(),
        "the write missed the cache"
    );
    stores.failing.store(false, Ordering::Release);
    stores
        .fast_slow
        .update_oneshot(action, "new result".into())
        .await?;
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(
        stores.fast_slow.get_part_unchunked(action, 0, None).await?,
        "new result"
    );
    Ok(())
}

/// After a cache tier fails it is skipped for a short cool-off, reads and
/// writes alike, and tried again after it.
#[nativelink_test(start_paused = true)]
async fn a_failed_cache_tier_is_skipped_for_a_cool_off() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    let digest = cached_digest();
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    stores.failing.store(true, Ordering::Release);
    stores.fast_slow.get_part_unchunked(digest, 0, None).await?;
    let after_failure = stores.calls.load(Ordering::Acquire);
    assert!(after_failure > 0);
    stores.fast_slow.get_part_unchunked(digest, 0, None).await?;
    stores
        .fast_slow
        .update_oneshot(digest, CACHED.into())
        .await?;
    assert_eq!(
        stores.calls.load(Ordering::Acquire),
        after_failure,
        "skipped during the cool-off"
    );
    tokio::time::sleep(Duration::from_secs(11)).await;
    stores.fast_slow.get_part_unchunked(digest, 0, None).await?;
    assert!(
        stores.calls.load(Ordering::Acquire) > after_failure,
        "tried again after it"
    );
    Ok(())
}

/// An Action Cache miss over an object store: the fill starts, the slow
/// tier has no such key, and the cache loses its input. That is not the
/// cache failing, so the next write still reaches it.
#[nativelink_test]
async fn an_action_cache_miss_over_an_object_store_leaves_the_cache_tier_on() -> Result<(), Error> {
    let cache = Store::new(MemoryStore::new(&MemorySpec::default()));
    let fast = Store::new(Arc::new(FailingCache {
        inner: cache.clone(),
        cache_tier: true,
        failing: Arc::new(AtomicBool::new(false)),
        failing_writes: Arc::new(AtomicBool::new(false)),
        fail_reads_after: None,
        calls: Arc::new(AtomicUsize::new(0)),
        busy: Arc::new(AtomicBool::new(false)),
    }));
    let (fast_slow, _fast, _slow) = make_stores_with_lazy_slow_over(fast);
    let err = fast_slow
        .get_part_unchunked(StoreKey::new_str("missing-action"), 0, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    assert!(
        cache_took_a_write(&fast_slow, &cache).await?,
        "the cache tier was skipped after a miss"
    );
    Ok(())
}

/// A client that breaks its upload fails the write, and the cache's side
/// with it; that is not the cache failing either.
#[nativelink_test]
async fn an_upload_its_client_breaks_leaves_the_cache_tier_on() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    let (mut tx, rx) = make_buf_channel_pair();
    tx.send("part of it".into()).await?;
    drop(tx);
    assert!(
        stores
            .fast_slow
            .update(
                cached_digest(),
                rx,
                UploadSizeInfo::ExactSize(CACHED.len() as u64)
            )
            .await
            .is_err()
    );
    assert!(
        cache_took_a_write(&stores.fast_slow, &stores.cache).await?,
        "the cache tier was skipped after a broken upload"
    );
    Ok(())
}

/// A Redis cache tier that takes connections and never answers. A read and
/// a write each wait on it at most the cache's short bound at a time, not
/// Redis's own timeouts and retries, and the slow tier serves them.
#[nativelink_test]
async fn a_hung_redis_cache_tier_holds_a_read_or_write_up_only_briefly() -> Result<(), Error> {
    use nativelink_config::stores::RedisSpec;
    use nativelink_redis_tester::{FakeRedisBackend, Fault};
    use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager};

    let fake: FakeRedisBackend<RedisSubscriptionManager> = FakeRedisBackend::new();
    let port = fake.clone().run().await;
    let redis = Store::new(
        RedisStore::new_standard(RedisSpec {
            addresses: vec![format!("redis://127.0.0.1:{port}/")],
            ..Default::default()
        })
        .await?,
    );
    let slow = Store::new(MemoryStore::new(&MemorySpec::default()));
    let over_redis = || {
        Store::new(FastSlowStore::new(
            &FastSlowSpec {
                fast: StoreSpec::Memory(MemorySpec::default()),
                slow: StoreSpec::Memory(MemorySpec::default()),
                fast_direction: StoreDirection::default(),
                slow_direction: StoreDirection::default(),
                bypass_dedup_threshold_bytes: 0,
                has_slow_write_wait_timeout_s: 0,
                leader_inactivity_timeout_s: 0,
            },
            redis.clone(),
            slow.clone(),
        ))
    };
    let digest = cached_digest();
    slow.update_oneshot(digest, CACHED.into()).await?;
    // Every reply is held, as behind a partition that drops packets.
    // Intercept commands before the fake's scheduler-only handler so CAS
    // commands (`SET`, `STRLEN`, `EVAL`) are held rather than panicking the
    // connection task, closing the socket, and leaving an in-flight
    // `ConnectionManager::reconnect` cycle pinned at runtime shutdown.
    fake.fail_commands("*", None, Fault::Error("hung".into()), None);
    fake.set_latency(Some(Duration::from_hours(1)));
    tokio::time::pause();

    // Ten chunks: the cache takes none, so the tee's third send to it waits.
    let chunk = Bytes::from(vec![7u8; 1024]);
    let written = DigestInfo::try_new(&format!("{:064x}", 5), 10 * chunk.len())?;
    let start = tokio::time::Instant::now();
    let (mut tx, rx) = make_buf_channel_pair();
    let writer = over_redis();
    let write = writer.update(written, rx, UploadSizeInfo::ExactSize(10 * 1024));
    let send = async {
        for _ in 0..10 {
            tx.send(chunk.clone()).await?;
        }
        tx.send_eof()
    };
    let (write, send) = tokio::time::timeout(Duration::from_mins(5), async {
        futures::join!(write, send)
    })
    .await
    .expect("the write hung");
    send?;
    write?;
    assert!(
        start.elapsed() < Duration::from_secs(6),
        "the write waited {:?}",
        start.elapsed()
    );
    assert_eq!(slow.has(written).await?, Some(10 * 1024));

    let start = tokio::time::Instant::now();
    let read = tokio::time::timeout(
        Duration::from_mins(5),
        over_redis().get_part_unchunked(digest, 0, None),
    )
    .await
    .expect("the read hung")?;
    assert_eq!(read, CACHED);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "the read waited {:?}",
        start.elapsed()
    );
    Ok(())
}

/// A reader that goes away during a read the cache tier serves ends the
/// read; that is not the cache failing, so the next read still asks it.
#[nativelink_test]
async fn a_reader_that_goes_away_leaves_the_cache_tier_on() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    let digest = cached_digest();
    stores.cache.update_oneshot(digest, CACHED.into()).await?;
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    let (tx, rx) = make_buf_channel_pair();
    drop(rx);
    assert!(
        stores
            .fast_slow
            .get_part(digest, tx, 0, None)
            .await
            .is_err()
    );
    let calls = stores.calls.load(Ordering::Acquire);
    assert_eq!(
        stores.fast_slow.get_part_unchunked(digest, 0, None).await?,
        CACHED
    );
    assert!(
        stores.calls.load(Ordering::Acquire) > calls,
        "the cache tier was skipped after its reader went"
    );
    Ok(())
}

/// A cache tier that is busy rather than failing (a Redis whose client
/// permits are all held by transfers paced by slow clients) takes longer
/// than the bound: the read misses it this once and the slow tier serves
/// it, and the cache is not skipped, so the next write still reaches it.
#[nativelink_test(start_paused = true)]
async fn a_busy_cache_tier_is_a_miss_without_a_cool_off() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    let digest = cached_digest();
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    stores.busy.store(true, Ordering::Release);
    let start = tokio::time::Instant::now();
    assert_eq!(
        stores.fast_slow.get_part_unchunked(digest, 0, None).await?,
        CACHED
    );
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    stores.busy.store(false, Ordering::Release);
    assert!(
        cache_took_a_write(&stores.fast_slow, &stores.cache).await?,
        "the busy cache tier was skipped"
    );
    Ok(())
}

/// A cache tier that fails after part of a read is a failure like any other:
/// the read resumes from the slow tier, and the cache is skipped after it.
#[nativelink_test]
async fn a_cache_tier_failing_mid_read_starts_the_cool_off() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), Some(10));
    let digest = cached_digest();
    stores.cache.update_oneshot(digest, CACHED.into()).await?;
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    assert_eq!(
        stores.fast_slow.get_part_unchunked(digest, 0, None).await?,
        CACHED
    );
    assert!(
        !cache_took_a_write(&stores.fast_slow, &stores.cache).await?,
        "the cache tier was not skipped after it failed mid-read"
    );
    Ok(())
}

/// A hung cache tier answers nothing: after five waits over the bound in a
/// row it is skipped, as a failing one is, so a read no longer pays the
/// bound.
#[nativelink_test(start_paused = true)]
async fn a_hung_cache_tier_is_skipped_after_five_slow_waits() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    let digest = cached_digest();
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    stores.busy.store(true, Ordering::Release);
    for _ in 0..5 {
        stores.fast_slow.get_part_unchunked(digest, 0, None).await?;
    }
    stores.busy.store(false, Ordering::Release);
    assert!(
        !cache_took_a_write(&stores.fast_slow, &stores.cache).await?,
        "the hung cache tier was not skipped"
    );
    Ok(())
}

/// A busy cache tier answers some calls: slow waits between answered ones
/// never add up to a streak, and it is never skipped.
#[nativelink_test(start_paused = true)]
async fn a_busy_cache_tier_that_answers_some_calls_is_never_skipped() -> Result<(), Error> {
    let stores = cache_over_memory(true, StoreDirection::default(), None);
    let digest = cached_digest();
    stores.slow.update_oneshot(digest, CACHED.into()).await?;
    for _ in 0..3 {
        stores.busy.store(true, Ordering::Release);
        for _ in 0..4 {
            stores.fast_slow.get_part_unchunked(digest, 0, None).await?;
        }
        stores.busy.store(false, Ordering::Release);
        stores.fast_slow.get_part_unchunked(digest, 0, None).await?;
    }
    assert!(
        cache_took_a_write(&stores.fast_slow, &stores.cache).await?,
        "the busy cache tier was skipped"
    );
    Ok(())
}

/// A worker fills its fast tier for an input and then links the file. One
/// left short of its digest on disk before the restart is fetched again.
#[nativelink_test]
async fn populating_replaces_a_file_left_short_of_its_digest() -> Result<(), Error> {
    let filesystem_spec = FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        block_size: 1,
        ..Default::default()
    };
    let content = Bytes::from(make_random_data(1000));
    let digest = DigestInfo::try_new(VALID_HASH, content.len())?;
    let dir = format!("{}/d2", filesystem_spec.content_path);
    fs::create_dir_all(&dir).await?;
    std::fs::write(format!("{dir}/{digest}-1"), &content[..500])?;
    let filesystem = FilesystemStore::<FileEntryImpl>::new(&filesystem_spec).await?;
    let slow = Store::new(MemoryStore::new(&MemorySpec::default()));
    slow.update_oneshot(digest, content.clone()).await?;
    let store = FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Filesystem(filesystem_spec),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(filesystem.clone()),
        slow,
    );

    store.populate_fast_store(digest.into()).await?;
    let entry = filesystem.get_file_entry_for_digest(&digest).await?;
    let on_disk = entry
        .get_file_path_locked(|path| async move { Ok(std::fs::read(path)?) })
        .await?;
    assert_eq!(on_disk, content);
    Ok(())
}

/// An unoptimized build keeps copies of an awaited future in the frames that
/// await it. With the fill held by value, the read path's futures were 16 KiB
/// and a worker's input fetch overflowed its 2 MiB stack; with it boxed they
/// are under 1 KiB. The inner stores sit behind `dyn`, so their kind does not
/// change these sizes.
#[nativelink_test]
async fn read_path_futures_stay_small() -> Result<(), Error> {
    const MAX_FUTURE_BYTES: usize = 4096;
    let (store, _fast_store, _slow_store) = make_stores();
    let digest = DigestInfo::try_new(VALID_HASH, 100)?;
    let (mut tx, _rx) = make_buf_channel_pair();

    let get_part = store
        .as_store_driver_pin()
        .get_part(digest.into(), &mut tx, 0, None);
    let get_part_bytes = size_of_val(&*get_part);
    drop(get_part);
    let fast_slow_store = store.downcast_ref::<FastSlowStore>(None).unwrap();
    let populate_bytes = size_of_val(&fast_slow_store.populate_fast_store(digest.into()));

    assert!(
        get_part_bytes < MAX_FUTURE_BYTES,
        "get_part future is {get_part_bytes} bytes"
    );
    assert!(
        populate_bytes < MAX_FUTURE_BYTES,
        "populate_fast_store future is {populate_bytes} bytes"
    );
    Ok(())
}
