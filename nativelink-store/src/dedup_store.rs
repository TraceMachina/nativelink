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

use core::cmp;
use core::ops::Bound;
use core::pin::Pin;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::stream::{self, FuturesOrdered, FuturesUnordered, StreamExt, TryStreamExt};
use futures::try_join;
use nativelink_config::stores::DedupSpec;
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::fastcdc::FastCDC;
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo, blob_presence,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio_util::codec::FramedRead;
use tokio_util::io::StreamReader;
use tracing::{debug, warn};

use crate::cache_metrics_store::CacheMetricsStore;
use crate::cas_utils::is_zero_digest;
use crate::compression_store::WincodeConfig;
use crate::existence_cache_store::ExistenceCacheStore;
use crate::ref_store::RefStore;
use crate::verify_store::VerifyStore;

// NOTE: If these change update the comments in `stores.rs` to reflect
// the new defaults.
const DEFAULT_MIN_SIZE: u64 = 64 * 1024;
const DEFAULT_NORM_SIZE: u64 = 256 * 1024;
const DEFAULT_MAX_SIZE: u64 = 512 * 1024;
const DEFAULT_MAX_CONCURRENT_FETCH_PER_GET: usize = 10;

#[derive(
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    Debug,
    Default,
    Clone,
    wincode::SchemaRead,
    wincode::SchemaWrite,
)]
pub struct DedupIndex {
    pub entries: Vec<DigestInfo>,
}

/// Options controlling chunk-aware mark-and-sweep GC on a [`DedupStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DedupGcOptions {
    /// Minimum chunk age in seconds required before an unreferenced chunk may
    /// be deleted. Protects concurrent uploads from peer replicas that have
    /// uploaded chunks to `content_store` before committing their index entry
    /// to `index_store`.
    pub min_age_secs: u64,
    /// When `true`, scans and reports unreferenced chunks without deleting
    /// anything from `content_store`.
    pub dry_run: bool,
    /// Optional cap on chunk deletions per pass (`0` = unlimited).
    pub max_deletions: usize,
}

impl Default for DedupGcOptions {
    fn default() -> Self {
        Self {
            min_age_secs: 3_600,
            dry_run: false,
            max_deletions: 0,
        }
    }
}

/// Summary returned by [`DedupStore::gc_unreferenced_chunks`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DedupGcReport {
    /// Total `DedupIndex` entries scanned in `index_store`.
    pub scanned_indexes: usize,
    /// Distinct live chunk digests referenced by scanned index entries.
    pub live_chunks: usize,
    /// Total candidate chunk keys listed in `content_store`.
    pub candidate_chunks: usize,
    /// Candidate chunks not referenced by any live index entry.
    pub unreferenced_chunks: usize,
    /// Unreferenced chunks skipped because they were touched by an in-flight
    /// upload during the GC pass.
    pub skipped_in_flight: usize,
    /// Unreferenced chunks skipped because they were younger than
    /// `min_age_secs` (or the backend did not report entry age).
    pub skipped_min_age: usize,
    /// Chunks actually deleted from `content_store` (`0` when `dry_run` is
    /// `true`).
    pub deleted_chunks: usize,
    /// Sum of uncompressed chunk digest sizes deleted from `content_store`.
    pub deleted_bytes: u64,
    /// Whether this pass ran in dry-run mode.
    pub dry_run: bool,
}

/// Unwraps transparent store layers (`verify`, `ref_store`, `cache_metrics`,
/// `existence_cache`) to locate an inner [`DedupStore`].
pub fn find_dedup_store(store: &Store) -> Result<Option<Arc<DedupStore>>, Error> {
    const MAX_DEPTH: usize = 32;
    let mut current = store.clone();
    for _ in 0..MAX_DEPTH {
        let arc = current.clone().into_inner().as_any_arc();
        if let Ok(dedup) = Arc::downcast::<DedupStore>(arc) {
            return Ok(Some(dedup));
        }
        let inner = current.as_store_driver().as_any();
        if let Some(verify) = inner.downcast_ref::<VerifyStore>() {
            current = verify.underlying_store().clone();
        } else if let Some(ref_store) = inner.downcast_ref::<RefStore>() {
            current = ref_store.underlying_store()?.clone();
        } else if let Some(metrics) = inner.downcast_ref::<CacheMetricsStore>() {
            current = metrics.underlying_store().clone();
        } else if let Some(existence) = inner.downcast_ref::<ExistenceCacheStore<SystemTime>>() {
            current = existence.underlying_store().clone();
        } else {
            return Ok(None);
        }
    }
    Err(make_err!(
        Code::Internal,
        "Store wrapper chain exceeded maximum depth ({MAX_DEPTH}) while locating DedupStore"
    ))
}

