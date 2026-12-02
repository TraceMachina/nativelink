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
use core::sync::atomic::{AtomicU64, Ordering};
use std::borrow::Cow;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use nativelink_config::stores::{EXISTENCE_CACHE_DEFAULT_MAX_SECONDS, ExistenceCacheSpec};
use nativelink_error::{Code, Error, ResultExt, error_if};
use nativelink_metric::MetricsComponent;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::evicting_map::{EvictingMap, LenEntry};
use nativelink_util::health_utils::{HealthStatus, HealthStatusIndicator};
use nativelink_util::instant_wrapper::InstantWrapper;
use nativelink_util::store_trait::{
    RemoveCallback, RemoveItemCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};
use parking_lot::Mutex;
use tracing::{debug, trace};

#[derive(Clone, Debug)]
struct ExistenceItem(u64);

impl LenEntry for ExistenceItem {
    #[inline]
    fn len(&self) -> u64 {
        self.0
    }

    #[inline]
    fn is_empty(&self) -> bool {
        false
    }
}

#[derive(Debug, MetricsComponent)]
pub struct ExistenceCacheStore<I: InstantWrapper> {
    #[metric(group = "inner_store")]
    inner_store: Store,
    existence_cache: EvictingMap<DigestInfo, DigestInfo, ExistenceItem, I>,

    // We need to pause them temporarily when inserting into the inner store
    // as if it immediately expires them, we should only apply the remove callbacks
    // afterwards. If this is None, we're not pausing; if it's Some it's the location to
    // store them in temporarily
    pause_remove_callbacks: Mutex<Option<Vec<StoreKey<'static>>>>,

    // Bumped when a presence entry is dropped, or a write lands, so an
    // in-flight `has` that queried the backend before cannot put the old
    // answer back. A later backend lookup may legitimately repopulate it.
    // One counter per slice of the digest space: a removal event arrives for
    // every key a Redis tier drops, most of them never cached here, and one
    // shared counter would stop every lookup on the pod from caching.
    removal_epochs: Box<[AtomicU64]>,
}

/// How many slices the removal epochs split the digest space into.
const REMOVAL_EPOCH_SLOTS: usize = 256;

impl ExistenceCacheStore<SystemTime> {
    pub fn new(spec: &ExistenceCacheSpec, inner_store: Store) -> Arc<Self> {
        Self::new_with_time(spec, inner_store, SystemTime::now())
    }
}

impl<I: InstantWrapper> RemoveItemCallback for ExistenceCacheStore<I> {
    fn callback<'a>(
        &'a self,
        store_key: StoreKey<'a>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        debug!(?store_key, "Removing item from cache due to callback");
        let digest = store_key.borrow().into_digest();
        Box::pin(async move {
            let deleted_key = self.invalidate_presence(&digest).await;
            if !deleted_key {
                // The subscription delivers every key event on the server,
                // most of them for keys this cache never held.
                debug!(?store_key, "Key removed below the cache was not cached");
            }
        })
    }
}

#[derive(Debug)]
struct ExistenceCacheCallback<I: InstantWrapper> {
    cache: Weak<ExistenceCacheStore<I>>,
}

impl<I: InstantWrapper> RemoveItemCallback for ExistenceCacheCallback<I> {
    fn callback<'a>(
        &'a self,
        store_key: StoreKey<'a>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let cache = self.cache.upgrade();
        if let Some(local_cache) = cache {
            if let Some(callbacks) = local_cache.pause_remove_callbacks.lock().as_mut() {
                callbacks.push(store_key.into_owned());
            } else {
                let store_key = store_key.into_owned();
                return Box::pin(async move {
                    local_cache.callback(store_key).await;
                });
            }
        } else {
            debug!("Cache dropped, so not doing callback");
        }
        Box::pin(async {})
    }
}

impl<I: InstantWrapper> ExistenceCacheStore<I> {
    pub fn new_with_time(
        spec: &ExistenceCacheSpec,
        inner_store: Store,
        anchor_time: I,
    ) -> Arc<Self> {
        let mut eviction_policy = spec.eviction_policy.unwrap_or_default();
        if eviction_policy.max_seconds == 0 {
            // A blob can leave the store below with no event to say so, so
            // no answer is trusted forever.
            eviction_policy.max_seconds = EXISTENCE_CACHE_DEFAULT_MAX_SECONDS;
        }
        let existence_cache_store = Arc::new(Self {
            inner_store,
            existence_cache: EvictingMap::new(&eviction_policy, anchor_time),
            pause_remove_callbacks: Mutex::new(None),
            removal_epochs: (0..REMOVAL_EPOCH_SLOTS)
                .map(|_| AtomicU64::new(0))
                .collect(),
        });
        let other_ref = Arc::downgrade(&existence_cache_store);
        existence_cache_store
            .inner_store
            .register_remove_callback(Arc::new(ExistenceCacheCallback { cache: other_ref }))
            .expect("Register remove callback should work");
        existence_cache_store
    }

