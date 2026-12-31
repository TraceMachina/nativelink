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
use std::sync::Arc;

use async_trait::async_trait;
use nativelink_config::stores::{
    CompressionAlgorithm, CompressionSpec, DedupSpec, FastSlowSpec, FilesystemSpec, Lz4Config,
    MemorySpec, NoopSpec, RefSpec, StoreDirection, StoreSpec, VerifySpec,
};
use nativelink_error::{Code, Error, ResultExt};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_store::cas_utils::ZERO_BYTE_DIGESTS;
use nativelink_store::compression_store::CompressionStore;
use nativelink_store::dedup_store::{DedupGcOptions, DedupStore, find_dedup_store};
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::filesystem_store::{FileEntryImpl, FilesystemStore};
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::noop_store::NoopStore;
use nativelink_store::ref_store::RefStore;
use nativelink_store::store_manager::StoreManager;
use nativelink_store::verify_store::VerifyStore;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::store_trait::{Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo};
use pretty_assertions::assert_eq;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use tokio::sync::Notify;

fn make_default_config() -> DedupSpec {
    DedupSpec {
        index_store: StoreSpec::Memory(MemorySpec::default()),
        content_store: StoreSpec::Memory(MemorySpec::default()),
        min_size: 8 * 1024,
        normal_size: 32 * 1024,
        max_size: 128 * 1024,
        max_concurrent_fetch_per_get: 10,
    }
}

fn make_random_data(sz: usize) -> Vec<u8> {
    let mut value = vec![0u8; sz];
    let mut rng = SmallRng::seed_from_u64(1);
    rng.fill(&mut value[..]);
    value
}

const VALID_HASH1: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";
const VALID_HASH2: &str = "0123456789abcdef000000000000000000020000000000000123456789abcdef";
const MEGABYTE_SZ: usize = 1024 * 1024;

#[nativelink_test]
async fn simple_round_trip_test() -> Result<(), Error> {
    let store = DedupStore::new(
        &make_default_config(),
        Store::new(MemoryStore::new(&MemorySpec::default())), // Index store.
        Store::new(MemoryStore::new(&MemorySpec::default())), // Content store.
    )?;

    let original_data = make_random_data(MEGABYTE_SZ);
    let digest = DigestInfo::try_new(VALID_HASH1, MEGABYTE_SZ).unwrap();

    store
        .update_oneshot(digest, original_data.clone().into())
        .await
        .err_tip(|| "Failed to write data to dedup store")?;

    let rt_data = store
        .get_part_unchunked(digest, 0, None)
        .await
        .err_tip(|| "Failed to get_part from dedup store")?;

    assert_eq!(rt_data, original_data, "Expected round trip data to match");
    Ok(())
}

#[nativelink_test]
async fn check_missing_last_chunk_test() -> Result<(), Error> {
    // This is the hash & size of the last chunk item in the content_store.
    const LAST_CHUNK_HASH: &str =
        "f6a29384357a77575b0a8cc79f731a4188d0155c00d5fb9a18becd92f6d1f074";
    const LAST_CHUNK_SIZE: usize = 10669;

    let content_store = MemoryStore::new(&MemorySpec::default());
    let store = DedupStore::new(
        &make_default_config(),
        Store::new(MemoryStore::new(&MemorySpec::default())), // Index store.
        Store::new(content_store.clone()),
    )?;

    let original_data = make_random_data(MEGABYTE_SZ);
    let digest = DigestInfo::try_new(VALID_HASH1, MEGABYTE_SZ).unwrap();

    store
        .update_oneshot(digest, original_data.into())
        .await
        .err_tip(|| "Failed to write data to dedup store")?;

    let did_delete = content_store
        .remove_entry(
            DigestInfo::try_new(LAST_CHUNK_HASH, LAST_CHUNK_SIZE)
                .unwrap()
                .into(),
        )
        .await;

    assert_eq!(did_delete, true, "Expected item to exist in store");

    let result = store.get_part_unchunked(digest, 0, None).await;
    assert!(result.is_err(), "Expected result to be an error");
    assert_eq!(
        result.unwrap_err().code,
        Code::NotFound,
        "Expected result to not be found"
    );
    Ok(())
}