#[derive(Default, Debug)]
struct InFlightChunkState {
    /// Refcount of chunks currently being uploaded by active `DedupStore::update`
    /// calls before their `index_store` commit finishes.
    active_uploads: HashMap<DigestInfo, usize>,
    /// Number of active `gc_unreferenced_chunks` passes.
    active_gc_passes: usize,
    /// Chunks touched by any upload while `active_gc_passes > 0`. Kept until
    /// all concurrent GC passes finish so an upload that starts and completes
    /// mid-scan cannot have its chunks swept.
    gc_protected: HashSet<DigestInfo>,
}

struct InFlightChunksGuard<'a> {
    state: &'a Mutex<InFlightChunkState>,
    chunks: Mutex<Vec<DigestInfo>>,
}

impl<'a> InFlightChunksGuard<'a> {
    const fn new(state: &'a Mutex<InFlightChunkState>) -> Self {
        Self {
            state,
            chunks: Mutex::new(Vec::new()),
        }
    }

    fn track(&self, digest: DigestInfo) {
        {
            let mut state = self.state.lock();
            *state.active_uploads.entry(digest).or_insert(0) += 1;
            if state.active_gc_passes > 0 {
                state.gc_protected.insert(digest);
            }
        }
        self.chunks.lock().push(digest);
    }
}

impl Drop for InFlightChunksGuard<'_> {
    fn drop(&mut self) {
        let tracked = core::mem::take(self.chunks.get_mut());
        if tracked.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        for digest in tracked {
            if let Some(count) = state.active_uploads.get_mut(&digest) {
                if *count <= 1 {
                    state.active_uploads.remove(&digest);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

struct GcPassGuard<'a> {
    state: &'a Mutex<InFlightChunkState>,
}

impl<'a> GcPassGuard<'a> {
    fn enter(state: &'a Mutex<InFlightChunkState>) -> Self {
        let mut guard = state.lock();
        guard.active_gc_passes += 1;
        let current_active: Vec<DigestInfo> = guard.active_uploads.keys().copied().collect();
        guard.gc_protected.extend(current_active);
        Self { state }
    }

    fn snapshot_protected(&self) -> HashSet<DigestInfo> {
        let guard = self.state.lock();
        let mut protected = guard.gc_protected.clone();
        protected.extend(guard.active_uploads.keys().copied());
        protected
    }
}

impl Drop for GcPassGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.state.lock();
        guard.active_gc_passes = guard.active_gc_passes.saturating_sub(1);
        if guard.active_gc_passes == 0 {
            guard.gc_protected.clear();
        }
    }
}

#[derive(MetricsComponent)]
pub struct DedupStore {
    #[metric(group = "index_store")]
    index_store: Store,
    #[metric(group = "content_store")]
    content_store: Store,
    fast_cdc_decoder: FastCDC,
    #[metric(help = "Maximum number of concurrent fetches per get")]
    max_concurrent_fetch_per_get: usize,
    wincode_config: WincodeConfig,
    in_flight_chunks: Mutex<InFlightChunkState>,
}

impl core::fmt::Debug for DedupStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DedupStore")
            .field("index_store", &self.index_store)
            .field("content_store", &self.content_store)
            .field("fast_cdc_decoder", &self.fast_cdc_decoder)
            .field(
                "max_concurrent_fetch_per_get",
                &self.max_concurrent_fetch_per_get,
            )
            .finish_non_exhaustive()
    }
}

impl DedupStore {
    fn deserialize_index(&self, data: &[u8]) -> Result<DedupIndex, Error> {
        // Guard against corrupt length prefixes before handing bytes to
        // `wincode` (which uses `PREALLOCATION_SIZE_LIMIT_DISABLED` for
        // backwards compatibility with legacy bincode payloads and would
        // otherwise panic with `capacity overflow` on corrupt data).
        const LEN_PREFIX_BYTES: usize = size_of::<u64>();
        const ENTRY_BYTES: usize = size_of::<DigestInfo>();
        let Some(len_bytes) = data.get(..LEN_PREFIX_BYTES) else {
            return Err(make_err!(
                Code::DataLoss,
                "Truncated dedup index entry ({} bytes)",
                data.len()
            ));
        };
        let entry_count = u64::from_le_bytes(len_bytes.try_into().unwrap());
        let expected_len = entry_count
            .checked_mul(ENTRY_BYTES as u64)
            .and_then(|n| n.checked_add(LEN_PREFIX_BYTES as u64));
        if expected_len != Some(data.len() as u64) {
            return Err(make_err!(
                Code::DataLoss,
                "Corrupt dedup index entry: declared {entry_count} entries for {} bytes",
                data.len()
            ));
        }
        wincode::config::deserialize::<DedupIndex, WincodeConfig>(data, self.wincode_config)
            .map_err(|err| make_err!(Code::DataLoss, "Failed to deserialize dedup index: {err:?}"))
    }