    pub async fn exists_in_cache(&self, digest: &DigestInfo) -> bool {
        let mut results = [None];
        self.existence_cache
            .sizes_for_keys([digest], &mut results[..], true /* peek */)
            .await;
        results[0].is_some()
    }

    pub async fn remove_from_cache(&self, digest: &DigestInfo) {
        let _ = self.invalidate_presence(digest).await;
    }

    /// The removal epoch of the slice `digest` falls in.
    fn removal_epoch(&self, digest: &DigestInfo) -> &AtomicU64 {
        &self.removal_epochs[usize::from(digest.packed_hash()[0]) % REMOVAL_EPOCH_SLOTS]
    }

    /// Drop the local presence entry and bump its removal epoch. Returns
    /// whether an entry was present. This is metadata only: it does not
    /// delete a blob.
    async fn invalidate_presence(&self, digest: &DigestInfo) -> bool {
        self.removal_epoch(digest).fetch_add(1, Ordering::SeqCst);
        self.existence_cache.remove(digest).await
    }

    async fn inner_has_with_results(
        self: Pin<&Self>,
        keys: &[DigestInfo],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.existence_cache
            .sizes_for_keys(keys, results, true /* peek */)
            .await;

        let not_cached_keys: Vec<_> = keys
            .iter()
            .zip(results.iter())
            .filter_map(|(digest, result)| result.map_or_else(|| Some(digest.into()), |_| None))
            .collect();

        // Hot path optimization when all keys are cached.
        if not_cached_keys.is_empty() {
            return Ok(());
        }

        // Now query only the items not found in the cache.
        let mut inner_results = vec![None; not_cached_keys.len()];
        let epochs: Vec<u64> = not_cached_keys
            .iter()
            .map(|key: &StoreKey<'_>| {
                self.removal_epoch(&key.borrow().into_digest())
                    .load(Ordering::SeqCst)
            })
            .collect();
        self.inner_store
            .has_with_results(&not_cached_keys, &mut inner_results)
            .await
            .err_tip(|| "In ExistenceCacheStore::inner_has_with_results")?;

        // Insert found from previous query into our cache, unless a concurrent
        // removal invalidated presence while this lookup was in flight.
        let unchanged = |digest: &DigestInfo, epoch: u64| {
            self.removal_epoch(digest).load(Ordering::SeqCst) == epoch
        };
        // Note: Sadly due to some weird lifetime issues we need to collect here, but
        // in theory we don't actually need to collect.
        let inserts = not_cached_keys
            .iter()
            .zip(inner_results.iter())
            .zip(&epochs)
            .filter_map(|((key, result), epoch)| {
                let digest = key.borrow().into_digest();
                result
                    .filter(|_| unchanged(&digest, *epoch))
                    .map(|size| (digest, ExistenceItem(size), *epoch))
            })
            .collect::<Vec<_>>();
        let inserted: Vec<(DigestInfo, u64)> = inserts
            .iter()
            .map(|(digest, _, epoch)| (*digest, *epoch))
            .collect();
        drop(
            self.existence_cache
                .insert_many(inserts.into_iter().map(|(digest, item, _)| (digest, item)))
                .await,
        );
        // A removal after the check above and before the insert moved the
        // epoch too late to stop it, so take back what this answer put in,
        // as `remove` does with its second removal. A removal after this
        // check removes the entry itself.
        for (digest, epoch) in &inserted {
            if !unchanged(digest, *epoch) {
                self.existence_cache.remove(digest).await;
            }
        }

        // Merge the results from the cache and the query.
        {
            let mut inner_results_iter = inner_results.into_iter();
            // We know at this point that any None in results was queried and will have
            // a result in inner_results_iter, so use this knowledge to fill in the results.
            for result in results.iter_mut() {
                if result.is_none() {
                    *result = inner_results_iter
                        .next()
                        .expect("has_with_results returned less results than expected");
                }
            }
            // Ensure that there was no logic error by ensuring our iterator is not empty.
            error_if!(
                inner_results_iter.next().is_some(),
                "has_with_results returned more results than expected"
            );
        }

        Ok(())
    }
}

