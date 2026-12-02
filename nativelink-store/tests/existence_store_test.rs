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
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::sync::Arc;

use async_trait::async_trait;
use mock_instant::thread_local::MockClock;
use nativelink_config::stores::{
    EvictionPolicy, ExistenceCacheSpec, FastSlowSpec, MemorySpec, NoopSpec, StoreDirection,
    StoreSpec, VerifySpec,
};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_store::existence_cache_store::ExistenceCacheStore;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::verify_store::VerifyStore;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::spawn;
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};
use pretty_assertions::assert_eq;
use tokio::sync::Notify;

const VALID_HASH1: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";

#[nativelink_test]
async fn simple_exist_cache_test() -> Result<(), Error> {
    const VALUE: &str = "123";
    let spec = ExistenceCacheSpec {
        backend: StoreSpec::Noop(NoopSpec::default()), // Note: Not used.
        eviction_policy: Option::default(),
    };
    let inner_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let store = ExistenceCacheStore::new(&spec, inner_store.clone());

    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store
        .update_oneshot(digest, VALUE.into())
        .await
        .err_tip(|| "Failed to update store")?;
    store.remove_from_cache(&digest).await;

    assert!(
        !store.exists_in_cache(&digest).await,
        "Expected digest to not exist in cache"
    );

    assert_eq!(
        store
            .has(digest)
            .await
            .err_tip(|| "Failed to check store")?,
        Some(VALUE.len() as u64),
        "Expected digest to exist in store"
    );

    assert!(
        store.exists_in_cache(&digest).await,
        "Expected digest to exist in cache in direct check"
    );
    Ok(())
}

#[nativelink_test]
async fn update_flags_existence_cache_test() -> Result<(), Error> {
    const VALUE: &str = "123";
    let spec = ExistenceCacheSpec {
        backend: StoreSpec::Noop(NoopSpec::default()),
        eviction_policy: Option::default(),
    };
    let inner_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let store = ExistenceCacheStore::new(&spec, inner_store.clone());

    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store
        .update_oneshot(digest, VALUE.into())
        .await
        .err_tip(|| "Failed to update store")?;

    assert!(
        store.exists_in_cache(&digest).await,
        "Expected digest to exist in cache"
    );
    Ok(())
}

/// A read is not the tier of record's answer, so it does not make the
/// cache vouch for a blob; the next `has` asks the store below.
#[nativelink_test]
async fn a_read_does_not_make_the_cache_vouch() -> Result<(), Error> {
    const VALUE: &str = "123";
    let spec = ExistenceCacheSpec {
        backend: StoreSpec::Noop(NoopSpec::default()),
        eviction_policy: Option::default(),
    };
    let inner_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    inner_store
        .update_oneshot(digest, VALUE.into())
        .await
        .err_tip(|| "Failed to update store")?;
    let store = ExistenceCacheStore::new(&spec, inner_store.clone());

    drop(
        store
            .get_part_unchunked(digest, 0, None)
            .await
            .err_tip(|| "Expected get_part to succeed")?,
    );

    assert!(
        !store.exists_in_cache(&digest).await,
        "a read put the digest in the cache"
    );
    assert_eq!(store.has(digest).await?, Some(3));
    assert!(store.exists_in_cache(&digest).await);
    Ok(())
}

// Regression test for: https://github.com/TraceMachina/nativelink/issues/1199.
#[nativelink_test]
async fn ensure_has_requests_do_let_evictions_happen() -> Result<(), Error> {
    const VALUE: &str = "123";
    let inner_store = MemoryStore::new(&MemorySpec::default());
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    inner_store
        .update_oneshot(digest, VALUE.into())
        .await
        .err_tip(|| "Failed to update store")?;
    let store = ExistenceCacheStore::new_with_time(
        &ExistenceCacheSpec {
            backend: StoreSpec::Noop(NoopSpec::default()),
            eviction_policy: Some(EvictionPolicy {
                max_seconds: 0, // Explicitly set this level to "don't timeout"
                ..Default::default()
            }),
        },
        Store::new(inner_store.clone()),
        MockInstantWrapped::default(),
    );

    assert_eq!(store.has(digest).await, Ok(Some(VALUE.len() as u64)));
    MockClock::advance(Duration::from_secs(3));

    // Now that our existence cache has been populated, remove
    // it from the inner store.
    inner_store.remove_entry(digest.into()).await;

    // It should be immediately evicted from the existence cache.
    assert_eq!(store.has(digest).await, Ok(None));

    Ok(())
}