    async fn read_index_entries_for_gc(
        &self,
        key: StoreKey<'static>,
    ) -> Result<Option<Vec<DigestInfo>>, Error> {
        match self
            .index_store
            .get_part_unchunked(key.borrow(), 0, None)
            .await
        {
            Ok(data) => {
                let index = self.deserialize_index(&data).map_err(|err| {
                    err.append(format!(
                        "Aborting DedupStore GC: corrupt index entry {}",
                        key.as_str()
                    ))
                })?;
                Ok(Some(index.entries))
            }
            Err(err) if err.code == Code::NotFound => Ok(None),
            Err(err) => Err(err.append(format!(
                "Aborting DedupStore GC: failed to read index entry {}",
                key.as_str()
            ))),
        }
    }

    pub fn new(
        spec: &DedupSpec,
        index_store: Store,
        content_store: Store,
    ) -> Result<Arc<Self>, Error> {
        let min_size = if spec.min_size == 0 {
            DEFAULT_MIN_SIZE
        } else {
            u64::from(spec.min_size)
        };
        let normal_size = if spec.normal_size == 0 {
            DEFAULT_NORM_SIZE
        } else {
            u64::from(spec.normal_size)
        };
        let max_size = if spec.max_size == 0 {
            DEFAULT_MAX_SIZE
        } else {
            u64::from(spec.max_size)
        };
        let max_concurrent_fetch_per_get = if spec.max_concurrent_fetch_per_get == 0 {
            DEFAULT_MAX_CONCURRENT_FETCH_PER_GET
        } else {
            spec.max_concurrent_fetch_per_get as usize
        };
        Ok(Arc::new(Self {
            index_store,
            content_store,
            fast_cdc_decoder: FastCDC::new(
                usize::try_from(min_size).err_tip(|| "Could not convert min_size to usize")?,
                usize::try_from(normal_size)
                    .err_tip(|| "Could not convert normal_size to usize")?,
                usize::try_from(max_size).err_tip(|| "Could not convert max_size to usize")?,
            ),
            max_concurrent_fetch_per_get,
            wincode_config: WincodeConfig::new(),
            in_flight_chunks: Mutex::new(InFlightChunkState::default()),
        }))
    }

