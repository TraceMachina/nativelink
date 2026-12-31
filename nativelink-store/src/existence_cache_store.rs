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

use core::ops::Bound;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use nativelink_config::stores::{EvictionPolicy, ExistenceCacheSpec};
use nativelink_error::{Code, Error, ResultExt};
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
use tokio::sync::OnceCell;
use tokio::time::Instant as TokioInstant;
use tracing::{debug, trace, warn};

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

/// How many blobs one backend lookup covers. Smaller lookups finish and are
/// kept individually when a request runs out of time.
const LOOKUP_CHUNK_SIZE: usize = 256;

/// Backend lookups currently running, by digest and the position of that
/// digest in the lookup's key list. Entries are weak: a lookup lives only while
/// some request is waiting on it.
type InFlightMap = Mutex<HashMap<DigestInfo, (Weak<Lookup>, usize)>>;

/// The requests waiting on one lookup: the lookup and, for each digest of
/// theirs it covers, the digest's index in the lookup and its position in the
/// request's results.
type Group = (Arc<Lookup>, Vec<(usize, usize)>);

/// One backend `has_with_results` call that concurrent requests can join.
///
/// The waiting requests share `outcome`: one of them runs the lookup while the
/// rest wait for it. The lookup is not a task of its own, so it only runs while
/// some request is polling it. If the one running it goes away (answered,
/// timed out or cancelled by its client) another takes over, and when the last
/// one goes away the backend call is dropped, so no work is done for answers
/// nobody is waiting for.
#[derive(Debug)]
struct Lookup {
    keys: Vec<DigestInfo>,
    outcome: OnceCell<Result<Vec<Option<u64>>, Error>>,
    // Set (never cleared) when any of the lookup's digests is invalidated
    // while it runs, after which its answers may be stale and are not cached.
    // The lookup checks it under the cache's lock when it publishes, and an
    // invalidation sets it before removing from the cache, so either the
    // lookup sees it and caches nothing or the removal runs after the insert.
    invalidated: AtomicBool,
    map: Arc<InFlightMap>,
}

impl Lookup {
    /// Stop new requests joining this lookup.
    fn unregister(&self) {
        let mut map = self.map.lock();
        for digest in &self.keys {
            if map
                .get(digest)
                .is_some_and(|(running, _)| core::ptr::eq(running.as_ptr(), self))
            {
                map.remove(digest);
            }
        }
    }
}

impl Drop for Lookup {
    fn drop(&mut self) {
        self.unregister();
    }
}

/// Add a digest to the group of its lookup, making the group if need be.
fn add_to_group(
    groups: &mut Vec<Group>,
    group_of: &mut HashMap<usize, usize>,
    lookup: &Arc<Lookup>,
    index: usize,
    position: usize,
) {
    let group = *group_of
        .entry(Arc::as_ptr(lookup) as usize)
        .or_insert_with(|| {
            groups.push((lookup.clone(), Vec::new()));
            groups.len() - 1
        });
    groups[group].1.push((index, position));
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

    // Bumped when a presence entry is dropped so an in-flight `has`/`get_part`
    // that queried the backend before this invalidation cannot put the old
    // positive back. A later backend lookup may legitimately repopulate it.
    removal_epoch: AtomicU64,

    // Concurrent requests for the same digest join the running backend lookup
    // instead of repeating it.
    in_flight: Arc<InFlightMap>,
    // See `ExistenceCacheSpec::lookup_timeout_seconds`.
    lookup_timeout: Option<Duration>,
}

impl ExistenceCacheStore<SystemTime> {
    pub fn new(spec: &ExistenceCacheSpec, inner_store: Store) -> Arc<Self> {
        Self::new_with_time(spec, inner_store, SystemTime::now())
    }
}

