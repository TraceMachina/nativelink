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

use core::borrow::Borrow;
use core::cmp::Eq;
use core::fmt::{Debug, Display};
use core::future::Future;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut, RangeBounds};
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::hash::DefaultHasher;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use lru::LruCache;
use nativelink_config::stores::EvictionPolicy;
use nativelink_metric::MetricsComponent;
use opentelemetry::KeyValue;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::background_spawn;
use crate::instant_wrapper::InstantWrapper;
use crate::metrics::{record_cache_entries_delta, record_room_wait, saturating_i64};
use crate::metrics_utils::{Counter, CounterWithTime};

/// How many evicted entries' `unref` a map's evictor runs at once.
const EVICTOR_CONCURRENCY: usize = 8;

/// How many entries the evictor takes in one hold of the map's lock.
const SWEEP_BATCH: usize = 256;

/// A map whose `max_count` gives each shard at least `SHARD_MIN_ENTRIES` is
/// split into `SHARDS` shards; any other has one. A byte budget says nothing
/// of how many entries a shard holds, and with few, eviction across shards
/// is far from one LRU.
const SHARDS: usize = 64;
const SHARD_MIN_ENTRIES: u64 = 1_024;

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone)]
pub struct SerializedLRU<K> {
    pub data: Vec<(K, i32)>,
    pub anchor_time: u64,
}

#[derive(Debug)]
struct EvictionItem<T: LenEntry + Debug> {
    seconds_since_anchor: i32,
    data: T,
}

pub trait LenEntry: 'static {
    /// Length of referenced data.
    fn len(&self) -> u64;

    /// Length of the content a read of the entry returns. This, not `len()`,
    /// is the size `sizes_for_keys` reports, since callers size reads by it.
    #[inline]
    fn content_len(&self) -> u64 {
        self.len()
    }

    /// Returns `true` if `self` has zero length.
    fn is_empty(&self) -> bool;

    /// This will be called when object is removed from map.
    /// Note: There may still be a reference to it held somewhere else, which
    /// is why it can't be mutable. This is a good place to mark the item
    /// to be deleted and then in the Drop call actually do the deleting.
    /// This will ensure nowhere else in the program still holds a reference
    /// to this object.
    /// You should not rely only on the Drop trait. Doing so might result in the
    /// program safely shutting down and calling the Drop method on each object,
    /// which if you are deleting items you may not want to do.
    /// It is undefined behavior to have `unref()` called more than once.
    /// Runs outside the map lock. Another task may insert a replacement for
    /// the same key before this call finishes; cleanup must only affect the
    /// removed entry's resources.
    #[inline]
    fn unref(&self) -> impl Future<Output = ()> + Send {
        core::future::ready(())
    }
}

impl<T: LenEntry + Send + Sync> LenEntry for Arc<T> {
    #[inline]
    fn len(&self) -> u64 {
        T::len(self.as_ref())
    }

    #[inline]
    fn content_len(&self) -> u64 {
        T::content_len(self.as_ref())
    }

    #[inline]
    fn is_empty(&self) -> bool {
        T::is_empty(self.as_ref())
    }

    #[inline]
    async fn unref(&self) {
        self.as_ref().unref().await;
    }
}

// Callback to be called when the EvictingMap removes an item
// either via eviction or direct deletion. This will be called with
// whatever key type the EvictingMap uses.
pub trait RemoveItemCallback<Q>: Debug + Send + Sync {
    fn callback(&self, store_key: &Q) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// Figures across every shard, read without a lock.
#[derive(Debug, Default, MetricsComponent)]
struct Totals {
    #[metric(help = "Total size of all items in the store")]
    sum_store_size: AtomicU64,
    #[metric(help = "Number of items currently leased and not evictable")]
    leased_items: AtomicU64,
    #[metric(help = "Number of bytes currently leased and not evictable")]
    leased_bytes: AtomicU64,

    #[metric(help = "Number of bytes evicted from the store")]
    evicted_bytes: Counter,
    #[metric(help = "Number of items evicted from the store")]
    evicted_items: CounterWithTime,
    #[metric(help = "Number of bytes replaced in the store")]
    replaced_bytes: Counter,
    #[metric(help = "Number of items replaced in the store")]
    replaced_items: CounterWithTime,
    #[metric(help = "Number of bytes inserted into the store since it was created")]
    lifetime_inserted_bytes: Counter,
    #[metric(
        help = "Bytes of evicted entries whose cleanup has not finished; they count toward max_bytes"
    )]
    cleanup_bytes: AtomicU64,
    #[metric(help = "Number of evicted entries whose cleanup has not finished")]
    cleanup_items: AtomicU64,
    #[metric(
        help = "Number of writes that waited the whole bound for cleanup and went on over max_bytes"
    )]
    room_wait_timeouts: Counter,

    /// Entries resident in every shard.
    entries: AtomicU64,
    /// Set when evicted entries' `unref` runs on the evictor.
    deferred: AtomicBool,
    /// Size and entry-count changes waiting to be reported as `cache.size` and
    /// `cache.entries`. Recording to `OpenTelemetry` costs far more than the
    /// plain atomic counters beside it, so the mutation paths only do integer
    /// arithmetic here and the totals are flushed once the lock is released.
    /// A flush that is missed only delays the next update, it never loses a
    /// change.
    pending_size_delta: AtomicI64,
    pending_entries_delta: AtomicI64,
}

impl Totals {
    fn bytes(&self) -> u64 {
        self.sum_store_size.load(Ordering::SeqCst)
    }

    fn entries(&self) -> usize {
        usize::try_from(self.entries.load(Ordering::Relaxed)).unwrap_or(usize::MAX)
    }
}

/// Why an entry leaves the map.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Removal {
    /// An insert of the same key replaced it.
    Replaced,
    /// A caller removed it by key; the caller runs its `unref`.
    Removed,
    /// Evicted by size, count or age; with an evictor, its `unref` runs there
    /// and its bytes count until it has.
    Evicted,
}

#[derive(Debug)]
struct State<
    K: Ord + Hash + Eq + Clone + Debug + Send + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug,
    T: LenEntry + Debug + Send,
    C: RemoveItemCallback<Q>,
> {
    lru: LruCache<K, EvictionItem<T>>,
    btree: Option<BTreeSet<K>>,
    /// A mirror of `lru` that contains only currently unleased keys.
    /// Keeping this index in LRU order lets eviction visit candidates without
    /// scanning entries that an active operation has pinned.
    evictable_lru: LruCache<K, ()>,
    /// Reference counts for keys that must not be evicted while an active
    /// operation is using them. A key can be leased before it is inserted,
    /// which closes the admission-to-insert race for cache populations.
    leases: HashMap<K, u32>,
    totals: Arc<Totals>,
    _key_type: PhantomData<Q>,
    remove_callbacks: Vec<C>,
}

type RemoveFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Debug)]
struct Shard<
    K: Ord + Hash + Eq + Clone + Debug + Send + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug,
    T: LenEntry + Debug + Send,
    C: RemoveItemCallback<Q>,
> {
    state: Mutex<State<K, Q, T, C>>,
    /// In a map of several shards, when the shard's least recently used
    /// evictable entry was last used (`i32::MAX` with none), so eviction can
    /// pick the older of two shards without locking both.
    oldest: Option<AtomicI32>,
}

impl<
    K: Ord + Hash + Eq + Clone + Debug + Send + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug,
    T: LenEntry + Debug + Send,
    C: RemoveItemCallback<Q>,