    /// Runs chunk-aware mark-and-sweep garbage collection against
    /// `content_store`, deleting chunks that are no longer referenced by any
    /// entry in `index_store`.
    ///
    /// Safety invariants:
    /// 1. Candidate chunks in `content_store` are listed *before* scanning
    ///    `index_store`, and any chunk touched by an in-process
    ///    [`DedupStore::update`] during the pass is pinned in
    ///    `in_flight_chunks` until after sweeping finishes.
    /// 2. Marking fails closed: any listing failure, non-`NotFound` index read
    ///    error, or index deserialization error aborts the pass with zero
    ///    deletions.
    /// 3. When `options.min_age_secs > 0`, chunks younger than `min_age_secs`
    ///    (or from backends that do not report entry ages) are skipped to
    ///    protect concurrent uploads on peer replicas.
    pub async fn gc_unreferenced_chunks(
        &self,
        options: DedupGcOptions,
    ) -> Result<DedupGcReport, Error> {
        let gc_guard = GcPassGuard::enter(&self.in_flight_chunks);

        // 1. Snapshot candidate chunks in `content_store` before marking
        //    `index_store` so chunks created after this point are never swept.
        let mut candidates: Vec<(DigestInfo, Option<u64>)> = Vec::new();
        self.content_store
            .list_with_age(.., |key, age_secs| {
                if let StoreKey::Digest(digest) = key
                    && !is_zero_digest(StoreKey::Digest(*digest))
                {
                    candidates.push((*digest, age_secs));
                }
                true
            })
            .await
            .err_tip(|| "Failed to list content_store during DedupStore GC")?;

        let candidate_chunks = candidates.len();
        if candidates.is_empty() {
            return Ok(DedupGcReport {
                dry_run: options.dry_run,
                ..DedupGcReport::default()
            });
        }

        // 2. Mark phase: list every index entry and collect all live chunk
        //    digests. Fail closed on any read or deserialization error.
        let mut index_keys: Vec<StoreKey<'static>> = Vec::new();
        self.index_store
            .list(.., |key| {
                index_keys.push(key.borrow().into_owned());
                true
            })
            .await
            .err_tip(|| "Failed to list index_store during DedupStore GC")?;

        let mut pending = FuturesUnordered::new();
        let mut iter = index_keys.into_iter();
        let concurrency = self.max_concurrent_fetch_per_get.max(1);
        for key in iter.by_ref().take(concurrency) {
            pending.push(self.read_index_entries_for_gc(key));
        }

        let mut scanned_indexes = 0_usize;
        let mut live_chunks: HashSet<DigestInfo> = HashSet::new();
        while let Some(maybe_entries) = pending.try_next().await? {
            if let Some(entries) = maybe_entries {
                scanned_indexes += 1;
                live_chunks.extend(entries);
            }
            if let Some(next_key) = iter.next() {
                pending.push(self.read_index_entries_for_gc(next_key));
            }
        }

        // 3. Sweep phase: snapshot in-flight protections after marking, then
        //    remove unreferenced chunks that satisfy the grace period.
        let protected_in_flight = gc_guard.snapshot_protected();
        let mut unreferenced_chunks = 0_usize;
        let mut skipped_in_flight = 0_usize;
        let mut skipped_min_age = 0_usize;
        let mut deleted_chunks = 0_usize;
        let mut deleted_bytes = 0_u64;

        for (digest, age_secs) in candidates {
            if live_chunks.contains(&digest) {
                continue;
            }
            unreferenced_chunks += 1;
            if protected_in_flight.contains(&digest) {
                skipped_in_flight += 1;
                continue;
            }
            if options.min_age_secs > 0 {
                match age_secs {
                    Some(age) if age >= options.min_age_secs => {}
                    _ => {
                        skipped_min_age += 1;
                        continue;
                    }
                }
            }
            if options.dry_run {
                continue;
            }
            if options.max_deletions > 0 && deleted_chunks >= options.max_deletions {
                break;
            }
            if self
                .content_store
                .as_store_driver_pin()
                .remove(StoreKey::Digest(digest))
                .await
                .err_tip(|| {
                    format!("Failed to remove unreferenced chunk {digest} in DedupStore GC")
                })?
            {
                deleted_chunks += 1;
                deleted_bytes = deleted_bytes.saturating_add(digest.size_bytes());
            }
        }

        debug!(
            scanned_indexes,
            live_chunks = live_chunks.len(),
            candidate_chunks,
            unreferenced_chunks,
            skipped_in_flight,
            skipped_min_age,
            deleted_chunks,
            deleted_bytes,
            dry_run = options.dry_run,
            "DedupStore chunk GC completed"
        );

        Ok(DedupGcReport {
            scanned_indexes,
            live_chunks: live_chunks.len(),
            candidate_chunks,
            unreferenced_chunks,
            skipped_in_flight,
            skipped_min_age,
            deleted_chunks,
            deleted_bytes,
            dry_run: options.dry_run,
        })
    }

    async fn has(self: Pin<&Self>, key: StoreKey<'_>) -> Result<Option<u64>, Error> {
        // First we need to load the index that contains where the individual parts actually
        // can be fetched from.
        let index_entries = {
            let maybe_data = self
                .index_store
                .get_part_unchunked(key.borrow(), 0, None)
                .await
                .err_tip(|| "Failed to read index store in dedup store");
            let data = match maybe_data {
                Err(e) => {
                    if e.code == Code::NotFound {
                        return Ok(None);
                    }
                    return Err(e);
                }
                Ok(data) => data,
            };

            match wincode::config::deserialize::<DedupIndex, WincodeConfig>(
                &data,
                self.wincode_config,
            ) {
                Ok(dedup_index) => dedup_index,
                Err(err) => {
                    warn!(?key, ?err, "Failed to deserialize index in dedup store",);
                    // We return the equivalent of NotFound here so the client is happy.
                    return Ok(None);
                }
            }
        };

        let digests: Vec<_> = index_entries
            .entries
            .into_iter()
            .map(StoreKey::Digest)
            .collect();
        let mut sum = 0;
        for size in self.content_store.has_many(&digests).await? {
            let Some(size) = size else {
                // A part is missing so return None meaning not-found.
                // This will abort all in-flight queries related to this request.
                return Ok(None);
            };
            sum += size;
        }
        Ok(Some(sum))
    }
}