/// A chunk the content store holds at another length than its digest names
/// is not the chunk: an upload of a blob that contains it writes it again,
/// and the blob reads back whole. Skipped, the short chunk would fail every
/// read of the blob while every upload of it found the chunk present.
#[nativelink_test]
async fn a_short_chunk_is_uploaded_over() -> Result<(), Error> {
    // The last chunk of the blob below, as in `check_missing_last_chunk_test`.
    const LAST_CHUNK_HASH: &str =
        "f6a29384357a77575b0a8cc79f731a4188d0155c00d5fb9a18becd92f6d1f074";
    const LAST_CHUNK_SIZE: usize = 10669;
    let content_store = MemoryStore::new(&MemorySpec::default());
    let store = DedupStore::new(
        &make_default_config(),
        Store::new(MemoryStore::new(&MemorySpec::default())),
        Store::new(content_store.clone()),
    )?;
    let last_chunk = DigestInfo::try_new(LAST_CHUNK_HASH, LAST_CHUNK_SIZE)?;
    content_store
        .update_oneshot(last_chunk, vec![0u8; LAST_CHUNK_SIZE - 9].into())
        .await?;

    let original_data = make_random_data(MEGABYTE_SZ);
    let digest = DigestInfo::try_new(VALID_HASH1, MEGABYTE_SZ).unwrap();
    store
        .update_oneshot(digest, original_data.clone().into())
        .await?;
    assert_eq!(
        content_store.has(last_chunk).await?,
        Some(LAST_CHUNK_SIZE as u64)
    );
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?,
        original_data
    );
    Ok(())
}

/// Test to ensure if we upload a bit of data then request just a slice of it, we get the
/// proper data out. Internal to `DedupStore` we only download the slices that contain the
/// requested data; this test covers that use case.
#[nativelink_test]
async fn fetch_part_test() -> Result<(), Error> {
    const DATA_SIZE: usize = MEGABYTE_SZ / 4;
    const ONE_THIRD_SZ: usize = DATA_SIZE / 3;

    let store = DedupStore::new(
        &make_default_config(),
        Store::new(MemoryStore::new(&MemorySpec::default())), // Index store.
        Store::new(MemoryStore::new(&MemorySpec::default())), // Content store.
    )?;

    let original_data = make_random_data(DATA_SIZE);
    let digest = DigestInfo::try_new(VALID_HASH1, DATA_SIZE).unwrap();

    store
        .update_oneshot(digest, original_data.clone().into())
        .await
        .err_tip(|| "Failed to write data to dedup store")?;

    let rt_data = store
        .get_part_unchunked(digest, ONE_THIRD_SZ as u64, Some(ONE_THIRD_SZ as u64))
        .await
        .err_tip(|| "Failed to get_part from dedup store")?;

    assert_eq!(
        rt_data.len(),
        ONE_THIRD_SZ,
        "Expected round trip sizes to match"
    );
    assert_eq!(
        rt_data,
        original_data[ONE_THIRD_SZ..(ONE_THIRD_SZ * 2)],
        "Expected round trip data to match"
    );
    Ok(())
}