> Shard<K, Q, T, C>
{
    fn lock(&self) -> ShardGuard<'_, K, Q, T, C> {
        ShardGuard {
            state: self.state.lock(),
            oldest: self.oldest.as_ref(),
        }
    }

    fn oldest(&self) -> i32 {
        self.oldest
            .as_ref()
            .map_or(i32::MAX, |oldest| oldest.load(Ordering::Relaxed))
    }
}

/// A shard's lock; updates the shard's `oldest` as it is released.
struct ShardGuard<
    'a,
    K: Ord + Hash + Eq + Clone + Debug + Send + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug,
    T: LenEntry + Debug + Send,
    C: RemoveItemCallback<Q>,
> {
    state: parking_lot::MutexGuard<'a, State<K, Q, T, C>>,
    oldest: Option<&'a AtomicI32>,
}

impl<
    K: Ord + Hash + Eq + Clone + Debug + Send + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug,
    T: LenEntry + Debug + Send,
    C: RemoveItemCallback<Q>,
> Deref for ShardGuard<'_, K, Q, T, C>
{
    type Target = State<K, Q, T, C>;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl<
    K: Ord + Hash + Eq + Clone + Debug + Send + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug,
    T: LenEntry + Debug + Send,
    C: RemoveItemCallback<Q>,
> DerefMut for ShardGuard<'_, K, Q, T, C>
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl<
    K: Ord + Hash + Eq + Clone + Debug + Send + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug,
    T: LenEntry + Debug + Send,
    C: RemoveItemCallback<Q>,
> Drop for ShardGuard<'_, K, Q, T, C>
{
    fn drop(&mut self) {
        if let Some(oldest) = self.oldest {
            let state = &*self.state;
            let last_used = state
                .evictable_lru
                .peek_lru()
                .and_then(|(key, ())| state.lru.peek(key.borrow()))
                .map_or(i32::MAX, |item| item.seconds_since_anchor);
            oldest.store(last_used, Ordering::Relaxed);
        }
    }
}

impl<
    K: Ord + Hash + Eq + Clone + Debug + Send + Sync + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug + Sync,
    T: LenEntry + Debug + Sync + Send,
    C: RemoveItemCallback<Q>,
> State<K, Q, T, C>
{
    fn new(totals: Arc<Totals>) -> Self {
        Self {
            // We use unbounded because if we use the bounded version we can't call the delete
            // function on the LenEntry properly.
            lru: LruCache::unbounded(),
            btree: None,
            evictable_lru: LruCache::unbounded(),
            leases: HashMap::new(),
            totals,
            _key_type: PhantomData,
            remove_callbacks: Vec::new(),
        }
    }

    fn is_leased(&self, key: &Q) -> bool {
        self.leases.contains_key(key)
    }

    /// Keep candidate recency aligned with a normal read from `lru`.
    /// Returns whether the key is leased so callers do not repeat the lookup.
    fn touch_evictable(&mut self, key: &Q) -> bool {
        if self.is_leased(key) {
            return true;
        }
        self.evictable_lru.get(key);
        false
    }

    /// Add a newly written key to the candidate index unless it is reserved
    /// by a lease that was acquired before insertion.
    fn insert_evictable(&mut self, key: K) {
        if !self.is_leased(key.borrow()) {
            self.evictable_lru.put(key, ());
        }
    }

    fn lease(&mut self, key: K) {
        if let Some(lease_count) = self.leases.get_mut(key.borrow()) {
            *lease_count = lease_count.checked_add(1).expect("lease count overflow");
            return;
        }

        self.evictable_lru.pop(key.borrow());
        if let Some(entry) = self.lru.peek(key.borrow()) {
            self.totals
                .leased_bytes
                .fetch_add(entry.data.len(), Ordering::Relaxed);
        }
        self.totals.leased_items.fetch_add(1, Ordering::Relaxed);
        self.leases.insert(key, 1);
    }

    /// Release one reference and return the owned key when the lease ends.
    fn release_lease(&mut self, key: &Q) -> Option<K> {
        let lease_count = self.leases.get_mut(key)?;
        if *lease_count > 1 {
            *lease_count -= 1;
            return None;
        }

        let leased_key = self
            .leases
            .remove_entry(key)
            .expect("Lease must exist when its final reference is released")
            .0;
        self.totals.leased_items.fetch_sub(1, Ordering::Relaxed);
        if let Some(entry) = self.lru.peek(leased_key.borrow()) {
            self.totals
                .leased_bytes
                .fetch_sub(entry.data.len(), Ordering::Relaxed);
        }
        Some(leased_key)
    }

    /// Re-enter a resident key as the newest eviction candidate. Its age is
    /// intentionally preserved, so a long lease does not extend the TTL.
    fn reinsert_evictable(&mut self, key: K) {
        if self.lru.peek(key.borrow()).is_some() {
            self.evictable_lru.put(key, ());
        }
    }

    fn peek_evictable(&self) -> Option<&EvictionItem<T>> {
        let (key, ()) = self.evictable_lru.peek_lru()?;
        Some(
            self.lru
                .peek(key.borrow())
                .expect("Evictable LRU key must be resident in the main LRU"),
        )
    }

    fn pop_evictable(&mut self) -> Option<(K, EvictionItem<T>)> {
        let (candidate_key, ()) = self.evictable_lru.pop_lru()?;
        let (key, entry) = self
            .lru
            .pop_entry(candidate_key.borrow())
            .expect("Evictable LRU key must be resident in the main LRU");
        Some((key, entry))
    }

    /// Removes an item from the cache and returns the data for deferred cleanup.
    /// The caller is responsible for calling `unref()` on the returned data outside of the lock.
    #[must_use]
    fn remove(
        &mut self,
        key: &Q,
        eviction_item: &EvictionItem<T>,
        removal: Removal,
    ) -> (T, Vec<RemoveFuture>)
    where
        T: Clone,
    {
        let len = eviction_item.data.len();
        let totals = &self.totals;
        if removal == Removal::Evicted && totals.deferred.load(Ordering::Relaxed) {
            // Counted as being cleaned up before it leaves the store's bytes,
            // so a reader of both never sees the bytes gone early.
            totals.cleanup_bytes.fetch_add(len, Ordering::SeqCst);
            totals.cleanup_items.fetch_add(1, Ordering::SeqCst);
        }
        if let Some(btree) = &mut self.btree {
            btree.remove(key);
        }
        // Keep every auxiliary resident index in sync with the main LRU.
        self.evictable_lru.pop(key);
        if self.is_leased(key) {
            totals.leased_bytes.fetch_sub(len, Ordering::Relaxed);
        }
        totals.sum_store_size.fetch_sub(len, Ordering::SeqCst);
        totals
            .pending_size_delta
            .fetch_sub(saturating_i64(len), Ordering::Relaxed);
        if removal == Removal::Replaced {
            totals.replaced_items.inc();
            totals.replaced_bytes.add(len);
        } else {
            totals.entries.fetch_sub(1, Ordering::Relaxed);
            totals.pending_entries_delta.fetch_sub(1, Ordering::Relaxed);
            totals.evicted_items.inc();
            totals.evicted_bytes.add(len);
        }

        let callbacks = self
            .remove_callbacks
            .iter()
            .map(|callback| callback.callback(key))
            .collect();

        // Return the data for deferred unref outside of lock
        (eviction_item.data.clone(), callbacks)
    }

    /// Inserts a new item into the cache. If the key already exists, the old item is returned
    /// for deferred cleanup.
    #[must_use]
    fn put(&mut self, key: &K, eviction_item: EvictionItem<T>) -> Option<(T, Vec<RemoveFuture>)>
    where
        K: Clone,
        T: Clone,
    {
        let is_leased = self.is_leased(key.borrow());
        let new_item_size = eviction_item.data.len();
        let replaced_item = self
            .lru
            .put(key.clone(), eviction_item)
            .map(|old_item| self.remove(key.borrow(), &old_item, Removal::Replaced));

        let totals = &self.totals;
        if is_leased {
            totals
                .leased_bytes
                .fetch_add(new_item_size, Ordering::Relaxed);
        }
        totals
            .sum_store_size
            .fetch_add(new_item_size, Ordering::SeqCst);
        totals.lifetime_inserted_bytes.add(new_item_size);
        totals
            .pending_size_delta
            .fetch_add(saturating_i64(new_item_size), Ordering::Relaxed);
        if replaced_item.is_none() {
            totals.entries.fetch_add(1, Ordering::Relaxed);
            totals.pending_entries_delta.fetch_add(1, Ordering::Relaxed);
        }
        // `remove()` drops the old key from both indexes. Reinsert it after
        // replacement so an unleased write is MRU in both LRU indexes.
        self.insert_evictable(key.clone());
        if let Some(btree) = &mut self.btree {
            btree.insert(key.clone());
        }

        replaced_item
    }
}

/// What the evictor works through, in the order it was handed it.
#[derive(Debug)]
struct Cleanup<T> {
    /// Evicted entries waiting for the evictor to run their `unref`.
    deferred: VecDeque<T>,
    running: bool,
    /// Set when an eviction left the evictor to go on to the low watermark.
    sweep_requested: bool,
    /// Bytes queued for the evictor, and bytes it has cleaned up, since the
    /// map was built.
    started_bytes: u64,
    finished_bytes: u64,
}

/// The evictor's accounting for the batch it is cleaning up.
struct EvictorRun<'a, T> {
    totals: &'a Totals,
    cleanup: &'a Mutex<Cleanup<T>>,
    progress: &'a Notify,
    bytes: u64,
    items: u64,
    /// Cleared when the evictor decides to exit, in the same lock hold.
    running: bool,
}