#[async_trait]
impl StoreDriver for DedupStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        try_join!(
            self.index_store.clone().into_inner().post_init(),
            self.content_store.clone().into_inner().post_init(),
        )?;
        Ok(())
    }

    async fn shutdown(self: Pin<&Self>) -> Result<(), Error> {
        try_join!(
            self.index_store.as_store_driver_pin().shutdown(),
            self.content_store.as_store_driver_pin().shutdown(),
        )?;
        Ok(())
    }

    /// Removes the top-level entry from `index_store` only. Chunks in
    /// `content_store` may be shared across other live entries and are
    /// reclaimed via [`DedupStore::gc_unreferenced_chunks`].
    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        if is_zero_digest(key.borrow()) {
            return Ok(false);
        }
        self.index_store.as_store_driver_pin().remove(key).await
    }

    async fn remove_cached(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        if is_zero_digest(key.borrow()) {
            return Ok(false);
        }
        self.index_store
            .as_store_driver_pin()
            .remove_cached(key)
            .await
    }

    async fn list(
        self: Pin<&Self>,
        range: (Bound<StoreKey<'_>>, Bound<StoreKey<'_>>),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        self.index_store
            .as_store_driver_pin()
            .list(range, handler)
            .await
    }

    async fn list_with_age(
        self: Pin<&Self>,
        range: (Bound<StoreKey<'_>>, Bound<StoreKey<'_>>),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey, Option<u64>) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        self.index_store
            .as_store_driver_pin()
            .list_with_age(range, handler)
            .await
    }

    async fn has_with_results(
        self: Pin<&Self>,
        digests: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        digests
            .iter()
            .zip(results.iter_mut())
            .map(|(key, result)| async move {
                if is_zero_digest(key.borrow()) {
                    *result = Some(0);
                    return Ok(());
                }

                match self.has(key.borrow()).await {
                    Ok(maybe_size) => {
                        *result = maybe_size;
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            })
            .collect::<FuturesOrdered<_>>()
            .try_collect()
            .await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        if is_zero_digest(key.borrow()) {
            let size = reader.drain().await?;
            UploadSizeInfo::ExactSize(0).validate_size(size)?;
            size_info.validate_size(size)?;
            return Ok(0);
        }
        let in_flight_guard = InFlightChunksGuard::new(&self.in_flight_chunks);
        let in_flight_ref = &in_flight_guard;
        let mut bytes_reader = StreamReader::new(reader);
        let frame_reader = FramedRead::new(&mut bytes_reader, self.fast_cdc_decoder.clone());
        let index_entries: Vec<_> = frame_reader
            .map(|r| r.err_tip(|| "Failed to decode frame from fast_cdc"))
            .map_ok(|frame| async move {
                let hash = blake3::hash(&frame[..]).into();
                let index_entry = DigestInfo::new(hash, frame.len() as u64);
                // Track before checking/writing `content_store` so a concurrent
                // GC pass cannot sweep either newly uploaded or reused chunks
                // before the index entry is committed below.
                in_flight_ref.track(index_entry);
                let held = self
                    .content_store
                    .has(index_entry)
                    .await
                    .err_tip(|| "Failed to call .has() in DedupStore::update()")?;
                // A chunk of another length is not the chunk, so it is
                // uploaded over.
                if blob_presence(&index_entry, held).is_some() {
                    return Result::<_, Error>::Ok(index_entry);
                }
                self.content_store
                    .update_oneshot(index_entry, frame)
                    .await
                    .err_tip(|| "Failed to update content store in dedup_store")?;
                Ok(index_entry)
            })
            .try_buffered(self.max_concurrent_fetch_per_get)
            .try_collect()
            .await?;

        let total_size = index_entries.iter().map(DigestInfo::size_bytes).sum();
        size_info.validate_size(total_size)?;

        let serialized_index = wincode::config::serialize(
            &DedupIndex {
                entries: index_entries,
            },
            self.wincode_config,
        )
        .map_err(|e| {
            make_err!(
                Code::Internal,
                "Failed to serialize index in dedup_store : {:?}",
                e
            )
        })?;

        self.index_store
            .update_oneshot(key, serialized_index.into())
            .await
            .err_tip(|| "Failed to insert our index entry to index_store in dedup_store")?;

        drop(in_flight_guard);
        Ok(total_size)
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        if is_zero_digest(key.borrow()) {
            writer
                .send_eof()
                .err_tip(|| "Failed to send zero EOF in dedup store get_part")?;
            return Ok(());
        }
        // Special case for if a client tries to read zero bytes.
        if length == Some(0) {
            writer
                .send_eof()
                .err_tip(|| "Failed to write EOF out from get_part dedup")?;
            return Ok(());
        }
        // First we need to download the index that contains where the individual parts actually
        // can be fetched from.
        let index_entries = {
            let data = self
                .index_store
                .get_part_unchunked(key, 0, None)
                .await
                .err_tip(|| "Failed to read index store in dedup store")?;
            wincode::config::deserialize::<DedupIndex, WincodeConfig>(&data, self.wincode_config)
                .map_err(|e| {
                    make_err!(
                        Code::Internal,
                        "Failed to deserialize index in dedup_store::get_part : {:?}",
                        e
                    )
                })?
        };

        let mut start_byte_in_stream: u64 = 0;
        let entries = {
            if offset == 0 && length.is_none() {
                index_entries.entries
            } else {
                let mut current_entries_sum = 0;
                let mut entries = Vec::with_capacity(index_entries.entries.len());
                for entry in index_entries.entries {
                    let first_byte = current_entries_sum;
                    let entry_size = entry.size_bytes();
                    current_entries_sum += entry_size;
                    // Filter any items who's end byte is before the first requested byte.
                    if current_entries_sum <= offset {
                        start_byte_in_stream = current_entries_sum;
                        continue;
                    }
                    // If we are not going to read any bytes past the length we are done.
                    if let Some(length) = length
                        && first_byte >= offset + length
                    {
                        break;
                    }
                    entries.push(entry);
                }
                entries
            }
        };

        // Second we we create a stream of futures for each chunk, but buffer/limit them so only
        // `max_concurrent_fetch_per_get` will be executed at a time.
        // The results will be streamed out in the same order they are in the entries table.
        // The results will execute in a "window-like" fashion, meaning that if we limit to
        // 5 requests at a time, and request 3 is stalled, request 1 & 2 can be output and
        // request 4 & 5 can be executing (or finished) while waiting for 3 to finish.
        // Note: We will buffer our data here up to:
        // `spec.max_size * spec.max_concurrent_fetch_per_get` per `get_part()` request.
        let mut entries_stream = stream::iter(entries)
            .map(move |index_entry| async move {
                let data = self
                    .content_store
                    .get_part_unchunked(index_entry, 0, None)
                    .await
                    .err_tip(|| "Failed to get_part in content_store in dedup_store")?;

                Result::<_, Error>::Ok(data)
            })
            .buffered(self.max_concurrent_fetch_per_get);

        // Stream out the buffered data one at a time and write the data to our writer stream.
        // In the event any of these error, we will abort early and abandon all the rest of the
        // streamed data.
        // Note: Need to take special care to ensure we send the proper slice of data requested.
        let mut bytes_to_skip = usize::try_from(offset - start_byte_in_stream)
            .err_tip(|| "Could not convert (offset - start_byte_in_stream) to usize")?;
        let mut bytes_to_send = usize::try_from(length.unwrap_or(u64::MAX - offset))
            .err_tip(|| "Could not convert length to usize")?;
        while let Some(result) = entries_stream.next().await {
            let mut data = result.err_tip(|| "Inner store iterator closed early in DedupStore")?;
            assert!(
                bytes_to_skip <= data.len(),
                "Formula above must be wrong, {} > {}",
                bytes_to_skip,
                data.len()
            );
            let end_pos = cmp::min(data.len(), bytes_to_send + bytes_to_skip);
            if bytes_to_skip != 0 || data.len() > bytes_to_send {
                data = data.slice(bytes_to_skip..end_pos);
            }
            writer
                .send(data)
                .await
                .err_tip(|| "Failed to write data to get_part dedup")?;
            bytes_to_send -= end_pos - bytes_to_skip;
            bytes_to_skip = 0;
        }

        // Finish our stream by writing our EOF and shutdown the stream.
        writer
            .send_eof()
            .err_tip(|| "Failed to write EOF out from get_part dedup")?;
        Ok(())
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
        self.index_store
            .register_remove_callback(callback.clone())?;
        self.content_store.register_remove_callback(callback)?;
        Ok(())
    }
}

default_health_status_indicator!(DedupStore);