#[nativelink_test]
async fn copes_with_dropped_items() -> Result<(), Error> {
    const VALUE: &str = "123";
    let spec = ExistenceCacheSpec {
        backend: StoreSpec::Noop(NoopSpec::default()), // Note: Not used.
        eviction_policy: Option::default(),
    };
    let inner_store = Store::new(MemoryStore::new(&MemorySpec {
        eviction_policy: Some(EvictionPolicy {
            max_bytes: 1,
            ..Default::default()
        }),
    }));
    let store = ExistenceCacheStore::new(&spec, inner_store.clone());

    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store
        .update_oneshot(digest, VALUE.into())
        .await
        .err_tip(|| "Failed to update store")?;

    let inner_store_item = inner_store.has(digest).await;
    assert!(
        inner_store_item.is_ok(),
        "Failed inner item: {inner_store_item:#?}",
    );
    let unwrapped_inner = inner_store_item.unwrap();
    assert!(
        unwrapped_inner.is_none(),
        "Failed inner item: {unwrapped_inner:#?}"
    );

    let store_item = store.has(digest).await;
    assert!(store_item.is_ok(), "Failed item: {store_item:#?}");
    let unwrapped_store = store_item.unwrap();
    assert!(
        unwrapped_store.is_none(),
        "Failed item: {unwrapped_store:#?}"
    );

    Ok(())
}

/// A store that loses entries without telling anyone: Redis under
/// allkeys-lru whose keyspace events never reach the subscriber, which is
/// what the September 2026 capture showed. The remove callback is accepted
/// and never called.
#[derive(Debug, MetricsComponent)]
struct SilentlyEvictingStore {
    inner: Arc<MemoryStore>,
}

impl SilentlyEvictingStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(&MemorySpec::default()),
        })
    }

    /// The eviction nobody hears about.
    async fn lose(&self, digest: DigestInfo) {
        assert!(self.inner.remove_entry(digest.into()).await);
    }
}

#[async_trait]
impl StoreDriver for SilentlyEvictingStore {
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
        Pin::new(self.inner.as_ref())
            .get_part(key, writer, offset, length)
            .await
    }

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Ok(false)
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

default_health_status_indicator!(SilentlyEvictingStore);

/// The September failure. A blob the cache has seen is lost by the tier under
/// it, and the cache is not told. Within its TTL the cache keeps saying
/// present, which is the accepted window; what must never happen is the
/// upload of a client that sends the blob anyway being thrown away, because
/// that turns a late answer into a blob nothing holds.
#[nativelink_test]
async fn an_upload_for_a_blob_the_cache_believes_present_still_lands() -> Result<(), Error> {
    const VALUE: &str = "123";
    let lossy = SilentlyEvictingStore::new();
    let store = ExistenceCacheStore::new(
        &ExistenceCacheSpec {
            backend: StoreSpec::Noop(NoopSpec::default()),
            eviction_policy: Some(EvictionPolicy {
                max_seconds: 1800,
                ..Default::default()
            }),
        },
        Store::new(lossy.clone()),
    );
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    assert!(store.exists_in_cache(&digest).await);

    lossy.lose(digest).await;
    assert_eq!(
        lossy.inner.has(digest).await?,
        None,
        "the tier lost the blob"
    );
    assert_eq!(
        store.has(digest).await?,
        Some(VALUE.len() as u64),
        "within the TTL the cache still answers present; that is the accepted window"
    );

    // A client uploads it anyway: another pod said missing, or a retry.
    store.update_oneshot(digest, VALUE.into()).await?;
    assert_eq!(
        lossy.inner.has(digest).await?,
        Some(VALUE.len() as u64),
        "the upload was discarded because the cache believed the blob present"
    );
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?,
        VALUE.as_bytes(),
        "the blob is not readable after its re-upload"
    );
    Ok(())
}