impl<T> EvictorRun<'_, T> {
    fn finish_batch(&mut self) {
        self.totals
            .cleanup_bytes
            .fetch_sub(self.bytes, Ordering::SeqCst);
        self.totals
            .cleanup_items
            .fetch_sub(self.items, Ordering::SeqCst);
        self.cleanup.lock().finished_bytes += self.bytes;
        self.bytes = 0;
        self.items = 0;
        self.progress.notify_waiters();
    }
}

impl<T> Drop for EvictorRun<'_, T> {
    fn drop(&mut self) {
        // Still running here means an `unref` or callback panicked: stop
        // counting the batch and mark the evictor idle, so the next hand-off
        // starts another.
        if self.running {
            self.finish_batch();
            self.cleanup.lock().running = false;
        }
        self.progress.notify_waiters();
    }
}

/// Starts a map's evictor; set by `EvictingMap::defer_unref`.
struct EvictorStart(Box<dyn Fn() + Send + Sync>);

impl Debug for EvictorStart {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("EvictorStart")
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NoopRemove;

impl<Q> RemoveItemCallback<Q> for NoopRemove {
    fn callback(&self, _store_key: &Q) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async {})
    }
}

/// An LRU map with a byte, count and age budget. A map of many entries is
/// split into shards chosen by the key's hash, each its own LRU behind its
/// own lock, under one budget: eviction takes the least recently used entry
/// of the older of two shards.
#[derive(Debug, MetricsComponent)]
pub struct EvictingMap<
    K: Ord + Hash + Eq + Clone + Debug + Send + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug,
    T: LenEntry + Debug + Send,
    I: InstantWrapper,
    C: RemoveItemCallback<Q> = NoopRemove,
> {
    shards: Box<[Shard<K, Q, T, C>]>,
    #[metric]
    state: Arc<Totals>,
    cleanup: Mutex<Cleanup<T>>,
    /// The shard the next eviction looks at first.
    eviction_cursor: AtomicUsize,
    anchor_time: I,
    #[metric(help = "Maximum size of the store in bytes")]
    max_bytes: AtomicU64,
    /// `max_bytes` as configured, which `set_max_bytes` may lower.
    configured_max_bytes: u64,
    #[metric(help = "Number of bytes to evict when the store is full")]
    evict_bytes: u64,
    #[metric(help = "Maximum number of seconds to keep an item in the store")]
    max_seconds: i32,
    #[metric(help = "Maximum number of items to keep in the store")]
    max_count: u64,
    /// Attributes to report `cache.size` and `cache.entries` under. Unset until
    /// a `cache_metrics` wrapper enables it, which is what keeps those two
    /// instruments off by default.
    cache_size_attrs: OnceLock<Vec<KeyValue>>,
    /// Set when evicted entries' `unref` runs on the evictor.
    evictor: OnceLock<EvictorStart>,
    /// Notified when the evictor finishes a batch or goes idle.
    cleanup_progress: Notify,
}

// debugging helper used mostly to get a snapshot of what eviction threshold might be causing issues
#[derive(Debug, Copy, Clone)]
pub struct EvictionSnapshot {
    max_bytes: u64,
    current_bytes: u64,
    cleanup_bytes: u64,
    max_items: u64,
    current_items: usize,
    max_seconds: i32,
}

impl EvictionSnapshot {
    /// The byte budget; 0 for none.
    pub const fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Bytes the map holds, with evicted entries whose cleanup has not
    /// finished.
    pub const fn current_bytes(&self) -> u64 {
        self.current_bytes
    }

    /// Bytes of evicted entries whose cleanup has not finished.
    pub const fn cleanup_bytes(&self) -> u64 {
        self.cleanup_bytes
    }
}

impl Display for EvictionSnapshot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.max_bytes != 0 {
            write!(
                f,
                "Bytes: {} of {} ({:.3}%); ",
                self.current_bytes,
                self.max_bytes,
                (self.current_bytes as f64 * 100.0) / (self.max_bytes as f64)
            )?;
        } else {
            write!(f, "Bytes: {} of unlimited; ", self.current_bytes)?;
        }
        if self.cleanup_bytes != 0 {
            write!(f, "{} of them awaiting cleanup; ", self.cleanup_bytes)?;
        }
        if self.max_items != 0 {
            write!(
                f,
                "Items: {} of {} ({:.3}%); ",
                self.current_items,
                self.max_items,
                (self.current_items as f64 * 100.0) / (self.max_items as f64)
            )?;
        } else {
            write!(f, "Items: {} of unlimited; ", self.current_items)?;
        }
        if self.max_seconds > 0 {
            write!(f, "Timeout: {}s", self.max_seconds)?;
        } else {
            write!(f, "Timeout: unlimited")?;
        }
        Ok(())
    }
}