#[nativelink_test]
async fn check_length_not_set_with_chunk_read_beyond_first_chunk_regression_test()
-> Result<(), Error> {
    const DATA_SIZE: usize = 30;
    const START_READ_BYTE: usize = 7;

    let store = DedupStore::new(
        &DedupSpec {
            index_store: StoreSpec::Memory(MemorySpec::default()),
            content_store: StoreSpec::Memory(MemorySpec::default()),
            min_size: 5,
            normal_size: 6,
            max_size: 7,
            max_concurrent_fetch_per_get: 10,
        },
        Store::new(MemoryStore::new(&MemorySpec::default())), // Index store.
        Store::new(MemoryStore::new(&MemorySpec::default())), // Content store.
    )?;

    let original_data = make_random_data(DATA_SIZE);
    let digest = DigestInfo::try_new(VALID_HASH1, DATA_SIZE).unwrap();

    store
        .update_oneshot(digest, original_data.clone().into())
        .await
        .err_tip(|| "Failed to write data to dedup store")?;

    // This value must be larger than `max_size` in the config above.
    let rt_data = store
        .get_part_unchunked(digest, START_READ_BYTE as u64, None)
        .await
        .err_tip(|| "Failed to get_part from dedup store")?;

    assert_eq!(
        rt_data.len(),
        DATA_SIZE - START_READ_BYTE,
        "Expected round trip sizes to match"
    );
    assert_eq!(
        rt_data,
        original_data[START_READ_BYTE..],
        "Expected round trip data to match"
    );
    Ok(())
}

#[nativelink_test]
async fn check_chunk_boundary_reads_test() -> Result<(), Error> {
    const DATA_SIZE: usize = 30;
    const START_READ_BYTE: usize = 10;

    let store = DedupStore::new(
        &DedupSpec {
            index_store: StoreSpec::Memory(MemorySpec::default()),
            content_store: StoreSpec::Memory(MemorySpec::default()),
            min_size: 5,
            normal_size: 6,
            max_size: 7,
            max_concurrent_fetch_per_get: 10,
        },
        Store::new(MemoryStore::new(&MemorySpec::default())), // Index store.
        Store::new(MemoryStore::new(&MemorySpec::default())), // Content store.
    )?;

    let original_data = make_random_data(DATA_SIZE);
    let digest = DigestInfo::try_new(VALID_HASH1, DATA_SIZE).unwrap();
    store
        .update_oneshot(digest, original_data.clone().into())
        .await
        .err_tip(|| "Failed to write data to dedup store")?;

    for offset in 0..=DATA_SIZE {
        for len in 0..DATA_SIZE {
            // If reading at DATA_SIZE, we will set len to None to check that edge case.
            let maybe_len = if offset == DATA_SIZE {
                None
            } else {
                Some(len as u64)
            };
            let len = if maybe_len.is_none() { DATA_SIZE } else { len };

            let rt_data = store
                .get_part_unchunked(digest, offset as u64, maybe_len)
                .await
                .err_tip(|| "Failed to get_part from dedup store")?;

            let len_fenced = core::cmp::min(len, rt_data.len());
            assert_eq!(
                rt_data.len(),
                len_fenced,
                "Expected round trip sizes to match"
            );
            assert_eq!(
                rt_data,
                original_data[offset..(offset + len_fenced)],
                "Expected round trip data to match"
            );
        }
    }

    // This value must be larger than `max_size` in the config above.
    let rt_data = store
        .get_part_unchunked(digest, START_READ_BYTE as u64, None)
        .await
        .err_tip(|| "Failed to get_part from dedup store")?;

    assert_eq!(
        rt_data.len(),
        DATA_SIZE - START_READ_BYTE,
        "Expected round trip sizes to match"
    );
    assert_eq!(
        rt_data,
        original_data[START_READ_BYTE..],
        "Expected round trip data to match"
    );
    Ok(())
}

