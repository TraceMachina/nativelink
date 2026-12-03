// Copyright 2024-2025 Trace Machina, Inc. All rights reserved.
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

use core::borrow::BorrowMut;
use core::cmp::{max, min};
use core::ops::Range;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use futures::{FutureExt, join, try_join};
use nativelink_config::stores::{FastSlowSpec, StoreDirection};
use nativelink_error::{Code, Error, ErrorContext, ResultExt, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_util::buf_channel::{
    DropCloserReadHalf, DropCloserWriteHalf, make_buf_channel_pair,
};
use nativelink_util::digest_hasher::digest_hasher_func_from_context;
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::metrics::{record_store_tier_io, record_store_tier_read};
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, StoreOptimizations, UploadSizeInfo,
    slow_update_store_with_file,
};
use nativelink_util::{background_spawn, fs};
use parking_lot::Mutex;
use tokio::sync::OnceCell;
use tracing::{debug, info, trace, warn};

use crate::filesystem_store::FilesystemStore;

// TODO(palfrey) This store needs to be evaluated for more efficient memory usage,
// there are many copies happening internally.

type Loader = Arc<OnceCell<()>>;

// TODO(palfrey) We should consider copying the data in the background to allow the
// client to hang up while the data is buffered. An alternative is to possibly make a
// "BufferedStore" that could be placed on the "slow" store that would hang up early
// if data is in the buffer.
#[derive(Debug, MetricsComponent)]
pub struct FastSlowStore {
    #[metric(group = "fast_store")]
    fast_store: Store,
    fast_direction: StoreDirection,
    #[metric(group = "slow_store")]
    slow_store: Store,
    slow_direction: StoreDirection,
    /// See [`FastSlowSpec::bypass_dedup_threshold_bytes`].
    bypass_dedup_threshold_bytes: u64,
    weak_self: Weak<Self>,
    #[metric]
    metrics: FastSlowStoreMetrics,
    // De-duplicate requests for the fast store, only the first streams, others
    // are blocked.  This may feel like it's causing a slow down of tasks, but
    // actually it's faster because we're not downloading the file multiple
    // times are doing loads of duplicate IO.
    populating_digests: Mutex<HashMap<StoreKey<'static>, Loader>>,
    // How many slow-store writes of each key are open, to count the ones
    // that start while another is open. Nothing waits on it.
    open_slow_writes: Mutex<HashMap<StoreKey<'static>, usize>>,
    /// See [`FastSlowSpec::leader_inactivity_timeout_s`]. `None` never
    /// times a fill out.
    leader_inactivity_timeout: Option<Duration>,
    /// Whether a cache fill is hashed against its key before the fast store
    /// commits it. See [`FastSlowStore::new_verifying_fills`].
    verify_fills: bool,
    /// When a cache tier's error was last logged, in ms since `start`.
    last_cache_warning_ms: AtomicU64,
    /// Until when the cache tier is skipped after an error, in ms since
    /// `start`; 0 when it is not.
    cache_skipped_until_ms: AtomicU64,
    /// Waits over [`CACHE_WAIT`] since the cache last answered a call, and
    /// when the first of them was, in ms since `start`.
    cache_slow_streak: AtomicU64,
    cache_slow_streak_since_ms: AtomicU64,
    start: tokio::time::Instant,
}

/// A cache tier's errors are logged at most once in this long.
const CACHE_WARNING_INTERVAL: Duration = Duration::from_secs(10);

/// After a cache tier fails, it is skipped for this long: a hung or
/// refusing cache would otherwise slow every read and write behind it, and
/// a full `noeviction` server would take a write it refuses every time.
const CACHE_COOL_OFF: Duration = Duration::from_secs(10);

/// How long a read or write waits on a cache tier at a time: its `has`, each
/// chunk of its read, each chunk sent to it, and its commit once the slow
/// tier is done. A cache that hangs rather than fails would otherwise hold
/// everything behind it for its own timeouts and retries.
const CACHE_WAIT: Duration = Duration::from_secs(2);

/// A busy cache (a Redis whose client permits are all held by transfers
/// paced by slow clients) still answers some calls; a hung one (behind a
/// silent partition) answers none. This many waits over [`CACHE_WAIT`] with no
/// call answered between them, within [`CACHE_SLOW_WINDOW`], start the
/// cool-off. Five is past what one stalled transfer or a short burst of busy
/// calls causes, and a hung cache reaches it within one wait under load, or
/// within five waits (10 s) for a single caller, which the window allows.
const CACHE_SLOW_STREAK: u64 = 5;

/// How long a streak of slow waits may take to count, the same as the
/// cool-off it starts: older waits are history, not a hung cache.
const CACHE_SLOW_WINDOW: Duration = CACHE_COOL_OFF;

/// What a wait over [`CACHE_WAIT`] fails with.
const CACHE_SLOW: &str = "The cache tier did not answer in time";

/// `call` to a cache tier, failed when it takes longer than [`CACHE_WAIT`].
async fn bounded<T>(cache: bool, call: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    if !cache {
        return call.await;
    }
    tokio::time::timeout(CACHE_WAIT, call)
        .await
        .unwrap_or_else(|_| Err(cache_slow()))
}

fn cache_slow() -> Error {
    make_err!(Code::DeadlineExceeded, "{CACHE_SLOW}")
}

/// Whether `err` is a cache tier taking longer than [`CACHE_WAIT`], not
/// failing.
fn cache_was_slow(err: &Error) -> bool {
    err.messages.iter().any(|message| message == CACHE_SLOW)
}

/// Runs `rest` and the fast tier's side of a fill or write together. Over a
/// cache tier, once `rest` is done the cache gets [`CACHE_WAIT`] more, so a
/// hung cache cannot hold up what the slow tier has finished.
async fn join_fast<R, F>(
    cache: bool,
    rest: impl Future<Output = R>,
    fast: impl Future<Output = Result<F, Error>>,
) -> (R, Result<F, Error>) {
    if !cache {
        return join!(rest, fast);
    }
    // Boxed, as is the cache read: stores nest deeply, and the ones without
    // a cache tier should not carry this on the stack.
    Box::pin(join_cache(rest, fast)).await
}

async fn join_cache<R, F>(
    rest: impl Future<Output = R>,
    fast: impl Future<Output = Result<F, Error>>,
) -> (R, Result<F, Error>) {
    tokio::pin!(rest, fast);
    let mut fast_res = None;
    let rest_res = loop {
        tokio::select! {
            res = &mut fast, if fast_res.is_none() => fast_res = Some(res),
            res = &mut rest => break res,
        }
    };
    let fast_res = match fast_res {
        Some(res) => res,
        None => bounded(true, fast).await,
    };
    (rest_res, fast_res)
}

/// A slow-store write counted in `open_slow_writes`; dropping it, finished
/// or cancelled, takes it out again.
struct OpenSlowWrite<'a> {
    store: &'a FastSlowStore,
    key: StoreKey<'static>,
}

impl Drop for OpenSlowWrite<'_> {
    fn drop(&mut self) {
        let mut open = self.store.open_slow_writes.lock();
        let closed_last = open.get_mut(&self.key).is_some_and(|count| {
            *count -= 1;
            *count == 0
        });
        if closed_last {
            open.remove(&self.key);
        }
    }
}

/// Activity signal shared between a fill's transfer loop and the inactivity
/// watchdog in `populate_and_maybe_stream`. Allocated only when
/// `leader_inactivity_timeout` is set, so the default path pays nothing.
#[derive(Debug, Default)]
struct FillActivity {
    /// Bumped whenever the fill observably moves: a chunk pulled off the
    /// slow stream, or a chunk delivered to the fast tier and the reader.
    ticks: AtomicU64,
    /// Set once the slow stream has delivered EOF and every in-range byte
    /// has been handed on. What remains after that (the fast tier's commit,
    /// the reader's EOF) is local work, so the watchdog stands down instead
    /// of killing a completed transfer during a slow commit. It also covers
    /// a zero-byte blob, whose fill never ticks at all.
    transfer_complete: AtomicBool,
}