impl<K, Q, T, I, C> EvictingMap<K, Q, T, I, C>
where
    K: Ord + Hash + Eq + Clone + Debug + Send + Sync + Borrow<Q>,
    Q: Ord + Hash + Eq + Debug + Sync,
    T: LenEntry + Debug + Clone + Send + Sync,
    I: InstantWrapper,
    C: RemoveItemCallback<Q>,
{
    pub fn new(config: &EvictionPolicy, anchor_time: I) -> Self {
        let shards = if config.max_count >= SHARDS as u64 * SHARD_MIN_ENTRIES {
            SHARDS
        } else {
            1
        };
        Self::with_shards(config, anchor_time, shards)
    }

    /// As `new`, with the number of shards given: for measuring the map.
    #[doc(hidden)]
    pub fn with_shards(config: &EvictionPolicy, anchor_time: I, shards: usize) -> Self {
        if config.max_bytes != 0 && config.evict_bytes >= config.max_bytes {
            warn!(
                max_bytes = config.max_bytes,
                evict_bytes = config.evict_bytes,
                "eviction_policy.evict_bytes is not below max_bytes; the store is held just below max_bytes, as with evict_bytes 0"
            );
        }
        let totals = Arc::new(Totals::default());
        let shards = shards.max(1);
        Self {
            shards: (0..shards)
                .map(|_| Shard {
                    state: Mutex::new(State::new(totals.clone())),
                    oldest: (shards > 1).then(|| AtomicI32::new(i32::MAX)),
                })
                .collect(),
            state: totals,
            cleanup: Mutex::new(Cleanup {
                deferred: VecDeque::new(),
                running: false,
                sweep_requested: false,
                started_bytes: 0,
                finished_bytes: 0,
            }),
            eviction_cursor: AtomicUsize::new(0),
            anchor_time,
            max_bytes: AtomicU64::new(config.max_bytes as u64),
            configured_max_bytes: config.max_bytes as u64,
            evict_bytes: config.evict_bytes as u64,
            max_seconds: config.max_seconds.try_into().unwrap_or(i32::MAX),
            max_count: config.max_count,
            cache_size_attrs: OnceLock::new(),
            evictor: OnceLock::new(),
            cleanup_progress: Notify::new(),
        }
    }

    fn shard_index(&self, key: &Q) -> usize {
        if self.shards.len() == 1 {
            return 0;
        }
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let shards = u64::try_from(self.shards.len()).unwrap_or(1);
        usize::try_from(hasher.finish() % shards).unwrap_or(0)
    }

    fn shard(&self, key: &Q) -> &Shard<K, Q, T, C> {
        &self.shards[self.shard_index(key)]
    }

    /// Runs evicted entries' `unref` on a task of the map's own, at most
    /// `EVICTOR_CONCURRENCY` at a time, instead of on the call that evicted
    /// them: for entries whose `unref` does I/O. An entry leaves the map when
    /// it is evicted, but its bytes count toward `max_bytes` until its
    /// `unref` has finished. Remove callbacks still run on the caller.
    pub fn defer_unref(self: &Arc<Self>)
    where
        K: 'static,
        Q: Send + 'static,
        C: 'static,
    {
        let map: Weak<Self> = Arc::downgrade(self);
        if self
            .evictor
            .set(EvictorStart(Box::new(move || {
                if let Some(map) = map.upgrade() {
                    drop(background_spawn!("evicting_map_evictor", map.run_evictor()));
                }
            })))
            .is_ok()
        {
            self.state.deferred.store(true, Ordering::Relaxed);
        }
    }

    async fn run_evictor(self: Arc<Self>) {
        let mut run = EvictorRun {
            totals: &self.state,
            cleanup: &self.cleanup,
            progress: &self.cleanup_progress,
            bytes: 0,
            items: 0,
            running: true,
        };
        loop {
            let batch: Vec<T> = {
                let mut cleanup = self.cleanup.lock();
                let take = cleanup.deferred.len().min(SWEEP_BATCH);
                if take == 0 && !cleanup.sweep_requested {
                    cleanup.running = false;
                    run.running = false;
                    return;
                }
                cleanup.deferred.drain(..take).collect()
            };
            if batch.is_empty() {
                self.sweep_batch().await;
                continue;
            }
            run.bytes = batch.iter().map(LenEntry::len).sum();
            run.items = batch.len() as u64;
            futures::stream::iter(&batch)
                .for_each_concurrent(EVICTOR_CONCURRENCY, LenEntry::unref)
                .await;
            drop(batch);
            run.finish_batch();
        }
    }

    /// Pops up to `SWEEP_BATCH` entries toward the low watermark and queues
    /// them behind what is already queued.
    async fn sweep_batch(&self) {
        // Cleared before the pop, so an insert that asks for a sweep while
        // this one pops keeps its request.
        self.cleanup.lock().sweep_requested = false;
        let low_watermark = self.low_watermark();
        let (victims, removal_futures) = self.pop_victims(SWEEP_BATCH, |map, _, head| {
            map.should_evict(map.state.entries(), head, map.state.bytes(), low_watermark)
        });
        if victims.len() == SWEEP_BATCH {
            self.cleanup.lock().sweep_requested = true;
        }
        self.finish_eviction(victims, removal_futures).await;
    }

    /// Takes the least recently used unleased entry of the older of two
    /// shards, the first in turn from where the last eviction stopped, while
    /// `want` holds for it, at most `limit` entries; a lap of the shards that
    /// finds none it wants ends it. One shard lock per entry.
    fn pop_victims(
        &self,
        limit: usize,
        mut want: impl FnMut(&Self, usize, &EvictionItem<T>) -> bool,
    ) -> (Vec<T>, Vec<RemoveFuture>) {
        let mut victims = Vec::new();
        let mut removal_futures = Vec::new();
        let mut passed = 0;
        while victims.len() < limit && passed < self.shards.len() {
            let index = self.older_of_two(self.eviction_cursor.fetch_add(1, Ordering::Relaxed));
            let mut state = self.shards[index].lock();
            let wanted = state
                .peek_evictable()
                .is_some_and(|head| want(self, victims.len(), head));
            if !wanted {
                passed += 1;
                continue;
            }
            passed = 0;
            let (key, eviction_item) = state
                .pop_evictable()
                .expect("Evictable LRU key disappeared while state was locked");
            debug!(?key, "Evicting");
            let (data, futures) = state.remove(key.borrow(), &eviction_item, Removal::Evicted);
            victims.push(data);
            removal_futures.extend(futures);
        }
        (victims, removal_futures)
    }

    /// The shard `step` lands on, or the one paired with it, which changes
    /// every lap, if that one's least recently used entry is older.
    fn older_of_two(&self, step: usize) -> usize {
        let shards = self.shards.len();
        let first = step % shards;
        if shards == 1 {
            return first;
        }
        let second = (first + 1 + (step / shards) % (shards - 1)) % shards;
        if self.shards[second].oldest() < self.shards[first].oldest() {
            second
        } else {
            first
        }
    }

    /// Evicts what the budget asks for after a change. Without an evictor,
    /// down to the low watermark once `max_bytes` or `max_count` is crossed.
    /// With one, only what `max_bytes`, `max_count` and a batch of expired
    /// entries need, and the evictor sweeps on.
    #[must_use]
    fn evict_items(&self) -> (Vec<T>, Vec<RemoveFuture>) {
        let deferred = self.evictor.get().is_some();
        let over_budget = |map: &Self| {
            (map.max_bytes() != 0 && map.state.bytes() >= map.max_bytes())
                || (map.max_count != 0
                    && u64::try_from(map.state.entries()).unwrap_or(u64::MAX) > map.max_count)
        };
        let triggered = over_budget(self);
        let target = if triggered && !deferred {
            self.low_watermark()
        } else {
            self.max_bytes()
        };
        let (victims, removal_futures) = self.pop_victims(usize::MAX, |map, popped, head| {
            map.should_evict(map.state.entries(), head, map.state.bytes(), target)
                && (!deferred || popped < SWEEP_BATCH || over_budget(map))
        });
        if victims.is_empty() && triggered {
            debug!(
                resident_items = self.state.entries(),
                leased_items = self.state.leased_items.load(Ordering::Relaxed),
                leased_bytes = self.state.leased_bytes.load(Ordering::Relaxed),
                resident_bytes = self.state.bytes(),
                "Eviction requested, but every resident entry is leased",
            );
        }
        if deferred
            && ((triggered && self.low_watermark() < self.max_bytes())
                || victims.len() >= SWEEP_BATCH)
        {
            self.cleanup.lock().sweep_requested = true;
        }
        (victims, removal_futures)
    }

    /// With an evictor, queues `victims` for it; returns what the caller
    /// must unref itself.
    fn hand_off(&self, victims: Vec<T>) -> Vec<T> {
        if victims.is_empty() || self.evictor.get().is_none() {
            return victims;
        }
        let start = {
            let mut cleanup = self.cleanup.lock();
            for victim in victims {
                cleanup.started_bytes += victim.len();
                cleanup.deferred.push_back(victim);
            }
            let start = !cleanup.running;
            cleanup.running = true;
            start
        };
        if start && let Some(EvictorStart(start_evictor)) = self.evictor.get() {
            start_evictor();
        }
        Vec::new()
    }

    /// After the lock: hands the victims to the evictor, then runs the remove
    /// callbacks, then the `unref` of victims no evictor takes. The hand-off
    /// comes before the first await, so a cancelled caller cannot leave
    /// victims counted as being cleaned up that nothing will clean up.
    async fn finish_eviction(&self, victims: Vec<T>, removal_futures: Vec<RemoveFuture>) {
        let victims = self.hand_off(victims);
        self.flush_cache_size_metrics();
        let mut callbacks: FuturesUnordered<_> = removal_futures.into_iter().collect();
        while callbacks.next().await.is_some() {}
        let mut unrefs: FuturesUnordered<_> = victims.iter().map(LenEntry::unref).collect();
        while unrefs.next().await.is_some() {}
    }

    /// Waits while evicted entries still being cleaned up hold the map at or
    /// over `max_bytes`, at most `timeout`; past it the caller goes on over
    /// the budget, with a warning, since failing a write would fail the work
    /// behind it. It never waits on leases: with nothing being cleaned up
    /// there is nothing to wait for.
    pub async fn wait_for_room(&self, timeout: Duration) {
        let max_bytes = self.max_bytes();
        if max_bytes == 0 {
            return;
        }
        let started = tokio::time::Instant::now();
        let deadline = started + timeout;
        let mut waited = false;
        loop {
            let mut notified = core::pin::pin!(self.cleanup_progress.notified());
            notified.as_mut().enable();
            let indexed_bytes = self.state.bytes();
            let cleanup_bytes = self.state.cleanup_bytes.load(Ordering::SeqCst);
            if cleanup_bytes == 0 || indexed_bytes + cleanup_bytes < max_bytes {
                if waited {
                    record_room_wait(started.elapsed().as_secs_f64(), false);
                }
                return;
            }
            waited = true;
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                self.state.room_wait_timeouts.inc();
                record_room_wait(started.elapsed().as_secs_f64(), true);
                warn!(
                    cleanup_bytes,
                    max_bytes,
                    ?timeout,
                    "Evicted files still being removed held this store at max_bytes for the whole wait; writing over the budget"
                );
                return;
            }
        }
    }

    /// Evicts least recently used entries until the map holds at most
    /// `target_bytes`, or nothing it may evict is left: exactly that far,
    /// without the `evict_bytes` watermark an insert takes, at most
    /// `SWEEP_BATCH` per round. Leased entries stay. Returns the bytes
    /// evicted once their cleanup has finished.
    pub async fn evict_to(&self, target_bytes: u64) -> u64 {
        let mut evicted_bytes = 0;
        loop {
            let (victims, removal_futures) =
                self.pop_victims(SWEEP_BATCH, |map, _, _| map.state.bytes() > target_bytes);
            evicted_bytes += victims.iter().map(LenEntry::len).sum::<u64>();
            let more = victims.len() == SWEEP_BATCH;
            self.finish_eviction(victims, removal_futures).await;
            if !more {
                break;
            }
        }
        let mark = self.cleanup.lock().started_bytes;
        self.wait_for_cleanup(|map| map.cleanup.lock().finished_bytes >= mark)
            .await;
        evicted_bytes
    }

    async fn wait_for_cleanup(&self, mut done: impl FnMut(&Self) -> bool) {
        loop {
            let mut notified = core::pin::pin!(self.cleanup_progress.notified());
            notified.as_mut().enable();
            if done(self) {
                return;
            }
            notified.await;
        }
    }

    /// Evicted entries whose cleanup is queued or under way.
    pub fn cleanups_in_flight(&self) -> u64 {
        self.state.cleanup_items.load(Ordering::SeqCst)
    }

    /// Waits until the evictor has cleaned up every entry handed to it.
    pub async fn settled(&self) {
        self.wait_for_cleanup(|map| {
            map.state.cleanup_items.load(Ordering::SeqCst) == 0 && !map.cleanup.lock().running
        })
        .await;
    }

    /// Reports this map's size and entry count as `cache.size` and
    /// `cache.entries` under `attrs`, starting from what it already holds.
    /// Only the first call takes effect, so a map is never counted twice.
    pub fn enable_cache_size_metrics(&self, attrs: Vec<KeyValue>) {
        if self.cache_size_attrs.set(attrs).is_err() {
            return;
        }
        // Nothing has been reported yet, so the first flush is the map's
        // current totals. Overwrite rather than add: the mutations that filled
        // the map accumulated deltas too, and counting those as well would
        // report everything already resident twice.
        self.state
            .pending_size_delta
            .store(saturating_i64(self.state.bytes()), Ordering::Relaxed);
        self.state.pending_entries_delta.store(
            i64::try_from(self.state.entries()).unwrap_or(i64::MAX),
            Ordering::Relaxed,
        );
        self.flush_cache_size_metrics();
    }

    /// Records the size and entry-count changes accumulated under the lock.
    ///
    /// Call after releasing the state lock: reporting to `OpenTelemetry` is
    /// much costlier than the counters updated inside it, and the state lock is
    /// contended across the whole store.
    fn flush_cache_size_metrics(&self) {
        let Some(attrs) = self.cache_size_attrs.get() else {
            return;
        };
        let size_delta = self.state.pending_size_delta.swap(0, Ordering::Relaxed);
        let entries_delta = self.state.pending_entries_delta.swap(0, Ordering::Relaxed);
        if size_delta == 0 && entries_delta == 0 {
            return;
        }
        record_cache_entries_delta(size_delta, entries_delta, attrs);
    }

    // Only used for tests
    pub fn enable_filtering(&self) {
        for shard in &self.shards {
            let mut state = shard.lock();
            if state.btree.is_none() {
                Self::rebuild_btree_index(&mut state);
            }
        }
    }

    fn rebuild_btree_index(state: &mut State<K, Q, T, C>) {
        state.btree = Some(state.lru.iter().map(|(k, _)| k).cloned().collect());
    }

    /// Run the `handler` function on each key-value pair that matches the `prefix_range`
    /// and return the number of items that were processed.
    /// The `handler` function should return `true` to continue processing the next item
    /// or `false` to stop processing.
    pub fn range<F>(&self, prefix_range: impl RangeBounds<Q> + Send, mut handler: F) -> u64
    where
        F: FnMut(&K, &T) -> bool + Send,
        K: Ord,
    {
        // Each shard's part, then in key order across shards.
        let mut matches = Vec::new();
        for shard in &self.shards {
            let mut state = shard.lock();
            if state.btree.is_none() {
                Self::rebuild_btree_index(&mut state);
            }
            let btree = state.btree.as_ref().unwrap();
            for key in btree.range((prefix_range.start_bound(), prefix_range.end_bound())) {
                let value = state.lru.peek(key.borrow()).unwrap().data.clone();
                matches.push((key.clone(), value));
            }
        }
        matches.sort_by(|(left, _), (right, _)| left.cmp(right));
        let mut continue_count = 0;
        for (key, value) in &matches {
            if !handler(key, value) {
                break;
            }
            continue_count += 1;
        }
        continue_count
    }

    /// Returns the number of key-value pairs that are currently in the the cache.
    /// Function is not for production code paths.
    pub fn len_for_test(&self) -> usize {
        self.state.entries()
    }

    fn should_evict(
        &self,
        lru_len: usize,
        peek_entry: &EvictionItem<T>,
        sum_store_size: u64,
        max_bytes: u64,
    ) -> bool {
        let is_over_size = max_bytes != 0 && sum_store_size >= max_bytes;

        let is_over_count =
            self.max_count != 0 && u64::try_from(lru_len).unwrap_or(u64::MAX) > self.max_count;

        is_over_size || self.is_expired(peek_entry) || is_over_count
    }

    /// Whether `entry` has outlived `max_seconds`: the only reason a read
    /// removes the entry it was asked for. The byte and count budgets are
    /// trimmed by the writes that cross them, from the least recently used
    /// end. A read that went by the count would take the key it was asked
    /// for, and between an insert and its eviction the count is over, so that
    /// is often the entry just inserted.
    fn is_expired(&self, entry: &EvictionItem<T>) -> bool {
        self.max_seconds != 0
            && entry.seconds_since_anchor < self.elapsed_seconds().saturating_sub(self.max_seconds)
    }

    /// Where a sweep that `max_bytes` started stops. A budget lowered below
    /// the configured one keeps the same proportion of `evict_bytes`. An
    /// `evict_bytes` at or above the budget would put it at 0, which
    /// `should_evict` reads as no limit at all, so it falls back to the
    /// budget.
    fn low_watermark(&self) -> u64 {
        let budget = self.max_bytes();
        let evict_bytes = if budget < self.configured_max_bytes {
            u64::try_from(
                u128::from(self.evict_bytes) * u128::from(budget)
                    / u128::from(self.configured_max_bytes),
            )
            .unwrap_or(u64::MAX)
        } else {
            self.evict_bytes
        };
        if evict_bytes < budget {
            budget - evict_bytes
        } else {
            budget
        }
    }

    fn elapsed_seconds(&self) -> i32 {
        i32::try_from(self.anchor_time.elapsed().as_secs()).unwrap_or(i32::MAX)
    }

    // Gets a debugging snapshot of the state of the map. It's inevitably out of date by the time it gets sent to the user
    // but does provide a momentary glimpse into possible issues e.g. if current_bytes is close to max_bytes
    pub fn get_snapshot(&self) -> EvictionSnapshot {
        let indexed_bytes = self.state.bytes();
        let cleanup_bytes = self.state.cleanup_bytes.load(Ordering::SeqCst);
        EvictionSnapshot {
            max_bytes: self.max_bytes(),
            current_bytes: indexed_bytes + cleanup_bytes,
            cleanup_bytes,
            max_items: self.max_count,
            current_items: self.state.entries(),
            max_seconds: self.max_seconds,
        }
    }

    /// The byte budget inserts evict against; 0 for none.
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Relaxed)
    }

    /// The byte budget as configured; 0 for none.
    pub const fn configured_max_bytes(&self) -> u64 {
        self.configured_max_bytes
    }

    /// Changes the byte budget the next insert evicts against. Nothing is
    /// evicted here; see `evict_to`.
    pub fn set_max_bytes(&self, max_bytes: u64) {
        self.max_bytes.store(max_bytes, Ordering::Relaxed);
    }

    /// What eviction could free now: everything not leased.
    pub fn evictable_bytes(&self) -> u64 {
        self.state
            .bytes()
            .saturating_sub(self.state.leased_bytes.load(Ordering::Relaxed))
    }

    /// Return the size of a `key`, if not found `None` is returned.
    pub async fn size_for_key(&self, key: &Q) -> Option<u64> {
        let mut results = [None];
        self.sizes_for_keys([key], &mut results[..], false).await;
        results[0]
    }

    /// Return the sizes of a collection of `keys`. Expects `results` collection
    /// to be provided for storing the resulting key sizes. Each index value in
    /// `keys` maps directly to the size value for the key in `results`.
    /// The size is the entry's `content_len()`, not its eviction `len()`.
    /// If no key is found in the internal map, `None` is filled in its place.
    /// If `peek` is set to `true`, the items are not promoted to the front of the
    /// LRU cache. Note: peek may still reap an expired entry, but won't promote.
    pub async fn sizes_for_keys<It, R>(&self, keys: It, results: &mut [Option<u64>], peek: bool)
    where
        It: IntoIterator<Item = R> + Send,
        // Note: It's not enough to have the inserts themselves be Send. The
        // returned iterator should be Send as well.
        <It as IntoIterator>::IntoIter: Send,
        // This may look strange, but what we are doing is saying:
        // * `K` must be able to borrow `Q`
        // * `R` (the input stream item type) must also be able to borrow `Q`
        // Note: That K and R do not need to be the same type, they just both need
        // to be able to borrow a `Q`.
        R: Borrow<Q> + Send,
    {
        let keys: Vec<R> = keys.into_iter().take(results.len()).collect();
        // One hold of each shard a batch touches.
        let mut by_shard = vec![Vec::new(); self.shards.len()];
        for (index, key) in keys.iter().enumerate() {
            by_shard[self.shard_index(key.borrow())].push(index);
        }
        let mut data_to_unref = Vec::new();
        let mut removal_futures = Vec::new();
        for (shard, indexes) in self.shards.iter().zip(&by_shard) {
            if indexes.is_empty() {
                continue;
            }
            let mut state = shard.lock();
            for &index in indexes {
                let key: &Q = keys[index].borrow();
                let result = &mut results[index];
                let is_leased = if peek {
                    state.is_leased(key)
                } else {
                    state.touch_evictable(key)
                };
                let maybe_entry = if peek {
                    state.lru.peek_mut(key)
                } else {
                    state.lru.get_mut(key)
                };
                match maybe_entry {
                    Some(entry) => {
                        // The item might be expired based on the current time. In
                        // such case, we remove the item while we are here.
                        if !is_leased && self.is_expired(entry) {
                            *result = None;
                            if let Some((key, eviction_item)) = state.lru.pop_entry(key) {
                                info!(?key, "Item expired, evicting");
                                let (data, futures) =
                                    state.remove(key.borrow(), &eviction_item, Removal::Evicted);
                                data_to_unref.push(data);
                                removal_futures.extend(futures);
                            }
                        } else {
                            if !peek {
                                entry.seconds_since_anchor = self.elapsed_seconds();
                            }
                            *result = Some(entry.data.content_len());
                        }
                    }
                    None => *result = None,
                }
            }
        }
        self.finish_eviction(data_to_unref, removal_futures).await;
    }

    /// Fires the registered remove callbacks for `key` without touching the map.
    /// A store uses this to invalidate downstream listeners (e.g. an
    /// `ExistenceCacheStore`) when a write is rejected outright and never
    /// inserted — mirroring the callbacks an insert-then-immediate-evict would
    /// otherwise have fired. It only *notifies*; it does not remove anything from
    /// the map (there is nothing to remove). A no-op when no callbacks are
    /// registered.
    pub async fn fire_remove_callbacks(&self, key: &Q) {
        let mut callbacks: FuturesUnordered<_> = {
            let state = self.shards[0].lock();
            state
                .remove_callbacks
                .iter()
                .map(|callback| callback.callback(key))
                .collect()
        };
        while callbacks.next().await.is_some() {}
    }

    /// Returns the value for `key` if present and not expired, refreshing
    /// its LRU/atime position. If the entry is present but TTL-expired, it is
    /// reaped and `None` is returned.
    ///
    /// A read never cascades into other entries — only the queried key is
    /// ever touched. Global eviction (size/count overflow trim) runs on
    /// inserts; it is not driven by reads, since `sum_store_size` cannot
    /// grow without an insert.
    pub async fn get(&self, key: &Q) -> Option<T> {
        // Lazily reap *only* the requested entry if it is itself expired;
        // leave the rest for inserts (which already run the global eviction
        // loop).
        let (data, expired_data, removal_futures) = {
            let mut state = self.shard(key).lock();
            let is_leased = state.touch_evictable(key);
            let entry = state.lru.get_mut(key)?;
            // Mirrors the per-key reap path in `sizes_for_keys`.
            if !is_leased && self.is_expired(entry) {
                let (popped_key, eviction_item) = state
                    .lru
                    .pop_entry(key)
                    .expect("entry was just observed via get_mut");
                info!(?popped_key, "Item expired, evicting");
                let (data, futures) =
                    state.remove(popped_key.borrow(), &eviction_item, Removal::Evicted);
                (None, vec![data], futures)
            } else {
                entry.seconds_since_anchor = self.elapsed_seconds();
                (Some(entry.data.clone()), Vec::new(), Vec::new())
            }
        };

        self.finish_eviction(expired_data, removal_futures).await;
        data
    }

    /// Returns the replaced item if any.
    pub async fn insert(&self, key: K, data: T) -> Option<T>
    where
        K: 'static,
    {
        self.insert_with_time(key, data, self.elapsed_seconds())
            .await
    }

    /// Same as `insert()`, but allows for a conditional to be applied to the
    /// entry before insertion in an atomic fashion.
    pub async fn insert_if<F>(&self, key: K, data: T, cond: F) -> (bool, Option<T>)
    where
        F: FnOnce(&T, &T) -> bool + Send,
    {
        self.insert_with_time_if(key, data, cond, self.elapsed_seconds())
            .await
    }

    /// Returns the replaced item if any.
    pub async fn insert_with_time(&self, key: K, data: T, seconds_since_anchor: i32) -> Option<T> {
        self.insert_with_time_if(key, data, |_, _| true, seconds_since_anchor)
            .await
            .1
    }

    /// Conditional insertion with an explicit timestamp. The predicate runs
    /// under the map lock; a rejected value is left for the caller to clean up.
    pub async fn insert_with_time_if<F>(
        &self,
        key: K,
        data: T,
        cond: F,
        seconds_since_anchor: i32,
    ) -> (bool, Option<T>)
    where
        F: FnOnce(&T, &T) -> bool + Send,
    {
        let (replaced, mut removal_futures) = {
            let mut state = self.shard(key.borrow()).lock();

            state.touch_evictable(key.borrow());
            if let Some(old_entry) = state.lru.get(key.borrow())
                && !cond(&old_entry.data, &data)
            {
                return (false, None);
            }

            Self::put(&mut state, key, data, seconds_since_anchor)
        };
        let (evicted, futures) = self.evict_items();
        removal_futures.extend(futures);
        self.finish_eviction(evicted, removal_futures).await;

        // Unref the replaced entry outside of lock
        if let Some(replaced) = &replaced {
            replaced.unref().await;
        }
        (true, replaced)
    }

    /// Puts `data` into a locked shard; returns the entry it replaced and
    /// that entry's remove callbacks.
    fn put(
        state: &mut State<K, Q, T, C>,
        key: K,
        data: T,
        seconds_since_anchor: i32,
    ) -> (Option<T>, Vec<RemoveFuture>) {
        let eviction_item = EvictionItem {
            seconds_since_anchor,
            data,
        };
        match state.put(&key, eviction_item) {
            Some((old_item, futures)) => {
                debug!(?key, "Evicting old item");
                (Some(old_item), futures)
            }
            None => (None, Vec::new()),
        }
    }

    /// Same as `insert()`, but optimized for multiple inserts.
    /// Returns the replaced items if any.
    pub async fn insert_many<It>(&self, inserts: It) -> Vec<T>
    where
        It: IntoIterator<Item = (K, T)> + Send,
        // Note: It's not enough to have the inserts themselves be Send. The
        // returned iterator should be Send as well.
        <It as IntoIterator>::IntoIter: Send,
        K: 'static,
    {
        let mut inserts = inserts.into_iter().peekable();
        // Shortcut for cases where there are no inserts, so we don't need to lock.
        if inserts.peek().is_none() {
            return Vec::new();
        }

        let seconds_since_anchor = self.elapsed_seconds();
        let mut replaced = Vec::new();
        let mut removal_futures = Vec::new();
        for (key, data) in inserts {
            let mut state = self.shard(key.borrow()).lock();
            let (old, futures) = Self::put(&mut state, key, data, seconds_since_anchor);
            replaced.extend(old);
            removal_futures.extend(futures);
        }
        let (evicted, futures) = self.evict_items();
        removal_futures.extend(futures);
        self.finish_eviction(evicted, removal_futures).await;

        // Unref the replaced entries outside of lock
        let mut futures: FuturesUnordered<_> = replaced.iter().map(LenEntry::unref).collect();
        while futures.next().await.is_some() {}
        drop(futures);
        replaced
    }

    /// Lease a key so automatic size, count, and expiry eviction cannot remove it.
    ///
    /// Leasing before the value is inserted is intentional: an action can
    /// reserve a digest before populating the fast tier, so insertion and
    /// eviction cannot race with the start of input materialization. Explicit
    /// `remove` and `remove_if` calls still remove leased entries; those paths
    /// are used for deliberate deletion and filesystem self-healing.
    pub fn lease_key(&self, key: K) {
        self.shard(key.borrow()).lock().lease(key);
    }

    /// Release one lease and trim any entries that were retained while the
    /// lease was active.
    pub async fn release_key(&self, key: &Q) {
        self.release_keys([key]).await;
    }

    /// Release a batch of leases and trim retained entries once.
    ///
    /// Action input leases commonly contain thousands of digests. Batching
    /// avoids rescanning the LRU and running deferred cleanup once per digest
    /// during action teardown.
    pub async fn release_keys<It, R>(&self, keys: It)
    where
        It: IntoIterator<Item = R> + Send,
        <It as IntoIterator>::IntoIter: Send,
        R: Borrow<Q> + Send,
    {
        let mut released_any = false;
        for key in keys {
            let mut state = self.shard(key.borrow()).lock();
            if let Some(leased_key) = state.release_lease(key.borrow()) {
                // A released key re-enters as MRU, giving an actively used
                // input a fair chance to remain cached after its action.
                state.reinsert_evictable(leased_key);
                released_any = true;
            }
        }
        if released_any {
            let (evicted, removal_futures) = self.evict_items();
            self.finish_eviction(evicted, removal_futures).await;
        }
    }

    pub async fn remove(&self, key: &Q) -> bool {
        self.remove_matching(key, |_| true, "Evicting (direct remove)")
            .await
    }

    /// Same as `remove()`, but allows for a conditional to be applied to the
    /// entry before removal in an atomic fashion.
    pub async fn remove_if<F>(&self, key: &Q, cond: F) -> bool
    where
        F: FnOnce(&T) -> bool + Send,
    {
        self.remove_matching(key, cond, "Evicting (conditional remove)")
            .await
    }

    async fn remove_matching<F>(&self, key: &Q, cond: F, message: &'static str) -> bool
    where
        F: FnOnce(&T) -> bool + Send,
    {
        // First perform eviction, then remove the item if it is still there.
        let (evicted, mut removal_futures) = self.evict_items();
        let removed_item = {
            let mut state = self.shard(key).lock();
            state.touch_evictable(key);
            match state.lru.peek(key) {
                Some(entry) if cond(&entry.data) => {
                    let entry = state
                        .lru
                        .pop(key)
                        .expect("entry was just observed via peek");
                    let (item, futures) = state.remove(key, &entry, Removal::Removed);
                    removal_futures.extend(futures);
                    Some(item)
                }
                _ => None,
            }
        };
        self.finish_eviction(evicted, removal_futures).await;

        // Unref removed item if any
        let Some(item) = removed_item else {
            return false;
        };
        debug!(?key, "{message}");
        item.unref().await;
        true
    }

    /// Adds `callback` to every shard.
    pub fn add_remove_callback(&self, callback: C)
    where
        C: Clone,
    {
        let (last, rest) = self
            .shards
            .split_last()
            .expect("A map has at least one shard");
        for shard in rest {
            shard.lock().remove_callbacks.push(callback.clone());
        }
        last.lock().remove_callbacks.push(callback);
    }
}