/// The TTL, not a callback, is what bounds a stale positive: once an entry is
/// older than `max_seconds` the cache asks the inner store again.
#[nativelink_test]
async fn an_aged_positive_asks_the_inner_store_again() -> Result<(), Error> {
    const VALUE: &str = "123";
    let lossy = SilentlyEvictingStore::new();
    let store = ExistenceCacheStore::new_with_time(
        &ExistenceCacheSpec {
            backend: StoreSpec::Noop(NoopSpec::default()),
            eviction_policy: Some(EvictionPolicy {
                max_seconds: 600,
                ..Default::default()
            }),
        },
        Store::new(lossy.clone()),
        MockInstantWrapped::default(),
    );
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    lossy.lose(digest).await;

    MockClock::advance(Duration::from_secs(599));
    assert_eq!(store.has(digest).await?, Some(VALUE.len() as u64));
    MockClock::advance(Duration::from_secs(2));
    assert_eq!(
        store.has(digest).await?,
        None,
        "a positive older than max_seconds must not be trusted"
    );
    Ok(())
}

/// A cache configured without a TTL does not vouch forever: a blob lost
/// below it with no event (a lifecycle rule, a manual delete) is reported
/// missing once the default ten minutes have passed.
#[nativelink_test]
async fn a_cache_built_without_a_ttl_stops_vouching() -> Result<(), Error> {
    const VALUE: &str = "123";
    let lossy = SilentlyEvictingStore::new();
    let store = ExistenceCacheStore::new_with_time(
        &ExistenceCacheSpec {
            backend: StoreSpec::Noop(NoopSpec::default()),
            eviction_policy: None,
        },
        Store::new(lossy.clone()),
        MockInstantWrapped::default(),
    );
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    lossy.lose(digest).await;

    MockClock::advance(Duration::from_secs(599));
    assert_eq!(store.has(digest).await?, Some(VALUE.len() as u64));
    MockClock::advance(Duration::from_secs(2));
    assert_eq!(
        store.has(digest).await?,
        None,
        "an entry older than the default TTL must not be trusted"
    );
    Ok(())
}

/// The lifecycle delete through a local tier: the tier of record lost the
/// blob with no event, but the fast tier beneath the cache still serves it.
/// Reads keep succeeding, and they must not keep the cache vouching: once
/// the TTL has passed since the tier of record last answered, the cache asks
/// it again and reports the blob missing, so a client uploads it again.
#[nativelink_test]
async fn reads_served_by_a_fast_tier_do_not_extend_the_ttl() -> Result<(), Error> {
    const VALUE: &str = "123";
    let lossy = SilentlyEvictingStore::new();
    let fast_slow = FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Noop(NoopSpec::default()),
            slow: StoreSpec::Noop(NoopSpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(MemoryStore::new(&MemorySpec::default())),
        Store::new(lossy.clone()),
    );
    let store = ExistenceCacheStore::new_with_time(
        &ExistenceCacheSpec {
            backend: StoreSpec::Noop(NoopSpec::default()),
            eviction_policy: Some(EvictionPolicy {
                max_seconds: 600,
                ..Default::default()
            }),
        },
        Store::new(fast_slow),
        MockInstantWrapped::default(),
    );
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    lossy.lose(digest).await;

    for _ in 0..3 {
        MockClock::advance(Duration::from_secs(300));
        assert_eq!(
            store.get_part_unchunked(digest, 0, None).await?,
            VALUE.as_bytes(),
            "the fast tier still serves the bytes"
        );
    }
    assert_eq!(
        store.has(digest).await?,
        None,
        "900 s after the tier of record last answered, the cache still vouches"
    );
    Ok(())
}

/// A read that finds no blob below the cache drops the digest from the
/// cache at once. Without that, a blob that left the object store keeps
/// being reported present for the whole TTL while every read of it fails.
#[nativelink_test]
async fn a_read_that_finds_nothing_stops_the_cache_vouching() -> Result<(), Error> {
    let spec = ExistenceCacheSpec {
        backend: StoreSpec::Noop(NoopSpec::default()),
        eviction_policy: Option::default(),
    };
    let inner = SilentlyEvictingStore::new();
    let store = ExistenceCacheStore::new(&spec, Store::new(inner.clone()));
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    Store::new(inner.clone())
        .update_oneshot(digest, "123".into())
        .await?;
    assert_eq!(store.has(digest).await?, Some(3));
    inner.lose(digest).await;
    assert_eq!(store.has(digest).await?, Some(3), "the cache still vouches");

    let err = store
        .get_part_unchunked(digest, 0, None)
        .await
        .expect_err("the blob is gone");
    assert_eq!(err.code, Code::NotFound);
    assert!(!store.exists_in_cache(&digest).await);
    assert_eq!(
        store.has(digest).await?,
        None,
        "the next check tells the truth"
    );
    Ok(())
}