// This guard ensures that the populating_digests is cleared even if the future
// is dropped, it is cancel safe.
struct LoaderGuard<'a> {
    weak_store: Weak<FastSlowStore>,
    key: StoreKey<'a>,
    loader: Option<Loader>,
    is_leader: bool,
}

impl LoaderGuard<'_> {
    async fn get_or_try_init<E, F, Fut>(&self, f: F) -> Result<(), E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(), E>>,
    {
        if let Some(loader) = &self.loader {
            loader.get_or_try_init(f).await.map(|&()| ())
        } else {
            // This is impossible, but we do it anyway.
            f().await
        }
    }
}

/// Removes `key`'s entry from `map` only when it still holds `own` (by Arc
/// identity) and `should_remove` agrees, all under one lock, so that no drop
/// ever removes a successor's live entry: a later loader of the same key
/// replaces the map slot, and the earlier guard's drop must leave that
/// replacement alone.
///
/// `own` is consumed and dropped INSIDE the locked section, before
/// `should_remove` runs, so a predicate reading `Arc::strong_count` sees a
/// count serialized with every other guard's drop: two guards dropping
/// concurrently cannot both observe each other's still-undropped clone and
/// both leave the entry behind.
fn remove_map_entry_if_own<K: Eq + core::hash::Hash, V>(
    map: &Mutex<HashMap<K, Arc<V>>>,
    key: K,
    own: Arc<V>,
    should_remove: impl FnOnce(&Arc<V>) -> bool,
) {
    let mut guard = map.lock();
    if let std::collections::hash_map::Entry::Occupied(occupied_entry) = guard.entry(key) {
        let is_own = Arc::ptr_eq(occupied_entry.get(), &own);
        drop(own);
        if is_own && should_remove(occupied_entry.get()) {
            occupied_entry.remove();
        }
    }
}

impl Drop for LoaderGuard<'_> {
    fn drop(&mut self) {
        let Some(store) = self.weak_store.upgrade() else {
            // The store has already gone away, nothing to remove from.
            return;
        };
        let Some(loader) = self.loader.take() else {
            // This should never happen, but we do it to be safe.
            return;
        };

        remove_map_entry_if_own(
            &store.populating_digests,
            self.key.borrow().into_owned(),
            loader,
            // Our own clone was dropped under the map lock just before this
            // runs, so a count of 1 means the map is the only holder left:
            // no follower still waits on the loader, and it can go.
            |entry| Arc::strong_count(entry) == 1,
        );
    }
}

impl FastSlowStore {
    /// A store whose fills are held to their key's length but not hashed
    /// against it. Tests build stores this way and keep blobs under made-up
    /// digests of the right length, which a hash check would refuse; the
    /// store factory builds with [`Self::new_verifying_fills`].
    pub fn new(spec: &FastSlowSpec, fast_store: Store, slow_store: Store) -> Arc<Self> {
        Self::new_inner(spec, fast_store, slow_store, false)
    }

    /// As [`Self::new`], and every cache fill is hashed against its key
    /// before the fast store commits it: what a fill stores is served to
    /// every later reader. This is what the store factory builds, so every
    /// configured store verifies its fills.
    pub fn new_verifying_fills(
        spec: &FastSlowSpec,
        fast_store: Store,
        slow_store: Store,
    ) -> Arc<Self> {
        Self::new_inner(spec, fast_store, slow_store, true)
    }

    fn new_inner(
        spec: &FastSlowSpec,
        fast_store: Store,
        slow_store: Store,
        verify_fills: bool,
    ) -> Arc<Self> {
        Arc::new_cyclic(|weak_self| Self {
            fast_store,
            fast_direction: spec.fast_direction,
            slow_store,
            slow_direction: spec.slow_direction,
            // 0 (default) disables the bypass entirely (always dedup).
            bypass_dedup_threshold_bytes: spec.bypass_dedup_threshold_bytes,
            weak_self: weak_self.clone(),
            metrics: FastSlowStoreMetrics::default(),
            populating_digests: Mutex::new(HashMap::new()),
            open_slow_writes: Mutex::new(HashMap::new()),
            leader_inactivity_timeout: (spec.leader_inactivity_timeout_s > 0)
                .then(|| Duration::from_secs(spec.leader_inactivity_timeout_s as u64)),
            verify_fills,
            last_cache_warning_ms: AtomicU64::new(0),
            cache_skipped_until_ms: AtomicU64::new(0),
            cache_slow_streak: AtomicU64::new(0),
            cache_slow_streak_since_ms: AtomicU64::new(0),
            start: tokio::time::Instant::now(),
        })
    }

    /// Whether uploads stop at the fast tier because the slow store is
    /// read-only, get-only or a noop store. The fast tier then holds the
    /// only copy of a new blob, and the slow store is not this store's to
    /// change.
    fn slow_takes_no_writes(&self, key: StoreKey<'_>) -> bool {
        matches!(
            self.slow_direction,
            StoreDirection::ReadOnly | StoreDirection::Get
        ) || self
            .slow_store
            .inner_store(Some(key))
            .optimized_for(StoreOptimizations::NoopUpdates)
    }

    /// Digest size in bytes, or `None` for non-digest keys.
    const fn digest_size_bytes(key: &StoreKey<'_>) -> Option<u64> {
        match key {
            StoreKey::Digest(d) => Some(d.size_bytes()),
            StoreKey::Str(_) => None,
        }
    }

    /// Whether a read should skip dedup and hit the slow store directly. A
    /// threshold of 0 disables the bypass so every read goes through dedup.
    fn should_bypass_dedup(&self, key: &StoreKey<'_>) -> bool {
        self.bypass_dedup_threshold_bytes != 0
            && Self::digest_size_bytes(key)
                .is_some_and(|size| size >= self.bypass_dedup_threshold_bytes)
    }

    pub const fn fast_store(&self) -> &Store {
        &self.fast_store
    }

    pub const fn slow_store(&self) -> &Store {
        &self.slow_store
    }