#[cfg(test)]
mod tests {
    use nativelink_config::stores::EvictionPolicy;
    use nativelink_macro::nativelink_test;
    use pretty_assertions::assert_eq;

    use super::{EvictingMap, EvictionItem, LenEntry};
    use crate::instant_wrapper::MockInstantWrapped;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct TestEntry(u64);

    impl LenEntry for TestEntry {
        fn len(&self) -> u64 {
            self.0
        }
        fn is_empty(&self) -> bool {
            self.0 == 0
        }
    }

    /// An insert puts its entry under its shard's lock and evicts for the
    /// budget after releasing it, so a read can land while the map is one
    /// over `max_count`. A read of the key being inserted must find it, and
    /// the insert's eviction must then take the least recently used entry.
    #[nativelink_test("crate")]
    async fn a_read_between_an_insert_and_its_eviction_keeps_the_new_entry() {
        let map = EvictingMap::<String, String, TestEntry, MockInstantWrapped>::new(
            &EvictionPolicy {
                max_count: 2,
                ..Default::default()
            },
            MockInstantWrapped::default(),
        );
        let [old, recent, new] = ["old", "recent", "new"].map(String::from);
        map.insert(old.clone(), TestEntry(1)).await;
        map.insert(recent.clone(), TestEntry(2)).await;

        // The insert of `new` up to the point where it releases the lock.
        {
            let mut state = map.shard(&new).lock();
            let replaced = state.put(
                &new,
                EvictionItem {
                    seconds_since_anchor: 0,
                    data: TestEntry(3),
                },
            );
            assert!(replaced.is_none());
        }
        assert_eq!(map.len_for_test(), 3);

        // Reads of the new key in that window, by `has()` and by `get()`.
        assert_eq!(map.size_for_key(&new).await, Some(3));
        assert_eq!(map.get(&new).await, Some(TestEntry(3)));
        assert_eq!(map.len_for_test(), 3);

        // The rest of the insert.
        let (victims, removal_futures) = map.evict_items();
        map.finish_eviction(victims, removal_futures).await;
        assert_eq!(map.len_for_test(), 2);
        assert_eq!(map.get(&old).await, None);
        assert_eq!(map.get(&recent).await, Some(TestEntry(2)));
        assert_eq!(map.get(&new).await, Some(TestEntry(3)));
    }

