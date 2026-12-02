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

//! A bad copy under every wrapper: the reader gets `DataLoss` and the cache
//! tier beneath the wrapper is told to drop it.

use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use nativelink_config::stores::{
    CacheMetricsSpec, CompressionAlgorithm, CompressionSpec, DedupSpec, ExistenceCacheSpec,
    FastSlowSpec, Lz4Config, MemorySpec, NoopSpec, RefSpec, ShardConfig, ShardSpec,
    SizePartitioningSpec, StoreDirection, StoreSpec, VerifySpec,
};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_store::ac_utils::compute_buf_digest;
use nativelink_store::cache_metrics_store::CacheMetricsStore;
use nativelink_store::completeness_checking_store::CompletenessCheckingStore;
use nativelink_store::compression_store::CompressionStore;
use nativelink_store::dedup_store::DedupStore;
use nativelink_store::existence_cache_store::ExistenceCacheStore;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::ref_store::RefStore;
use nativelink_store::shard_store::ShardStore;
use nativelink_store::size_partitioning_store::SizePartitioningStore;
use nativelink_store::store_manager::StoreManager;
use nativelink_store::verify_store::VerifyStore;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::default_health_status_indicator;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::health_utils::HealthStatusIndicator;
use nativelink_util::store_trait::{
    READ_HASH_SAMPLE_EVERY, RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};

const GOOD: &[u8] = b"the bytes this digest names, all forty-two";

fn good_digest() -> DigestInfo {
    compute_buf_digest(GOOD, &mut DigestHasherFunc::Sha256.hasher())
}

/// What is wrong with the copy a tier holds.
#[derive(Debug, Clone, Copy)]
enum Fault {
    /// What a failed upload left in an object store: no bytes at all.
    Empty,
    Truncated,
    OverLong,
    Corrupted,
}

impl Fault {
    fn bytes(self) -> Bytes {
        let mut bytes = GOOD.to_vec();
        match self {
            Self::Empty => bytes.clear(),
            Self::Truncated => bytes.truncate(GOOD.len() - 7),
            Self::OverLong => bytes.extend_from_slice(b" and then some"),
            Self::Corrupted => bytes[3] ^= 0xff,
        }
        bytes.into()
    }
}

/// A memory store that is a cache tier: it drops its copy when asked through
/// `remove_cached`, and counts the requests that reach it.
#[derive(Debug, MetricsComponent)]
struct CacheTier {
    inner: Arc<MemoryStore>,
    remove_cached_calls: AtomicUsize,
}

impl CacheTier {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(&MemorySpec::default()),
            remove_cached_calls: AtomicUsize::new(0),
        })
    }

    fn pin(&self) -> Pin<&MemoryStore> {
        Pin::new(self.inner.as_ref())
    }

    async fn holds(&self, key: DigestInfo) -> bool {
        self.inner.has(key).await.unwrap().is_some()
    }
}