    /// Returns the filesystem-backed tiers that can evict a digest.
    ///
    /// The worker's fast store is normally a `FilesystemStore`, while the slow
    /// store may be one behind a `RefStore`. `Store::downcast_ref` follows
    /// wrappers that delegate `inner_store`; transforming wrappers intentionally
    /// keep themselves visible because their digest-to-bytes mapping may differ,
    /// so they are not recursively inspected here.
    pub fn get_filesystem_stores(&self) -> Vec<Arc<FilesystemStore>> {
        let mut stores = Vec::with_capacity(2);
        for store in [&self.fast_store, &self.slow_store] {
            let Some(filesystem_store) = store
                .downcast_ref::<FilesystemStore>(None)
                .and_then(FilesystemStore::get_arc)
            else {
                continue;
            };
            if !stores
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &filesystem_store))
            {
                stores.push(filesystem_store);
            }
        }
        stores
    }

    /// Slow-store writes that started while another write of the same key
    /// was open on this store: uploads of one blob that arrived together and
    /// were all sent, since a write in flight is not yet present.
    pub fn slow_store_concurrent_duplicate_writes(&self) -> u64 {
        self.metrics
            .slow_store_concurrent_duplicate_writes
            .load(Ordering::Relaxed)
    }

    /// Marks a slow-store write of `key` open until the guard drops,
    /// counting it when another write of `key` is already open.
    fn open_slow_write(&self, key: StoreKey<'_>) -> OpenSlowWrite<'_> {
        let key = key.into_owned();
        let mut open = self.open_slow_writes.lock();
        let count = open.entry(key.clone()).or_insert(0);
        if *count > 0 {
            self.metrics
                .slow_store_concurrent_duplicate_writes
                .fetch_add(1, Ordering::Relaxed);
        }
        *count += 1;
        OpenSlowWrite { store: self, key }
    }

    pub fn get_arc(&self) -> Option<Arc<Self>> {
        self.weak_self.upgrade()
    }

    fn get_loader<'a>(&self, key: StoreKey<'a>) -> LoaderGuard<'a> {
        // Get a single loader instance that's used to populate the fast store
        // for this digest.  If another request comes in then it's de-duplicated.
        let mut is_leader = false;
        let loader = match self
            .populating_digests
            .lock()
            .entry(key.borrow().into_owned())
        {
            // A finished fill stays here while its followers hold it. A reader
            // that missed the fast store after it needs a new fill: joining the
            // finished one returns at once, and `get_part` would re-enter and
            // find it again without yielding until the stack overflows.
            std::collections::hash_map::Entry::Occupied(occupied_entry)
                if !occupied_entry.get().initialized() =>
            {
                occupied_entry.get().clone()
            }
            entry => {
                is_leader = true;
                entry.insert_entry(Arc::new(OnceCell::new())).get().clone()
            }
        };
        LoaderGuard {
            weak_store: self.weak_self.clone(),
            key,
            loader: Some(loader),
            is_leader,
        }
    }

    /// Records one inactivity-watchdog trip (metric plus WARN) and builds
    /// the error the fill fails with. `phase` names which fill phase made
    /// no progress, so the log tells a wedged existence check from a
    /// wedged transfer or commit.
    fn fill_inactivity_error(
        &self,
        key: &StoreKey<'_>,
        inactivity: Duration,
        phase: &str,
    ) -> Error {
        self.metrics
            .leader_inactivity_timeouts
            .fetch_add(1, Ordering::Relaxed);
        warn!(
            %key,
            timeout_secs = inactivity.as_secs(),
            phase,
            "Cache fill made no progress within the inactivity timeout; failing it so a new leader can take over"
        );
        make_err!(
            Code::DeadlineExceeded,
            "The cache fill for {} made no progress for {}s during {phase}",
            key.as_str(),
            inactivity.as_secs()
        )
    }

    /// Whether the fast tier holding `key` is a cache tier: its failures
    /// are misses, and the slow tier holds the data.
    fn fast_is_cache(&self, key: &StoreKey<'_>) -> bool {
        self.fast_store
            .inner_store(Some(key.borrow()))
            .optimized_for(StoreOptimizations::CacheTier)
    }

    /// A cache tier failed: counted, logged at most once per
    /// [`CACHE_WARNING_INTERVAL`], and not passed on. One that was only slow
    /// is busy, not failing (a Redis whose client permits are all held by
    /// transfers paced by slow clients): the call misses it, it counts as a
    /// `timeout` rather than an `error`, and the cool-off is left for errors
    /// the cache returns itself or for a hung cache's streak of slow waits.
    fn cache_failed(&self, op: &'static str, err: &Error) {
        let now = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let cool_off_starts = if cache_was_slow(err) {
            record_store_tier_read("fast", "timeout");
            self.slow_streak_reached(now)
        } else {
            record_store_tier_read("fast", "error");
            true
        };
        if cool_off_starts {
            let cool_off = u64::try_from(CACHE_COOL_OFF.as_millis()).unwrap_or(u64::MAX);
            self.cache_skipped_until_ms
                .store(now.saturating_add(cool_off), Ordering::Relaxed);
        }
        let last = self.last_cache_warning_ms.load(Ordering::Relaxed);
        let interval = u64::try_from(CACHE_WARNING_INTERVAL.as_millis()).unwrap_or(u64::MAX);
        if (last == 0 || now.saturating_sub(last) >= interval)
            && self
                .last_cache_warning_ms
                .compare_exchange(last, now.max(1), Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            warn!(
                op,
                ?err,
                "The cache tier failed; serving from the slow store"
            );
        }
    }

    /// Counts a wait over [`CACHE_WAIT`]; whether it ends a streak of
    /// [`CACHE_SLOW_STREAK`] within [`CACHE_SLOW_WINDOW`].
    fn slow_streak_reached(&self, now: u64) -> bool {
        let window = u64::try_from(CACHE_SLOW_WINDOW.as_millis()).unwrap_or(u64::MAX);
        let since = self.cache_slow_streak_since_ms.load(Ordering::Relaxed);
        let streak = if self.cache_slow_streak.load(Ordering::Relaxed) == 0
            || now.saturating_sub(since) > window
        {
            self.cache_slow_streak_since_ms
                .store(now, Ordering::Relaxed);
            self.cache_slow_streak.store(1, Ordering::Relaxed);
            1
        } else {
            self.cache_slow_streak.fetch_add(1, Ordering::Relaxed) + 1
        };
        if streak < CACHE_SLOW_STREAK {
            return false;
        }
        self.cache_slow_streak.store(0, Ordering::Relaxed);
        true
    }

    /// The cache tier answered a call: it is not hung, whatever it was slow
    /// at before.
    fn cache_answered(&self) {
        self.cache_slow_streak.store(0, Ordering::Relaxed);
    }

    /// Whether the cache tier is being skipped after an error.
    fn cache_skipped(&self) -> bool {
        let now = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        now < self.cache_skipped_until_ms.load(Ordering::Relaxed)
    }

    /// Reads from the cache tier through a channel of its own, so each wait
    /// on the cache is bounded by [`CACHE_WAIT`] and a wait on the reader is
    /// not. `Err` when the cache failed or hung, `Ok(Err)` when the reader
    /// did.
    async fn read_cache(
        &self,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<Result<(), Error>, Error> {
        let (mut tx, mut rx) = make_buf_channel_pair();
        if writer.is_unverified() {
            tx.set_unverified();
        }
        // The store's own read, not the checked one: the reader's writer
        // carries the read's check, so a short copy fails it there as when
        // the cache wrote to the reader itself. `tx` goes with the read, so a
        // read that fails ends the channel at once.
        let read = async move {
            let mut tx = tx;
            self.fast_store
                .as_store_driver_pin()
                .get_part(key, &mut tx, offset, length)
                .await
        };
        let forward = async {
            loop {
                let chunk = bounded(true, rx.recv()).await?;
                if chunk.is_empty() {
                    return Ok(writer.send_eof());
                }
                if let Err(err) = writer.send(chunk).await {
                    return Ok(Err(err));
                }
            }
        };
        // What the cache sent before it failed still reaches the reader, as
        // when it wrote to the reader itself; a hung cache is dropped.
        tokio::pin!(read, forward);
        let mut read_res = None;
        let forward_res = loop {
            tokio::select! {
                res = &mut read, if read_res.is_none() => read_res = Some(res),
                res = &mut forward => break res,
            }
        };
        match read_res {
            Some(Err(err)) => Err(err),
            _ => forward_res,
        }
    }

    async fn populate_and_maybe_stream(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        maybe_writer: Option<&mut DropCloserWriteHalf>,
        offset: u64,
        length: Option<u64>,
        // The reader said the value is not the blob its key names, so the
        // fill's own read of the slow store is not held to the key either.
        unverified: bool,
    ) -> Result<(), Error> {
        // A `NotFound` for a digest key carries the digest as typed
        // context, so the worker can report it as the missing input and the
        // client re-uploads exactly that blob; see `ErrorContext`.
        fn name_missing_digest(err: Error, key: &StoreKey<'_>) -> Error {
            if let StoreKey::Digest(d) = key {
                // The digest function of the active request, so a BLAKE3
                // digest is not reported as if it were SHA256.
                err.with_context(ErrorContext::MissingDigest {
                    hash: d.packed_hash().to_string(),
                    size: d.size_bytes().try_into().unwrap_or(i64::MAX),
                    digest_function: digest_hasher_func_from_context()
                        .resource_name_segment()
                        .map(str::to_string),
                })
            } else {
                err
            }
        }
        let slow_inner_store = self.slow_store.inner_store(Some(key.borrow()));
        let reader_stream_size = if slow_inner_store
            .optimized_for(StoreOptimizations::LazyExistenceOnSync)
        {
            trace!(
                %key,
                store_name = %slow_inner_store.get_name(),
                "Skipping .has() check due to LazyExistenceOnSync optimization"
            );
            // The length is unknown without the skipped `.has()`, but the
            // slow store could not have held anything larger than its limit.
            // A digest's size is no substitute: an AC value's length differs
            // from its key's.
            UploadSizeInfo::MaxSize(slow_inner_store.max_upload_size())
        } else {
            // The sizing `has()` is the fill's first remote call, issued
            // before the transfer (and its watchdog) exists, so a backend
            // that wedges the existence check instead of the read would
            // otherwise pin the fill forever. There is no progress to
            // measure on a point query: one full inactivity window is the
            // bound.
            let has_fut = self.slow_store.has(key.borrow());
            let maybe_len = match self.leader_inactivity_timeout {
                None => has_fut.await,
                Some(inactivity) => match tokio::time::timeout(inactivity, has_fut).await {
                    Ok(result) => result,
                    Err(_elapsed) => {
                        return Err(self.fill_inactivity_error(
                            &key,
                            inactivity,
                            "the slow store's sizing has()",
                        ));
                    }
                },
            };
            UploadSizeInfo::ExactSize(maybe_len
                    .err_tip(|| "Failed to run has() on slow store")?
                    .ok_or_else(|| {
                        name_missing_digest(
                            make_err!(
                                Code::NotFound,
                                "Object {} not found in either fast or slow store, \
                                    or the slow store considers it expired (consider_expired_after_s). \
                                    If using multiple workers, ensure all workers share the same CAS storage path.",
                                key.as_str()
                            ),
                            &key,
                        )
                    })?
            )
        };

        let send_range = offset..length.map_or(u64::MAX, |length| length + offset);
        let mut bytes_received: u64 = 0;
        let mut counted_hit = false;

        // Read by the inactivity watchdog below to tell a slow transfer from
        // a wedged one. Allocated only when the watchdog is armed.
        let fill_activity = self
            .leader_inactivity_timeout
            .map(|_| Arc::new(FillActivity::default()));
        let data_stream_activity = fill_activity.clone();
        let (mut fast_tx, fast_rx) = make_buf_channel_pair();
        let (mut slow_tx, mut slow_rx) = make_buf_channel_pair();
        if unverified {
            slow_tx.set_unverified();
        } else if self.verify_fills {
            // Hashed as it passes, so a mismatch withholds the EOF the fast
            // store commits on.
            slow_tx.request_hash_check();
        }
        if self.slow_takes_no_writes(key.borrow()) {
            slow_tx.keep_source();
        }
        let cache = self.fast_is_cache(&key);
        // The fill gave up on a slow cache: what its side then fails with is
        // that, not the cache failing.
        let fast_slow = AtomicBool::new(false);
        let fast_slow_ref = &fast_slow;
        let data_stream_fut = async move {
            let mut maybe_writer_pin = maybe_writer.map(Pin::new);
            // A cache tier that failed takes no more of the fill.
            let mut fast_gone = false;
            loop {
                let output_buf = slow_rx
                    .recv()
                    .await
                    .err_tip(|| "Failed to read data data buffer from slow store")?;
                if output_buf.is_empty() {
                    reader_stream_size
                        .validate_size(bytes_received)
                        .map_err(|mut err| {
                            err.code = Code::DataLoss;
                            err.append("Slow store ended before the cache fill was complete")
                        })?;
                    if let Some(activity) = &data_stream_activity {
                        activity.transfer_complete.store(true, Ordering::Release);
                    }
                    // Write out our EOF.
                    // We are dropped as soon as we send_eof to writer_pin, so
                    // we wait until we've finished all of our joins to do that.
                    let fast_res = if fast_gone {
                        Ok(())
                    } else {
                        fast_tx.send_eof()
                    };
                    return Ok::<_, Error>((fast_res, maybe_writer_pin));
                }

                if !counted_hit {
                    self.metrics
                        .slow_store_hit_count
                        .fetch_add(1, Ordering::Acquire);
                    record_store_tier_read("slow", "hit");
                    counted_hit = true;
                }

                let output_buf_len = u64::try_from(output_buf.len())
                    .err_tip(|| "Could not output_buf.len() to u64")?;
                self.metrics
                    .slow_store_downloaded_bytes
                    .fetch_add(output_buf_len, Ordering::Acquire);
                record_store_tier_io("slow", "read", output_buf_len);

                let writer_fut = Self::calculate_range(
                    &(bytes_received..bytes_received + output_buf_len),
                    &send_range,
                )?
                .zip(maybe_writer_pin.as_mut())
                .map_or_else(
                    || futures::future::ready(Ok(())).left_future(),
                    |(range, writer_pin)| writer_pin.send(output_buf.slice(range)).right_future(),
                );

                bytes_received += output_buf_len;
                if let Some(activity) = &data_stream_activity {
                    activity.ticks.fetch_add(1, Ordering::Release);
                }

                let fast_fut = if fast_gone {
                    futures::future::ready(Ok(())).left_future()
                } else {
                    bounded(cache, fast_tx.send(output_buf)).right_future()
                };
                let (fast_tx_res, writer_res) = join!(fast_fut, writer_fut);
                if let Err(err) = fast_tx_res {
                    if !cache {
                        return Err(err.append("Failed to write to fast store in fast_slow store"));
                    }
                    self.cache_failed("fill", &err);
                    fast_slow_ref.store(cache_was_slow(&err), Ordering::Relaxed);
                    fast_gone = true;
                }
                writer_res.err_tip(|| "Failed to write result to writer in fast_slow store")?;
                if let Some(activity) = &data_stream_activity {
                    // Delivery completing is progress too: without this tick
                    // the final chunk's consumption by the fast tier and the
                    // reader would run on a dead clock.
                    activity.ticks.fetch_add(1, Ordering::Release);
                }
            }
        };

        let slow_store_fut = self.slow_store.get(key.borrow(), slow_tx);
        let fast_store_fut = self
            .fast_store
            .update(key.borrow(), fast_rx, reader_stream_size);

        // The fill fails once no byte has moved for the inactivity timeout:
        // dropping the joined future tears down all three sides at once, so
        // a wedged slow read cannot pin the fill (and every follower waiting
        // on it) forever. Progress resets the clock, so a slow but moving
        // multi-gigabyte transfer is never cut; a whole-transfer deadline
        // would be wrong here for exactly that reason. Once the transfer
        // itself completes, only the fast tier's commit remains: it gets one
        // further full window — grace for a slow local sync that must not
        // cost a completed transfer, still a bound when the fast tier is a
        // remote store whose commit can wedge.
        let joined_fut = async {
            let ((data_stream_res, slow_res), fast_res) = join_fast(
                cache,
                async { join!(data_stream_fut, slow_store_fut) },
                fast_store_fut,
            )
            .await;
            (data_stream_res, slow_res, fast_res)
        };
        let (data_stream_res, slow_res, fast_res) =
            match self.leader_inactivity_timeout.zip(fill_activity) {
                None => joined_fut.await,
                Some((inactivity, activity)) => {
                    tokio::pin!(joined_fut);
                    loop {
                        let seen = activity.ticks.load(Ordering::Acquire);
                        match tokio::time::timeout(inactivity, &mut joined_fut).await {
                            Ok(results) => break results,
                            Err(_elapsed) => {
                                if activity.transfer_complete.load(Ordering::Acquire) {
                                    break match tokio::time::timeout(inactivity, &mut joined_fut)
                                        .await
                                    {
                                        Ok(results) => results,
                                        Err(_elapsed) => {
                                            return Err(self.fill_inactivity_error(
                                                &key,
                                                inactivity,
                                                "the fast tier's commit",
                                            ));
                                        }
                                    };
                                }
                                if activity.ticks.load(Ordering::Acquire) != seen {
                                    continue;
                                }
                                return Err(self.fill_inactivity_error(
                                    &key,
                                    inactivity,
                                    "the transfer",
                                ));
                            }
                        }
                    }
                }
            };
        // A cache tier's failed fill costs nothing but the fill. When the
        // read itself failed (the slow tier has no such key, the reader went)
        // the cache only lost its input, which is not the cache failing.
        let fast_res = if cache {
            match (&data_stream_res, &fast_res) {
                (Ok(_), Err(_)) if fast_slow.load(Ordering::Relaxed) => {
                    self.cache_failed("fill", &cache_slow());
                }
                (Ok(_), Err(err)) => self.cache_failed("fill", err),
                (_, Ok(_)) => self.cache_answered(),
                _ => {}
            }
            Ok(())
        } else {
            fast_res.map(|_| ())
        };
        match data_stream_res {
            Ok((fast_eof_res, maybe_writer_pin)) =>
            // Sending the EOF will drop us almost immediately in bytestream_server
            // so we perform it as the very last action in this method.
            {
                fast_eof_res.merge(fast_res).merge(slow_res).merge(
                    if let Some(mut writer_pin) = maybe_writer_pin {
                        writer_pin.send_eof()
                    } else {
                        Ok(())
                    },
                )
            }
            Err(err) if err.code == Code::DataLoss => Err(err),
            Err(err) => match slow_res {
                // The slow store lost the blob under the read (an evicting
                // tier behind a gRPC store, say): the same missing input as
                // a blob that was never there.
                Err(slow_err) if matches!(slow_err.code, Code::NotFound | Code::DataLoss) => {
                    Err(name_missing_digest(slow_err, &key))
                }
                _ => fast_res.merge(slow_res).merge(Err(err)),
            },
        }
    }

    /// Ensure our fast store is populated. This should be kept as a low
    /// cost function. Since the data itself is shared and not copied it should be fairly
    /// low cost to just discard the data, but does cost a few mutex locks while
    /// streaming.
    pub async fn populate_fast_store(&self, key: StoreKey<'_>) -> Result<(), Error> {
        let maybe_size_info = self
            .fast_store
            .has(key.borrow())
            .await
            .err_tip(|| "While querying in populate_fast_store")?;
        // A copy of another length than its digest names is fetched again.
        if maybe_size_info
            .is_some_and(|size| Self::digest_size_bytes(&key).is_none_or(|n| n == size))
        {
            return Ok(());
        }

        // If the fast store is noop or read only or update only then this is an error.
        if self
            .fast_store
            .inner_store(Some(key.borrow()))
            .optimized_for(StoreOptimizations::NoopUpdates)
            || self.fast_direction == StoreDirection::ReadOnly
            || self.fast_direction == StoreDirection::Update
        {
            return Err(make_err!(
                Code::Internal,
                "Attempt to populate fast store that is read only or noop"
            ));
        }

        self.get_loader(key.borrow())
            .get_or_try_init(|| {
                Pin::new(self).populate_and_maybe_stream(key.borrow(), None, 0, None, false)
            })
            .await
            .err_tip(|| "Failed to populate()")
    }

    /// Returns the range of bytes that should be sent given a slice bounds
    /// offset so the output range maps the `received_range.start` to 0.
    // TODO(palfrey) This should be put into utils, as this logic is used
    // elsewhere in the code.
    pub fn calculate_range(
        received_range: &Range<u64>,
        send_range: &Range<u64>,
    ) -> Result<Option<Range<usize>>, Error> {
        // Protect against subtraction overflow.
        if received_range.start >= received_range.end {
            return Ok(None);
        }

        let start = max(received_range.start, send_range.start);
        let end = min(received_range.end, send_range.end);
        if received_range.contains(&start) && received_range.contains(&(end - 1)) {
            // Offset both to the start of the received_range.
            let calculated_range_start = usize::try_from(start - received_range.start)
                .err_tip(|| "Could not convert (start - received_range.start) to usize")?;
            let calculated_range_end = usize::try_from(end - received_range.start)
                .err_tip(|| "Could not convert (end - received_range.start) to usize")?;
            Ok(Some(calculated_range_start..calculated_range_end))
        } else {
            Ok(None)
        }
    }
}