/// Ensure that when we run a `.has()` on a dedup store it will check to ensure all indexed
/// content items exist instead of just checking the entry in the index store.
#[nativelink_test]
async fn has_checks_content_store() -> Result<(), Error> {
    const DATA_SIZE: usize = MEGABYTE_SZ / 4;

    let index_store = MemoryStore::new(&MemorySpec::default());
    let content_store = MemoryStore::new(&MemorySpec {
        eviction_policy: Some(nativelink_config::stores::EvictionPolicy {
            max_bytes: DATA_SIZE + 1,
            ..Default::default()
        }),
    });

    let store = DedupStore::new(
        &make_default_config(),
        Store::new(index_store.clone()),
        Store::new(content_store.clone()),
    )?;

    let original_data = make_random_data(DATA_SIZE);
    let digest1 = DigestInfo::try_new(VALID_HASH1, DATA_SIZE).unwrap();

    store
        .update_oneshot(digest1, original_data.clone().into())
        .await
        .err_tip(|| "Failed to write data to dedup store")?;

    {
        // Check to ensure we our baseline `.has()` succeeds.
        let size_info = store.has(digest1).await.err_tip(|| "Failed to run .has")?;
        assert_eq!(size_info, Some(DATA_SIZE as u64), "Expected sizes to match");
    }
    {
        // We now add one more item to the store, which will trigger eviction of one of
        // the existing items because max_bytes will be exceeded.
        const DATA2: &str = "1234";
        let digest2 = DigestInfo::try_new(VALID_HASH2, DATA2.len()).unwrap();
        store
            .update_oneshot(digest2, DATA2.into())
            .await
            .err_tip(|| "Failed to write data to dedup store")?;

        {
            // Check our recently added entry is still valid.
            let size_info = store.has(digest2).await.err_tip(|| "Failed to run .has")?;
            assert_eq!(
                size_info,
                Some(DATA2.len() as u64),
                "Expected sizes to match"
            );
        }
        {
            // Check our first added entry is now invalid (because part of it was evicted).
            let size_info = store.has(digest1).await.err_tip(|| "Failed to run .has")?;
            assert_eq!(
                size_info, None,
                "Expected .has() to return None (not found)"
            );
        }
    }

    Ok(())
}

/// Ensure that when we run a `.has()` on a dedup store and the index does not exist it will
/// properly return None.
#[nativelink_test]
async fn has_with_no_existing_index_returns_none_test() -> Result<(), Error> {
    const DATA_SIZE: usize = 10;

    let index_store = MemoryStore::new(&MemorySpec::default());
    let content_store = MemoryStore::new(&MemorySpec {
        eviction_policy: Some(nativelink_config::stores::EvictionPolicy {
            max_count: 10,
            ..Default::default()
        }),
    });

    let store = DedupStore::new(
        &make_default_config(),
        Store::new(index_store.clone()),
        Store::new(content_store.clone()),
    )?;

    let digest = DigestInfo::try_new(VALID_HASH1, DATA_SIZE).unwrap();

    {
        let size_info = store.has(digest).await.err_tip(|| "Failed to run .has")?;
        assert_eq!(
            size_info, None,
            "Expected None to be returned, got {:?}",
            size_info
        );
    }
    Ok(())
}

/// Ensure that when we run a `.has()` on a dedup store to check for empty blobs it will
/// properly return Some(0).
#[nativelink_test]
async fn has_with_zero_digest_returns_some_test() -> Result<(), Error> {
    let index_store = MemoryStore::new(&MemorySpec::default());
    let content_store = MemoryStore::new(&MemorySpec {
        eviction_policy: Some(nativelink_config::stores::EvictionPolicy {
            max_count: 10,
            ..Default::default()
        }),
    });

    let store = DedupStore::new(
        &make_default_config(),
        Store::new(index_store.clone()),
        Store::new(content_store.clone()),
    )?;

    let digest = ZERO_BYTE_DIGESTS[0];

    {
        let size_info = store.has(digest).await.err_tip(|| "Failed to run .has")?;
        assert_eq!(
            size_info,
            Some(0),
            "Expected Sone(0) to be returned, got {:?}",
            size_info
        );
    }
    Ok(())
}