#[async_trait]
impl StoreDriver for CacheTier {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        self.pin().remove(key).await
    }

    async fn remove_cached(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        self.remove_cached_calls.fetch_add(1, Ordering::Relaxed);
        self.pin().remove(key).await
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.pin().has_with_results(keys, results).await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.pin().update(key, reader, size_info).await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        self.pin().get_part(key, writer, offset, length).await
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

    // Like the object stores that hold a blob's record, it tells nobody when
    // a copy goes.
    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(CacheTier);

fn memory() -> Store {
    Store::new(MemoryStore::new(&MemorySpec::default()))
}

fn noop() -> StoreSpec {
    StoreSpec::Noop(NoopSpec::default())
}

fn compression(backend: Store) -> Result<Store, Error> {
    Ok(Store::new(CompressionStore::new(
        &CompressionSpec {
            backend: noop(),
            compression_algorithm: CompressionAlgorithm::Lz4(Lz4Config::default()),
        },
        backend,
    )?))
}

/// One wrapper over a cache tier, with the way a bad copy gets under it.
struct Wrapped {
    name: &'static str,
    store: Store,
    /// Writes go through the wrapper unless it would refuse a bad blob.
    plant_through: Store,
    tier: Arc<CacheTier>,
    // A `ref` resolves through the manager for as long as it lives.
    _manager: Option<Arc<StoreManager>>,
}

async fn wrapped(name: &'static str) -> Result<Wrapped, Error> {
    let tier = CacheTier::new();
    let below = Store::new(tier.clone());
    let mut manager = None;
    let mut plant_through = None;
    let store = match name {
        "verify" => {
            // Its write side would refuse the planted copy.
            plant_through = Some(below.clone());
            Store::new(VerifyStore::new(
                &VerifySpec {
                    backend: noop(),
                    verify_size: true,
                    verify_hash: true,
                },
                below,
            ))
        }
        "existence_cache" => Store::new(ExistenceCacheStore::new(
            &ExistenceCacheSpec {
                backend: noop(),
                eviction_policy: None,
            },
            below,
        )),
        "shard" => Store::new(ShardStore::new(
            &ShardSpec {
                stores: vec![ShardConfig {
                    store: noop(),
                    weight: Some(1),
                }],
            },
            vec![below],
        )?),
        "size_partitioning" => Store::new(SizePartitioningStore::new(
            &SizePartitioningSpec {
                size: 1024,
                lower_store: noop(),
                upper_store: noop(),
            },
            below,
            memory(),
        )),
        "ref" => {
            let store_manager = Arc::new(StoreManager::new());
            store_manager.add_store("tier", below)?;
            let ref_store = RefStore::new(
                &RefSpec {
                    name: "tier".to_string(),
                },
                Arc::downgrade(&store_manager),
            );
            ref_store.clone().post_init().await?;
            manager = Some(store_manager);
            Store::new(ref_store)
        }
        "cache_metrics" => Store::new(CacheMetricsStore::new(
            &CacheMetricsSpec {
                cache_type: "cas".to_string(),
                allow_remove: true,
                backend: noop(),
            },
            below,
        )),
        "fast_slow" => Store::new(FastSlowStore::new(
            &FastSlowSpec {
                fast: noop(),
                slow: noop(),
                fast_direction: StoreDirection::default(),
                slow_direction: StoreDirection::default(),
                bypass_dedup_threshold_bytes: 0,
                has_slow_write_wait_timeout_s: 0,
                leader_inactivity_timeout_s: 0,
            },
            memory(),
            below,
        )),
        "compression" => compression(below)?,
        "dedup" => Store::new(DedupStore::new(
            &DedupSpec {
                index_store: noop(),
                content_store: noop(),
                min_size: 8,
                normal_size: 16,
                max_size: 32,
                max_concurrent_fetch_per_get: 2,
            },
            below,
            memory(),
        )?),
        other => panic!("no wrapper named {other}"),
    };
    Ok(Wrapped {
        name,
        plant_through: plant_through.unwrap_or_else(|| store.clone()),
        store,
        tier,
        _manager: manager,
    })
}

const WRAPPERS: [&str; 9] = [
    "verify",
    "existence_cache",
    "shard",
    "size_partitioning",
    "ref",
    "cache_metrics",
    "fast_slow",
    "compression",
    "dedup",
];

async fn a_bad_copy_is_reported_and_dropped(fault: Fault) {
    let key = good_digest();
    for name in WRAPPERS {
        let wrapped = wrapped(name).await.unwrap();
        wrapped
            .plant_through
            .update_oneshot(key, fault.bytes())
            .await
            .unwrap();
        assert!(wrapped.tier.holds(key).await, "{name}: nothing was planted");

        // The handle a service holds: it hashes one read in sixteen.
        let reader = wrapped.store.clone().with_read_sampling();
        if matches!(fault, Fault::Corrupted) {
            // Nothing but a hash tells these bytes from the blob, so the
            // reads before the sampled one hand them on.
            for _ in 1..READ_HASH_SAMPLE_EVERY {
                assert_eq!(
                    reader.get_part_unchunked(key, 0, None).await.unwrap(),
                    fault.bytes(),
                    "{name}"
                );
            }
        }
        let err = reader
            .get_part_unchunked(key, 0, None)
            .await
            .expect_err(wrapped.name);
        assert_eq!(err.code, Code::DataLoss, "{name} {fault:?}: {err:?}");
        assert!(
            wrapped.tier.remove_cached_calls.load(Ordering::Relaxed) >= 1,
            "{name} {fault:?}: the cache tier was never asked to drop its copy"
        );
        assert!(
            !wrapped.tier.holds(key).await,
            "{name} {fault:?}: the bad copy is still cached"
        );
        // With the bad copy gone the blob is missing, not corrupt.
        let err = wrapped
            .store
            .get_part_unchunked(key, 0, None)
            .await
            .expect_err(wrapped.name);
        assert_eq!(err.code, Code::NotFound, "{name} {fault:?}: {err:?}");
    }
}

#[nativelink_test]
async fn every_wrapper_reports_an_empty_copy_and_drops_it() -> Result<(), Error> {
    a_bad_copy_is_reported_and_dropped(Fault::Empty).await;
    Ok(())
}

#[nativelink_test]
async fn every_wrapper_reports_a_truncated_copy_and_drops_it() -> Result<(), Error> {
    a_bad_copy_is_reported_and_dropped(Fault::Truncated).await;
    Ok(())
}

#[nativelink_test]
async fn every_wrapper_reports_an_over_long_copy_and_drops_it() -> Result<(), Error> {
    a_bad_copy_is_reported_and_dropped(Fault::OverLong).await;
    Ok(())
}

#[nativelink_test]
async fn every_wrapper_reports_a_corrupted_copy_and_drops_it() -> Result<(), Error> {
    a_bad_copy_is_reported_and_dropped(Fault::Corrupted).await;
    Ok(())
}

#[nativelink_test]
async fn a_good_copy_reads_back_through_every_wrapper() -> Result<(), Error> {
    let key = good_digest();
    for name in WRAPPERS {
        let wrapped = wrapped(name).await?;
        wrapped.store.update_oneshot(key, GOOD.into()).await?;
        assert_eq!(
            wrapped.store.get_part_unchunked(key, 0, None).await?,
            GOOD,
            "{name}"
        );
        assert_eq!(
            wrapped.store.get_part_unchunked(key, 4, Some(9)).await?,
            GOOD[4..13],
            "{name}"
        );
        assert_eq!(
            wrapped.tier.remove_cached_calls.load(Ordering::Relaxed),
            0,
            "{name}"
        );
    }
    Ok(())
}

/// A blob the tier of record no longer holds, with no event to say so (a
/// lifecycle rule, a manual delete), stops being vouched for by an existence
/// cache above any wrapper after the first read that finds it gone. A
/// `fast_slow` is left out: its fast tier still serves the bytes, which is
/// the TTL's case, not this one.
#[nativelink_test]
async fn a_blob_gone_beneath_every_wrapper_is_missing_after_one_read() -> Result<(), Error> {
    let key = good_digest();
    for name in WRAPPERS.into_iter().filter(|name| *name != "fast_slow") {
        let wrapped = wrapped(name).await?;
        wrapped
            .plant_through
            .update_oneshot(key, GOOD.into())
            .await?;
        let cache = ExistenceCacheStore::new(
            &ExistenceCacheSpec {
                backend: noop(),
                eviction_policy: None,
            },
            wrapped.store.clone(),
        );
        let store = Store::new(cache.clone());
        assert_eq!(store.has(key).await?, Some(GOOD.len() as u64), "{name}");

        assert!(wrapped.tier.inner.remove_entry(key.into()).await, "{name}");
        assert_eq!(
            store.has(key).await?,
            Some(GOOD.len() as u64),
            "{name}: nothing has told the cache yet"
        );
        let err = store.get_part_unchunked(key, 0, None).await.unwrap_err();
        assert_eq!(err.code, Code::NotFound, "{name}: {err:?}");
        assert!(!cache.exists_in_cache(&key).await, "{name}");
        assert_eq!(store.has(key).await?, None, "{name}");
    }
    Ok(())
}

#[nativelink_test]
async fn an_existence_cache_stops_vouching_for_a_copy_that_failed_its_read() -> Result<(), Error> {
    let tier = CacheTier::new();
    let existence = ExistenceCacheStore::new(
        &ExistenceCacheSpec {
            backend: noop(),
            eviction_policy: None,
        },
        Store::new(tier.clone()),
    );
    let store = Store::new(existence.clone());
    let key = good_digest();
    store.update_oneshot(key, Fault::Truncated.bytes()).await?;
    assert!(existence.exists_in_cache(&key).await);

    let err = store.get_part_unchunked(key, 0, None).await.unwrap_err();
    assert_eq!(err.code, Code::DataLoss, "{err:?}");
    assert!(
        !existence.exists_in_cache(&key).await,
        "a client told the blob is present would never upload it again"
    );
    assert_eq!(store.has(key).await?, None);
    Ok(())
}

#[nativelink_test]
async fn completeness_checking_forwards_removal_and_reads_results_unverified() -> Result<(), Error>
{
    let tier = CacheTier::new();
    let store = Store::new(CompletenessCheckingStore::new(
        Store::new(tier.clone()),
        memory(),
    ));
    // An action cache key is the action's digest; the value is whatever
    // length the result message has.
    let action_digest = DigestInfo::new([7; 32], 142);
    let driver = store.as_store_driver_pin();

    assert!(!driver.remove_cached(action_digest.into()).await?);
    assert_eq!(tier.remove_cached_calls.load(Ordering::Relaxed), 1);

    tier.inner
        .update_oneshot(action_digest, Bytes::from_static(b"x"))
        .await?;
    assert!(driver.remove(action_digest.into()).await?);
    assert!(!tier.holds(action_digest).await);
    Ok(())
}