fn existence_spec() -> ExistenceCacheSpec {
    ExistenceCacheSpec {
        backend: StoreSpec::Noop(NoopSpec::default()),
        eviction_policy: Option::default(),
    }
}

/// Inner store whose `remove` / `remove_cached` fail. Presence metadata must
/// still be dropped so the old positive is not trusted.
#[derive(Debug, MetricsComponent)]
struct FailingRemoveStore {
    inner: Arc<MemoryStore>,
}

impl FailingRemoveStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(&MemorySpec::default()),
        })
    }
}

#[async_trait]
impl StoreDriver for FailingRemoveStore {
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
        Pin::new(self.inner.as_ref())
            .get_part(key, writer, offset, length)
            .await
    }

    async fn remove(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Err(make_err!(Code::Internal, "backend remove failed"))
    }

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Err(make_err!(Code::Internal, "backend remove_cached failed"))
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

    fn register_remove_callback(self: Arc<Self>, callback: RemoveCallback) -> Result<(), Error> {
        self.inner.clone().register_remove_callback(callback)
    }
}

default_health_status_indicator!(FailingRemoveStore);

/// Inner store that can hold `has()` until `release` is signalled, then
/// answers with a stale positive instead of consulting the live backend.
#[derive(Debug, MetricsComponent)]
struct GatedHasStore {
    inner: Arc<MemoryStore>,
    gate_has: AtomicBool,
    started: Notify,
    release: Notify,
}

impl GatedHasStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(&MemorySpec::default()),
            gate_has: AtomicBool::new(false),
            started: Notify::new(),
            release: Notify::new(),
        })
    }
}

#[async_trait]
impl StoreDriver for GatedHasStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        if self.gate_has.load(Ordering::SeqCst) {
            self.started.notify_one();
            self.release.notified().await;
            for (key, result) in keys.iter().zip(results.iter_mut()) {
                *result = Some(key.borrow().into_digest().size_bytes());
            }
            return Ok(());
        }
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

    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        Pin::new(self.inner.as_ref()).remove(key).await
    }

    async fn remove_cached(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        Pin::new(self.inner.as_ref()).remove_cached(key).await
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

    // An object store sends no event when a blob goes.
    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(GatedHasStore);

/// Warm a positive entry, remove the underlying eligible cached blob through
/// the wrapper, and confirm the next `has()` queries the backend and reports
/// missing.
#[nativelink_test]
async fn remove_evicts_presence_and_the_next_has_reports_missing() -> Result<(), Error> {
    const VALUE: &str = "123";
    let inner = MemoryStore::new(&MemorySpec::default());
    let store = ExistenceCacheStore::new(&existence_spec(), Store::new(inner.clone()));
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    assert!(store.exists_in_cache(&digest).await);

    assert!(store.as_store_driver_pin().remove(digest.into()).await?);
    assert!(!store.exists_in_cache(&digest).await);
    assert_eq!(inner.has(digest).await?, None);
    assert_eq!(store.has(digest).await?, None);
    Ok(())
}

/// A no-op inner `remove` still drops the old positive. Durable data stays,
/// so a later backend lookup may legitimately repopulate the index.
/// `removed=true` is not returned for metadata-only invalidation.
#[nativelink_test]
async fn remove_noop_backend_drops_presence_and_keeps_durable_data() -> Result<(), Error> {
    const VALUE: &str = "123";
    let inner = SilentlyEvictingStore::new();
    let store = ExistenceCacheStore::new(&existence_spec(), Store::new(inner.clone()));
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    assert!(store.exists_in_cache(&digest).await);

    assert!(
        !store.as_store_driver_pin().remove(digest.into()).await?,
        "dropping the index must not report a blob copy was removed"
    );
    assert!(!store.exists_in_cache(&digest).await);
    assert_eq!(
        inner.inner.has(digest).await?,
        Some(VALUE.len() as u64),
        "durable data remains"
    );
    assert_eq!(
        store.has(digest).await?,
        Some(VALUE.len() as u64),
        "a later backend lookup may repopulate the index"
    );
    assert!(store.exists_in_cache(&digest).await);
    Ok(())
}

#[nativelink_test]
async fn remove_backend_error_drops_presence() -> Result<(), Error> {
    const VALUE: &str = "123";
    let inner = FailingRemoveStore::new();
    let store = ExistenceCacheStore::new(&existence_spec(), Store::new(inner.clone()));
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    assert!(store.exists_in_cache(&digest).await);

    let err = store
        .as_store_driver_pin()
        .remove(digest.into())
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Internal);
    assert!(!store.exists_in_cache(&digest).await);
    assert_eq!(inner.inner.has(digest).await?, Some(VALUE.len() as u64));
    Ok(())
}