#[nativelink_test]
async fn incomplete_upload_does_not_publish_dedup_index() -> Result<(), Error> {
    use nativelink_util::buf_channel::make_buf_channel_pair;
    use nativelink_util::store_trait::UploadSizeInfo;

    let index = Store::new(MemoryStore::new(&MemorySpec::default()));
    let store = DedupStore::new(
        &make_default_config(),
        index.clone(),
        Store::new(MemoryStore::new(&MemorySpec::default())),
    )?;
    let key = DigestInfo::try_new(VALID_HASH1, 78)?;
    for payload in [bytes::Bytes::new(), bytes::Bytes::from_static(b"short")] {
        let (mut tx, rx) = make_buf_channel_pair();
        let send = async move {
            if !payload.is_empty() {
                tx.send(payload).await?;
            }
            tx.send_eof()
        };
        let (result, _) = tokio::join!(store.update(key, rx, UploadSizeInfo::ExactSize(78)), send);
        assert_eq!(result.unwrap_err().code, Code::InvalidArgument);
        assert_eq!(index.has(key).await?, None);
    }
    Ok(())
}

#[nativelink_test]
async fn empty_cas_upload_does_not_publish_dedup_index() -> Result<(), Error> {
    let index = MemoryStore::new(&MemorySpec::default());
    let content = MemoryStore::new(&MemorySpec::default());
    let store = DedupStore::new(
        &make_default_config(),
        Store::new(index.clone()),
        Store::new(content.clone()),
    )?;
    for digest in ZERO_BYTE_DIGESTS {
        store.update_oneshot(digest, bytes::Bytes::new()).await?;
        assert_eq!(store.has(digest).await?, Some(0));
        assert_eq!(
            store.get_part_unchunked(digest, 0, None).await?,
            bytes::Bytes::new()
        );
    }
    assert_eq!(index.len_for_test(), 0);
    assert_eq!(content.len_for_test(), 0);
    Ok(())
}

#[nativelink_test]
async fn dedup_remove_and_gc_reclaims_only_unreferenced_chunks() -> Result<(), Error> {
    let index = MemoryStore::new(&MemorySpec::default());
    let content = MemoryStore::new(&MemorySpec::default());
    let store = DedupStore::new(
        &make_default_config(),
        Store::new(index.clone()),
        Store::new(content.clone()),
    )?;

    // Build two artifacts sharing a 256 KiB common prefix and differing in a
    // 256 KiB unique suffix so FastCDC shares prefix chunks and creates unique
    // suffix chunks for each artifact.
    let shared_prefix = make_random_data(256 * 1024);
    let mut payload_a = shared_prefix.clone();
    payload_a.extend(make_random_data(256 * 1024).into_iter().map(|b| b ^ 0xAA));
    let mut payload_b = shared_prefix;
    payload_b.extend(make_random_data(256 * 1024).into_iter().map(|b| b ^ 0x55));

    let digest_a = DigestInfo::try_new(VALID_HASH1, payload_a.len())?;
    let digest_b = DigestInfo::try_new(VALID_HASH2, payload_b.len())?;

    store
        .update_oneshot(digest_a, payload_a.clone().into())
        .await?;
    store
        .update_oneshot(digest_b, payload_b.clone().into())
        .await?;
    let chunks_before = content.len_for_test();
    assert!(chunks_before > 2);

    // Removing `A` removes only its index entry; chunks remain until GC runs
    // and `B` remains completely readable.
    assert!(store.as_store_driver_pin().remove(digest_a.into()).await?);
    assert_eq!(store.has(digest_a).await?, None);
    assert_eq!(store.has(digest_b).await?, Some(payload_b.len() as u64));
    assert_eq!(content.len_for_test(), chunks_before);

    // Dry-run GC reports unreferenced chunks without deleting anything.
    let dry = store
        .gc_unreferenced_chunks(DedupGcOptions {
            min_age_secs: 0,
            dry_run: true,
            max_deletions: 0,
        })
        .await?;
    assert_eq!(dry.scanned_indexes, 1);
    assert!(dry.unreferenced_chunks > 0);
    assert_eq!(dry.deleted_chunks, 0);
    assert_eq!(dry.deleted_bytes, 0);
    assert!(dry.dry_run);
    assert_eq!(content.len_for_test(), chunks_before);

    // Real GC deletes only `A`'s unreferenced chunks and keeps all chunks
    // needed by `B`.
    let applied = store
        .gc_unreferenced_chunks(DedupGcOptions {
            min_age_secs: 0,
            dry_run: false,
            max_deletions: 0,
        })
        .await?;
    assert_eq!(applied.scanned_indexes, 1);
    assert_eq!(applied.unreferenced_chunks, dry.unreferenced_chunks);
    assert_eq!(applied.deleted_chunks, dry.unreferenced_chunks);
    assert!(applied.deleted_bytes > 0);
    assert_eq!(content.len_for_test(), applied.live_chunks);

    // Artifact `B` still reads back byte-for-byte identically.
    let fetched_b = store.get_part_unchunked(digest_b, 0, None).await?;
    assert_eq!(fetched_b.as_ref(), payload_b.as_slice());

    // A second GC pass is a no-op.
    let second = store
        .gc_unreferenced_chunks(DedupGcOptions {
            min_age_secs: 0,
            dry_run: false,
            max_deletions: 0,
        })
        .await?;
    assert_eq!(second.unreferenced_chunks, 0);
    assert_eq!(second.deleted_chunks, 0);

    Ok(())
}