    /// A batch existence check (`has()` → `sizes_for_keys`) over resident
    /// keys, run while the map is pinned one entry over `max_count` by a
    /// leased entry, must not evict the keys it asks about: a read only reaps
    /// an entry past `max_seconds`. The overage is trimmed by the next write,
    /// here the lease's release, from the least recently used end.
    ///
    /// An earlier bug read the count once for the whole batch and reaped
    /// every queried key, so a plain `has()` batch reported every resident
    /// blob missing.
    ///
    /// White-box: the pinning entry is planted with a raw leased `State::put`
    /// (no eviction pass), modeling the window in which an action-input lease
    /// holds the map over its count limit while unleased blobs stay resident.
    #[nativelink_test("crate")]
    async fn size_check_batch_leaves_the_overage_to_the_writes() {
        let map = EvictingMap::<String, String, TestEntry, MockInstantWrapped>::new(
            &EvictionPolicy {
                max_bytes: 0,
                evict_bytes: 0,
                max_seconds: 0,
                max_count: 3,
            },
            MockInstantWrapped::default(),
        );

        map.insert("k1".to_string(), TestEntry(10)).await;
        map.insert("k2".to_string(), TestEntry(20)).await;
        map.insert("k3".to_string(), TestEntry(30)).await;

        // Pin the map one over `max_count` with a leased entry, bypassing the
        // insert-time eviction pass exactly as an already-held lease does.
        {
            let mut state = map.shards[0].lock();
            state.lease("pinned".to_string());
            let replaced = state.put(
                &"pinned".to_string(),
                EvictionItem {
                    seconds_since_anchor: 0,
                    data: TestEntry(1),
                },
            );
            assert!(replaced.is_none());
        }
        assert_eq!(map.len_for_test(), 4);

        let keys = ["k1".to_string(), "k2".to_string(), "k3".to_string()];
        let mut results = [None, None, None];
        map.sizes_for_keys(keys.iter(), &mut results[..], false)
            .await;

        assert_eq!(
            results,
            [Some(10), Some(20), Some(30)],
            "every queried key must survive a batch size check"
        );
        assert_eq!(
            map.len_for_test(),
            4,
            "a size query must not evict by count"
        );

        // Releasing the lease trims the overage: the least recently used key.
        map.release_key(&"pinned".to_string()).await;
        assert_eq!(map.len_for_test(), 3);
        assert_eq!(map.size_for_key(&"k1".to_string()).await, None);
        assert_eq!(map.size_for_key(&"k2".to_string()).await, Some(20));
        assert_eq!(map.size_for_key(&"k3".to_string()).await, Some(30));
        assert_eq!(map.size_for_key(&"pinned".to_string()).await, Some(1));
    }
}