#[async_trait]
impl StoreDriver for FastSlowStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        try_join!(
            self.fast_store.clone().into_inner().post_init(),
            self.slow_store.clone().into_inner().post_init()
        )?;
        Ok(())
    }

    /// Both tiers drop their copy: the fast one is the cache this store
    /// keeps, the slow one may be a cache of its own. A slow store that takes
    /// no writes from this store keeps its copy.
    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        let fast = self
            .fast_store
            .as_store_driver_pin()
            .remove(key.borrow())
            .await?;
        if self.slow_takes_no_writes(key.borrow()) {
            return Ok(fast);
        }
        let slow = self.slow_store.as_store_driver_pin().remove(key).await?;
        Ok(fast || slow)
    }

    /// Only the fast tier is a cache; the slow tier keeps its own copy.
    /// Under a slow store that takes no writes the fast tier is where a new
    /// blob lives, not a cache of it, so it is kept as well.
    async fn remove_cached(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        let fast = !self.slow_takes_no_writes(key.borrow())
            && self
                .fast_store
                .as_store_driver_pin()
                .remove(key.borrow())
                .await?;
        let slow = self
            .slow_store
            .as_store_driver_pin()
            .remove_cached(key)
            .await?;
        Ok(fast || slow)
    }

    async fn has_with_results(
        self: Pin<&Self>,
        key: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        // If our slow store is a noop store, it'll always return a 404,
        // so only check the fast store in such case.
        let slow_store = self.slow_store.inner_store::<StoreKey<'_>>(None);
        if slow_store.optimized_for(StoreOptimizations::NoopDownloads) {
            return self.fast_store.has_with_results(key, results).await;
        }

        // A read-only slow store receives no uploads: the fast store is
        // where writes land and the only place a new blob can be, so it
        // counts toward presence, and the slow store answers for whatever
        // predates it. Without this a reader that misses the fast tier is
        // told the blob does not exist, and a blob is re-uploaded on every
        // check even though the upload can only land where it already is.
        // Across instances this holds when the fast store is shared (a
        // compression tier over one backend); a per-instance fast tier
        // such as memory or a local filesystem only answers for what that
        // instance stored.
        //
        // The two lookups stay sequential on purpose: the slow store is
        // asked only about the fast store's misses, so the second round
        // trip is paid on a shrinking share of keys instead of every key.
        if matches!(
            self.slow_direction,
            StoreDirection::ReadOnly | StoreDirection::Get
        ) {
            let all_cache = key.iter().all(|key| self.fast_is_cache(key));
            let fast_result = if all_cache && self.cache_skipped() {
                results.fill(None);
                Ok(())
            } else {
                bounded(all_cache, self.fast_store.has_with_results(key, results)).await
            };
            if fast_result.is_ok() {
                self.cache_answered();
            }
            if let Err(err) = fast_result {
                if !all_cache {
                    return Err(err);
                }
                self.cache_failed("has", &err);
                results.fill(None);
            }
            let missing: Vec<usize> = results
                .iter()
                .enumerate()
                .filter_map(|(i, r)| r.is_none().then_some(i))
                .collect();
            if missing.is_empty() {
                return Ok(());
            }
            let keys: Vec<StoreKey<'_>> = missing.iter().map(|&i| key[i].borrow()).collect();
            let mut slow_results = vec![None; keys.len()];
            self.slow_store
                .has_with_results(&keys, &mut slow_results)
                .await?;
            for (i, r) in missing.into_iter().zip(slow_results) {
                results[i] = r;
            }
            return Ok(());
        }

        // The slow store is the tier of record and its answer is final. A
        // write still in flight is missing until it lands there: reporting
        // it present would vouch for bytes that may never arrive, and
        // waiting on it hands every existence check the writer's fate (a
        // parked upload, a wedged backend). The cost is a client uploading
        // a blob that was landing anyway.
        self.slow_store.has_with_results(key, results).await?;

        // NOTE: With a writable slow store we intentionally *NEVER* check
        // the fast store, this is to ensure that we re-upload data to the
        // slow store if it only exists in the fast store. Workers depend on
        // this: `upload_file` asks `has` before uploading an output and
        // skips the upload when the digest is present, so consulting a
        // worker's local fast tier here would stop outputs reaching the CAS.

        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        // If either one of our stores is a noop store, bypass the multiplexing
        // and just use the store that is not a noop store.
        let ignore_slow = self
            .slow_store
            .inner_store(Some(key.borrow()))
            .optimized_for(StoreOptimizations::NoopUpdates)
            || self.slow_direction == StoreDirection::ReadOnly
            || self.slow_direction == StoreDirection::Get;
        let ignore_fast = self
            .fast_store
            .inner_store(Some(key.borrow()))
            .optimized_for(StoreOptimizations::NoopUpdates)
            || self.fast_direction == StoreDirection::ReadOnly
            || self.fast_direction == StoreDirection::Get
            || (self.fast_is_cache(&key) && self.cache_skipped());
        if ignore_slow && ignore_fast {
            // We need to drain the reader to avoid the writer complaining that we dropped
            // the connection prematurely.
            return reader.drain().await.err_tip(|| "In FastFlowStore::update");
        }
        if ignore_slow {
            return self.fast_store.update(key, reader, size_info).await;
        }
        let _open_slow_write = self.open_slow_write(key.borrow());
        if ignore_fast {
            return self.slow_store.update(key, reader, size_info).await;
        }

        let (mut fast_tx, fast_rx) = make_buf_channel_pair();
        let (mut slow_tx, slow_rx) = make_buf_channel_pair();

        let key_debug = format!("{key:?}");
        trace!(
            key = %key_debug,
            "FastSlowStore::update: starting dual-store upload",
        );
        let update_start = std::time::Instant::now();

        let cache = self.fast_is_cache(&key);
        // The tee gave up on a slow cache: what its side then fails with is
        // that, not the cache failing.
        let fast_slow = AtomicBool::new(false);
        let fast_slow_ref = &fast_slow;
        let data_stream_fut = async move {
            let mut bytes_sent: u64 = 0;
            // A cache tier whose side of the tee failed takes no more of it,
            // and no EOF. Sending one only closes a channel and cannot fail,
            // so the slow side always gets its own.
            let mut fast_gone = false;
            loop {
                let buffer = reader
                    .recv()
                    .await
                    .err_tip(|| "Failed to read buffer in fastslow store")?;
                if buffer.is_empty() {
                    // EOF received.
                    if !fast_gone {
                        fast_tx.send_eof().err_tip(
                            || "Failed to write eof to fast store in fast_slow store update",
                        )?;
                    }
                    slow_tx
                        .send_eof()
                        .err_tip(|| "Failed to write eof to writer in fast_slow store update")?;
                    debug!(
                        total_bytes = bytes_sent,
                        "FastSlowStore::update: data_stream sent EOF to both stores",
                    );
                    return Result::<u64, Error>::Ok(bytes_sent);
                }

                let chunk_len = buffer.len();
                let send_start = std::time::Instant::now();
                let fast_fut = if fast_gone {
                    futures::future::ready(Ok(())).left_future()
                } else {
                    bounded(cache, fast_tx.send(buffer.clone())).right_future()
                };
                let (fast_result, slow_result) = join!(fast_fut, slow_tx.send(buffer));
                let fast_result = match fast_result {
                    Err(err) if cache => {
                        fast_slow_ref.store(cache_was_slow(&err), Ordering::Relaxed);
                        fast_gone = true;
                        Ok(())
                    }
                    other => other,
                };
                let send_elapsed = send_start.elapsed();
                if send_elapsed.as_secs() >= 5 {
                    warn!(
                        chunk_len,
                        send_elapsed_ms = send_elapsed.as_millis(),
                        total_bytes = bytes_sent,
                        "FastSlowStore::update: channel send stalled (>5s). A downstream store may be hanging",
                    );
                }
                bytes_sent += u64::try_from(chunk_len).unwrap_or(u64::MAX);
                fast_result
                    .map_err(|e| {
                        make_err!(
                            Code::Internal,
                            "Failed to send message to fast_store in fast_slow_store {:?}",
                            e
                        )
                    })
                    .merge(slow_result.map_err(|e| {
                        make_err!(
                            Code::Internal,
                            "Failed to send message to slow_store in fast_slow store {:?}",
                            e
                        )
                    }))?;
            }
        };

        let fast_store_fut = self.fast_store.update(key.borrow(), fast_rx, size_info);
        let slow_store_fut = self.slow_store.update(key.borrow(), slow_rx, size_info);

        let ((data_stream_res, slow_res), fast_res) = join_fast(
            cache,
            async { join!(data_stream_fut, slow_store_fut) },
            fast_store_fut,
        )
        .await;

        let total_elapsed = update_start.elapsed();
        if data_stream_res.is_err() || fast_res.is_err() || slow_res.is_err() {
            let all_not_found = [&data_stream_res, &fast_res, &slow_res]
                .iter()
                .all(|r| match r {
                    Ok(_size) => true,
                    Err(e) => e.code == Code::NotFound,
                });
            if all_not_found {
                info!(
                    key = %key_debug,
                    elapsed_ms = total_elapsed.as_millis(),
                    data_stream_ok = data_stream_res.is_ok(),
                    fast_store_ok = fast_res.is_ok(),
                    slow_store_ok = slow_res.is_ok(),
                    "FastSlowStore::update: completed with NotFound error(s)",
                );
            } else {
                warn!(
                    key = %key_debug,
                    elapsed_ms = total_elapsed.as_millis(),
                    data_stream_ok = data_stream_res.is_ok(),
                    fast_store_ok = fast_res.is_ok(),
                    slow_store_ok = slow_res.is_ok(),
                    "FastSlowStore::update: completed with error(s)",
                );
            }
        } else {
            trace!(
                key = %key_debug,
                elapsed_ms = total_elapsed.as_millis(),
                "FastSlowStore::update: completed successfully",
            );
        }
        if cache && fast_res.is_ok() {
            self.cache_answered();
        }
        if cache {
            // The slow tier is the record. A cache that missed this write
            // may still hold an older value under the key (an action result
            // can be replaced), so it is asked to drop it, best effort. A
            // write its client broke ends the cache's side too, which is not
            // the cache failing.
            if let (Ok(_), Err(err)) = (&data_stream_res, &fast_res) {
                if fast_slow.load(Ordering::Relaxed) {
                    self.cache_failed("write", &cache_slow());
                } else {
                    self.cache_failed("write", err);
                }
                if slow_res.is_ok() {
                    let fast_store = self.fast_store.clone();
                    let key = key.into_owned();
                    background_spawn!("fast_slow_drop_missed_cache_write", async move {
                        drop(fast_store.as_store_driver_pin().remove(key).await);
                    });
                }
            }
            return data_stream_res.merge(slow_res);
        }
        data_stream_res.merge(fast_res).merge(slow_res)
    }

    /// `FastSlowStore` has optimizations for dealing with files.
    fn optimized_for(&self, optimization: StoreOptimizations) -> bool {
        match optimization {
            StoreOptimizations::FileUpdates => true,
            // `get_part` reports a missing key as `NotFound` on its own, so a
            // store above can skip its sizing `has()` whenever our slow store
            // lets us skip ours. Asked without a key, a key-routed slow store
            // (shard, size_partitioning) answers for itself and reports
            // `false`, so this never claims laziness for one route's backend.
            StoreOptimizations::LazyExistenceOnSync => self
                .slow_store
                .inner_store::<StoreKey<'_>>(None)
                .optimized_for(StoreOptimizations::LazyExistenceOnSync),
            _ => false,
        }
    }

    /// A store above sizes a lazy fill by this limit, so report the slow
    /// store's: a fill reads it from there.
    fn max_upload_size(&self) -> u64 {
        self.slow_store
            .inner_store::<StoreKey<'_>>(None)
            .max_upload_size()
    }

    /// Optimized variation to consume the file if one of the stores is a
    /// filesystem store. This makes the operation a move instead of a copy
    /// dramatically increasing performance for large files.
    async fn update_with_whole_file(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        path: OsString,
        mut file: fs::FileSlot,
        upload_size: UploadSizeInfo,
    ) -> Result<(u64, Option<fs::FileSlot>), Error> {
        trace!(
            key = ?key,
            ?upload_size,
            "FastSlowStore::update_with_whole_file: starting",
        );
        if self
            .fast_store
            .optimized_for(StoreOptimizations::FileUpdates)
        {
            if !self
                .slow_store
                .inner_store(Some(key.borrow()))
                .optimized_for(StoreOptimizations::NoopUpdates)
                && self.slow_direction != StoreDirection::ReadOnly
                && self.slow_direction != StoreDirection::Get
            {
                trace!("FastSlowStore::update_with_whole_file: uploading to slow_store");
                let slow_start = std::time::Instant::now();
                let _open_slow_write = self.open_slow_write(key.borrow());
                slow_update_store_with_file(
                    self.slow_store.as_store_driver_pin(),
                    key.borrow(),
                    &mut file,
                    upload_size,
                )
                .await
                .err_tip(|| "In FastSlowStore::update_with_whole_file slow_store")?;
                trace!(
                    elapsed_ms = slow_start.elapsed().as_millis(),
                    "FastSlowStore::update_with_whole_file: slow_store upload completed",
                );
            }
            if self.fast_direction == StoreDirection::ReadOnly
                || self.fast_direction == StoreDirection::Get
            {
                let file_size = match upload_size {
                    UploadSizeInfo::ExactSize(size) => size,
                    UploadSizeInfo::MaxSize(_) => file
                        .as_ref()
                        .metadata()
                        .await
                        .err_tip(|| format!("While reading metadata for {}", path.display()))?
                        .len(),
                };
                return Ok((file_size, Some(file)));
            }
            return self
                .fast_store
                .update_with_whole_file(key, path, file, upload_size)
                .await;
        }

        if self
            .slow_store
            .optimized_for(StoreOptimizations::FileUpdates)
        {
            let ignore_fast = self
                .fast_store
                .inner_store(Some(key.borrow()))
                .optimized_for(StoreOptimizations::NoopUpdates)
                || self.fast_direction == StoreDirection::ReadOnly
                || self.fast_direction == StoreDirection::Get;
            let maybe_size = if ignore_fast {
                None
            } else {
                Some(
                    slow_update_store_with_file(
                        self.fast_store.as_store_driver_pin(),
                        key.borrow(),
                        &mut file,
                        upload_size,
                    )
                    .await
                    .err_tip(|| "In FastSlowStore::update_with_whole_file fast_store")?,
                )
            };
            let ignore_slow = self.slow_direction == StoreDirection::ReadOnly
                || self.slow_direction == StoreDirection::Get;
            if ignore_slow {
                let size = match maybe_size {
                    Some(size) => size,
                    None => match upload_size {
                        UploadSizeInfo::ExactSize(size) => size,
                        UploadSizeInfo::MaxSize(_) => file
                            .as_ref()
                            .metadata()
                            .await
                            .err_tip(|| format!("While reading metadata for {}", path.display()))?
                            .len(),
                    },
                };
                return Ok((size, Some(file)));
            }
            let _open_slow_write = self.open_slow_write(key.borrow());
            return self
                .slow_store
                .update_with_whole_file(key, path, file, upload_size)
                .await;
        }

        let size = slow_update_store_with_file(self, key, &mut file, upload_size)
            .await
            .err_tip(|| "In FastSlowStore::update_with_whole_file")?;
        Ok((size, Some(file)))
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        // `has()` can report a stale map entry whose file is gone, so
        // get_part may still return NotFound; fall through to the slow
        // store. With bytes already streamed to the caller that is a resume:
        // a digest names an immutable blob, so what the fast tier sent is a
        // correct prefix and the slow store serves the rest from there (a
        // Redis tier evicting the key under a read is the live case). Any
        // other key could hold different content in each tier, so a short
        // read there stays an error.
        // One existence check, reused: this is the hot read path and `has()`
        // on a filesystem fast store is a syscall.
        let mut offset = offset;
        let mut length = length;
        let unverified = writer.is_unverified();
        let cache = self.fast_is_cache(&key);
        let mut skip_cache = cache && self.cache_skipped();
        let in_fast_store = if skip_cache {
            false
        } else {
            match bounded(cache, self.fast_store.has(key.borrow())).await {
                // A cache copy of another length than its digest is a write
                // cut short: none of it is served, the whole read comes from
                // the slow store and the fill writes the copy again.
                Ok(Some(size))
                    if cache
                        && !unverified
                        && Self::digest_size_bytes(&key).is_some_and(|n| n != size) =>
                {
                    self.cache_answered();
                    warn!(%key, size, "Dropping a cache copy that is not its digest's length");
                    if let Err(err) = bounded(
                        true,
                        self.fast_store.as_store_driver_pin().remove(key.borrow()),
                    )
                    .await
                    {
                        self.cache_failed("remove", &err);
                    }
                    false
                }
                Ok(size) => {
                    self.cache_answered();
                    size.is_some()
                }
                Err(err) if cache => {
                    self.cache_failed("has", &err);
                    skip_cache = true;
                    false
                }
                Err(err) => return Err(err),
            }
        };
        if !in_fast_store {
            record_store_tier_read("fast", "miss");
        }
        if in_fast_store {
            let bytes_before = writer.get_bytes_written();
            let fast_read = if cache {
                let read =
                    Box::pin(self.read_cache(key.borrow(), &mut *writer, offset, length)).await;
                // A reader that went away ends the read; the cache did not fail.
                if let Ok(Err(reader_gone)) = read {
                    return Err(reader_gone);
                }
                read.map(|_| ())
            } else {
                self.fast_store
                    .get_part(key.borrow(), writer.borrow_mut(), offset, length)
                    .await
            };
            match fast_read {
                Ok(()) => {
                    self.metrics
                        .fast_store_hit_count
                        .fetch_add(1, Ordering::Acquire);
                    self.metrics
                        .fast_store_downloaded_bytes
                        .fetch_add(writer.get_bytes_written(), Ordering::Acquire);
                    record_store_tier_read("fast", "hit");
                    record_store_tier_io("fast", "read", writer.get_bytes_written());
                    return Ok(());
                }
                Err(e)
                    if (e.code == Code::NotFound || cache)
                        && writer.get_bytes_written() == bytes_before =>
                {
                    if e.code != Code::NotFound {
                        self.cache_failed("read", &e);
                        skip_cache = true;
                    }
                    self.metrics
                        .fast_store_stale_map_falls_through
                        .fetch_add(1, Ordering::Acquire);
                    record_store_tier_read("fast", "stale");
                    warn!(%key, ?e, "Stale fast-store map entry; falling through to slow store");
                    // fall through to populate path
                }
                // Only a read checked against its digest can be resumed: an
                // unverified value (an action result) can differ between the
                // tiers, and a resume would splice two of them.
                Err(e)
                    if (e.code == Code::NotFound || cache)
                        && matches!(key, StoreKey::Digest(_))
                        && !unverified =>
                {
                    if cache && e.code != Code::NotFound {
                        self.cache_failed("read", &e);
                    }
                    let sent = writer.get_bytes_written() - bytes_before;
                    if let Some(wanted) = length {
                        let rest = wanted.saturating_sub(sent);
                        if rest == 0 {
                            return Ok(());
                        }
                        length = Some(rest);
                    }
                    offset += sent;
                    self.metrics
                        .fast_store_short_reads_resumed
                        .fetch_add(1, Ordering::Acquire);
                    record_store_tier_read("fast", "short");
                    warn!(
                        %key,
                        sent,
                        ?e,
                        "Fast store ended short; resuming from the slow store"
                    );
                    // fall through to populate path, from the next byte
                }
                Err(e) => return Err(e),
            }
        }

        // If the fast store is noop or read only or update only, or a cache
        // tier being skipped after an error, or one this read found failing
        // or slow, then bypass it.
        if skip_cache
            || (cache && self.cache_skipped())
            || self
                .fast_store
                .inner_store(Some(key.borrow()))
                .optimized_for(StoreOptimizations::NoopUpdates)
            || self.fast_direction == StoreDirection::ReadOnly
            || self.fast_direction == StoreDirection::Update
        {
            self.metrics
                .slow_store_hit_count
                .fetch_add(1, Ordering::Acquire);
            self.slow_store
                .get_part(key, writer.borrow_mut(), offset, length)
                .await?;
            self.metrics
                .slow_store_downloaded_bytes
                .fetch_add(writer.get_bytes_written(), Ordering::Acquire);
            record_store_tier_read("slow", "hit");
            record_store_tier_io("slow", "read", writer.get_bytes_written());
            return Ok(());
        }

        // Huge blobs: dedup is a net loss (followers time out anyway and
        // the fast tier is evicted), so read straight from the slow store.
        if self.should_bypass_dedup(&key) {
            self.metrics
                .huge_blob_dedup_bypasses
                .fetch_add(1, Ordering::Acquire);
            self.metrics
                .slow_store_hit_count
                .fetch_add(1, Ordering::Acquire);
            debug!(%key, threshold_bytes = self.bypass_dedup_threshold_bytes, "Bypassing dedup for huge blob");
            self.slow_store
                .get_part(key, writer.borrow_mut(), offset, length)
                .await
                .err_tip(|| "In FastSlowStore::get_part huge-blob bypass")?;
            self.metrics
                .slow_store_downloaded_bytes
                .fetch_add(writer.get_bytes_written(), Ordering::Acquire);
            record_store_tier_read("slow", "hit");
            record_store_tier_io("slow", "read", writer.get_bytes_written());
            return Ok(());
        }

        let mut writer = Some(writer);

        // Drive the dedup loader. Two distinct paths:
        //
        //   * Leader (created the OnceCell entry): runs `populate` with
        //     OUR `writer`, streaming directly to the caller while
        //     filling the fast cache. No whole-transfer deadline: a
        //     multi-GB blob legitimately takes minutes to stream, and
        //     cancelling our own populate propagates the failure to every
        //     other reader of this digest. When
        //     `leader_inactivity_timeout_s` is set, the populate IS
        //     cancelled (with `DEADLINE_EXCEEDED`) once it makes no
        //     progress for a full window — see the watchdog in
        //     `populate_and_maybe_stream`.
        //
        //   * Follower: bound the wait so a wedged leader does not pin
        //     us until the upstream `gRPC` deadline fires. The follower
        //     closure passes `None` for `writer`. This is critical: if
        //     the OnceCell ever promotes our follower closure to leader
        //     (because the original leader's future was dropped), and
        //     our `tokio::time::timeout` then cancels it, *no* caller
        //     `writer` was ever moved into the populate stream, so no
        //     `gRPC` sender is dropped without EOF. The follower then
        //     re-enters `get_part` below and reads from the now-warm
        //     fast cache, OR falls back to the slow store on timeout.
        let needs_slow_store_fallback: bool = {
            let loader_guard = self.get_loader(key.borrow());
            let is_leader = loader_guard.is_leader;
            if is_leader {
                loader_guard
                    .get_or_try_init(|| {
                        self.populate_and_maybe_stream(
                            key.borrow(),
                            writer.take(),
                            offset,
                            length,
                            unverified,
                        )
                    })
                    .await?;
                false
            } else {
                let load_fut = loader_guard.get_or_try_init(|| {
                    self.populate_and_maybe_stream(key.borrow(), None, offset, length, unverified)
                });
                match tokio::time::timeout(LEADER_WAIT_TIMEOUT, load_fut).await {
                    Ok(result) => {
                        result?;
                        false
                    }
                    Err(_elapsed) => {
                        self.metrics
                            .leader_wait_timeouts
                            .fetch_add(1, Ordering::Acquire);
                        warn!(
                            %key,
                            timeout_secs = LEADER_WAIT_TIMEOUT.as_secs(),
                            "FastSlowStore::get_part: leader-wait exceeded timeout, bypassing dedup and reading slow store directly",
                        );
                        true
                    }
                }
            }
        };

        if needs_slow_store_fallback && let Some(writer) = writer.take() {
            return self
                .slow_store
                .get_part(key, writer, offset, length)
                .await
                .err_tip(
                    || "In FastSlowStore::get_part slow_store fallback after leader-wait timeout",
                );
        }

        // If we didn't stream then re-enter which will stream from the fast
        // store, or retry the download. If the fast store already lost the
        // blob, the re-entry starts a new fill rather than rejoining this
        // finished one (see `get_loader`), so this cannot spin.
        if let Some(writer) = writer.take() {
            self.get_part(key, writer, offset, length).await
        } else {
            // This was the thread that did the streaming already, lucky duck.
            Ok(())
        }
    }

    fn inner_store(&self, _key: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any<'a>(&'a self) -> &'a (dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, callback: RemoveCallback) -> Result<(), Error> {
        self.fast_store.register_remove_callback(callback.clone())?;
        self.slow_store.register_remove_callback(callback)?;
        Ok(())
    }
}