#[nativelink_test]
async fn dedup_gc_respects_min_age_grace_period() -> Result<(), Error> {
    let index = MemoryStore::new(&MemorySpec::default());
    let content = MemoryStore::new(&MemorySpec::default());
    let store = DedupStore::new(
        &make_default_config(),
        Store::new(index),
        Store::new(content.clone()),
    )?;

    let payload = make_random_data(128 * 1024);
    let digest = DigestInfo::try_new(VALID_HASH1, payload.len())?;
    store.update_oneshot(digest, payload.into()).await?;
    let chunk_count = content.len_for_test();
    assert!(chunk_count > 0);

    assert!(store.as_store_driver_pin().remove(digest.into()).await?);

    // With a 1-hour grace period, freshly written chunks must not be deleted.
    let report = store
        .gc_unreferenced_chunks(DedupGcOptions {
            min_age_secs: 3_600,
            dry_run: false,
            max_deletions: 0,
        })
        .await?;
    assert_eq!(report.unreferenced_chunks, chunk_count);
    assert_eq!(report.skipped_min_age, chunk_count);
    assert_eq!(report.deleted_chunks, 0);
    assert_eq!(content.len_for_test(), chunk_count);

    Ok(())
}

#[derive(Debug, MetricsComponent)]
struct GatedIndexStore {
    inner: Store,
    entered_update: Arc<Notify>,
    release_update: Arc<Notify>,
}

#[async_trait]
impl StoreDriver for GatedIndexStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        digests: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.inner.has_with_results(digests, results).await
    }

    async fn list(
        self: Pin<&Self>,
        range: (
            core::ops::Bound<StoreKey<'_>>,
            core::ops::Bound<StoreKey<'_>>,
        ),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        self.inner.as_store_driver_pin().list(range, handler).await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.entered_update.notify_one();
        self.release_update.notified().await;
        self.inner.update(key, reader, size_info).await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        self.inner.get_part(key, writer, offset, length).await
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

    fn register_remove_callback(
        self: Arc<Self>,
        callback: nativelink_util::store_trait::RemoveCallback,
    ) -> Result<(), Error> {
        self.inner.register_remove_callback(callback)
    }
}

default_health_status_indicator!(GatedIndexStore);