/// Inner `remove` fires the registered callback, which drops the presence
/// entry even when the wrapper's own `remove` is not the caller.
#[nativelink_test]
async fn inner_remove_callback_drops_presence() -> Result<(), Error> {
    const VALUE: &str = "123";
    let inner = MemoryStore::new(&MemorySpec::default());
    let store = ExistenceCacheStore::new(&existence_spec(), Store::new(inner.clone()));
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    assert!(store.exists_in_cache(&digest).await);

    assert!(Pin::new(inner.as_ref()).remove(digest.into()).await?);
    assert!(!store.exists_in_cache(&digest).await);
    assert_eq!(store.has(digest).await?, None);
    Ok(())
}

/// A truncated fast-tier copy is dropped through `remove_cached` so the
/// verifier's follow-up read refills from the durable copy. Dropping presence
/// metadata is not durable-object repair.
#[nativelink_test]
async fn truncated_cache_entry_is_evicted_and_refills_from_durable() -> Result<(), Error> {
    const VALUE: &str = "123";
    let fast = MemoryStore::new(&MemorySpec::default());
    let slow = MemoryStore::new(&MemorySpec::default());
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
        Store::new(fast.clone()),
        Store::new(slow.clone()),
    ));
    let existence = ExistenceCacheStore::new(&existence_spec(), fast_slow);
    let store = Store::new(VerifyStore::new(
        &VerifySpec {
            backend: StoreSpec::Noop(NoopSpec::default()),
            verify_size: true,
            verify_hash: false,
        },
        Store::new(existence.clone()),
    ));
    let digest = DigestInfo::try_new(VALID_HASH1, VALUE.len()).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    assert!(existence.exists_in_cache(&digest).await);

    Store::new(fast.clone())
        .update_oneshot(digest, "12".into())
        .await?;
    assert_eq!(
        fast.get_part_unchunked_unverified(digest, 0, None).await?,
        b"12".as_slice(),
        "fast tier holds the truncated copy"
    );
    let err = store
        .get_part_unchunked(digest, 0, None)
        .await
        .expect_err("truncated fast copy must fail size verification");
    assert_eq!(err.code, Code::DataLoss);
    assert_eq!(
        slow.get_part_unchunked(digest, 0, None).await?,
        VALUE.as_bytes(),
        "durable copy remains"
    );
    assert_eq!(
        fast.get_part_unchunked(digest, 0, None).await?,
        VALUE.as_bytes(),
        "the truncated copy was dropped and the fast tier refilled from durable"
    );

    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?,
        VALUE.as_bytes(),
        "the next verified read succeeds"
    );
    Ok(())
}

/// Direct `remove_cached` through the wrapper drops the fast copy and the
/// presence entry, and leaves the durable copy.
#[nativelink_test]
async fn remove_cached_drops_fast_copy_and_keeps_durable() -> Result<(), Error> {
    const VALUE: &str = "123";
    let fast = MemoryStore::new(&MemorySpec::default());
    let slow = MemoryStore::new(&MemorySpec::default());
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
        Store::new(fast.clone()),
        Store::new(slow.clone()),
    ));
    let store = ExistenceCacheStore::new(&existence_spec(), fast_slow);
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    assert!(store.exists_in_cache(&digest).await);

    assert!(
        store
            .as_store_driver_pin()
            .remove_cached(digest.into())
            .await?
    );
    assert!(!store.exists_in_cache(&digest).await);
    assert_eq!(fast.has(digest).await?, None);
    assert_eq!(
        slow.get_part_unchunked(digest, 0, None).await?,
        VALUE.as_bytes()
    );
    assert_eq!(
        store.has(digest).await?,
        Some(VALUE.len() as u64),
        "has() queries the backend and sees the durable copy"
    );
    Ok(())
}