#[derive(Debug, Default, MetricsComponent)]
struct FastSlowStoreMetrics {
    #[metric(help = "Hit count for the fast store")]
    fast_store_hit_count: AtomicU64,
    #[metric(help = "Downloaded bytes from the fast store")]
    fast_store_downloaded_bytes: AtomicU64,
    #[metric(help = "Hit count for the slow store")]
    slow_store_hit_count: AtomicU64,
    #[metric(help = "Downloaded bytes from the slow store")]
    slow_store_downloaded_bytes: AtomicU64,
    #[metric(
        help = "Number of times a follower bypassed the populating-digests dedup because the leader exceeded LEADER_WAIT_TIMEOUT"
    )]
    leader_wait_timeouts: AtomicU64,
    #[metric(help = "get_part calls that bypassed dedup for huge blobs")]
    huge_blob_dedup_bypasses: AtomicU64,
    #[metric(
        help = "Cache fills failed because they made no progress for leader_inactivity_timeout_s (the sizing has(), the transfer, and the post-transfer commit alike; the WARN names the phase); the next reader of the key leads a fresh fill"
    )]
    leader_inactivity_timeouts: AtomicU64,
    #[metric(help = "Stale fast-store map entries that fell through to the slow store")]
    fast_store_stale_map_falls_through: AtomicU64,
    #[metric(
        help = "Reads of a digest the fast store ended short, resumed from the slow store at the byte it stopped"
    )]
    fast_store_short_reads_resumed: AtomicU64,
    #[metric(
        help = "Slow-store writes that started while another write of the same key was open on this store; each was sent in full, since a write in flight is not yet present"
    )]
    slow_store_concurrent_duplicate_writes: AtomicU64,
}

/// Maximum time a follower will wait on the leader-populator before
/// bypassing the dedup map and reading directly from the slow store.
///
/// Without this bound a single wedged populator would block every
/// concurrent reader of the same digest until each one's own `gRPC`
/// deadline fired (e.g. Bazel's `--remote_timeout`), turning a
/// single slow read into a fan-out of `DEADLINE_EXCEEDED` errors.
const LEADER_WAIT_TIMEOUT: Duration = Duration::from_mins(1);

default_health_status_indicator!(FastSlowStore);