#[nativelink_test]
async fn dedup_gc_protects_in_flight_upload_chunks() -> Result<(), Error> {
    let raw_index = Store::new(MemoryStore::new(&MemorySpec::default()));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gated_index = Arc::new(GatedIndexStore {
        inner: raw_index,
        entered_update: entered.clone(),
        release_update: release.clone(),
    });
    let content = MemoryStore::new(&MemorySpec::default());
    let store = DedupStore::new(
        &make_default_config(),
        Store::new(gated_index),
        Store::new(content.clone()),
    )?;

    let payload = make_random_data(128 * 1024);
    let digest = DigestInfo::try_new(VALID_HASH1, payload.len())?;

    // Start upload in the background: it uploads all chunks to `content_store`
    // and then blocks right before committing the index entry to `index_store`.
    let upload_store = store.clone();
    let upload_payload = payload.clone();
    let upload_task = tokio::spawn(async move {
        upload_store
            .update_oneshot(digest, upload_payload.into())
            .await
    });

    entered.notified().await;
    let uploaded_chunks = content.len_for_test();
    assert!(uploaded_chunks > 0);

    // Run GC with `min_age_secs = 0` while the upload is still uncommitted.
    // Every chunk belonging to the in-flight upload must be protected.
    let report = store
        .gc_unreferenced_chunks(DedupGcOptions {
            min_age_secs: 0,
            dry_run: false,
            max_deletions: 0,
        })
        .await?;
    assert_eq!(report.scanned_indexes, 0);
    assert_eq!(report.unreferenced_chunks, uploaded_chunks);
    assert_eq!(report.skipped_in_flight, uploaded_chunks);
    assert_eq!(report.deleted_chunks, 0);
    assert_eq!(content.len_for_test(), uploaded_chunks);

    // Let the upload finish committing its index and verify the blob is intact.
    release.notify_one();
    upload_task.await.unwrap()?;
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?.as_ref(),
        payload.as_slice()
    );

    Ok(())
}

#[nativelink_test]
async fn dedup_gc_fails_closed_on_corrupt_index_entry() -> Result<(), Error> {
    let index = MemoryStore::new(&MemorySpec::default());
    let content = MemoryStore::new(&MemorySpec::default());
    let store = DedupStore::new(
        &make_default_config(),
        Store::new(index.clone()),
        Store::new(content.clone()),
    )?;

    let payload = make_random_data(128 * 1024);
    let digest_a = DigestInfo::try_new(VALID_HASH1, payload.len())?;
    let digest_b = DigestInfo::try_new(VALID_HASH2, 16)?;
    store.update_oneshot(digest_a, payload.into()).await?;
    let chunks_before = content.len_for_test();

    // Remove `A`, but plant a corrupt index entry under `B`.
    assert!(store.as_store_driver_pin().remove(digest_a.into()).await?);
    index
        .update_oneshot(digest_b, bytes::Bytes::from_static(b"not-valid-wincode"))
        .await?;

    let err = store
        .gc_unreferenced_chunks(DedupGcOptions {
            min_age_secs: 0,
            dry_run: false,
            max_deletions: 0,
        })
        .await
        .expect_err("GC must fail closed when any index entry cannot be deserialized");
    assert_eq!(err.code, Code::DataLoss);
    assert_eq!(content.len_for_test(), chunks_before);

    Ok(())
}