/// An in-flight `has()` that queried the backend before `remove` finished
/// must not restore the stale positive.
#[nativelink_test]
async fn gated_has_during_remove_does_not_restore_stale_positive() -> Result<(), Error> {
    const VALUE: &str = "123";
    let inner = GatedHasStore::new();
    let store = ExistenceCacheStore::new(&existence_spec(), Store::new(inner.clone()));
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    store.remove_from_cache(&digest).await;
    assert!(!store.exists_in_cache(&digest).await);

    inner.gate_has.store(true, Ordering::SeqCst);
    let has_store = store.clone();
    let has_task = spawn!(
        "gated_existence_has",
        async move { has_store.has(digest).await }
    );
    inner.started.notified().await;

    assert!(store.as_store_driver_pin().remove(digest.into()).await?);
    inner.release.notify_one();
    let _ = has_task
        .await
        .expect("gated has() should finish")
        .expect("gated has() should not error");

    inner.gate_has.store(false, Ordering::SeqCst);
    assert!(
        !store.exists_in_cache(&digest).await,
        "in-flight lookup must not restore the stale positive"
    );
    assert_eq!(store.has(digest).await?, None);
    assert_eq!(inner.inner.has(digest).await?, None);
    Ok(())
}

/// A lookup that asked the store before a read found the blob gone, and
/// answers after it, must not put the blob back: the read's `NotFound` is
/// the newer news.
#[nativelink_test]
async fn a_read_that_finds_the_blob_gone_outlasts_a_lookup_in_flight() -> Result<(), Error> {
    const VALUE: &str = "123";
    let inner = GatedHasStore::new();
    let store = ExistenceCacheStore::new(&existence_spec(), Store::new(inner.clone()));
    let digest = DigestInfo::try_new(VALID_HASH1, 3).unwrap();
    store.update_oneshot(digest, VALUE.into()).await?;
    store.remove_from_cache(&digest).await;

    inner.gate_has.store(true, Ordering::SeqCst);
    let has_store = store.clone();
    let has_task = spawn!("lookup_before_the_read", async move {
        has_store.has(digest).await
    });
    inner.started.notified().await;

    assert!(inner.inner.remove_entry(digest.into()).await);
    let err = store
        .get_part_unchunked(digest, 0, None)
        .await
        .expect_err("the blob is gone");
    assert_eq!(err.code, Code::NotFound);

    inner.release.notify_one();
    assert_eq!(
        has_task.await.expect("the lookup finished")?,
        Some(3),
        "the lookup answers what it saw before the read"
    );
    inner.gate_has.store(false, Ordering::SeqCst);
    assert!(
        !store.exists_in_cache(&digest).await,
        "the stale answer was cached after the read found the blob gone"
    );
    assert_eq!(store.has(digest).await?, None);
    Ok(())
}

/// A store that reports every key present: the answer a lookup gets when it
/// asks just before the blobs go. It counts its lookups and sends no events.
#[derive(Debug, MetricsComponent)]
struct StalePositiveStore {
    lookups: AtomicU64,
}

#[async_trait]
impl StoreDriver for StalePositiveStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        for (key, result) in keys.iter().zip(results.iter_mut()) {
            *result = Some(key.borrow().into_digest().size_bytes());
        }
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        let mut reader = reader;
        reader.drain().await
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        Err(make_err!(Code::NotFound, "gone"))
    }

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Ok(false)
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

default_health_status_indicator!(StalePositiveStore);