#[async_trait]
impl<I: InstantWrapper> StoreDriver for ExistenceCacheStore<I> {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        self.inner_store.clone().into_inner().post_init().await?;
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        digests: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        // TODO(palfrey) This is a bit of a hack to get around the lifetime issues with the
        // existence_cache. We need to convert the digests to owned values to be able to
        // insert them into the cache. In theory it should be able to elide this conversion
        // but it seems to be a bit tricky to get right.
        let digests: Vec<_> = digests
            .iter()
            .map(|key| key.borrow().into_digest())
            .collect();
        self.inner_has_with_results(&digests, results).await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        let digest = key.into_digest();
        // Every upload reaches the inner store, whatever this cache believes.
        // A client only uploads what it was told is missing, so the write is
        // never wasted in the normal flow; and the one time the cache is
        // wrong (the tier under it lost the blob and the remove callback did
        // not arrive), discarding the upload is what turns a stale answer
        // into a blob nothing holds. The entry is refreshed on success.
        {
            let mut locked_callbacks = self.pause_remove_callbacks.lock();
            if locked_callbacks.is_none() {
                locked_callbacks.replace(vec![]);
            }
        }
        trace!(?digest, "Inserting into inner cache");
        let result = self.inner_store.update(digest, reader, size_info).await;
        if let Ok(size) = &result {
            // A lookup that read the store before this write landed may hold
            // the copy it replaced; moving the epoch keeps that answer out.
            self.removal_epoch(&digest).fetch_add(1, Ordering::SeqCst);
            trace!(?digest, "Inserting into existence cache");
            let _ = self
                .existence_cache
                .insert(digest, ExistenceItem(*size))
                .await;
        }
        {
            let maybe_keys = self.pause_remove_callbacks.lock().take();
            if let Some(keys) = maybe_keys {
                let mut callbacks: FuturesUnordered<_> = keys
                    .into_iter()
                    .map(|store_key| self.callback(store_key))
                    .collect();
                while callbacks.next().await.is_some() {}
            }
        }
        result
    }

    /// Drops the local presence entry, then forwards to the inner store.
    ///
    /// The existence map is metadata, not a copy of the blob. Invalidating it
    /// does not by itself make this method return `true`: `removed=true` means
    /// an eligible copy below this wrapper was dropped, not that a durable
    /// object was repaired. A failed or no-op inner removal still leaves the
    /// old positive untrusted; a later backend lookup may repopulate it.
    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        let digest = key.borrow().into_digest();
        self.invalidate_presence(&digest).await;
        let result = self.inner_store.as_store_driver_pin().remove(key).await;
        // A lookup that queried the backend during inner removal may still be
        // inserting. Drop again when a copy was (or may have been) removed so
        // that insert cannot restore the entry we just invalidated. A no-op
        // inner removal (`Ok(false)`) may legitimately repopulate from a
        // backend that still holds the blob.
        if !matches!(&result, Ok(false)) {
            self.existence_cache.remove(&digest).await;
        }
        result
    }

    /// Same metadata invalidation as [`Self::remove`], then
    /// [`StoreDriver::remove_cached`] on the inner store so only cache tiers
    /// below this wrapper drop a copy. The durable copy is kept. The returned
    /// boolean is the inner result; dropping the index does not make it true.
    async fn remove_cached(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        let digest = key.borrow().into_digest();
        self.invalidate_presence(&digest).await;
        let result = self
            .inner_store
            .as_store_driver_pin()
            .remove_cached(key)
            .await;
        if !matches!(&result, Ok(false)) {
            self.existence_cache.remove(&digest).await;
        }
        result
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        let digest = key.into_digest();
        let result = self
            .inner_store
            .get_part(digest, writer, offset, length)
            .await;
        // A read that succeeds adds nothing: a fast tier beneath may have
        // served it after the tier of record lost the blob, and caching that
        // would keep a stale entry alive past its TTL for as long as the
        // blob is read. Entries come from the tier of record's answer to
        // `has` or from a write it accepted.
        //
        // A read that finds nothing means the store below no longer holds a
        // blob we may be vouching for (deleted from the object store, say,
        // which sends no removal event). Stop vouching now rather than at
        // the TTL: a client told the blob is present skips uploading it, and
        // its retry would ask us again and be told the same. The epoch moves
        // too, so a lookup that asked the store before this read cannot put
        // its stale answer back.
        if let Err(err) = &result
            && err.code == Code::NotFound
            && self.invalidate_presence(&digest).await
        {
            debug!(
                ?digest,
                "Read found no blob; dropped it from the existence cache"
            );
        }
        result
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any<'a>(&'a self) -> &'a (dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, callback: RemoveCallback) -> Result<(), Error> {
        self.inner_store.register_remove_callback(callback)
    }
}

#[async_trait]
impl<I: InstantWrapper> HealthStatusIndicator for ExistenceCacheStore<I> {
    fn get_name(&self) -> &'static str {
        "ExistenceCacheStore"
    }

    async fn check_health(&self, namespace: Cow<'static, str>) -> HealthStatus {
        StoreDriver::check_health(Pin::new(self), namespace).await
    }
}