#[nativelink_test]
async fn dedup_gc_works_through_verify_compression_fast_slow_filesystem_pipeline()
-> Result<(), Error> {
    let tmp = tempfile::tempdir().unwrap();
    let make_fs = |name: &str| FilesystemSpec {
        content_path: tmp
            .path()
            .join(format!("{name}-content"))
            .to_string_lossy()
            .into_owned(),
        temp_path: tmp
            .path()
            .join(format!("{name}-tmp"))
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    };

    let index_fs = Store::new(FilesystemStore::<FileEntryImpl>::new(&make_fs("index")).await?);
    let fast_fs = Store::new(FilesystemStore::<FileEntryImpl>::new(&make_fs("fast")).await?);
    let slow_fs = Store::new(FilesystemStore::<FileEntryImpl>::new(&make_fs("slow")).await?);
    let fast_slow = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::Both,
            slow_direction: StoreDirection::Both,
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast_fs,
        slow_fs.clone(),
    ));
    let compressed = Store::new(CompressionStore::new(
        &CompressionSpec {
            compression_algorithm: CompressionAlgorithm::Lz4(Lz4Config::default()),
            backend: StoreSpec::Memory(MemorySpec::default()),
        },
        fast_slow,
    )?);
    let dedup = Store::new(DedupStore::new(
        &make_default_config(),
        index_fs,
        compressed,
    )?);
    let cas_store = Store::new(VerifyStore::new(
        &VerifySpec {
            verify_size: true,
            verify_hash: false,
            backend: StoreSpec::Memory(MemorySpec::default()),
        },
        dedup,
    ));

    // Also verify `CAS_ARTIFACTS_READ_ONLY` (`slow_direction: read_only`)
    // refuses to mutate `CAS_ARTIFACTS_STORE` on `remove`.
    let manager = Arc::new(StoreManager::new());
    manager.add_store("CAS_ARTIFACTS_STORE", cas_store.clone())?;
    let ro_ref = Store::new(RefStore::new(
        &RefSpec {
            name: "CAS_ARTIFACTS_STORE".to_owned(),
        },
        Arc::downgrade(&manager),
    ));
    let ro_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Noop(NoopSpec {}),
            slow: StoreSpec::RefStore(RefSpec {
                name: "CAS_ARTIFACTS_STORE".to_owned(),
            }),
            fast_direction: StoreDirection::Both,
            slow_direction: StoreDirection::ReadOnly,
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(NoopStore::new()),
        ro_ref,
    ));
    manager.add_store("CAS_ARTIFACTS_READ_ONLY", ro_store.clone())?;
    manager.run_post_init().await?;

    let payload_a = make_random_data(128 * 1024);
    let payload_b: Vec<u8> = make_random_data(128 * 1024)
        .into_iter()
        .map(|b| b ^ 0xFF)
        .collect();
    let digest_a = DigestInfo::try_new(VALID_HASH1, payload_a.len())?;
    let digest_b = DigestInfo::try_new(VALID_HASH2, payload_b.len())?;

    cas_store.update_oneshot(digest_a, payload_a.into()).await?;
    cas_store
        .update_oneshot(digest_b, payload_b.clone().into())
        .await?;

    // Removing through the read-only view must NOT delete from `CAS_ARTIFACTS_STORE`.
    assert!(
        !ro_store
            .as_store_driver_pin()
            .remove(digest_a.into())
            .await?
    );
    assert!(cas_store.has(digest_a).await?.is_some());

    // Remove `A` through the writable `CAS_ARTIFACTS_STORE` and run GC through
    // `find_dedup_store(&cas_store)`.
    assert!(
        cas_store
            .as_store_driver_pin()
            .remove(digest_a.into())
            .await?
    );
    assert_eq!(cas_store.has(digest_a).await?, None);

    let unwrapped = find_dedup_store(&cas_store)?
        .expect("find_dedup_store must unwrap VerifyStore -> DedupStore");
    let report = unwrapped
        .gc_unreferenced_chunks(DedupGcOptions {
            min_age_secs: 0,
            dry_run: false,
            max_deletions: 0,
        })
        .await?;
    assert_eq!(report.scanned_indexes, 1);
    assert!(report.deleted_chunks > 0);
    assert_eq!(
        cas_store
            .get_part_unchunked(digest_b, 0, None)
            .await?
            .as_ref(),
        payload_b.as_slice()
    );

    let mut slow_keys = 0_usize;
    slow_fs
        .list(.., |_key| {
            slow_keys += 1;
            true
        })
        .await?;
    assert_eq!(slow_keys, report.live_chunks);

    Ok(())
}