/// A lookup checks the epoch and then inserts, and the two take separate
/// locks. An invalidation that lands between them (here on another thread,
/// once the lookup has asked the store, and while it collects a large
/// batch) must still leave the blob uncached. The fixed code holds this on
/// every interleaving; against the code before it, the window is wide
/// enough that some rounds land in it.
#[nativelink_test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalidation_between_a_lookups_check_and_its_insert_wins() -> Result<(), Error> {
    const ROUNDS: u64 = 8;
    const KEYS: u64 = 20_000;
    let inner = Arc::new(StalePositiveStore {
        lookups: AtomicU64::new(0),
    });
    let store = ExistenceCacheStore::new(&existence_spec(), Store::new(inner.clone()));
    for round in 0..ROUNDS {
        let keys: Vec<StoreKey<'static>> = (0..KEYS)
            .map(|i| {
                let mut hash = [0u8; 32];
                hash[..8].copy_from_slice(&round.to_le_bytes());
                hash[8..16].copy_from_slice(&i.to_le_bytes());
                StoreKey::Digest(DigestInfo::new(hash, 3))
            })
            .collect();
        let victim = keys[0].borrow().into_digest();
        let asked_before = inner.lookups.load(Ordering::SeqCst);
        let invalidator = {
            let store = store.clone();
            let inner = inner.clone();
            std::thread::spawn(move || {
                // A bound, not an ordering: a lookup that never asks the
                // store fails the test instead of hanging it.
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while inner.lookups.load(Ordering::SeqCst) == asked_before {
                    if std::time::Instant::now() > deadline {
                        return false;
                    }
                    core::hint::spin_loop();
                }
                // Past the lookup's epoch check, inside its collect.
                for _ in 0..20_000 {
                    core::hint::spin_loop();
                }
                futures::executor::block_on(store.remove_from_cache(&victim));
                true
            })
        };
        store.has_many(&keys).await?;
        assert!(
            invalidator.join().expect("the invalidator finished"),
            "round {round}: the lookup never asked the store"
        );
        assert!(
            !store.exists_in_cache(&victim).await,
            "round {round}: a lookup that asked the store before the blob went cached it after"
        );
    }
    Ok(())
}

/// An invalidation of one digest does not keep a lookup of another, in a
/// different slice of the digest space, from caching its answer. With one
/// shared counter, every removal event a Redis tier sends for keys this
/// cache never held stopped all caching on the pod.
#[nativelink_test]
async fn an_invalidation_of_another_digest_does_not_stop_caching() -> Result<(), Error> {
    let inner = GatedHasStore::new();
    let store = ExistenceCacheStore::new(&existence_spec(), Store::new(inner.clone()));
    let asked = DigestInfo::new([0x11; 32], 3);
    let other = DigestInfo::new([0x22; 32], 3);

    inner.gate_has.store(true, Ordering::SeqCst);
    let has_store = store.clone();
    let has_task = spawn!(
        "lookup_of_one_digest",
        async move { has_store.has(asked).await }
    );
    inner.started.notified().await;
    store.remove_from_cache(&other).await;
    inner.release.notify_one();
    assert_eq!(has_task.await.expect("the lookup finished")?, Some(3));
    assert!(
        store.exists_in_cache(&asked).await,
        "a removal of another digest kept this answer out of the cache"
    );
    Ok(())
}

/// Inner store whose lookups, when gated, read the store first and then
/// wait to be released before answering what they read.
#[derive(Debug, MetricsComponent)]
struct ReadThenGatedHasStore {
    inner: Arc<MemoryStore>,
    gate_has: AtomicBool,
    started: Notify,
    release: Notify,
}

#[async_trait]
impl StoreDriver for ReadThenGatedHasStore {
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
            .await?;
        if self.gate_has.swap(false, Ordering::SeqCst) {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(())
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

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Ok(false)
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

default_health_status_indicator!(ReadThenGatedHasStore);

/// A lookup reads a short copy of a blob, a client's upload then replaces
/// the copy through the cache, and only after that does the lookup answer.
/// The short copy it read must not end up cached over the upload: the next
/// check reports the blob the store now holds.
#[nativelink_test]
async fn a_lookup_older_than_a_write_does_not_cache_the_copy_it_replaced() -> Result<(), Error> {
    const VALUE: &str = "the whole blob";
    let inner = Arc::new(ReadThenGatedHasStore {
        inner: MemoryStore::new(&MemorySpec::default()),
        gate_has: AtomicBool::new(false),
        started: Notify::new(),
        release: Notify::new(),
    });
    let store = ExistenceCacheStore::new(&existence_spec(), Store::new(inner.clone()));
    let digest = DigestInfo::try_new(VALID_HASH1, VALUE.len()).unwrap();
    Store::new(inner.clone())
        .update_oneshot(digest, VALUE[..4].into())
        .await?;

    inner.gate_has.store(true, Ordering::SeqCst);
    let has_store = store.clone();
    let lookup = spawn!("lookup_before_the_write", async move {
        has_store.has(digest).await
    });
    inner.started.notified().await;
    store.update_oneshot(digest, VALUE.into()).await?;
    inner.release.notify_one();
    assert_eq!(
        lookup.await.expect("the lookup finished")?,
        Some(4),
        "the lookup answers what it read"
    );

    assert_eq!(
        store.has(digest).await?,
        Some(VALUE.len() as u64),
        "the copy the upload replaced was cached after it"
    );
    Ok(())
}