impl<I: InstantWrapper> ExistenceCacheStore<I> {
    /// Returns the wrapped store beneath this existence cache.
    #[must_use]
    pub const fn underlying_store(&self) -> &Store {
        &self.inner_store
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
        let empty_policy = EvictionPolicy::default();
        let eviction_policy = spec.eviction_policy.as_ref().unwrap_or(&empty_policy);
        let existence_cache_store = Arc::new(Self {
            inner_store,
            existence_cache: EvictingMap::new(eviction_policy, anchor_time),
            pause_remove_callbacks: Mutex::new(None),
            removal_epoch: AtomicU64::new(0),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            lookup_timeout: (spec.lookup_timeout_seconds > 0)
                .then(|| Duration::from_secs(u64::from(spec.lookup_timeout_seconds))),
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

    /// Drop the local presence entry and bump `removal_epoch`. Returns whether
    /// an entry was present. This is metadata only: it does not delete a blob.
    async fn invalidate_presence(&self, digest: &DigestInfo) -> bool {
        self.removal_epoch.fetch_add(1, Ordering::SeqCst);
        // New requests must not join a lookup that started before the removal,
        // and that lookup must not cache anything when it finishes. Marked
        // before the entry is removed below: a lookup that publishes after the
        // mark caches nothing, and one that published before has its entry
        // removed by us.
        let running = self.in_flight.lock().remove(digest);
        if let Some(lookup) = running.and_then(|(lookup, _)| lookup.upgrade()) {
            lookup.invalidated.store(true, Ordering::SeqCst);
        }
        self.existence_cache.remove(digest).await
    }

    /// Run a backend lookup and fill the cache from its answers. Called by
    /// whichever waiting request gets to run it, see [`Lookup`].
    async fn run_lookup(&self, lookup: &Lookup) -> Result<Vec<Option<u64>>, Error> {
        let mut found = vec![None; lookup.keys.len()];
        let store_keys: Vec<StoreKey<'_>> =
            lookup.keys.iter().map(|digest| (*digest).into()).collect();
        let outcome = self
            .inner_store
            .has_with_results(&store_keys, &mut found)
            .await
            .err_tip(|| "In ExistenceCacheStore::run_lookup")
            .map(|()| found);

        if let Ok(found) = &outcome {
            // An invalidated lookup caches nothing (the answers may be stale)
            // and nothing is removed afterwards, so an entry cached by a newer
            // lookup is never evicted here. The check is made under the
            // cache's lock, see `Lookup::invalidated`.
            // Owned items: a closure over references that is held across an
            // await cannot be shown to be Send here.
            let inserts = lookup
                .keys
                .iter()
                .copied()
                .zip(found.iter().copied())
                .filter_map(|(digest, result)| result.map(|size| (digest, ExistenceItem(size))))
                .collect::<Vec<_>>();
            drop(
                self.existence_cache
                    .insert_many_if(inserts, || !lookup.invalidated.load(Ordering::SeqCst))
                    .await,
            );
        }

        // Stop new requests joining before the answer is published, so that
        // after this they either hit the cache or start a fresh lookup.
        lookup.unregister();
        outcome
    }

    async fn inner_has_with_results(
        self: Pin<&Self>,
        keys: &[DigestInfo],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.existence_cache
            .sizes_for_keys(keys, results, true /* peek */)
            .await;

        // Hot path optimization when all keys are cached.
        let uncached = results.iter().filter(|result| result.is_none()).count();
        if uncached == 0 {
            return Ok(());
        }

        // For each digest that is not cached, join the lookup already running
        // for it or start one. Checking and registering are one step under the
        // lock, a window of digests at a time, so concurrent requests for the
        // same digests cannot both start a lookup.
        let deadline = self
            .lookup_timeout
            .map(|timeout| TokioInstant::now() + timeout);
        let expected_groups = uncached.div_ceil(LOOKUP_CHUNK_SIZE);
        let mut groups: Vec<Group> = Vec::with_capacity(expected_groups);
        let mut group_of: HashMap<usize, usize> = HashMap::with_capacity(expected_groups);
        for (window_index, window) in keys.chunks(LOOKUP_CHUNK_SIZE).enumerate() {
            let base = window_index * LOOKUP_CHUNK_SIZE;
            // At most the digests of this window that are not cached.
            let window_uncached = results[base..base + window.len()]
                .iter()
                .filter(|result| result.is_none())
                .count();
            let mut fresh: Vec<DigestInfo> = Vec::with_capacity(window_uncached);
            let mut fresh_positions: Vec<usize> = Vec::with_capacity(window_uncached);
            let mut in_flight = self.in_flight.lock();
            for (offset, digest) in window.iter().enumerate() {
                let position = base + offset;
                if results[position].is_some() {
                    continue;
                }
                // A dead entry is a lookup that was abandoned; start afresh.
                let running = in_flight
                    .get(digest)
                    .and_then(|(lookup, index)| Some((lookup.upgrade()?, *index)));
                if let Some((lookup, index)) = running {
                    add_to_group(&mut groups, &mut group_of, &lookup, index, position);
                } else {
                    fresh.push(*digest);
                    fresh_positions.push(position);
                }
            }
            if !fresh.is_empty() {
                let lookup = Arc::new(Lookup {
                    keys: fresh,
                    outcome: OnceCell::new(),
                    invalidated: AtomicBool::new(false),
                    map: self.in_flight.clone(),
                });
                for (index, digest) in lookup.keys.iter().enumerate() {
                    in_flight.insert(*digest, (Arc::downgrade(&lookup), index));
                }
                for (index, position) in fresh_positions.into_iter().enumerate() {
                    add_to_group(&mut groups, &mut group_of, &lookup, index, position);
                }
            }
        }

        // Run or wait for every lookup at once. Past the deadline a lookup that
        // already finished is still collected; the others are given up on, and
        // dropped (stopping them if nobody else is waiting) on return.
        let total: usize = groups.iter().map(|(_, positions)| positions.len()).sum();
        let mut answered = 0_usize;
        let mut pending: FuturesUnordered<_> = groups
            .iter()
            .enumerate()
            .map(|(group, (lookup, _))| async move {
                (
                    group,
                    lookup.outcome.get_or_init(|| self.run_lookup(lookup)).await,
                )
            })
            .collect();
        loop {
            let next = match deadline {
                Some(deadline) => match tokio::time::timeout_at(deadline, pending.next()).await {
                    Ok(next) => next,
                    Err(_elapsed) => break,
                },
                None => pending.next().await,
            };
            let Some((group, outcome)) = next else { break };
            let found = outcome
                .as_ref()
                .map_err(Error::clone)
                .err_tip(|| "In ExistenceCacheStore::inner_has_with_results")?;
            for (index, position) in &groups[group].1 {
                results[*position] = found[*index];
                answered += 1;
            }
        }
        if answered < total {
            // Reported as missing; the unfinished lookups are stopped.
            warn!(
                timed_out = total - answered,
                total, "Existence lookup timed out, reporting unchecked blobs as missing"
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

    async fn shutdown(self: Pin<&Self>) -> Result<(), Error> {
        self.inner_store.as_store_driver_pin().shutdown().await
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

    async fn list(
        self: Pin<&Self>,
        range: (Bound<StoreKey<'_>>, Bound<StoreKey<'_>>),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        self.inner_store
            .as_store_driver_pin()
            .list(range, handler)
            .await
    }

    async fn list_with_age(
        self: Pin<&Self>,
        range: (Bound<StoreKey<'_>>, Bound<StoreKey<'_>>),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey, Option<u64>) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        self.inner_store
            .as_store_driver_pin()
            .list_with_age(range, handler)
            .await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        let digest = key.into_digest();
        let epoch = self.removal_epoch.load(Ordering::SeqCst);
        let result = self
            .inner_store
            .get_part(digest, writer, offset, length)
            .await;
        match &result {
            Ok(()) => {
                if self.removal_epoch.load(Ordering::SeqCst) == epoch {
                    let _ = self
                        .existence_cache
                        .insert(digest, ExistenceItem(digest.size_bytes()))
                        .await;
                }
            }
            // The store below no longer holds a blob we may be vouching
            // for (deleted from the object store, say, which sends no
            // removal event). Stop vouching now rather than at the TTL:
            // a client told the blob is present skips uploading it, and
            // its retry would ask us again and be told the same.
            Err(err) if err.code == Code::NotFound => {
                if self.existence_cache.remove(&digest).await {
                    debug!(
                        ?digest,
                        "Read found no blob; dropped it from the existence cache"
                    );
                }
            }
            Err(_) => {}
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
