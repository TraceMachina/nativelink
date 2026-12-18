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

use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, TryStreamExt};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::{
    MetricFieldData, MetricKind, MetricPublishKnownKindData, MetricsComponent, group, publish,
};
use nativelink_proto::build::bazel::remote::execution::v2::{
    Directory as ProtoDirectory, DirectoryNode, FileNode, GetTreeRequest, SymlinkNode,
};
use nativelink_store::ac_utils::get_and_decode_digest;
use nativelink_store::cas_utils::is_zero_digest;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::filesystem_store::{
    ExecutableSource, FileEntry, FilesystemStore, make_temp_key,
};
use nativelink_store::grpc_store::GrpcStore;
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc, default_digest_hasher_func};
use nativelink_util::fs_util::{
    CloneMethod, clone_file_pristine, hardlink_directory_tree_with_guard,
    set_dir_writable_recursive,
};
use nativelink_util::store_trait::{StoreKey, StoreLike};
use nativelink_util::{background_spawn, fs as nl_fs};
use prost::Message;
use tokio::fs;

/// Maximum number of concurrently-polled node materializations (file
/// fetches, subdirectory recursions, symlink creations) per directory
/// level. Matches `DOWNLOAD_TO_DIRECTORY_CONCURRENCY` in
/// `running_actions_manager.rs`: enough parallelism to overlap slow-store
/// round trips, bounded so hardlink/copy syscalls do not fight the
/// filesystem's metadata locks (see the gate comment in
/// `download_to_directory`).
const CONSTRUCT_DIRECTORY_CONCURRENCY: usize = 64;

/// Default for `DirectoryCacheConfig::max_concurrent_fetches`, preserving
/// the historical cache-wide fetch bound.
const DEFAULT_MAX_CONCURRENT_FETCHES: usize = 64;
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, mpsc, oneshot};
use tracing::{debug, info, trace, warn};

/// Prefix for in-progress construction trees under `cache_root`. Cache-entry
/// names are digest strings (hex), so dot-prefixed scratch names can never
/// collide with a published entry.
const TEMP_PREFIX: &str = ".tmp-";

/// Prefix for eviction tombstones awaiting background deletion.
const TOMBSTONE_PREFIX: &str = ".del-";

/// Name of the file the `experimental_clone_executables` startup probe
/// clones into `cache_root`. Removed by the probe itself; a leftover from a
/// crash is swept with the rest of `cache_root` at the next startup.
const CLONE_PROBE_NAME: &str = ".clone-probe";

/// Minimum interval between summary log lines, in nanoseconds (one minute).
const SUMMARY_LOG_INTERVAL_NANOS: u64 = 60_000_000_000;

#[derive(Clone)]
struct DirectoryWork<'a> {
    sender: mpsc::UnboundedSender<BoxFuture<'a, ()>>,
    scope: Option<Arc<DirectoryWorkScope>>,
}

// A child scope holds one registration in its parent for its entire lifetime.
#[derive(Debug)]
struct DirectoryWorkScope {
    parent: Option<Arc<Self>>,
    pending: AtomicUsize,
    idle: Notify,
}

impl DirectoryWorkScope {
    fn new(parent: Option<Arc<Self>>) -> Arc<Self> {
        if let Some(parent) = &parent {
            parent.retain();
        }
        Arc::new(Self {
            parent,
            pending: AtomicUsize::new(0),
            idle: Notify::new(),
        })
    }

    fn register(self: &Arc<Self>) -> DirectoryWorkGuard {
        self.retain();
        DirectoryWorkGuard(self.clone())
    }

    fn retain(&self) {
        self.pending.fetch_add(1, Ordering::AcqRel);
    }

    fn release(&self) {
        if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.idle.notify_one();
        }
    }

    async fn wait(&self) {
        while self.pending.load(Ordering::Acquire) != 0 {
            self.idle.notified().await;
        }
    }
}

impl Drop for DirectoryWorkScope {
    fn drop(&mut self) {
        // Unwind uniquely owned ancestors without nesting their destructors.
        let mut parent = self.parent.take();
        while let Some(scope) = parent {
            scope.release();
            parent = Arc::into_inner(scope).and_then(|mut scope| scope.parent.take());
        }
    }
}

struct DirectoryWorkGuard(Arc<DirectoryWorkScope>);

tokio::task_local! {
    static LEAF_SCOPE: Arc<DirectoryWorkScope>;
}

#[cfg(test)]
tokio::task_local! {
    static SCRATCH_CLEANUP_STARTED: Arc<Notify>;
}

async fn leaf_io(
    operation: impl Future<Output = Result<(), Error>> + Send + 'static,
) -> Result<(), Error> {
    let guard = LEAF_SCOPE.try_with(DirectoryWorkScope::register).ok();
    background_spawn!("directory_leaf_io", async move {
        let _guard = guard;
        operation.await
    })
    .await
    .err_tip(|| "Directory file operation failed")?
}

impl Drop for DirectoryWorkGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}

type DirectoryProtos = Arc<HashMap<DigestInfo, ProtoDirectory>>;

async fn drive_directory_work<'a, T>(
    start: impl FnOnce(DirectoryWork<'a>) -> BoxFuture<'a, Result<T, Error>>,
) -> Result<T, Error> {
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let mut root = start(DirectoryWork {
        sender,
        scope: None,
    });
    let mut pending = FuturesUnordered::new();
    loop {
        tokio::select! {
            result = &mut root => return result,
            Some(work) = receiver.recv() => pending.push(work),
            Some(()) = pending.next(), if !pending.is_empty() => {},
        }
    }
}

/// Current time as nanoseconds since the unix epoch, for lock-free LRU
/// timestamps. Saturates instead of failing (`u64` nanos overflow in 2554).
fn unix_nanos_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Configuration for the directory cache
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one switch per experimental behavior"
)]
pub struct DirectoryCacheConfig {
    /// Maximum number of cached directories
    pub max_entries: usize,
    /// Maximum total size in bytes (0 = unlimited)
    pub max_size_bytes: u64,
    /// Base directory for cache storage
    pub cache_root: PathBuf,
    /// Experimental: additionally cache every subdirectory by its own
    /// `Directory` digest so unchanged subtrees are shared across different
    /// root digests. Subtree entries participate in normal eviction and
    /// multiply the entry count, so `max_entries` should be raised when
    /// enabling this. Default: false (root-only caching, existing behavior).
    pub experimental_subtree_caching: bool,
    /// Maximum number of concurrent slow-store fetches across ALL directory
    /// constructions of this cache. Permits are held only across leaf I/O
    /// (directory-proto fetches, blob fetches/populates) and never across
    /// subdirectory recursion, so recursion depth cannot deadlock the
    /// semaphore. This is the bound that protects backing stores from RPC
    /// storms: per-level construction concurrency compounds multiplicatively
    /// across tree levels and concurrent actions (measured >1800 in-flight
    /// fetches for 6 concurrent ~500-file trees without this cap). Low
    /// values fragment coalesced/batched reads to at most this many items;
    /// see the config-crate doc for the `experimental_read_batching`
    /// interaction. Must be > 0. Default: 64.
    pub max_concurrent_fetches: usize,
    /// See `nativelink-config`'s `DirectoryCacheConfig::experimental_get_tree_prefetch`.
    pub experimental_get_tree_prefetch: bool,
    /// See `nativelink-config`'s `DirectoryCacheConfig::experimental_clone_executables`.
    pub experimental_clone_executables: bool,
    /// See `nativelink-config`'s `DirectoryCacheConfig::experimental_hardlink_code_files`.
    pub experimental_hardlink_code_files: bool,
    /// Library file names kept on private inodes (never hardlinked across
    /// actions on macOS); see `LocalWorkerConfig::private_inode_libraries`.
    pub private_inode_libraries: Vec<String>,
}

/// Receives every CAS digest before the directory cache starts materializing
/// that node. Action workers use this hook to keep the digest pinned in their
/// local eviction-managed CAS tiers for the duration of the action.
pub trait DigestLease: Send + Sync {
    fn acquire(&self, digest: &DigestInfo);
}

fn acquire_digest(lease: Option<&dyn DigestLease>, digest: &DigestInfo) {
    if let Some(lease) = lease {
        lease.acquire(digest);
    }
}

impl Default for DirectoryCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 1000,
            max_size_bytes: 10 * 1024 * 1024 * 1024, // 10 GB
            cache_root: std::env::temp_dir().join("nativelink_directory_cache"),
            experimental_subtree_caching: false,
            max_concurrent_fetches: DEFAULT_MAX_CONCURRENT_FETCHES,
            experimental_get_tree_prefetch: false,
            experimental_clone_executables: false,
            experimental_hardlink_code_files: false,
            private_inode_libraries: vec!["libjvm.dylib".to_string()],
        }
    }
}

/// Metadata for a cached directory
#[derive(Debug)]
struct CachedDirectoryMetadata {
    /// Path to the cached directory
    path: PathBuf,
    /// Recorded size in bytes. With subtree caching enabled this covers only
    /// bytes not owned by a descendant entry, so the sum over the map
    /// approximates unique materialized bytes.
    size: u64,
    /// Last access time (nanoseconds since the unix epoch) for LRU eviction.
    /// Atomic so cache hits can refresh it under the cache READ lock instead
    /// of serializing on the write lock.
    last_access: AtomicU64,
    /// Number of active users. Shared with the [`EntryPin`] RAII guards
    /// handed out by `acquire_entry`, which decrement it on drop — even when
    /// the future holding the pin is cancelled mid-await. Eviction skips
    /// entries with a non-zero count.
    ref_count: Arc<AtomicUsize>,
    /// The entry's code files, relative to `path`; see
    /// [`nl_fs::CodeFileCollector`].
    code_files: nl_fs::CodeFileList,
}

/// RAII pin on a cache entry: while alive, eviction will not select the
/// entry, so its on-disk tree cannot be deleted out from under an unlocked
/// materialization. Dropping the pin releases it — including implicitly when
/// a construction future is cancelled (e.g. `buffer_unordered` dropping
/// sibling futures after another node errors), so pins can never leak and
/// permanently block eviction.
#[derive(Debug)]
struct EntryPin {
    ref_count: Arc<AtomicUsize>,
}

impl Drop for EntryPin {
    fn drop(&mut self) {
        self.ref_count.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A prepared tree held against eviction for the lifetime of this handle.
/// A cache hit can return this handle without walking or recreating the tree.
/// Consumers must expose the prepared tree read-only.
#[derive(Debug)]
pub struct PreparedDirectory {
    path: PathBuf,
    size: u64,
    pin: EntryPin,
    code_files: nl_fs::CodeFileList,
}

/// Result of attempting to materialize an executable code file directly from
/// the store's shared executable variant before falling back to cloning/copying.
enum SharedExecutableOutcome {
    /// Directly hardlinked the shared executable variant to `file_path`.
    Linked(PathBuf),
    /// Confirmed not a shareable code file (main executable, private-inode
    /// library, or non-code data); create normally and do not record.
    NotCode,
    /// Could not directly link the shared variant (blob not in fast store,
    /// variants disabled, or link failed); fall back to `create_file_inode`.
    FallbackCopy { known_code: Option<bool> },
}

impl PreparedDirectory {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Drop guard for an in-progress temp construction tree: if the owning
/// future is dropped before [`Self::disarm`] (cancellation — e.g.
/// `buffer_unordered` drops sibling constructions on the first error), the
/// partial tree is deleted in the background. Error paths instead disarm and
/// clean up inline so a failed construction leaves nothing behind by the
/// time the error propagates.
#[derive(Debug)]
struct ScratchGuard {
    path: Option<PathBuf>,
    scope: Arc<DirectoryWorkScope>,
}

impl ScratchGuard {
    const fn new(path: PathBuf, scope: Arc<DirectoryWorkScope>) -> Self {
        Self {
            path: Some(path),
            scope,
        }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let scope = self.scope.clone();
            background_spawn!("cancelled_scratch_cleanup", async move {
                scope.wait().await;
                DirectoryCache::dispatch_evictions(vec![path]);
            });
        }
    }
}

/// High-performance directory cache that uses hardlinks to avoid repeated
/// directory reconstruction from the CAS.
///
/// When actions need input directories, instead of fetching and reconstructing
/// files from the CAS each time, we:
/// 1. Check if we've already constructed this exact directory (by digest)
/// 2. If yes, hardlink the entire tree to the action's workspace
/// 3. If no, construct it once and cache for future use
///
/// This dramatically reduces I/O and improves action startup time.
#[derive(Debug)]
pub struct DirectoryCache {
    /// Configuration
    config: DirectoryCacheConfig,
    /// Cache mapping digest -> metadata
    cache: Arc<RwLock<HashMap<DigestInfo, CachedDirectoryMetadata>>>,
    /// Lock for cache construction to prevent stampedes
    construction_locks: Arc<Mutex<HashMap<DigestInfo, Arc<Mutex<()>>>>>,
    /// CAS store for fetching directory protos and (fallback) file content.
    cas_store: Arc<FastSlowStore>,
    /// The `FastSlowStore`'s fast tier, if it is a `FilesystemStore`. When
    /// present, CAS blobs can be hardlinked directly into the cache entry
    /// (zero-copy) instead of fetched into RAM and rewritten. When absent
    /// (e.g. an unusual store layout) the cache falls back to fetch+write.
    filesystem_store: Option<Arc<FilesystemStore>>,
    /// Global slow-fetch budget shared by all constructions of this cache;
    /// see `DirectoryCacheConfig::max_concurrent_fetches`.
    fetch_permits: Semaphore,
    /// Count of materializations that used APFS `clonefile(2)` (macOS only;
    /// always zero on other platforms).
    clonefile_hits: AtomicU64,
    /// Count of materializations that used per-file `fs::hard_link`.
    hardlink_hits: AtomicU64,
    /// Whether executable files are cloned from the CAS blob instead of
    /// copied: `experimental_clone_executables` is set, the platform supports
    /// copy-on-write cloning, the fast tier is a `FilesystemStore`, and the
    /// startup probe could clone from it into `cache_root`. Fixed for the life
    /// of the cache.
    clone_executables: bool,
    /// Count of executable files given their private inode by cloning the
    /// CAS blob with APFS `clonefile(2)`. Only ever non-zero on macOS with
    /// `experimental_clone_executables` enabled.
    executable_clone_hits: AtomicU64,
    /// Whether code files are hardlinked into a cloned tree:
    /// `experimental_hardlink_code_files` is set and the host supports
    /// `clonefile(2)`.
    hardlink_code_files: bool,
    /// Whether the blob with a given digest is a code file, so each blob is
    /// read once however many trees it appears in (zero-sized on non-macOS).
    code_digests: nl_fs::CodeDigestCache,
    /// Count of code files hardlinked from a cache entry into a cloned tree.
    /// Only ever non-zero on macOS with `experimental_hardlink_code_files`.
    code_file_hardlinks: AtomicU64,
    /// Count of executable files whose clone was attempted and failed, so
    /// they were copied instead. Steadily rising with `executable_clone_hits`
    /// at zero means cloning is enabled but failing for every file (for
    /// example, the store's files carry metadata a clone would inherit).
    executable_clone_misses: AtomicU64,
    /// Count of files given a private inode by fetching the blob and
    /// writing a full copy: executables that could not be cloned, plus
    /// non-executables that could not be hardlinked. Counted once the copy
    /// is in place, so a failed copy is not a hit.
    file_copy_hits: AtomicU64,
    /// Count of subtree materializations served from the cache by the
    /// subtree's own `Directory` digest. Only ever non-zero when
    /// `experimental_subtree_caching` is enabled.
    subtree_hits: AtomicU64,
    /// Count of subtree constructions that could not be served from the
    /// cache. Only ever non-zero when `experimental_subtree_caching` is
    /// enabled.
    subtree_misses: AtomicU64,
    /// Count of entries removed by LRU eviction. A high rate relative to
    /// hits means the cache is thrashing (`max_entries`/`max_size_bytes` too
    /// small for the workload — especially with subtree caching enabled,
    /// which multiplies the entry count).
    evictions: AtomicU64,
    /// Monotonic counter for process-unique scratch names (temp construction
    /// trees and eviction tombstones) under `cache_root`.
    scratch_seq: AtomicU64,
    /// Mirror of the map's entry count, maintained at insert/evict/invalidate
    /// so the sync `MetricsComponent::publish` and the rate-limited log
    /// summary can read it without touching the async `RwLock`.
    map_entries: AtomicU64,
    /// Mirror of the map's total recorded size in bytes (see `map_entries`).
    map_size_bytes: AtomicU64,
    /// Timestamp (unix nanos) of the last summary log line, for rate
    /// limiting.
    last_summary_log: AtomicU64,
}

impl DirectoryCache {
    /// Creates a new `DirectoryCache`.
    ///
    /// `cas_store` is the worker's `FastSlowStore`. Its fast tier is expected
    /// to be a `FilesystemStore`; when it is, `construct_directory` hardlinks
    /// CAS blobs directly into the cache entry instead of copying them.
    pub async fn new(
        config: DirectoryCacheConfig,
        cas_store: Arc<FastSlowStore>,
    ) -> Result<Self, Error> {
        // A zero-permit semaphore would deadlock every construction.
        if config.max_concurrent_fetches == 0 {
            return Err(make_err!(
                Code::InvalidArgument,
                "directory_cache max_concurrent_fetches must be greater than 0"
            ));
        }
        let max_concurrent_fetches = config.max_concurrent_fetches;

        // Ensure cache root exists
        fs::create_dir_all(&config.cache_root).await.err_tip(|| {
            format!(
                "Failed to create cache root: {}",
                config.cache_root.display()
            )
        })?;

        // Mirror RunningActionsManagerImpl: the fast tier is normally a
        // FilesystemStore. If the downcast fails the cache still works — it
        // just falls back to the fetch+write path for every file.
        let filesystem_store = cas_store
            .fast_store()
            .downcast_ref::<FilesystemStore>(None)
            .and_then(FilesystemStore::get_arc);
        if filesystem_store.is_none() {
            warn!(
                "DirectoryCache fast store is not a FilesystemStore; \
                 CAS blobs will be copied instead of hardlinked"
            );
        }

        let clone_executables = if !config.experimental_clone_executables {
            false
        } else if !nl_fs::SUPPORTS_CLONEFILE {
            warn!(
                "experimental_clone_executables only has an effect on macOS; \
                 executable files will be copied"
            );
            false
        } else if let Some(filesystem_store) = &filesystem_store {
            Self::probe_clone_executables(filesystem_store, &config.cache_root).await
        } else {
            warn!(
                "experimental_clone_executables needs a FilesystemStore fast store; \
                 executable files will be copied"
            );
            false
        };

        let config_hardlink_code_files = config.experimental_hardlink_code_files;
        if config_hardlink_code_files && !nl_fs::SUPPORTS_CLONEFILE {
            warn!("experimental_hardlink_code_files only has an effect on macOS");
        }
        let cache = Self {
            config,
            cache: Arc::new(RwLock::new(HashMap::new())),
            construction_locks: Arc::new(Mutex::new(HashMap::new())),
            cas_store,
            filesystem_store,
            clone_executables,
            fetch_permits: Semaphore::new(max_concurrent_fetches),
            clonefile_hits: AtomicU64::new(0),
            hardlink_hits: AtomicU64::new(0),
            executable_clone_hits: AtomicU64::new(0),
            hardlink_code_files: nl_fs::SUPPORTS_CLONEFILE && config_hardlink_code_files,
            code_digests: nl_fs::CodeDigestCache::new(),
            code_file_hardlinks: AtomicU64::new(0),
            executable_clone_misses: AtomicU64::new(0),
            file_copy_hits: AtomicU64::new(0),
            subtree_hits: AtomicU64::new(0),
            subtree_misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            scratch_seq: AtomicU64::new(0),
            map_entries: AtomicU64::new(0),
            map_size_bytes: AtomicU64::new(0),
            last_summary_log: AtomicU64::new(0),
        };
        cache.sweep_cache_root().await;
        Ok(cache)
    }

    /// Clones one empty file from the `FilesystemStore` into `cache_root`
    /// to find out, once, whether executables can be cloned at all: both
    /// must be on the same APFS volume. The store's temp directory stands in
    /// for its content directory — the store renames every blob from one to
    /// the other, so they are on one filesystem — and is where the store
    /// already creates and prunes scratch files. A failure is logged once
    /// and turns cloning off for the life of the cache, so a layout that
    /// can never clone does not pay a failed `clonefile(2)` per file.
    async fn probe_clone_executables(
        filesystem_store: &FilesystemStore,
        cache_root: &Path,
    ) -> bool {
        let probe_key = make_temp_key(&StoreKey::Digest(DigestInfo::zero_digest()));
        let (probe_entry, probe_file, src) = match filesystem_store.make_temp_file(probe_key).await
        {
            Ok(probe) => probe,
            Err(e) => {
                warn!(
                    error = ?e,
                    "experimental_clone_executables: could not create a probe file in the \
                     filesystem store; executable files will be copied"
                );
                return false;
            }
        };
        drop(probe_file);
        let src = PathBuf::from(src);
        let dst = cache_root.join(CLONE_PROBE_NAME);
        drop(fs::remove_file(&dst).await);
        let result = clone_file_pristine(&src, &dst, 0o555).await;
        drop(fs::remove_file(&dst).await);
        // Dropping the entry makes the store delete its probe file.
        drop(probe_entry);
        match result {
            Ok(()) => true,
            Err(e) => {
                warn!(
                    cas_file = %src.display(),
                    cache_file = %dst.display(),
                    error = %e,
                    "experimental_clone_executables: a filesystem store file cannot be cloned \
                     into the directory cache (they must be on the same APFS volume); \
                     executable files will be copied"
                );
                false
            }
        }
    }

    /// Sweeps pre-existing content of `cache_root`. The in-memory map starts
    /// empty, so anything already on disk is orphaned: entries from a
    /// previous process (unusable — they are not in the map, and a partial
    /// one would poison re-construction of its digest), plus stale temp
    /// trees and tombstones. Each orphan is renamed to a tombstone
    /// synchronously — after `new` returns, a fresh construction could
    /// otherwise publish to the very canonical path a detached deletion is
    /// about to remove — and the tombstones are deleted in the background.
    async fn sweep_cache_root(&self) {
        let mut orphans = Vec::new();
        match fs::read_dir(&self.config.cache_root).await {
            Ok(mut dir) => loop {
                match dir.next_entry().await {
                    Ok(Some(entry)) => orphans.push(entry.path()),
                    Ok(None) => break,
                    Err(e) => {
                        warn!(error = ?e, "Failed reading cache root during orphan sweep");
                        break;
                    }
                }
            },
            Err(e) => {
                warn!(error = ?e, "Failed to scan cache root for orphaned entries");
                return;
            }
        }
        if orphans.is_empty() {
            return;
        }
        debug!(
            count = orphans.len(),
            "Sweeping orphaned directory cache content"
        );
        let tombstones = self.tombstone_victims(orphans).await;
        Self::dispatch_evictions(tombstones);
    }

    /// Acquires a permit from the cache-wide slow-fetch budget. Held only
    /// across leaf I/O awaits, never across subdirectory recursion.
    async fn acquire_fetch_permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, Error> {
        self.fetch_permits
            .acquire()
            .await
            .map_err(|e| make_err!(Code::Internal, "Fetch semaphore closed: {e:?}"))
    }

    /// Emits an `info!` summary of the cache counters, rate-limited to at
    /// most one line per [`SUMMARY_LOG_INTERVAL_NANOS`]. Called from the
    /// hit/miss path so deployments without a metrics pipeline can still
    /// verify the cache is working by grepping worker logs.
    fn maybe_log_summary(&self) {
        let now = unix_nanos_now();
        let last = self.last_summary_log.load(Ordering::Relaxed);
        if now.saturating_sub(last) < SUMMARY_LOG_INTERVAL_NANOS {
            return;
        }
        // Single winner per interval; losers skip the log line.
        if self
            .last_summary_log
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        info!(
            clonefile_hits = self.clonefile_hits.load(Ordering::Relaxed),
            hardlink_hits = self.hardlink_hits.load(Ordering::Relaxed),
            executable_clone_hits = self.executable_clone_hits.load(Ordering::Relaxed),
            code_file_hardlinks = self.code_file_hardlinks.load(Ordering::Relaxed),
            executable_clone_misses = self.executable_clone_misses.load(Ordering::Relaxed),
            file_copy_hits = self.file_copy_hits.load(Ordering::Relaxed),
            subtree_hits = self.subtree_hits.load(Ordering::Relaxed),
            subtree_misses = self.subtree_misses.load(Ordering::Relaxed),
            evictions = self.evictions.load(Ordering::Relaxed),
            entries = self.map_entries.load(Ordering::Relaxed),
            total_size_bytes = self.map_size_bytes.load(Ordering::Relaxed),
            "DirectoryCache summary"
        );
    }

    /// Records which kernel mechanism materialized a tree, for observability.
    fn record_clone_method(&self, method: CloneMethod) {
        let counter = match method {
            CloneMethod::Clonefile => &self.clonefile_hits,
            CloneMethod::Hardlink => &self.hardlink_hits,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Gets or creates a directory in the cache, then hardlinks it to the destination
    ///
    /// # Arguments
    /// * `digest` - Digest of the root Directory proto
    /// * `dest_path` - Where to hardlink/create the directory
    ///
    /// # Returns
    /// * `Ok(true)` - Cache hit (directory was hardlinked)
    /// * `Ok(false)` - Cache miss (directory was constructed)
    /// * `Err` - Error during construction or hardlinking
    pub async fn get_or_create(&self, digest: DigestInfo, dest_path: &Path) -> Result<bool, Error> {
        self.get_or_create_with_lease(digest, dest_path, None).await
    }

    /// Gets or creates a cached directory while optionally reserving each CAS
    /// digest used by a construction.
    ///
    /// Existing cache hits only hardlink from the already-materialized cache
    /// entry, whose own pin protects the source tree. On a miss, the lease is
    /// called before the root, file, and child-directory digests are fetched
    /// or populated, closing the admission-to-eviction race for active
    /// actions.
    pub async fn get_or_create_with_lease(
        &self,
        digest: DigestInfo,
        dest_path: &Path,
        lease: Option<&dyn DigestLease>,
    ) -> Result<bool, Error> {
        drive_directory_work(|work| {
            Box::pin(async move {
                let (hit, _size, _code_files) = self
                    .get_or_create_entry(digest, dest_path, None, true, lease, work)
                    .await?;
                Ok(hit)
            })
        })
        .await
    }

    /// Acquires a reusable tree without copying it to an action workspace.
    /// The returned handle must outlive every mount or other use of its path.
    pub async fn prepare_for_mount(
        &self,
        digest: DigestInfo,
        lease: Option<&dyn DigestLease>,
    ) -> Result<PreparedDirectory, Error> {
        drive_directory_work(|work| {
            Box::pin(async move { self.prepare_for_mount_inner(digest, lease, work).await })
        })
        .await
    }

    async fn prepare_for_mount_inner<'a>(
        &'a self,
        digest: DigestInfo,
        lease: Option<&'a dyn DigestLease>,
        work: DirectoryWork<'a>,
    ) -> Result<PreparedDirectory, Error> {
        self.maybe_log_summary();
        acquire_digest(lease, &digest);
        if let Some(prepared) = self.acquire_entry(&digest).await {
            nativelink_util::metrics::INPUT_MOUNT_METRICS
                .cache_hits
                .add(1, &[]);
            return Ok(prepared);
        }
        let lock = {
            let mut locks = self.construction_locks.lock().await;
            locks
                .entry(digest)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        let result = if let Some(prepared) = self.acquire_entry(&digest).await {
            nativelink_util::metrics::INPUT_MOUNT_METRICS
                .cache_hits
                .add(1, &[]);
            Ok(prepared)
        } else {
            nativelink_util::metrics::INPUT_MOUNT_METRICS
                .cache_misses
                .add(1, &[]);
            self.construct_entry(digest, None, true, lease, work).await
        };
        self.forget_construction_lock(&digest).await;
        result
    }

    /// Core get-or-create flow shared by root materializations
    /// ([`Self::get_or_create`]) and, with `experimental_subtree_caching`
    /// enabled, subtree materializations (`create_subdirectory`). Returns
    /// `(hit, size)` where `hit` is true when the destination was served by
    /// hardlinking an existing cache entry, and `size` is the entry's
    /// recorded size in bytes.
    ///
    /// `protos` is a map of prefetched `Directory` protos consulted during
    /// construction (see [`Self::prefetch_tree_protos`]); `prefetch_on_miss`
    /// is true only for root-level calls, which issue the tree's logical
    /// `GetTree` prefetch on a cold miss. Subtree flights pass the root's
    /// map down instead, so cache hits (root or subtree) never prefetch. A
    /// server may paginate that traversal across multiple RPCs.
    async fn get_or_create_entry<'a>(
        &'a self,
        digest: DigestInfo,
        dest_path: &Path,
        protos: Option<DirectoryProtos>,
        prefetch_on_miss: bool,
        lease: Option<&'a dyn DigestLease>,
        work: DirectoryWork<'a>,
    ) -> Result<(bool, u64, nl_fs::CodeFileList), Error> {
        self.maybe_log_summary();
        acquire_digest(lease, &digest);

        // Fast path: serve from an existing entry.
        if let Some((size, code_files)) = self
            .try_materialize_from_cache(&digest, dest_path, work.scope.as_ref())
            .await?
        {
            return Ok((true, size, code_files));
        }

        debug!(?digest, "Directory cache MISS");

        // Single-flight: only one task constructs a given digest at a time.
        // Concurrent callers for the same digest block on this per-digest
        // mutex; when the constructor finishes and inserts the entry, the
        // waiters wake, find it in the cache, and materialize their own
        // destination from the single shared cache entry. Root and subtree
        // flights for the same digest share one mutex, and the lock order is
        // deadlock-free by construction: a flight only ever waits on locks
        // of its strict descendants, and the content-addressed Merkle DAG is
        // acyclic.
        let construction_lock = {
            let mut locks = self.construction_locks.lock().await;
            locks
                .entry(digest)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = construction_lock.lock().await;

        // Run the construction/materialization under the per-digest guard,
        // then remove its lock from the map if no other callers are waiting.
        // Waiters must keep sharing this flight even if construction failed.
        let result = self
            .construct_and_materialize(digest, dest_path, protos, prefetch_on_miss, lease, work)
            .await;
        self.forget_construction_lock(&digest).await;
        result
    }

    /// Attempts to serve `digest` from an existing cache entry by hardlinking
    /// it to `dest_path`, returning the entry's recorded size on success.
    ///
    /// The entry is pinned (see [`EntryPin`]) across the unlocked
    /// `hardlink_directory_tree` so eviction cannot delete its tree
    /// mid-materialization; only the brief refcount/LRU bookkeeping runs
    /// under the cache lock (the READ lock — hits never serialize on the
    /// write lock).
    ///
    /// Returns `None` when the digest is not cached, or when the entry's
    /// on-disk tree failed to hardlink (missing/corrupt). In the failure
    /// case the dead entry has been invalidated (removed + tombstoned, so it
    /// cannot fail every future request forever) and the possibly partially
    /// populated destination cleared, so the caller can construct fresh.
    /// If another caller still holds the entry, return the error without
    /// invalidating it: that caller may be using its tree through a mount.
    async fn try_materialize_from_cache(
        &self,
        digest: &DigestInfo,
        dest_path: &Path,
        scope: Option<&Arc<DirectoryWorkScope>>,
    ) -> Result<Option<(u64, nl_fs::CodeFileList)>, Error> {
        let Some(PreparedDirectory {
            path: cache_path,
            size,
            pin,
            code_files,
        }) = self.acquire_entry(digest).await
        else {
            return Ok(None);
        };
        debug!(?digest, ?cache_path, "Directory cache HIT");
        match self
            .materialize(&cache_path, &code_files, dest_path, scope)
            .await
        {
            Ok(()) => {
                drop(pin);
                Ok(Some((size, code_files)))
            }
            Err(e) => {
                if !self.invalidate_entry(digest, &pin).await {
                    return Err(e).err_tip(|| "Cannot rebuild a directory while it is in use");
                }
                warn!(
                    ?digest,
                    error = ?e,
                    "Failed to hardlink from cache, invalidating entry and reconstructing"
                );
                drop(pin);
                // The failed walk may have partially populated the
                // destination; clear it so the reconstruction starts clean
                // (`hardlink_directory_tree` refuses an existing destination
                // and `create_file` fails on leftovers).
                Self::remove_tree_best_effort(dest_path).await;
                Ok(None)
            }
        }
    }

    /// The cache-miss body, run while holding the per-digest construction
    /// guard. Split out so `get_or_create_entry` can retire an unused
    /// construction lock after either success or failure.
    /// `protos` and `prefetch_on_miss` are documented on
    /// [`Self::get_or_create_entry`].
    async fn construct_and_materialize<'a>(
        &'a self,
        digest: DigestInfo,
        dest_path: &Path,
        protos: Option<DirectoryProtos>,
        prefetch_on_miss: bool,
        lease: Option<&'a dyn DigestLease>,
        work: DirectoryWork<'a>,
    ) -> Result<(bool, u64, nl_fs::CodeFileList), Error> {
        // Re-check: another task may have just constructed this digest while
        // we waited on the construction lock. If the entry turns out to be
        // damaged it is invalidated and we fall through to rebuild it fresh
        // (exactly once — we hold the construction lock).
        if let Some((size, code_files)) = self
            .try_materialize_from_cache(&digest, dest_path, work.scope.as_ref())
            .await?
        {
            return Ok((true, size, code_files));
        }

        let scope = work.scope.clone();
        let prepared = self
            .construct_entry(digest, protos, prefetch_on_miss, lease, work)
            .await?;
        self.materialize(
            prepared.path(),
            &prepared.code_files,
            dest_path,
            scope.as_ref(),
        )
        .await
        .err_tip(|| "Failed to hardlink newly cached directory")?;
        Ok((false, prepared.size, prepared.code_files.clone()))
    }

    /// Copies a cache entry's tree to `dest_path` the fastest way the
    /// filesystem allows, then, when that way was a clone, puts the entry's
    /// code files back as hardlinks: a clone is a new inode, and macOS
    /// assesses a library or script again for every new inode.
    async fn materialize(
        &self,
        cache_path: &Path,
        code_files: &nl_fs::CodeFileList,
        dest_path: &Path,
        scope: Option<&Arc<DirectoryWorkScope>>,
    ) -> Result<(), Error> {
        let method = hardlink_directory_tree_with_guard(
            cache_path,
            dest_path,
            scope.map(DirectoryWorkScope::register),
        )
        .await?;
        self.record_clone_method(method);
        if method != CloneMethod::Clonefile || code_files.is_empty() {
            return Ok(());
        }
        let (cache_path, dest_path) = (cache_path.to_owned(), dest_path.to_owned());
        let code_files = code_files.clone();
        let guard = scope.map(DirectoryWorkScope::register);
        let linked = nativelink_util::spawn_blocking!("directory_cache_link_code", move || {
            let _guard = guard;
            nl_fs::relink_cloned_code_files(&cache_path, &dest_path, &code_files)
        })
        .await
        .map_err(|e| make_err!(Code::Internal, "Linking code files panicked: {e:?}"))?;
        self.code_file_hardlinks
            .fetch_add(linked, Ordering::Relaxed);
        Ok(())
    }

    /// Constructs and publishes a pinned entry, without copying it elsewhere.
    async fn construct_entry<'a>(
        &'a self,
        digest: DigestInfo,
        protos: Option<DirectoryProtos>,
        prefetch_on_miss: bool,
        lease: Option<&'a dyn DigestLease>,
        work: DirectoryWork<'a>,
    ) -> Result<PreparedDirectory, Error> {
        // Construct the directory into a UNIQUE temp path first, then
        // atomically publish it to the canonical `cache_root/<digest>` path
        // via rename. Constructing at the canonical path directly would
        // poison the digest on failure: the partial tree left behind makes
        // every future construction of the digest fail on its leftovers —
        // and subtree digests are stable across builds, so one poisoned
        // popular subtree would fail every subsequent build.
        //
        // `construct_directory` returns the total tree size accumulated from
        // `FileNode.digest.size_bytes` as it builds — no post-hoc filesystem
        // walk is needed. It also sets every cache-entry directory's mode at
        // creation time (0o755), so no separate permission-fixup walk is
        // needed either.
        //
        // The cache entry's *files* are deliberately never chmod'd here:
        // non-executable files are hardlinks to FilesystemStore CAS blobs (see
        // `create_file`), and chmoding such a file mutates the inode shared
        // with the CAS and every other in-flight action that hardlinked the
        // same blob — the inode-corruption bug PR #2347 fixed.
        let cache_path = self.get_cache_path(&digest);
        // Root-level cold miss: prefetch the whole tree's `Directory` protos
        // with one logical `GetTree` traversal, following server pagination.
        // Subtree flights never prefetch — they inherit the root's map (or
        // `None`) through `protos` instead.
        let prefetched = if prefetch_on_miss {
            Box::pin(self.prefetch_tree_protos(digest)).await
        } else {
            None
        };
        let protos = prefetched.map(Arc::new).or(protos);
        let temp_path = self.allocate_scratch_path(TEMP_PREFIX);
        let scope = DirectoryWorkScope::new(work.scope);
        let work = DirectoryWork {
            sender: work.sender,
            scope: Some(scope.clone()),
        };
        let mut temp_guard = ScratchGuard::new(temp_path.clone(), scope.clone());
        let code_files = Arc::new(nl_fs::CodeFileCollector::new(&temp_path));
        let size = match self
            .construct_directory(digest, &temp_path, protos, lease, work, code_files.clone())
            .await
        {
            Ok(size) => size,
            Err(e) => {
                scope.wait().await;
                temp_guard.disarm();
                #[cfg(test)]
                let _ = SCRATCH_CLEANUP_STARTED.try_with(|started| started.notify_one());
                Self::remove_tree_best_effort(&temp_path).await;
                return Err(e);
            }
        };

        // Publish. A pre-existing canonical dir can only be crash leftovers
        // from a previous process that the startup sweep has not yet
        // removed: live entries are tracked in the map (this digest has no
        // entry — we hold its construction lock and just re-checked), and
        // eviction renames trees to tombstones under the cache write lock
        // before deleting them.
        Self::remove_tree_best_effort(&cache_path).await;
        temp_guard.disarm();
        if let Err(e) = fs::rename(&temp_path, &cache_path).await {
            Self::remove_tree_best_effort(&temp_path).await;
            return Err(e)
                .err_tip(|| format!("Failed to publish cache entry: {}", cache_path.display()));
        }

        // Insert into the cache. The in-memory map mutation and the
        // metadata-cheap tombstone renames of evicted victims run under the
        // write lock (see `tombstone_victims` for why the renames must);
        // the expensive filesystem deletion is dispatched off the lock so
        // eviction I/O never serializes other callers.
        //
        // Publish already pinned: a concurrent insertion must not evict the
        // tree before its caller has finished copying or mounting it. The
        // returned handle keeps the pin alive for the entire use.
        let code_files = Arc::try_unwrap(code_files)
            .map_err(|_| {
                make_err!(
                    Code::Internal,
                    "CodeFileCollector still retained after directory construction"
                )
            })?
            .finish();
        let ref_count = Arc::new(AtomicUsize::new(1));
        let pin = EntryPin {
            ref_count: Arc::clone(&ref_count),
        };
        let tombstones = {
            let mut cache = self.cache.write().await;
            let victims = self.evict_if_needed(size, &mut cache);
            let replaced = cache.insert(
                digest,
                CachedDirectoryMetadata {
                    path: cache_path.clone(),
                    size,
                    last_access: AtomicU64::new(unix_nanos_now()),
                    ref_count,
                    code_files: code_files.clone(),
                },
            );
            // Maintain the lock-free metric mirrors. A replaced entry cannot
            // happen (we hold the construction lock and just re-checked), but
            // account for it defensively so the mirrors can never drift.
            if let Some(old) = replaced {
                self.map_size_bytes.fetch_sub(old.size, Ordering::Relaxed);
            } else {
                self.map_entries.fetch_add(1, Ordering::Relaxed);
            }
            self.map_size_bytes.fetch_add(size, Ordering::Relaxed);
            self.tombstone_victims(victims).await
        };
        Self::dispatch_evictions(tombstones);

        Ok(PreparedDirectory {
            path: cache_path,
            size,
            pin,
            code_files,
        })
    }

    /// Removes a cache entry whose on-disk tree failed to materialize
    /// (missing or corrupt), renames the tree to a tombstone, and deletes it
    /// in the background — the same mechanism eviction uses. Without this, a
    /// damaged entry would stay in the map and fail every future request for
    /// its digest until it happened to be evicted.
    ///
    /// `pin` is the guard returned by `acquire_entry` for the failed
    /// attempt: invalidation is skipped if the map now holds a DIFFERENT
    /// entry for this digest (single-flight already rebuilt it), identified
    /// by refcount-handle pointer identity.
    /// Returns `false` if another caller still pins the entry.
    async fn invalidate_entry(&self, digest: &DigestInfo, pin: &EntryPin) -> bool {
        let tombstones = {
            let mut cache = self.cache.write().await;
            let is_same_entry = cache
                .get(digest)
                .is_some_and(|m| Arc::ptr_eq(&m.ref_count, &pin.ref_count));
            if !is_same_entry {
                return true;
            }
            // The failed materialization owns one pin. Other pins may belong
            // to mounted actions, whose source must not be renamed or deleted.
            // Holding the write lock prevents new pins during this check.
            if pin.ref_count.load(Ordering::SeqCst) > 1 {
                return false;
            }
            let Some(metadata) = cache.remove(digest) else {
                return true;
            };
            self.map_entries.fetch_sub(1, Ordering::Relaxed);
            self.map_size_bytes
                .fetch_sub(metadata.size, Ordering::Relaxed);
            self.tombstone_victims(vec![metadata.path]).await
        };
        Self::dispatch_evictions(tombstones);
        true
    }

    /// Best-effort `remove_dir_all` that treats `NotFound` as success and
    /// only warns on other failures. Used to clear partially populated
    /// destinations before a retry, partially built temp trees after a
    /// failed construction, and stale crash leftovers before publishing.
    async fn remove_tree_best_effort(path: &Path) {
        if let Err(e) = fs::remove_dir_all(path).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!(?path, error = ?e, "Failed to remove partial directory tree");
        }
    }

    /// Allocates a process-unique scratch path under `cache_root` (temp
    /// construction trees, eviction tombstones). Unique within the process
    /// via a monotonic counter; leftovers from previous processes are
    /// removed by the startup sweep in [`Self::new`].
    fn allocate_scratch_path(&self, prefix: &str) -> PathBuf {
        let seq = self.scratch_seq.fetch_add(1, Ordering::Relaxed);
        self.config.cache_root.join(format!("{prefix}{seq}"))
    }

    /// Renames each evicted tree to a unique tombstone path and returns the
    /// tombstones for background deletion.
    ///
    /// MUST be called while still holding the cache write lock that removed
    /// the victims from the map (or before the cache is shared, as in the
    /// startup sweep). That ordering is what makes eviction race-free
    /// against re-construction of an evicted digest: a constructor only
    /// constructs after a cache re-check, the re-check needs the read lock,
    /// so it is ordered after these renames — the background deletion can
    /// therefore never touch a canonical path a fresh construction publishes
    /// to. The rename itself is metadata-only and cheap; the expensive
    /// `remove_dir_all` still happens off-lock in the background.
    async fn tombstone_victims(&self, victims: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut tombstones = Vec::with_capacity(victims.len());
        for path in victims {
            let tombstone = self.allocate_scratch_path(TOMBSTONE_PREFIX);
            match fs::rename(&path, &tombstone).await {
                Ok(()) => tombstones.push(tombstone),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Already gone from disk; nothing to delete.
                }
                Err(e) => {
                    warn!(
                        ?path,
                        error = ?e,
                        "Failed to tombstone evicted directory, deleting in place"
                    );
                    tombstones.push(path);
                }
            }
        }
        tombstones
    }

    /// If `digest` is cached, pins it against eviction and returns a
    /// handle holding its on-disk path, recorded size, and the RAII pin.
    /// Runs under the cache READ lock — the refcount and LRU timestamp are
    /// atomics, so hits do not serialize on the write lock. The increment is
    /// race-free against eviction because eviction requires the write lock,
    /// which excludes every read-lock holder: an entry with an outstanding
    /// pin is always observed with a non-zero count by `evict_lru`.
    async fn acquire_entry(&self, digest: &DigestInfo) -> Option<PreparedDirectory> {
        let cache = self.cache.read().await;
        let metadata = cache.get(digest)?;
        metadata
            .last_access
            .store(unix_nanos_now(), Ordering::Relaxed);
        metadata.ref_count.fetch_add(1, Ordering::SeqCst);
        Some(PreparedDirectory {
            path: metadata.path.clone(),
            size: metadata.size,
            pin: EntryPin {
                ref_count: Arc::clone(&metadata.ref_count),
            },
            code_files: metadata.code_files.clone(),
        })
    }

    /// Removes an idle construction lock after the last caller finishes.
    /// Keep it mapped while another caller owns an `Arc`: after a failed
    /// construction that caller may retry before a cache entry exists, and
    /// giving new callers a different mutex would allow concurrent publication
    /// to the same path. The map lock prevents new clones during this check.
    async fn forget_construction_lock(&self, digest: &DigestInfo) {
        let mut locks = self.construction_locks.lock().await;
        // The map and this function's caller each own one strong reference.
        if locks
            .get(digest)
            .is_some_and(|lock| Arc::strong_count(lock) == 2)
        {
            locks.remove(digest);
        }
    }

    /// Constructs a directory from the CAS at the given path and returns the
    /// total size of the materialized tree in bytes.
    ///
    /// The size is accumulated from `FileNode.digest.size_bytes` in the
    /// `Directory` protos as the tree is built, rather than walking the
    /// filesystem afterwards with `fs::metadata` per file. Symlinks contribute
    /// nothing — a symlink's own inode is negligible and following it could
    /// double-count a file already counted via its `FileNode`.
    ///
    /// Each directory's final mode (0o755) is set at creation time, so no
    /// separate recursive permission pass is needed after construction.
    /// Prefetches every `Directory` proto of `root`'s tree with a logical
    /// `GetTree` traversal, following `next_page_token` when the server
    /// paginates it, and keys each proto by its re-computed digest (the
    /// responses carry protos, not digests). Returns `None` — meaning
    /// "use the per-level fetch path" — when the feature is disabled, the
    /// slow tier is not a `GrpcStore`, or the stream fails; a `Some` map
    /// may also be incomplete, which `construct_directory` tolerates by
    /// fetching any missing proto individually. One fetch permit covers
    /// the entire paginated traversal.
    async fn prefetch_tree_protos(
        &self,
        root: DigestInfo,
    ) -> Option<HashMap<DigestInfo, ProtoDirectory>> {
        if !self.config.experimental_get_tree_prefetch {
            return None;
        }
        let grpc_store = self
            .cas_store
            .slow_store()
            .downcast_ref::<GrpcStore>(None)?;
        let digest_hasher = opentelemetry::Context::current()
            .get::<DigestHasherFunc>()
            .map_or_else(default_digest_hasher_func, |v| *v);
        let result: Result<HashMap<DigestInfo, ProtoDirectory>, Error> = async {
            let _permit = self.acquire_fetch_permit().await?;
            let mut protos = HashMap::new();
            let mut page_token = String::new();
            loop {
                let mut stream = grpc_store
                    .get_tree(tonic::Request::new(GetTreeRequest {
                        instance_name: String::new(),
                        root_digest: Some(root.into()),
                        page_size: 0,
                        page_token,
                        digest_function: digest_hasher.proto_digest_func().into(),
                    }))
                    .await
                    .err_tip(|| "in prefetch_tree_protos")?
                    .into_inner();
                let mut next_page_token = String::new();
                while let Some(response) = stream
                    .message()
                    .await
                    .map_err(Error::from)
                    .err_tip(|| "reading GetTree stream in prefetch_tree_protos")?
                {
                    next_page_token = response.next_page_token;
                    for directory in response.directories {
                        // GetTree yields protos without digests; recompute with
                        // the caller's digest function so lookups match the
                        // digests embedded in parent directories.
                        let encoded = directory.encode_to_vec();
                        let mut hasher = digest_hasher.hasher();
                        hasher.update(&encoded);
                        protos.insert(hasher.finalize_digest(), directory);
                    }
                }
                if next_page_token.is_empty() {
                    break;
                }
                page_token = next_page_token;
            }
            Ok(protos)
        }
        .await;
        match result {
            Ok(protos) => {
                trace!(?root, protos = protos.len(), "GetTree prefetch complete");
                Some(protos)
            }
            Err(err) => {
                debug!(
                    ?err,
                    ?root,
                    "GetTree prefetch failed; using per-level fetches"
                );
                None
            }
        }
    }

    fn construct_directory<'a, 'b>(
        &'a self,
        digest: DigestInfo,
        dest_path: &'b Path,
        protos: Option<DirectoryProtos>,
        lease: Option<&'a dyn DigestLease>,
        work: DirectoryWork<'a>,
        code_files: Arc<nl_fs::CodeFileCollector>,
    ) -> Pin<Box<dyn Future<Output = Result<u64, Error>> + Send + 'b>>
    where
        'a: 'b,
    {
        Box::pin(async move {
            let scope = DirectoryWorkScope::new(work.scope.clone());
            let work = DirectoryWork {
                sender: work.sender,
                scope: Some(scope.clone()),
            };
            debug!(?digest, ?dest_path, "Constructing directory");
            // The root is reserved by `get_or_create_entry`; child digests are
            // reserved before their recursive futures are queued below.

            // Use the prefetched proto when available; otherwise fetch it
            // (permit held only for the fetch). A prefetch-map miss (e.g.
            // an incomplete GetTree response) degrades to the fetch path.
            let prefetched = protos.as_ref().and_then(|map| map.get(&digest));
            let directory: ProtoDirectory = if let Some(directory) = prefetched {
                directory.clone()
            } else {
                let _permit = self.acquire_fetch_permit().await?;
                get_and_decode_digest(self.cas_store.as_ref(), digest.into())
                    .await
                    .err_tip(|| format!("Failed to fetch directory digest: {digest:?}"))?
            };

            // Create the destination directory. It must be writable while it
            // is being populated; 0o755 is its final mode too, so set it now
            // (umask-independent) — no post-construction permission walk.
            Self::create_dir_writable(dest_path, &scope).await?;

            let mut total_size: u64 = 0;
            for file in &directory.files {
                if let Some(file_digest) = &file.digest {
                    // size_bytes is non-negative; clamp defensively.
                    total_size += u64::try_from(file_digest.size_bytes).unwrap_or(0);
                    if let Ok(file_digest) = DigestInfo::try_from(file_digest) {
                        acquire_digest(lease, &file_digest);
                    }
                }
            }

            // Materialize all nodes of this directory level concurrently,
            // sharing one concurrency budget — the same shape as
            // `download_to_directory`. Every file that is not in the fast
            // tier pays a full slow-store round trip, so awaiting nodes
            // sequentially serializes N round trips and dominates cold-cache
            // construction time for large trees. Futures yield the subtree
            // size they materialized (0 for files, whose sizes are already
            // summed from their digests above, and for symlinks).
            let mut node_futures: Vec<BoxFuture<'_, Result<u64, Error>>> = Vec::with_capacity(
                directory.files.len() + directory.directories.len() + directory.symlinks.len(),
            );
            for file in &directory.files {
                let scope = scope.clone();
                let code_files = code_files.clone();
                node_futures.push(Box::pin(async move {
                    LEAF_SCOPE
                        .scope(scope, self.create_file(dest_path, file, &code_files))
                        .await
                        .map(|()| 0)
                }));
            }
            for dir_node in &directory.directories {
                if let Some(dir_digest) = &dir_node.digest
                    && let Ok(dir_digest) = DigestInfo::try_from(dir_digest)
                {
                    acquire_digest(lease, &dir_digest);
                }
                let parent = dest_path.to_owned();
                let dir_node = dir_node.clone();
                let protos = protos.clone();
                let work = work.clone();
                let scope = scope.clone();
                let code_files = code_files.clone();
                node_futures.push(Box::pin(async move {
                    let (mut response, result) = oneshot::channel();
                    let child_work = work.clone();
                    let guard = scope.register();
                    work.sender
                        .send(Box::pin(async move {
                            let _guard = guard;
                            tokio::select! {
                                biased;
                                () = response.closed() => {},
                                value = self.create_subdirectory(
                                    &parent,
                                    &dir_node,
                                    protos,
                                    lease,
                                    child_work,
                                    code_files,
                                ) => {
                                    drop(response.send(value));
                                },
                            }
                        }))
                        .map_err(|_| make_err!(Code::Internal, "directory work queue closed"))?;
                    result
                        .await
                        .map_err(|_| make_err!(Code::Internal, "directory work cancelled"))?
                }));
            }
            for symlink in &directory.symlinks {
                let scope = scope.clone();
                node_futures.push(Box::pin(async move {
                    LEAF_SCOPE
                        .scope(scope, self.create_symlink(dest_path, symlink))
                        .await
                        .map(|()| 0)
                }));
            }
            let children = futures::stream::iter(node_futures)
                .buffer_unordered(CONSTRUCT_DIRECTORY_CONCURRENCY)
                .try_fold(0u64, |acc, size| async move { Ok(acc + size) })
                .await;
            // An error drops sibling receivers; wait until their queued work
            // and all descendants have actually stopped before cleanup.
            scope.wait().await;
            total_size += children?;

            Ok(total_size)
        })
    }

    /// Creates `dir` (and any missing parents) and sets its mode to 0o755 so
    /// that it is writable while the cache entry is being populated and stays
    /// at a stable, umask-independent final mode afterwards.
    async fn create_dir_writable(dir: &Path, scope: &Arc<DirectoryWorkScope>) -> Result<(), Error> {
        let dir = dir.to_owned();
        let guard = scope.register();
        background_spawn!("create_cache_directory", async move {
            let _guard = guard;
            fs::create_dir_all(&dir)
                .await
                .err_tip(|| format!("Failed to create directory: {}", dir.display()))?;
            nl_fs::ensure_dir_writable_mode(dir).await
        })
        .await
        .err_tip(|| "Directory creation task failed")?
    }

    /// Creates a file from a `FileNode` inside a cache entry.
    ///
    /// The fast path hardlinks the `FilesystemStore` CAS blob directly into the
    /// cache entry — zero-copy, metadata-only — exactly like
    /// `download_to_directory`. A hardlinked file shares its inode with the CAS
    /// store (and every other action that hardlinked the same blob), so it MUST
    /// NOT be chmod'd: doing so is the inode-corruption bug PR #2347 fixed.
    ///
    /// This imposes two correctness rules, both handled here:
    ///  * Executable files (`FileNode.is_executable`) need the `+x` bit, which
    ///    cannot be applied to a shared CAS inode. They are given their own
    ///    private inode and then chmod'd — never hardlinked. That inode is
    ///    a fetch+write copy, or, on macOS with
    ///    `experimental_clone_executables`, an APFS `clonefile(2)` clone of
    ///    the CAS blob (its own mode, copy-on-write data, nothing read or
    ///    written) with the copy as the fallback whenever a clone fails.
    ///  * If the blob is not locally hardlinkable (the fast tier is not a
    ///    `FilesystemStore`, or the blob is not present in it / was evicted),
    ///    fall back to fetch+write for that file rather than failing.
    async fn create_file(
        &self,
        parent: &Path,
        file_node: &FileNode,
        code_files: &nl_fs::CodeFileCollector,
    ) -> Result<(), Error> {
        if self.hardlink_code_files && file_node.is_executable {
            match self
                .try_create_shared_executable_code_file(parent, file_node)
                .await?
            {
                SharedExecutableOutcome::Linked(file_path) => {
                    code_files.push(&file_path);
                    return Ok(());
                }
                SharedExecutableOutcome::NotCode => {
                    return self.create_file_inode(parent, file_node).await;
                }
                SharedExecutableOutcome::FallbackCopy { known_code } => {
                    self.create_file_inode(parent, file_node).await?;
                    let file_path = parent.join(&file_node.name);
                    let is_code = match known_code {
                        Some(is_code) => is_code,
                        None => self.is_code_file(file_node, &file_path).await?,
                    };
                    if is_code {
                        code_files.push(&file_path);
                    }
                    return Ok(());
                }
            }
        }
        self.create_file_inode(parent, file_node).await?;
        if self.hardlink_code_files {
            let file_path = parent.join(&file_node.name);
            if self.is_code_file(file_node, &file_path).await? {
                code_files.push(&file_path);
            }
        }
        Ok(())
    }

    fn is_private_inode_library(&self, file_name: &str) -> bool {
        self.config
            .private_inode_libraries
            .iter()
            .any(|name| name == file_name)
    }

    /// Whether an action should reach this file of an entry by hardlink; see
    /// [`nl_fs::CodeFileCollector`]. Reads the start of each distinct blob once.
    async fn is_code_file(&self, file_node: &FileNode, file_path: &Path) -> Result<bool, Error> {
        if self.is_private_inode_library(&file_node.name) {
            return Ok(false);
        }
        let Some(digest) = file_node
            .digest
            .as_ref()
            .and_then(|digest| DigestInfo::try_from(digest).ok())
        else {
            return Ok(false);
        };
        if is_zero_digest(digest) {
            return Ok(false);
        }
        if let Some(is_code) = self.code_digests.get(&digest) {
            return Ok(is_code);
        }
        let path = file_path.to_owned();
        let guard = LEAF_SCOPE.try_with(DirectoryWorkScope::register).ok();
        let is_code = nativelink_util::spawn_blocking!("directory_cache_classify", move || {
            let _guard = guard;
            nl_fs::is_shareable_code(&mut std::fs::File::open(&path)?)
        })
        .await
        .map_err(|e| make_err!(Code::Internal, "Classifying a file panicked: {e:?}"))?
        .err_tip(|| format!("Failed to read the start of {}", file_path.display()))?;
        self.code_digests.insert(digest, is_code);
        Ok(is_code)
    }

    /// For an executable file when `experimental_hardlink_code_files` is
    /// enabled, classifies the blob in the fast store and links its shared
    /// `0o555` executable variant directly into the cache entry before falling
    /// back to `create_file_inode`. This avoids writing a throwaway private
    /// copy only to replace it immediately when `experimental_clone_executables`
    /// is off, and keeps `ExecutableSource::Private` (Mach-O main executables)
    /// and `private_inode_libraries` on private inodes.
    async fn try_create_shared_executable_code_file(
        &self,
        parent: &Path,
        file_node: &FileNode,
    ) -> Result<SharedExecutableOutcome, Error> {
        if self.is_private_inode_library(&file_node.name) {
            return Ok(SharedExecutableOutcome::NotCode);
        }
        let Some(digest) = file_node
            .digest
            .as_ref()
            .and_then(|digest| DigestInfo::try_from(digest).ok())
        else {
            return Ok(SharedExecutableOutcome::NotCode);
        };
        if is_zero_digest(digest) {
            return Ok(SharedExecutableOutcome::NotCode);
        }
        let Some(filesystem_store) = &self.filesystem_store else {
            return Ok(SharedExecutableOutcome::FallbackCopy { known_code: None });
        };

        let populated_fast_store = match self.code_digests.get(&digest) {
            Some(false) => return Ok(SharedExecutableOutcome::NotCode),
            Some(true) => false,
            None => {
                match self
                    .with_cas_blob_path_locked(
                        filesystem_store,
                        &digest,
                        "classify",
                        move |src| async move {
                            nativelink_util::spawn_blocking!(
                                "directory_cache_classify",
                                move || nl_fs::is_shareable_code(&mut std::fs::File::open(&src)?)
                            )
                            .await
                            .map_err(|e| {
                                make_err!(Code::Internal, "Classifying a file panicked: {e:?}")
                            })?
                            .err_tip(|| "Failed to read the start of CAS blob")
                        },
                    )
                    .await
                {
                    Ok(is_code) => {
                        self.code_digests.insert(digest, is_code);
                        if !is_code {
                            return Ok(SharedExecutableOutcome::NotCode);
                        }
                        true
                    }
                    Err(error) if error.code == Code::NotFound => {
                        trace!(
                            ?digest,
                            "Blob not in the fast store for classification, falling back"
                        );
                        return Ok(SharedExecutableOutcome::FallbackCopy { known_code: None });
                    }
                    Err(error) => return Err(error),
                }
            }
        };

        if !populated_fast_store {
            let _permit = self.acquire_fetch_permit().await?;
            if let Err(error) = self
                .cas_store
                .populate_fast_store(StoreKey::Digest(digest))
                .await
            {
                trace!(
                    ?digest,
                    ?error,
                    "Blob not in the fast store, falling back to private copy"
                );
                return Ok(SharedExecutableOutcome::FallbackCopy {
                    known_code: Some(true),
                });
            }
        }

        let variant = match filesystem_store.get_executable_source(&digest).await {
            Ok(ExecutableSource::Shared(variant)) => variant,
            Ok(ExecutableSource::Private(_)) => {
                return Ok(SharedExecutableOutcome::NotCode);
            }
            Err(error) => {
                trace!(
                    ?digest,
                    ?error,
                    "No executable variant, falling back to private copy"
                );
                return Ok(SharedExecutableOutcome::FallbackCopy {
                    known_code: Some(true),
                });
            }
        };

        let file_path = parent.join(&file_node.name);
        if let Err(error) = leaf_io(nl_fs::hard_link(variant, file_path.clone())).await {
            trace!(
                ?digest,
                ?error,
                "Variant not linkable, falling back to private copy"
            );
            return Ok(SharedExecutableOutcome::FallbackCopy {
                known_code: Some(true),
            });
        }
        Ok(SharedExecutableOutcome::Linked(file_path))
    }

    async fn create_file_inode(&self, parent: &Path, file_node: &FileNode) -> Result<(), Error> {
        let file_path = parent.join(&file_node.name);
        let digest = DigestInfo::try_from(
            file_node
                .digest
                .clone()
                .ok_or_else(|| make_err!(Code::InvalidArgument, "File node missing digest"))?,
        )
        .err_tip(|| "Invalid file digest")?;

        trace!(?file_path, ?digest, "Creating file");

        // Zero-byte files (digest af1349b9...-0) are not stored in
        // FilesystemStore / many CAS backends, so fetching here returns
        // NotFound. In Bazel-style trees these show up frequently as empty
        // marker / config files (.linksearchpaths, empty .env, .toml, etc.),
        // and a single failure aborts the whole DirectoryCache construction.
        // Short-circuit and write the empty file directly.
        if is_zero_digest(digest) {
            let dst = file_path.clone();
            let executable = file_node.is_executable;
            leaf_io(async move {
                fs::write(&dst, b"").await?;
                nl_fs::set_empty_input_file_mode(dst, executable).await
            })
            .await
            .err_tip(|| format!("Failed to create empty file: {}", file_path.display()))?;
            return Ok(());
        }

        // Executable files need their own inode to carry the +x bit without
        // mutating the shared CAS blob — clone or copy, never hardlink.
        if file_node.is_executable {
            if self.clone_executables
                && let Some(filesystem_store) = &self.filesystem_store
            {
                match self
                    .clone_cas_blob_executable(filesystem_store, &digest, &file_path)
                    .await
                {
                    Ok(()) => {
                        self.executable_clone_hits.fetch_add(1, Ordering::Relaxed);
                        return Ok(());
                    }
                    // The blob left the filesystem tier, it carries
                    // metadata a copy would not, ... — not fatal: a
                    // failed clone normally leaves nothing behind, and the
                    // copy below builds the same file the way it always
                    // has. `executable_clone_misses` makes a clone that
                    // always fails visible.
                    Err(e) => {
                        self.executable_clone_misses.fetch_add(1, Ordering::Relaxed);
                        // A rejected clone that could not be removed is
                        // still in the way, and the copy cannot be written
                        // over it. A file that was there before the clone
                        // (AlreadyExists) is not ours, and the copy
                        // overwrites it as it always has.
                        if e.code != Code::AlreadyExists
                            && fs::symlink_metadata(&file_path).await.is_ok()
                        {
                            return Err(e.append(format!(
                                "{} is left behind, so the file cannot be copied there instead",
                                file_path.display()
                            )));
                        }
                        trace!(
                            ?digest,
                            ?file_path,
                            error = ?e,
                            "CAS blob not cloneable, copying instead"
                        );
                    }
                }
            }
            return self.copy_file_to(&digest, &file_path, true).await;
        }

        // Non-executable file: try to hardlink the CAS blob directly.
        if let Some(filesystem_store) = &self.filesystem_store {
            match self
                .hardlink_cas_blob(filesystem_store, &digest, &file_path)
                .await
            {
                Ok(()) => return Ok(()),
                Err(e) if e.code == Code::NotFound => {
                    // The blob is not in the filesystem tier (e.g. it lives
                    // only in the slow store, or was evicted). Fall through
                    // to fetch+write rather than failing the whole build.
                    trace!(
                        ?digest,
                        ?file_path,
                        "CAS blob not locally hardlinkable, copying instead"
                    );
                }
                Err(e) => return Err(e),
            }
        }

        // Fallback: fetch the blob and write a private copy. Non-executable,
        // but still made read-only (0o444) by copy_file_to so the materialized
        // input is immutable like the hardlink path.
        self.copy_file_to(&digest, &file_path, false).await
    }

    /// Hardlinks the `FilesystemStore` CAS blob for `digest` into `file_path`.
    /// Mirrors `download_to_directory`: populate the fast store, resolve the
    /// blob's on-disk path under the entry lock, then `fs::hard_link`.
    ///
    /// Returns a `NotFound` error if the blob is not present in the filesystem
    /// tier; callers fall back to fetch+write in that case.
    async fn hardlink_cas_blob(
        &self,
        filesystem_store: &FilesystemStore,
        digest: &DigestInfo,
        file_path: &Path,
    ) -> Result<(), Error> {
        let file_path = file_path.to_path_buf();
        self.with_cas_blob_path_locked(
            filesystem_store,
            digest,
            "hardlink",
            move |src| async move {
                leaf_io(nl_fs::hard_link(src, file_path.clone()))
                    .await
                    .err_tip(|| {
                        format!(
                            "Failed to hardlink CAS blob into cache entry: {}",
                            file_path.display()
                        )
                    })
            },
        )
        .await
    }

    /// Runs `materialize` on the on-disk path of the `FilesystemStore` CAS
    /// blob for `digest`, for `hardlink_cas_blob` and
    /// `clone_cas_blob_executable` alike, so the eviction-race discipline
    /// lives in one place: the blob is first populated into the fast tier
    /// (which may fetch from the slow store, so it holds a fetch permit),
    /// then its path is resolved and used under the entry lock, so an
    /// eviction cannot move it while `materialize` runs.
    ///
    /// Returns a `NotFound` error if the blob is not present in the
    /// filesystem tier; `purpose` names the use in that error.
    async fn with_cas_blob_path_locked<T, Fut, F>(
        &self,
        filesystem_store: &FilesystemStore,
        digest: &DigestInfo,
        purpose: &'static str,
        materialize: F,
    ) -> Result<T, Error>
    where
        Fut: Future<Output = Result<T, Error>> + Send,
        F: FnOnce(std::ffi::OsString) -> Fut + Send,
    {
        {
            let _permit = self.acquire_fetch_permit().await?;
            self.cas_store
                .populate_fast_store(StoreKey::Digest(*digest))
                .await
                .err_tip(|| format!("Failed to populate fast store for {digest}"))?;
        }

        filesystem_store
            .get_file_entry_for_digest(digest)
            .await
            .err_tip(|| format!("Resolving CAS file entry for {purpose}"))?
            .get_file_path_locked(materialize)
            .await
    }

    /// Gives the executable `digest` its private `0o555` inode at `file_path`
    /// by cloning the `FilesystemStore` CAS blob with APFS `clonefile(2)`
    /// instead of fetching it into memory and writing it back out.
    ///
    /// A clone is a new inode that shares the blob's data blocks
    /// copy-on-write, so its chmod lands on the clone alone and the shared
    /// `0o444` CAS inode is never touched — the same guarantee
    /// `copy_file_to` gives, without reading or writing the file's bytes.
    /// The blob's path is resolved and cloned under the entry lock, exactly
    /// like `hardlink_cas_blob`, so an eviction cannot move it mid-clone.
    /// A clone that would carry more than the blob's bytes (extended
    /// attributes, BSD file flags) is discarded; see `clone_file_pristine`.
    ///
    /// The clone keeps the blob's mtime, as the hardlink of a
    /// non-executable file does.
    ///
    /// Any error means "not cloneable" and normally leaves nothing at
    /// `file_path`, and callers fall back to `copy_file_to`; a rejected
    /// clone that could not be removed is the exception, which `create_file`
    /// checks for.
    async fn clone_cas_blob_executable(
        &self,
        filesystem_store: &FilesystemStore,
        digest: &DigestInfo,
        file_path: &Path,
    ) -> Result<(), Error> {
        let dst = file_path.to_path_buf();
        self.with_cas_blob_path_locked(filesystem_store, digest, "clone", move |src| async move {
            leaf_io(async move {
                clone_file_pristine(Path::new(&src), &dst, 0o555)
                    .await
                    .map_err(Into::into)
            })
            .await
            .err_tip(|| {
                format!(
                    "Failed to clone CAS blob into cache entry: {}",
                    file_path.display()
                )
            })
        })
        .await
    }

    /// Fetches the blob for `digest` from the CAS and writes a private copy at
    /// `file_path`, then chmods it read-only (`0o555` when `executable`, else
    /// `0o444`). This is safe because the copy has its own inode, unshared with
    /// the CAS, so the chmod cannot mutate a shared blob.
    async fn copy_file_to(
        &self,
        digest: &DigestInfo,
        file_path: &Path,
        executable: bool,
    ) -> Result<(), Error> {
        let data = {
            let _permit = self.acquire_fetch_permit().await?;
            self.cas_store
                .get_part_unchunked(StoreKey::Digest(*digest), 0, None)
                .await
                .err_tip(|| format!("Failed to fetch file: {}", file_path.display()))?
        };

        let dst = file_path.to_owned();
        leaf_io(async move {
            fs::write(&dst, data.as_ref()).await?;
            nl_fs::set_file_mode_readonly(dst, executable).await
        })
        .await
        .err_tip(|| format!("Failed to write file: {}", file_path.display()))?;

        self.file_copy_hits.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Creates a subdirectory from a `DirectoryNode`, returning the total size
    /// of the subtree it materializes.
    ///
    /// With `experimental_subtree_caching` enabled, the subtree is looked up
    /// in (and inserted into) the cache by its own `Directory` digest, so a
    /// subtree already constructed under any previous root is one
    /// `hardlink_directory_tree` call instead of a full recursive rebuild.
    /// When disabled (the default), the subtree is always constructed
    /// directly under the parent with no cache interaction — today's
    /// behavior, unchanged.
    async fn create_subdirectory<'a>(
        &'a self,
        parent: &Path,
        dir_node: &DirectoryNode,
        protos: Option<DirectoryProtos>,
        lease: Option<&'a dyn DigestLease>,
        work: DirectoryWork<'a>,
        code_files: Arc<nl_fs::CodeFileCollector>,
    ) -> Result<u64, Error> {
        let dir_path = parent.join(&dir_node.name);
        let digest =
            DigestInfo::try_from(dir_node.digest.clone().ok_or_else(|| {
                make_err!(Code::InvalidArgument, "Directory node missing digest")
            })?)
            .err_tip(|| "Invalid directory digest")?;

        trace!(?dir_path, ?digest, "Creating subdirectory");

        if self.config.experimental_subtree_caching {
            // Subtree caching: look the subtree up in (and insert it into)
            // the cache by its own digest through the same core flow root
            // materializations use. REAPI `Directory` nodes are
            // content-addressed, so a subtree digest seen under one root is
            // byte-identical wherever else it appears; construction recurses
            // through this method, so nested subtrees get their own entries
            // too (leaf-level reuse).
            let (hit, _size, subtree_code_files) = self
                .get_or_create_entry(digest, &dir_path, protos, false, lease, work)
                .await?;
            // The subtree's code files are now links to its own entry's
            // inodes; an action reaches them through this entry the same way.
            code_files.extend_from_subtree(&dir_path, &subtree_code_files);
            let counter = if hit {
                &self.subtree_hits
            } else {
                &self.subtree_misses
            };
            counter.fetch_add(1, Ordering::Relaxed);
            // The child's cache entry owns its bytes: contribute 0 to the
            // parent's recorded size, so an entry's size covers only bytes
            // not owned by a descendant entry and the sum over the map
            // approximates unique materialized bytes. Counting the real
            // subtree size here instead would tally every file once per
            // ancestor level (~depth-fold inflation of `max_size_bytes`
            // pressure) and make the cache self-defeat via phantom
            // evictions.
            return Ok(0);
        }

        // Recursively construct subdirectory
        self.construct_directory(digest, &dir_path, protos, lease, work, code_files)
            .await
    }

    /// Creates a symlink from a `SymlinkNode`
    async fn create_symlink(&self, parent: &Path, symlink: &SymlinkNode) -> Result<(), Error> {
        let link_path = parent.join(&symlink.name);
        let target = Path::new(&symlink.target);

        trace!(?link_path, ?target, "Creating symlink");

        leaf_io(nl_fs::symlink(target.to_owned(), link_path.clone()))
            .await
            .err_tip(|| format!("Failed to create symlink: {}", link_path.display()))?;

        Ok(())
    }

    /// Selects and removes victim entries from the in-memory `cache` map until
    /// it is within the entry-count and size budgets, and returns the on-disk
    /// paths of the removed entries.
    ///
    /// This is a pure in-memory operation — it does NO filesystem I/O and is
    /// not `async`. The caller runs it under the cache write lock and then,
    /// after releasing the lock, dispatches the returned paths for deletion
    /// via [`Self::dispatch_evictions`]. Keeping eviction's `remove_dir_all`
    /// off the write lock prevents one caller's eviction I/O from serializing
    /// every other concurrent `get_or_create`.
    fn evict_if_needed(
        &self,
        incoming_size: u64,
        cache: &mut HashMap<DigestInfo, CachedDirectoryMetadata>,
    ) -> Vec<PathBuf> {
        let mut evicted_paths = Vec::new();

        // Check entry count
        while cache.len() >= self.config.max_entries {
            let Some((e_size, path)) = Self::evict_lru(cache) else {
                // nothing evictable (all entries pinned) — have to exit
                warn!(
                    current_items = cache.len(),
                    max_entries = self.config.max_entries,
                    "Unable to evict anything from directory_cache, will exceed max entries"
                );
                break;
            };
            self.evictions.fetch_add(1, Ordering::Relaxed);
            self.map_entries.fetch_sub(1, Ordering::Relaxed);
            self.map_size_bytes.fetch_sub(e_size, Ordering::Relaxed);
            evicted_paths.push(path);
        }

        // Check total size
        if self.config.max_size_bytes > 0 {
            let current_size: u64 = cache.values().map(|m| m.size).sum();
            let mut size_after = current_size + incoming_size;

            while size_after > self.config.max_size_bytes {
                let Some((e_size, path)) = Self::evict_lru(cache) else {
                    // nothing evictable (all entries pinned) — have to exit
                    warn!(
                        size_after,
                        max_size_bytes = self.config.max_size_bytes,
                        "Unable to evict anything from directory_cache, will exceed max size"
                    );
                    break;
                };
                self.evictions.fetch_add(1, Ordering::Relaxed);
                self.map_entries.fetch_sub(1, Ordering::Relaxed);
                self.map_size_bytes.fetch_sub(e_size, Ordering::Relaxed);
                size_after -= e_size;
                evicted_paths.push(path);
            }
        }

        evicted_paths
    }

    /// Removes the least-recently-used unpinned entry from the in-memory map
    /// and returns its `(size, path)`. Entries with `ref_count > 0` are
    /// in-flight materializations and are never selected — their on-disk tree
    /// must not be deleted while a caller is hardlinking from it.
    ///
    /// Pure in-memory; the actual filesystem deletion is the caller's job.
    fn evict_lru(
        cache: &mut HashMap<DigestInfo, CachedDirectoryMetadata>,
    ) -> Option<(u64, PathBuf)> {
        let to_evict = cache
            .iter()
            .filter(|(_, m)| m.ref_count.load(Ordering::SeqCst) == 0)
            .min_by_key(|(_, m)| m.last_access.load(Ordering::Relaxed))
            .map(|(digest, _)| *digest)?;
        let metadata = cache.remove(&to_evict)?;
        debug!(
            digest = ?to_evict,
            size = metadata.size,
            "Evicting cached directory"
        );
        Some((metadata.size, metadata.path))
    }

    /// Dispatches filesystem deletion of evicted cache-entry trees onto a
    /// background task, so eviction I/O never runs under the cache write lock.
    ///
    /// Each tree's directories are chmod'd writable first
    /// (`set_dir_writable_recursive`) — never its files: a cache-entry file
    /// shares an inode with the `FilesystemStore` CAS blob and every action
    /// that hardlinked it, so chmoding it would corrupt that shared inode (the
    /// PR #2347 bug). Directory write permission alone is sufficient to unlink
    /// files on unix.
    fn dispatch_evictions(paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        background_spawn!("directory_cache_evict", async move {
            for path in paths {
                match fs::metadata(&path).await {
                    Err(_) => {
                        // Already gone (e.g. a prior cleanup, or the cache
                        // root was torn down). Nothing to do, not an error.
                        continue;
                    }
                    Ok(metadata) if !metadata.is_dir() => {
                        // Stray file (only plausible from an orphan sweep of
                        // a polluted cache root).
                        if let Err(e) = fs::remove_file(&path).await {
                            warn!(?path, error = ?e, "Failed to remove evicted file from disk");
                        }
                        continue;
                    }
                    Ok(_) => {}
                }
                if let Err(e) = set_dir_writable_recursive(&path).await {
                    warn!(
                        ?path,
                        error = ?e,
                        "Unable to mark evicted directory writable, removal may fail"
                    );
                }
                if let Err(e) = fs::remove_dir_all(&path).await {
                    warn!(
                        ?path,
                        error = ?e,
                        "Failed to remove evicted directory from disk"
                    );
                }
            }
        });
    }

    /// Gets the cache path for a digest
    fn get_cache_path(&self, digest: &DigestInfo) -> PathBuf {
        self.config.cache_root.join(format!("{digest}"))
    }

    /// Returns cache statistics
    pub async fn stats(&self) -> CacheStats {
        let cache = self.cache.read().await;
        let total_size: u64 = cache.values().map(|m| m.size).sum();
        let in_use = cache
            .values()
            .filter(|m| m.ref_count.load(Ordering::SeqCst) > 0)
            .count();

        CacheStats {
            entries: cache.len(),
            total_size_bytes: total_size,
            in_use_entries: in_use,
            clonefile_hits: self.clonefile_hits.load(Ordering::Relaxed),
            hardlink_hits: self.hardlink_hits.load(Ordering::Relaxed),
            executable_clone_hits: self.executable_clone_hits.load(Ordering::Relaxed),
            code_file_hardlinks: self.code_file_hardlinks.load(Ordering::Relaxed),
            executable_clone_misses: self.executable_clone_misses.load(Ordering::Relaxed),
            file_copy_hits: self.file_copy_hits.load(Ordering::Relaxed),
            subtree_hits: self.subtree_hits.load(Ordering::Relaxed),
            subtree_misses: self.subtree_misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }
}

impl MetricsComponent for DirectoryCache {
    fn publish(
        &self,
        _kind: MetricKind,
        field_metadata: MetricFieldData,
    ) -> Result<MetricPublishKnownKindData, nativelink_metric::Error> {
        let _enter = group!(field_metadata.name).entered();
        publish!(
            "clonefile_hits",
            &self.clonefile_hits,
            MetricKind::Counter,
            "Materializations that used APFS clonefile(2) (macOS only)"
        );
        publish!(
            "hardlink_hits",
            &self.hardlink_hits,
            MetricKind::Counter,
            "Materializations that used per-file hardlinks"
        );
        publish!(
            "executable_clone_hits",
            &self.executable_clone_hits,
            MetricKind::Counter,
            "Executable files cloned from the CAS blob with APFS clonefile(2) (macOS only)"
        );
        publish!(
            "code_file_hardlinks",
            &self.code_file_hardlinks,
            MetricKind::Counter,
            "Libraries and scripts hardlinked from a cache entry into a cloned tree (macOS only)"
        );
        publish!(
            "executable_clone_misses",
            &self.executable_clone_misses,
            MetricKind::Counter,
            "Executable files whose clone failed and that were copied instead (macOS only)"
        );
        publish!(
            "file_copy_hits",
            &self.file_copy_hits,
            MetricKind::Counter,
            "Files fetched and written as a full private copy"
        );
        publish!(
            "subtree_hits",
            &self.subtree_hits,
            MetricKind::Counter,
            "Subtree materializations served from the cache (experimental_subtree_caching)"
        );
        publish!(
            "subtree_misses",
            &self.subtree_misses,
            MetricKind::Counter,
            "Subtree materializations that had to be constructed (experimental_subtree_caching)"
        );
        publish!(
            "evictions",
            &self.evictions,
            MetricKind::Counter,
            "Cache entries removed by LRU eviction (high rate = cache thrash)"
        );
        publish!(
            "entries",
            &self.map_entries,
            MetricKind::Default,
            "Current number of cached directory entries"
        );
        publish!(
            "total_size_bytes",
            &self.map_size_bytes,
            MetricKind::Default,
            "Current recorded size of all cached entries in bytes"
        );
        Ok(MetricPublishKnownKindData::Component)
    }
}

/// Statistics about the directory cache
#[derive(Debug, Clone, Copy)]
pub struct CacheStats {
    pub entries: usize,
    pub total_size_bytes: u64,
    pub in_use_entries: usize,
    /// Materializations that used APFS `clonefile(2)` (macOS).
    pub clonefile_hits: u64,
    /// Materializations that used per-file `fs::hard_link`.
    pub hardlink_hits: u64,
    /// Executable files cloned from the CAS blob with APFS `clonefile(2)`
    /// (macOS).
    pub executable_clone_hits: u64,
    /// Libraries and scripts hardlinked from a cache entry into a cloned
    /// tree (macOS, with `experimental_hardlink_code_files`).
    pub code_file_hardlinks: u64,
    /// Executable files whose clone failed and that were copied instead
    /// (macOS).
    pub executable_clone_misses: u64,
    /// Files fetched and written as a full private copy.
    pub file_copy_hits: u64,
    /// Subtree materializations served from the cache by digest. Always zero
    /// unless `experimental_subtree_caching` is enabled.
    pub subtree_hits: u64,
    /// Subtree constructions not servable from the cache. Always zero unless
    /// `experimental_subtree_caching` is enabled.
    pub subtree_misses: u64,
    /// Entries removed by LRU eviction. A high rate relative to hits means
    /// the cache is thrashing and `max_entries`/`max_size_bytes` should be
    /// raised.
    pub evictions: u64,
}

#[cfg(test)]
mod tests {
    use nativelink_config::stores::{
        FastSlowSpec, FilesystemSpec, MemorySpec, StoreDirection, StoreSpec,
    };
    use nativelink_macro::nativelink_test;
    use nativelink_store::memory_store::MemoryStore;
    use nativelink_util::store_trait::Store;
    use prost::Message;
    use tempfile::TempDir;

    use super::*;

    #[nativelink_test]
    async fn dropping_deep_work_scopes_releases_the_root() {
        let root = DirectoryWorkScope::new(None);
        let mut leaf = root.clone();
        for _ in 0..8_192 {
            leaf = DirectoryWorkScope::new(Some(leaf));
        }
        assert!(futures::poll!(Box::pin(root.wait())).is_pending());
        drop(leaf);
        root.wait().await;
    }

    #[nativelink_test]
    async fn work_scope_waits_for_cancelled_descendants() {
        let root = DirectoryWorkScope::new(None);
        let child = DirectoryWorkScope::new(Some(root.clone()));
        let child_job = root.register();
        let descendant_job = child.register();

        drop(child_job);
        assert!(futures::poll!(Box::pin(root.wait())).is_pending());
        assert!(futures::poll!(Box::pin(child.wait())).is_pending());
        drop(child);

        drop(descendant_job);
        root.wait().await;
    }

    #[nativelink_test]
    async fn work_scope_waits_for_queued_task_to_stop() -> Result<(), Error> {
        drive_directory_work(|work| {
            Box::pin(async move {
                let root = DirectoryWorkScope::new(None);
                let child = DirectoryWorkScope::new(Some(root.clone()));
                let child_job = root.register();
                let descendant_job = child.register();
                drop(child);
                let (started, started_rx) = oneshot::channel();
                let (release, release_rx) = oneshot::channel::<()>();
                work.sender
                    .send(Box::pin(async move {
                        let _guard = descendant_job;
                        let _ = started.send(());
                        drop(release_rx.await);
                    }))
                    .map_err(|_| make_err!(Code::Internal, "directory work queue closed"))?;
                started_rx
                    .await
                    .map_err(|_| make_err!(Code::Internal, "queued task did not start"))?;
                drop(child_job);
                assert!(futures::poll!(Box::pin(root.wait())).is_pending());
                drop(release);
                root.wait().await;
                Ok(())
            })
        })
        .await
    }

    #[nativelink_test]
    async fn cancelled_filesystem_operation_keeps_cleanup_pending() -> Result<(), Error> {
        check_cancelled_filesystem_operation().await
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a separate one-thread blocking pool makes cancellation ordering deterministic"
    )]
    async fn check_cancelled_filesystem_operation() -> Result<(), Error> {
        let temp_dir = TempDir::new()?;
        let scratch = temp_dir.path().join("scratch");
        fs::create_dir_all(&scratch).await?;
        let late_directory = scratch.join("late/leaf");
        let scope = DirectoryWorkScope::new(None);
        let guard = scope.register();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()?;
        let (started, started_rx) = oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let blocker = runtime.spawn_blocking(move || {
            let _ = started.send(());
            let _ = release_rx.recv();
        });
        started_rx.await.expect("blocking worker started");

        // Poll the real filesystem call while its blocking worker is occupied.
        // Dropping the outer job must not release cleanup ahead of that call.
        let mut operation = Box::pin(async {
            let _guard = guard;
            DirectoryCache::create_dir_writable(&late_directory, &scope).await
        });
        let pending = std::thread::scope(|threads| {
            threads
                .spawn(|| {
                    runtime.block_on(async {
                        let pending = futures::poll!(&mut operation).is_pending();
                        tokio::task::yield_now().await;
                        pending
                    })
                })
                .join()
                .expect("filesystem worker scheduled")
        });
        drop(operation);
        let waits_for_io = futures::poll!(Box::pin(scope.wait())).is_pending();
        if !waits_for_io {
            DirectoryCache::remove_tree_best_effort(&scratch).await;
        }
        drop(release);
        blocker.await.expect("blocking worker released");
        runtime
            .spawn_blocking(|| ())
            .await
            .expect("filesystem queue drained");
        std::thread::scope(|threads| {
            threads
                .spawn(|| runtime.block_on(scope.wait()))
                .join()
                .expect("filesystem worker finished");
        });
        runtime.shutdown_background();
        let recreated = scratch.exists();
        DirectoryCache::remove_tree_best_effort(&scratch).await;
        assert!(pending, "filesystem operation must have been queued");
        assert!(
            waits_for_io,
            "cleanup was allowed before cancelled filesystem I/O completed; scratch recreated: {recreated}"
        );
        Ok(())
    }

    async fn filesystem_cancellation_case(subtree: bool, cancel_root: bool) -> Result<(), Error> {
        let temp_dir = TempDir::new()?;
        let (store, slow) = make_fast_slow_store(&temp_dir).await;
        let file = upload_blob(&slow, 10, b"cancel regression").await;
        let mut branch_digest = upload_blob(
            &slow,
            11,
            &ProtoDirectory {
                files: vec![FileNode {
                    name: "file".into(),
                    digest: Some(file.into()),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .encode_to_vec(),
        )
        .await;
        for (tag, name) in [(12, "leaf"), (13, "middle")] {
            branch_digest = upload_blob(
                &slow,
                tag,
                &ProtoDirectory {
                    directories: vec![DirectoryNode {
                        name: name.into(),
                        digest: Some(branch_digest.into()),
                    }],
                    ..Default::default()
                }
                .encode_to_vec(),
            )
            .await;
        }
        let missing_data = ProtoDirectory {
            files: vec![FileNode {
                name: "recovered".into(),
                digest: Some(file.into()),
                ..Default::default()
            }],
            ..Default::default()
        }
        .encode_to_vec();
        let missing = DigestInfo::new([14; 32], missing_data.len() as u64);
        let digest = upload_blob(
            &slow,
            15,
            &ProtoDirectory {
                directories: vec![
                    DirectoryNode {
                        name: "branch".into(),
                        digest: Some(branch_digest.into()),
                    },
                    DirectoryNode {
                        name: "missing".into(),
                        digest: Some(missing.into()),
                    },
                ],
                ..Default::default()
            }
            .encode_to_vec(),
        )
        .await;
        let cache_root = temp_dir.path().join("cache");
        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                cache_root: cache_root.clone(),
                experimental_subtree_caching: subtree,
                max_concurrent_fetches: 1,
                ..Default::default()
            },
            store,
        )
        .await?;
        let destination = temp_dir.path().join("cancelled");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let cleanup_started = Arc::new(Notify::new());
        let mut root = Box::pin(SCRATCH_CLEANUP_STARTED.scope(
            cleanup_started.clone(),
            cache.get_or_create_entry(
                digest,
                &destination,
                None,
                true,
                None,
                DirectoryWork {
                    sender,
                    scope: None,
                },
            ),
        ));

        // Drive production construction against real disk, but retain control
        // of queued jobs so cancellation cannot finish before we inspect cleanup.
        let mut first = tokio::select! {
            result = &mut root => panic!("root finished before queuing children: {result:?}"),
            job = receiver.recv() => job.expect("first child job"),
        };
        let mut second = tokio::select! {
            result = &mut root => panic!("root finished before queuing failure: {result:?}"),
            job = receiver.recv() => job.expect("second child job"),
        };
        let mut entries = fs::read_dir(&cache_root).await?;
        let scratch = entries.next_entry().await?.expect("root scratch").path();
        assert!(
            scratch
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(TEMP_PREFIX)
        );
        assert!(entries.next_entry().await?.is_none());
        let marker = scratch.join("cleanup-marker");
        fs::write(&marker, b"parent still owns this tree").await?;
        // Only the missing child can finish while its sibling's queued
        // descendants are held by the test.
        let mut branch = tokio::select! {
            () = &mut first => second,
            () = &mut second => first,
        };
        let mut middle = tokio::select! {
            () = &mut branch => panic!("branch finished before queuing middle"),
            job = receiver.recv() => job.expect("middle job"),
        };
        let leaf = tokio::select! {
            () = &mut middle => panic!("middle finished before queuing leaf"),
            job = receiver.recv() => job.expect("leaf job"),
        };

        if cancel_root {
            drop(root);
            branch.await;
            middle.await;
            leaf.await;
        } else {
            tokio::select! {
                biased;
                result = &mut root => panic!("parent cleaned up before branch stopped: {result:?}"),
                () = &mut branch => {},
            }
            assert!(futures::poll!(root.as_mut()).is_pending());
            assert!(
                futures::poll!(Box::pin(cleanup_started.notified())).is_pending(),
                "parent completed while a cancelled descendant was still alive"
            );
            assert_eq!(fs::read(&marker).await?, b"parent still owns this tree");
            middle.await;
            assert!(futures::poll!(root.as_mut()).is_pending());
            assert!(futures::poll!(Box::pin(cleanup_started.notified())).is_pending());
            assert!(
                marker.exists(),
                "parent cleaned up before queued leaf stopped"
            );
            leaf.await;
            assert!(root.await.is_err());
            assert!(
                !scratch.exists(),
                "failed root must remove its scratch tree"
            );
        }
        drop(receiver);

        // Root cancellation uses background scratch cleanup. Wait for its real
        // filesystem effects, not just for the cancelled futures to disappear.
        loop {
            let mut entries = fs::read_dir(&cache_root).await?;
            let mut has_scratch = false;
            while let Some(entry) = entries.next_entry().await? {
                has_scratch |= entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX);
            }
            if !has_scratch {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(cache.stats().await.in_use_entries, 0);
        slow.as_store_driver_pin()
            .update_oneshot(missing.into(), missing_data.into())
            .await?;
        let retry = temp_dir.path().join("retry");
        assert!(!cache.get_or_create(digest, &retry).await?);
        assert_eq!(
            fs::read(retry.join("branch/middle/leaf/file")).await?,
            b"cancel regression"
        );
        assert_eq!(
            fs::read(retry.join("missing/recovered")).await?,
            b"cancel regression"
        );
        assert_eq!(cache.stats().await.in_use_entries, 0);
        assert!(cache.construction_locks.lock().await.is_empty());
        Ok(())
    }

    #[nativelink_test]
    async fn filesystem_parent_cleanup_waits_for_cancelled_descendants() -> Result<(), Error> {
        for subtree in [false, true] {
            tokio::time::timeout(
                std::time::Duration::from_secs(15),
                filesystem_cancellation_case(subtree, false),
            )
            .await
            .expect("cancellation or retry deadlocked")?;
        }
        Ok(())
    }

    #[nativelink_test]
    async fn filesystem_root_cancellation_cleans_up_and_retries() -> Result<(), Error> {
        for subtree in [false, true] {
            tokio::time::timeout(
                std::time::Duration::from_secs(15),
                filesystem_cancellation_case(subtree, true),
            )
            .await
            .expect("root cancellation or retry deadlocked")?;
        }
        Ok(())
    }

    /// Builds a `FastSlowStore` whose fast tier is a real `FilesystemStore`
    /// and whose slow tier is a `MemoryStore` — the same shape the worker
    /// wires up. Returns the `FastSlowStore` plus the slow `Store` handle so
    /// tests can seed blobs/protos into the slow tier.
    async fn make_fast_slow_store(temp_dir: &TempDir) -> (Arc<FastSlowStore>, Store) {
        let fast_spec = FilesystemSpec {
            content_path: temp_dir
                .path()
                .join("cas_content")
                .to_string_lossy()
                .into_owned(),
            temp_path: temp_dir
                .path()
                .join("cas_temp")
                .to_string_lossy()
                .into_owned(),
            eviction_policy: None,
            ..Default::default()
        };
        let slow_spec = MemorySpec::default();
        let fast_store: Arc<FilesystemStore> = FilesystemStore::new(&fast_spec).await.unwrap();
        let slow_store = MemoryStore::new(&slow_spec);
        let cas_store = FastSlowStore::new(
            &FastSlowSpec {
                fast: StoreSpec::Filesystem(fast_spec),
                slow: StoreSpec::Memory(slow_spec),
                fast_direction: StoreDirection::default(),
                slow_direction: StoreDirection::default(),
                bypass_dedup_threshold_bytes: 0,
                has_slow_write_wait_timeout_s: 0,
                leader_inactivity_timeout_s: 0,
            },
            Store::new(fast_store),
            Store::new(slow_store.clone()),
        );
        (cas_store, Store::new(slow_store))
    }

    /// Uploads `content` to `store` under a digest derived from `tag`, returns
    /// the digest. `FastSlowStore`/`MemoryStore`/`FilesystemStore` do not
    /// verify content hashes, so a synthetic-but-unique digest is sufficient.
    async fn upload_blob(store: &Store, tag: u8, content: &[u8]) -> DigestInfo {
        let digest = DigestInfo::new([tag; 32], content.len() as u64);
        store
            .as_store_driver_pin()
            .update_oneshot(digest.into(), content.to_vec().into())
            .await
            .unwrap();
        digest
    }

    /// Seeds a one-file directory ("test.txt" = "Hello, World!") into the slow
    /// store and returns the `FastSlowStore` + the root directory digest.
    async fn setup_test_store(temp_dir: &TempDir) -> (Arc<FastSlowStore>, DigestInfo) {
        let (cas_store, slow_store) = make_fast_slow_store(temp_dir).await;

        let file_digest = upload_blob(&slow_store, 1, b"Hello, World!").await;

        let directory = ProtoDirectory {
            files: vec![FileNode {
                name: "test.txt".to_string(),
                digest: Some(file_digest.into()),
                is_executable: false,
                ..Default::default()
            }],
            directories: vec![],
            symlinks: vec![],
            ..Default::default()
        };
        let mut dir_data = Vec::new();
        directory.encode(&mut dir_data).unwrap();
        let dir_digest = upload_blob(&slow_store, 2, &dir_data).await;

        (cas_store, dir_digest)
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    #[ignore = "requires a filesystem with a hardlink limit below 70000 (e.g. ext4)"]
    async fn link_limit_copies_cas_and_cached_files() -> Result<(), Error> {
        use std::os::unix::fs::MetadataExt;

        fn saturate(src: &Path, links: &Path) -> Result<(), Error> {
            std::fs::create_dir(links)?;
            for index in 0..70_000 {
                match std::fs::hard_link(src, links.join(index.to_string())) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::TooManyLinks => return Ok(()),
                    Err(err) => return Err(err.into()),
                }
            }
            Err(make_err!(
                Code::FailedPrecondition,
                "hardlink limit not reached"
            ))
        }

        let temp = TempDir::new()?;
        let (store, digest) = setup_test_store(&temp).await;
        let file = DigestInfo::new([1; 32], 13);
        store.populate_fast_store(StoreKey::Digest(file)).await?;
        let cas = store
            .fast_store()
            .downcast_ref::<FilesystemStore>(None)
            .unwrap()
            .get_file_entry_for_digest(&file)
            .await?
            .get_file_path_locked(|path| async move { Ok(PathBuf::from(path)) })
            .await?;
        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                cache_root: temp.path().join("cache"),
                ..Default::default()
            },
            store,
        )
        .await?;
        let entry = cache.get_cache_path(&digest).join("test.txt");
        let cold = temp.path().join("cold");
        let hot = temp.path().join("hot");
        saturate(&cas, &temp.path().join("cas-links"))?;
        assert!(!cache.get_or_create(digest, &cold).await?);
        assert_eq!(
            fs::metadata(cold.join("test.txt")).await?.ino(),
            fs::metadata(&entry).await?.ino()
        );
        saturate(&entry, &temp.path().join("entry-links"))?;
        assert!(cache.get_or_create(digest, &hot).await?);
        let output = hot.join("test.txt");
        for (src, dst) in [(&cas, &entry), (&entry, &output)] {
            let source = fs::metadata(src).await?;
            let copy = fs::metadata(dst).await?;
            assert_ne!(source.ino(), copy.ino());
            assert_eq!(source.mode(), copy.mode());
            assert_eq!(fs::read(dst).await?, b"Hello, World!");
        }
        Ok(())
    }

    #[nativelink_test]
    async fn test_directory_cache_basic() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (store, dir_digest) = setup_test_store(&temp_dir).await;

        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            ..Default::default()
        };

        let cache = DirectoryCache::new(config, store).await?;

        // First access - cache miss
        let dest1 = temp_dir.path().join("dest1");
        let hit = cache.get_or_create(dir_digest, &dest1).await?;
        assert!(!hit, "First access should be cache miss");
        assert!(dest1.join("test.txt").exists());
        assert_eq!(
            fs::read(dest1.join("test.txt")).await.unwrap(),
            b"Hello, World!",
            "materialized file content must be byte-identical to the CAS blob"
        );

        // Second access - cache hit
        let dest2 = temp_dir.path().join("dest2");
        let hit = cache.get_or_create(dir_digest, &dest2).await?;
        assert!(hit, "Second access should be cache hit");
        assert!(dest2.join("test.txt").exists());
        assert_eq!(
            fs::read(dest2.join("test.txt")).await.unwrap(),
            b"Hello, World!",
            "cache-hit materialized content must be byte-identical"
        );

        // Verify stats
        let stats = cache.stats().await;
        assert_eq!(stats.entries, 1);

        // Two get_or_create calls succeeded → two materializations were
        // recorded. On macOS both should be clonefile; on Linux both hardlink.
        #[cfg(target_os = "macos")]
        {
            assert_eq!(stats.clonefile_hits, 2, "macOS should record 2 clones");
            assert_eq!(stats.hardlink_hits, 0);
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(stats.clonefile_hits, 0);
            assert_eq!(
                stats.hardlink_hits, 2,
                "non-macOS should record 2 hardlinks"
            );
        }

        Ok(())
    }

    /// A Directory containing a zero-byte file must be constructible even when
    /// the CAS has no entry for the zero-byte digest. In production CAS
    /// backends (`FilesystemStore` in particular) refuse to store zero-byte
    /// blobs, so without the short-circuit this is a `NotFound` error and 30%+
    /// of cache constructions fail (per PR #2243).
    #[nativelink_test]
    async fn test_directory_cache_zero_byte_file() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (store, slow_store) = make_fast_slow_store(&temp_dir).await;

        // RFC 6234 / Bazel zero-byte SHA-256 digest, hash for b"".
        let zero_digest = DigestInfo::try_new(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            0,
        )
        .unwrap();
        // Deliberately do NOT upload the zero-byte blob — that's the whole
        // point: real CAS backends won't have it.

        let directory = ProtoDirectory {
            files: vec![
                FileNode {
                    name: "empty.sh".to_string(),
                    digest: Some(zero_digest.into()),
                    is_executable: true,
                    ..Default::default()
                },
                FileNode {
                    name: "empty.txt".to_string(),
                    digest: Some(zero_digest.into()),
                    is_executable: false,
                    ..Default::default()
                },
            ],
            directories: vec![],
            symlinks: vec![],
            ..Default::default()
        };
        let mut dir_data = Vec::new();
        directory.encode(&mut dir_data).unwrap();
        let dir_digest = upload_blob(&slow_store, 3, &dir_data).await;

        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            ..Default::default()
        };
        let cache = DirectoryCache::new(config, store).await?;

        let dest = temp_dir.path().join("dest_empty");
        let hit = cache.get_or_create(dir_digest, &dest).await?;
        assert!(!hit, "First construction should be a cache miss");

        let empty_path = dest.join("empty.txt");
        assert!(empty_path.exists(), "zero-byte file should be created");
        let metadata = fs::metadata(&empty_path).await.unwrap();
        assert_eq!(metadata.len(), 0, "zero-byte file must be 0 bytes");

        // Read-only like every other input, and an empty executable keeps
        // its +x bit (an empty wrapper script must still exec). Checked on
        // macOS only: Linux keeps the default mode for empty files.
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt;
            for (name, mode) in [("empty.txt", 0o444), ("empty.sh", 0o555)] {
                let metadata = fs::metadata(dest.join(name)).await.unwrap();
                assert_eq!(metadata.len(), 0, "{name}");
                assert_eq!(metadata.permissions().mode() & 0o7777, mode, "{name}");
            }
        }
        // Elsewhere empty files keep the default mode from `fs::write`, which
        // is owner-writable; a chmod to 0o444 or 0o555 would clear that bit.
        // Only the executable one gains its +x bits (REv2
        // `FileNode.is_executable`: an empty wrapper script must still exec).
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use std::os::unix::fs::PermissionsExt;
            for (name, executable) in [("empty.txt", false), ("empty.sh", true)] {
                let mode = fs::metadata(dest.join(name))
                    .await
                    .unwrap()
                    .permissions()
                    .mode();
                assert_ne!(mode & 0o200, 0, "{name} must stay writable: mode {mode:o}");
                assert_eq!((mode & 0o111) != 0, executable, "{name}: mode {mode:o}");
            }
        }

        Ok(())
    }

    /// Regression test for CAS inode corruption during directory cache
    /// eviction.
    ///
    /// Background: a cached directory's files share an inode (via hardlink)
    /// with both the `FilesystemStore` CAS entry and every action workspace
    /// that has consumed this cached directory. The cleanup path that runs
    /// before `fs::remove_dir_all` used to call `set_readwrite_recursive`,
    /// which chmods every file in the tree to 0o644 — silently mutating the
    /// shared inode's mode for every in-flight action holding a hardlink to
    /// the same blob. In production this surfaced as EACCES on exec for
    /// `cc_wrapper.sh` (whose CAS mode is 0o555, but eviction turned it into
    /// 0o644, dropping the +x bit).
    ///
    /// This test models the real scenario: a "cached" directory tree whose
    /// files are hardlinked to a still-active "action workspace" file. The
    /// eviction cleanup runs on the cached tree, and we assert the active
    /// workspace file's mode is untouched. Before the fix this test fails
    /// because `set_readwrite_recursive` chmods the cached-side file, and
    /// the same inode underlies the workspace file.
    #[cfg(unix)]
    #[nativelink_test]
    async fn test_eviction_cleanup_preserves_hardlinked_file_mode() -> Result<(), Error> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        use nativelink_util::fs_util::{set_dir_writable_recursive, set_readonly_recursive};

        let temp_dir = TempDir::new().unwrap();

        // Build a "cached" directory tree mimicking what DirectoryCache
        // produces: a top-level dir with a nested subdir and an executable
        // file inside. Mode 0o555 matches the CAS mode of an executable like
        // `cc_wrapper.sh`.
        let cache_entry_dir = temp_dir.path().join("cache_entry");
        let nested_dir = cache_entry_dir.join("nested");
        fs::create_dir_all(&nested_dir).await.unwrap();
        let cached_file = nested_dir.join("cc_wrapper.sh");
        fs::write(&cached_file, b"#!/bin/sh\necho hi\n")
            .await
            .unwrap();
        fs::set_permissions(&cached_file, std::fs::Permissions::from_mode(0o555))
            .await
            .unwrap();

        // Lock the cached tree down the way DirectoryCache does after
        // construction (set_readonly_recursive). This makes every file
        // read-only (0o555) and leaves every directory writable (0o755).
        set_readonly_recursive(&cache_entry_dir).await?;

        // Simulate an in-flight action workspace that has hardlinked the
        // cached file. This is what `hardlink_directory_tree` does in
        // `get_or_create` after the cached tree is built and locked down.
        let action_workspace = temp_dir.path().join("action_workspace");
        fs::create_dir_all(&action_workspace).await.unwrap();
        let workspace_file = action_workspace.join("cc_wrapper.sh");
        fs::hard_link(&cached_file, &workspace_file).await.unwrap();

        // Sanity check: cached file and workspace file share the same inode.
        let cached_ino = fs::metadata(&cached_file).await.unwrap().ino();
        let workspace_ino = fs::metadata(&workspace_file).await.unwrap().ino();
        assert_eq!(
            cached_ino, workspace_ino,
            "workspace file must share inode with cached file (hardlinked)",
        );
        let workspace_mode_before = fs::metadata(&workspace_file)
            .await
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(workspace_mode_before, 0o555);

        // Run the cleanup that `evict_lru` runs before removing the tree.
        // After the fix this only chmods directories; before the fix this
        // chmoded every file to 0o644, mutating the shared inode.
        set_dir_writable_recursive(&cache_entry_dir).await?;

        // Critical assertion: the action workspace file's mode (i.e. the
        // shared inode's mode) MUST be unchanged. If this fails, the cleanup
        // path corrupted the inode for an in-flight action — that is the
        // bug we are guarding against.
        let workspace_mode_after = fs::metadata(&workspace_file)
            .await
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            workspace_mode_after, workspace_mode_before,
            "eviction cleanup mutated the inode mode of an active workspace \
             file (was 0o{workspace_mode_before:o}, now 0o{workspace_mode_after:o}); \
             this is the CAS inode corruption bug",
        );

        // We should still be able to remove the cached tree. This proves
        // directory writability alone is sufficient to unlink files on unix.
        fs::remove_dir_all(&cache_entry_dir).await.unwrap();
        assert!(!cache_entry_dir.exists());

        // The workspace's file is still intact and the mode survives even
        // after the cached tree is gone.
        assert!(workspace_file.exists());
        let workspace_mode_after_remove = fs::metadata(&workspace_file)
            .await
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(workspace_mode_after_remove, workspace_mode_before);

        Ok(())
    }

    /// Builds a nested directory tree in the CAS: a root directory containing
    /// one file plus a subdirectory, and the subdirectory in turn containing a
    /// file. Returns the `FastSlowStore` and the root directory's digest. Uses
    /// the same `make_fast_slow_store` + `upload_blob` shape as the other tests
    /// so the store matches `DirectoryCache::new`'s `Arc<FastSlowStore>` arg.
    ///
    /// Only used by `test_materialized_tree_dirs_writable_files_readonly`,
    /// which is `#[cfg(unix)]`; gated to match so non-unix builds (Windows)
    /// do not flag this helper as dead code.
    #[cfg(unix)]
    async fn setup_nested_test_store(temp_dir: &TempDir) -> (Arc<FastSlowStore>, DigestInfo) {
        let (cas_store, slow_store) = make_fast_slow_store(temp_dir).await;

        // A file shared by both the root and the nested subdirectory.
        let file_digest = upload_blob(&slow_store, 10, b"Hello, World!").await;

        // The nested subdirectory: contains a single file.
        let subdir = ProtoDirectory {
            files: vec![FileNode {
                name: "nested.txt".to_string(),
                digest: Some(file_digest.into()),
                is_executable: false,
                ..Default::default()
            }],
            directories: vec![],
            symlinks: vec![],
            ..Default::default()
        };
        let mut subdir_data = Vec::new();
        subdir.encode(&mut subdir_data).unwrap();
        let subdir_digest = upload_blob(&slow_store, 11, &subdir_data).await;

        // The root directory: one file plus the subdirectory above.
        let root = ProtoDirectory {
            files: vec![FileNode {
                name: "root.txt".to_string(),
                digest: Some(file_digest.into()),
                is_executable: false,
                ..Default::default()
            }],
            directories: vec![DirectoryNode {
                name: "subdir".to_string(),
                digest: Some(subdir_digest.into()),
            }],
            symlinks: vec![],
            ..Default::default()
        };
        let mut root_data = Vec::new();
        root.encode(&mut root_data).unwrap();
        let root_digest = upload_blob(&slow_store, 12, &root_data).await;

        (cas_store, root_digest)
    }

    /// Asserts every directory in `root` (the root itself and every nested
    /// subdirectory) is writable and every file is read-only.
    #[cfg(unix)]
    fn assert_dirs_writable_files_readonly(
        root: &Path,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>> {
        Box::pin(async move {
            use std::os::unix::fs::PermissionsExt;

            let metadata = fs::symlink_metadata(root)
                .await
                .err_tip(|| format!("metadata for {}", root.display()))?;
            let mode = metadata.permissions().mode() & 0o777;

            if metadata.is_dir() {
                assert_eq!(
                    mode & 0o200,
                    0o200,
                    "directory {} must be writable (mode 0o{mode:o})",
                    root.display(),
                );
                let mut entries = fs::read_dir(root).await?;
                while let Some(entry) = entries.next_entry().await? {
                    assert_dirs_writable_files_readonly(&entry.path()).await?;
                }
            } else if metadata.is_file() {
                assert_eq!(
                    mode & 0o222,
                    0,
                    "file {} must be read-only (mode 0o{mode:o})",
                    root.display(),
                );
            }
            // Symlinks: mode is not meaningful, skip.

            Ok(())
        })
    }

    /// After `get_or_create` materializes a tree — on both the fresh
    /// cache-miss path and the cache-hit path — every directory in the
    /// destination must be writable (so Bazel actions can create outputs at
    /// nested declared paths) and every file must be read-only (the file
    /// inodes are CAS-hardlinked; chmoding them would corrupt the shared
    /// inode). `prepare_action_inputs` relies on this so it no longer needs a
    /// separate `set_dir_writable_recursive` post-walk.
    #[cfg(unix)]
    #[nativelink_test]
    async fn test_materialized_tree_dirs_writable_files_readonly() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (store, root_digest) = setup_nested_test_store(&temp_dir).await;

        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            ..Default::default()
        };
        let cache = DirectoryCache::new(config, store).await?;

        // Fresh-materialize path (cache miss).
        let miss_dest = temp_dir.path().join("dest_miss");
        let hit = cache.get_or_create(root_digest, &miss_dest).await?;
        assert!(!hit, "first access must be a cache miss");
        assert!(miss_dest.join("subdir").join("nested.txt").exists());
        assert_dirs_writable_files_readonly(&miss_dest).await?;

        // A nested output can be created with no separate chmod walk.
        let nested_output = miss_dest.join("subdir").join("output.o");
        fs::write(&nested_output, b"action output").await.err_tip(
            || "creating a nested output must succeed without set_dir_writable_recursive",
        )?;

        // Cache-hit path: a second materialization of the same digest.
        let hit_dest = temp_dir.path().join("dest_hit");
        let hit = cache.get_or_create(root_digest, &hit_dest).await?;
        assert!(hit, "second access must be a cache hit");
        assert!(hit_dest.join("subdir").join("nested.txt").exists());
        assert_dirs_writable_files_readonly(&hit_dest).await?;

        // The cache-hit destination also accepts a nested output directly.
        fs::write(hit_dest.join("subdir").join("output.o"), b"action output")
            .await
            .err_tip(|| "cache-hit destination must accept a nested output directly")?;

        Ok(())
    }

    /// OPT #1: a non-executable file in a cache entry must be a hardlink to
    /// the `FilesystemStore` CAS blob — sharing the same inode — rather than a
    /// fresh copy. This is the zero-copy materialization the optimization
    /// delivers.
    #[cfg(unix)]
    #[nativelink_test]
    async fn test_construct_hardlinks_cas_blob() -> Result<(), Error> {
        use std::os::unix::fs::MetadataExt;

        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (store, dir_digest) = setup_test_store(&temp_dir).await;

        // Resolve the filesystem-tier CAS blob path for the file before
        // construction so we can compare inodes afterwards.
        let filesystem_store = store
            .fast_store()
            .downcast_ref::<FilesystemStore>(None)
            .unwrap()
            .get_arc()
            .unwrap();
        // Pull the blob into the fast tier (construction does this too).
        store
            .populate_fast_store(StoreKey::Digest(DigestInfo::new([1u8; 32], 13)))
            .await?;
        let cas_ino = filesystem_store
            .get_file_entry_for_digest(&DigestInfo::new([1u8; 32], 13))
            .await?
            .get_file_path_locked(|p| async move { Ok(fs::metadata(&p).await?.ino()) })
            .await?;

        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            ..Default::default()
        };
        let cache = DirectoryCache::new(config, store).await?;

        let dest = temp_dir.path().join("dest");
        let hit = cache.get_or_create(dir_digest, &dest).await?;
        assert!(!hit, "first access is a miss");

        // The cache entry's file (not yet the dest, which is a clone on macOS)
        // must share the CAS inode. The cache entry path is cache_root/<digest>.
        let cache_entry_file = cache.get_cache_path(&dir_digest).join("test.txt");
        let entry_ino = fs::metadata(&cache_entry_file).await?.ino();
        assert_eq!(
            entry_ino, cas_ino,
            "cache-entry file must be hardlinked to the CAS blob inode (zero-copy)"
        );

        // Content must still be byte-identical.
        assert_eq!(
            fs::read(&cache_entry_file).await?,
            b"Hello, World!",
            "hardlinked file content must match the CAS blob"
        );

        Ok(())
    }

    /// OPT #1 correctness: an executable file must NOT be hardlinked to the
    /// shared CAS blob (chmoding it would corrupt the inode shared with the
    /// CAS and every other action — the PR #2347 bug). It must instead get
    /// its own private inode AND carry the +x bit.
    #[cfg(unix)]
    #[nativelink_test]
    async fn test_construct_executable_gets_private_inode() -> Result<(), Error> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (cas_store, slow_store) = make_fast_slow_store(&temp_dir).await;

        let script = b"#!/bin/sh\necho ran\n";
        let file_digest = upload_blob(&slow_store, 7, script).await;

        let directory = ProtoDirectory {
            files: vec![FileNode {
                name: "run.sh".to_string(),
                digest: Some(file_digest.into()),
                is_executable: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut dir_data = Vec::new();
        directory.encode(&mut dir_data).unwrap();
        let dir_digest = upload_blob(&slow_store, 8, &dir_data).await;

        // Resolve the CAS blob inode for the executable.
        cas_store
            .populate_fast_store(StoreKey::Digest(file_digest))
            .await?;
        let filesystem_store = cas_store
            .fast_store()
            .downcast_ref::<FilesystemStore>(None)
            .unwrap()
            .get_arc()
            .unwrap();
        let (cas_ino, cas_mode) = filesystem_store
            .get_file_entry_for_digest(&file_digest)
            .await?
            .get_file_path_locked(|p| async move {
                let m = fs::metadata(&p).await?;
                Ok((m.ino(), m.permissions().mode() & 0o777))
            })
            .await?;

        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            ..Default::default()
        };
        let cache = DirectoryCache::new(config, cas_store).await?;

        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;

        let cache_entry_file = cache.get_cache_path(&dir_digest).join("run.sh");
        let entry_meta = fs::metadata(&cache_entry_file).await?;
        let entry_mode = entry_meta.permissions().mode() & 0o777;

        // Private inode: distinct from the shared CAS blob.
        assert_ne!(
            entry_meta.ino(),
            cas_ino,
            "executable must have its own inode, not the shared CAS blob inode"
        );
        // The +x bit is set on the cache entry.
        assert_ne!(entry_mode & 0o111, 0, "executable bit must be set");
        // Content byte-identical.
        assert_eq!(fs::read(&cache_entry_file).await?, script);
        // The CAS blob's mode was NOT mutated by the chmod of the private copy.
        let cas_mode_after = filesystem_store
            .get_file_entry_for_digest(&file_digest)
            .await?
            .get_file_path_locked(|p| async move {
                Ok(fs::metadata(&p).await?.permissions().mode() & 0o777)
            })
            .await?;
        assert_eq!(
            cas_mode_after, cas_mode,
            "CAS blob mode must be untouched by the executable's private chmod"
        );

        Ok(())
    }

    /// OPT #1 fallback: when the CAS blob lives only in the slow tier and is
    /// not locally hardlinkable, construction must still succeed by copying.
    /// `populate_fast_store` resolves this in practice, but the fetch+write
    /// fallback must remain correct and produce identical content.
    #[nativelink_test]
    async fn test_construct_file_content_roundtrip() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (store, dir_digest) = setup_test_store(&temp_dir).await;

        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            ..Default::default()
        };
        let cache = DirectoryCache::new(config, store).await?;

        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;
        assert_eq!(
            fs::read(dest.join("test.txt")).await?,
            b"Hello, World!",
            "materialized content must round-trip the CAS blob exactly"
        );

        Ok(())
    }

    /// OPT #2: the cache entry's recorded size must equal the sum of
    /// `FileNode.digest.size_bytes` across the whole (nested) tree —
    /// accumulated during construction, with no post-hoc filesystem walk.
    #[nativelink_test]
    async fn test_size_accounting_from_digest_sizes() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (cas_store, slow_store) = make_fast_slow_store(&temp_dir).await;

        // Two files at the root, one file in a nested subdir.
        let f1 = upload_blob(&slow_store, 10, b"aaaaaaaa").await; // 8 bytes
        let f2 = upload_blob(&slow_store, 11, b"bbb").await; // 3 bytes
        let f3 = upload_blob(&slow_store, 12, b"ccccc").await; // 5 bytes

        let sub = ProtoDirectory {
            files: vec![FileNode {
                name: "nested.bin".to_string(),
                digest: Some(f3.into()),
                is_executable: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut sub_data = Vec::new();
        sub.encode(&mut sub_data).unwrap();
        let sub_digest = upload_blob(&slow_store, 13, &sub_data).await;

        let root = ProtoDirectory {
            files: vec![
                FileNode {
                    name: "a.bin".to_string(),
                    digest: Some(f1.into()),
                    is_executable: false,
                    ..Default::default()
                },
                FileNode {
                    name: "b.bin".to_string(),
                    digest: Some(f2.into()),
                    is_executable: false,
                    ..Default::default()
                },
            ],
            directories: vec![DirectoryNode {
                name: "sub".to_string(),
                digest: Some(sub_digest.into()),
            }],
            ..Default::default()
        };
        let mut root_data = Vec::new();
        root.encode(&mut root_data).unwrap();
        let root_digest = upload_blob(&slow_store, 14, &root_data).await;

        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            ..Default::default()
        };
        let cache = DirectoryCache::new(config, cas_store).await?;

        let dest = temp_dir.path().join("dest");
        cache.get_or_create(root_digest, &dest).await?;

        let stats = cache.stats().await;
        assert_eq!(
            stats.total_size_bytes,
            8 + 3 + 5,
            "cache size must be the sum of all FileNode digest sizes (incl. nested)"
        );

        Ok(())
    }

    /// OPT #2: every directory in a cache entry — root and nested — must be
    /// left at mode 0o755, set at creation time without a separate walk.
    #[cfg(unix)]
    #[nativelink_test]
    async fn test_cache_entry_dirs_are_writable() -> Result<(), Error> {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (cas_store, slow_store) = make_fast_slow_store(&temp_dir).await;

        let f = upload_blob(&slow_store, 20, b"data").await;
        let sub = ProtoDirectory {
            files: vec![FileNode {
                name: "leaf.txt".to_string(),
                digest: Some(f.into()),
                is_executable: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut sub_data = Vec::new();
        sub.encode(&mut sub_data).unwrap();
        let sub_digest = upload_blob(&slow_store, 21, &sub_data).await;

        let root = ProtoDirectory {
            directories: vec![DirectoryNode {
                name: "sub".to_string(),
                digest: Some(sub_digest.into()),
            }],
            ..Default::default()
        };
        let mut root_data = Vec::new();
        root.encode(&mut root_data).unwrap();
        let root_digest = upload_blob(&slow_store, 22, &root_data).await;

        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            ..Default::default()
        };
        let cache = DirectoryCache::new(config, cas_store).await?;
        let dest = temp_dir.path().join("dest");
        cache.get_or_create(root_digest, &dest).await?;

        let entry_root = cache.get_cache_path(&root_digest);
        for dir in [entry_root.clone(), entry_root.join("sub")] {
            let mode = fs::metadata(&dir).await?.permissions().mode() & 0o777;
            assert_eq!(
                mode,
                0o755,
                "cache-entry directory {} must be 0o755",
                dir.display()
            );
        }

        Ok(())
    }

    /// OPT #5: many concurrent `get_or_create` calls for the *same* digest
    /// must be single-flighted — the directory is constructed exactly once
    /// and every caller materializes its own destination from that single
    /// cache entry. Single-flight is observable through the hit/miss return:
    /// exactly one call sees a miss (`false` — it did the construct), all
    /// others see a hit (`true`). Every destination must also be correct.
    ///
    /// Runs on a multi-threaded runtime so the calls truly race.
    #[nativelink_test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_get_or_create_single_flight() -> Result<(), Error> {
        use futures::future::join_all;

        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (store, dir_digest) = setup_test_store(&temp_dir).await;

        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            ..Default::default()
        };
        let cache = Arc::new(DirectoryCache::new(config, store).await?);

        // Fire 16 concurrent requests for the same digest, each to its own
        // destination.
        #[allow(clippy::items_after_statements)]
        const N: usize = 16;
        let dests: Vec<PathBuf> = (0..N)
            .map(|i| temp_dir.path().join(format!("dest_{i}")))
            .collect();
        let futures = dests.iter().map(|dest| {
            let cache = Arc::clone(&cache);
            let dest = dest.clone();
            async move { cache.get_or_create(dir_digest, &dest).await }
        });
        let results: Vec<bool> = join_all(futures)
            .await
            .into_iter()
            .collect::<Result<_, _>>()?;

        // Exactly one construction (one miss); the rest are cache hits.
        let misses = results.iter().filter(|hit| !**hit).count();
        assert_eq!(
            misses, 1,
            "exactly one caller should construct the directory (single-flight)"
        );
        assert_eq!(results.iter().filter(|hit| **hit).count(), N - 1);

        // The cache holds exactly one entry, and every destination has the
        // correct, byte-identical content.
        let stats = cache.stats().await;
        assert_eq!(stats.entries, 1, "digest must be cached exactly once");
        for dest in &dests {
            assert_eq!(
                fs::read(dest.join("test.txt")).await?,
                b"Hello, World!",
                "every concurrently-materialized destination must be correct"
            );
        }

        Ok(())
    }

    #[nativelink_test]
    async fn get_tree_prefetch_falls_back_without_grpc_store() -> Result<(), Error> {
        // With the flag on but a non-grpc slow tier, prefetch must return
        // None and construction must fall back to per-level fetches with
        // identical results.
        let temp_dir = TempDir::new().unwrap();
        let cache_root = temp_dir.path().join("cache");
        let (store, dir_digest) = setup_test_store(&temp_dir).await;
        let config = DirectoryCacheConfig {
            max_entries: 10,
            max_size_bytes: 1024 * 1024,
            cache_root,
            experimental_get_tree_prefetch: true,
            ..Default::default()
        };
        let cache = DirectoryCache::new(config, store).await?;
        let dest = temp_dir.path().join("dest");
        assert!(!cache.get_or_create(dir_digest, &dest).await?);
        assert!(dest.join("test.txt").exists());
        Ok(())
    }

    #[nativelink_test]
    async fn queued_construction_retry_excludes_new_requests() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let (store, digest) = setup_test_store(&temp_dir).await;
        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                cache_root: temp_dir.path().join("cache"),
                ..Default::default()
            },
            store,
        )
        .await?;
        // Reproduce a failed constructor handing its lock to a waiting retry.
        // No entry has been published yet, so new requests must join
        // that same flight rather than race to replace the same cache path.
        let constructor = Arc::new(Mutex::new(()));
        cache
            .construction_locks
            .lock()
            .await
            .insert(digest, constructor.clone());
        let retry = constructor.clone();
        let retry_guard = retry.lock().await;
        cache.forget_construction_lock(&digest).await;
        drop(constructor);

        let dest = temp_dir.path().join("dest");
        let request = cache.get_or_create(digest, &dest);
        tokio::pin!(request);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), request.as_mut())
                .await
                .is_err(),
            "a new request bypassed an existing construction retry"
        );
        drop(retry_guard);
        drop(retry);
        assert!(!request.await?);
        assert!(dest.join("test.txt").exists());
        assert!(cache.construction_locks.lock().await.is_empty());
        Ok(())
    }

    #[nativelink_test]
    async fn failed_materialization_preserves_mounted_entry() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let (store, digest) = setup_test_store(&temp_dir).await;
        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                cache_root: temp_dir.path().join("cache"),
                ..Default::default()
            },
            store,
        )
        .await?;
        let prepared = cache.prepare_for_mount(digest, None).await?;
        // An invalid destination must not invalidate another action's mount.
        let dest = temp_dir.path().join("dest");
        fs::write(&dest, b"not a directory").await?;
        assert!(cache.get_or_create(digest, &dest).await.is_err());
        let cached = cache.acquire_entry(&digest).await.unwrap();
        assert!(
            Arc::ptr_eq(&prepared.pin.ref_count, &cached.pin.ref_count),
            "failed materialization replaced a pinned mount source"
        );
        assert!(prepared.path().join("test.txt").exists());
        drop(cached);
        drop(prepared);
        fs::remove_file(&dest).await?;
        assert!(cache.get_or_create(digest, &dest).await?);
        Ok(())
    }

    /// What the executable-clone tests need to know about a CAS blob file.
    #[cfg(target_os = "macos")]
    #[derive(Debug, PartialEq, Eq)]
    struct BlobStat {
        ino: u64,
        mode: u32,
        nlink: u64,
        content: Vec<u8>,
    }

    #[cfg(target_os = "macos")]
    async fn stat_blob(path: &Path) -> BlobStat {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let m = fs::metadata(path).await.unwrap();
        BlobStat {
            ino: m.ino(),
            mode: m.permissions().mode() & 0o7777,
            nlink: m.nlink(),
            content: fs::read(path).await.unwrap(),
        }
    }

    /// Seeds a directory holding one executable `tool` (64 KiB, so it spans
    /// several filesystem blocks) and pulls the blob into the filesystem
    /// tier. Returns the store, the root digest, the blob's bytes and the
    /// CAS blob's on-disk path.
    #[cfg(target_os = "macos")]
    async fn setup_executable_store(
        temp_dir: &TempDir,
    ) -> (Arc<FastSlowStore>, DigestInfo, Vec<u8>, PathBuf) {
        let (cas_store, slow_store) = make_fast_slow_store(temp_dir).await;

        let content: Vec<u8> = (0..64 * 1024u32).map(|i| (i % 251) as u8).collect();
        let file_digest = upload_blob(&slow_store, 21, &content).await;
        let directory = ProtoDirectory {
            files: vec![FileNode {
                name: "tool".to_string(),
                digest: Some(file_digest.into()),
                is_executable: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut dir_data = Vec::new();
        directory.encode(&mut dir_data).unwrap();
        let dir_digest = upload_blob(&slow_store, 22, &dir_data).await;

        cas_store
            .populate_fast_store(StoreKey::Digest(file_digest))
            .await
            .unwrap();
        let cas_path = cas_store
            .fast_store()
            .downcast_ref::<FilesystemStore>(None)
            .unwrap()
            .get_file_entry_for_digest(&file_digest)
            .await
            .unwrap()
            .get_file_path_locked(|p| async move { Ok(PathBuf::from(p)) })
            .await
            .unwrap();
        (cas_store, dir_digest, content, cas_path)
    }

    /// On macOS an executable is a `clonefile(2)` clone of the CAS blob: it
    /// has the bytes and the 0o555 mode the copy path produces, on its own
    /// inode, and the CAS blob keeps its inode, its 0o444 mode, its single
    /// link and its bytes.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_construct_executable_clones_cas_blob() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let (cas_store, dir_digest, content, cas_path) = setup_executable_store(&temp_dir).await;
        let cas_before = stat_blob(&cas_path).await;
        assert_eq!(cas_before.mode, 0o444, "CAS blobs are stored read-only");
        assert_eq!(cas_before.nlink, 1);

        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                max_entries: 10,
                max_size_bytes: 1024 * 1024,
                cache_root: temp_dir.path().join("cache"),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store,
        )
        .await?;
        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;

        let stats = cache.stats().await;
        assert_eq!(stats.executable_clone_hits, 1, "executable must be cloned");
        assert_eq!(stats.file_copy_hits, 0, "nothing may be copied");

        // Both the cache entry and the action's materialized tree.
        for file in [
            cache.get_cache_path(&dir_digest).join("tool"),
            dest.join("tool"),
        ] {
            let got = stat_blob(&file).await;
            assert_eq!(got.mode, 0o555, "{}: mode", file.display());
            assert_eq!(got.content, content, "{}: bytes", file.display());
            assert_ne!(got.ino, cas_before.ino, "{}: private inode", file.display());
            assert_eq!(got.nlink, 1, "{}: not a hardlink", file.display());
        }

        assert_eq!(
            stat_blob(&cas_path).await,
            cas_before,
            "CAS blob inode, mode, link count and bytes must be untouched"
        );
        Ok(())
    }

    /// Copy-on-write isolation: rewriting, truncating and chmod-ing the
    /// cloned executable never reaches the CAS blob it shares blocks with.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_executable_clone_is_isolated_from_cas_blob() -> Result<(), Error> {
        use std::os::unix::fs::PermissionsExt;

        use tokio::io::{AsyncSeekExt, AsyncWriteExt};

        let temp_dir = TempDir::new().unwrap();
        let (cas_store, dir_digest, content, cas_path) = setup_executable_store(&temp_dir).await;
        let cas_before = stat_blob(&cas_path).await;

        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                max_entries: 10,
                max_size_bytes: 1024 * 1024,
                cache_root: temp_dir.path().join("cache"),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store,
        )
        .await?;
        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;
        assert_eq!(cache.stats().await.executable_clone_hits, 1);
        let clone = cache.get_cache_path(&dir_digest).join("tool");

        // chmod the clone.
        fs::set_permissions(&clone, std::fs::Permissions::from_mode(0o700)).await?;
        assert_eq!(stat_blob(&cas_path).await, cas_before, "after chmod");

        // Overwrite a range in the middle of the clone, in place.
        let mut file = fs::OpenOptions::new().write(true).open(&clone).await?;
        file.seek(std::io::SeekFrom::Start(8192)).await?;
        file.write_all(&vec![0xAA; 20_000]).await?;
        file.sync_all().await?;
        drop(file);
        assert_eq!(stat_blob(&cas_path).await, cas_before, "after overwrite");
        let mut expected = content.clone();
        expected[8192..28_192].fill(0xAA);
        assert_eq!(fs::read(&clone).await?, expected, "the write hit the clone");

        // Truncate the clone.
        let file = fs::OpenOptions::new().write(true).open(&clone).await?;
        file.set_len(100).await?;
        file.sync_all().await?;
        drop(file);
        assert_eq!(stat_blob(&cas_path).await, cas_before, "after truncate");
        assert_eq!(fs::metadata(&clone).await?.len(), 100);

        // The action's tree is a clone of the entry taken before any of
        // that, so it is still pristine.
        assert_eq!(fs::read(dest.join("tool")).await?, content);
        Ok(())
    }

    /// The clone owns a reference to its data blocks: evicting the CAS blob
    /// from the `FilesystemStore` (rename to temp, then unlink) leaves the
    /// cached executable intact and readable.
    /// Polls for up to five seconds until no file under `root` (recursively)
    /// matches `counts`, for files a store unlinks in the background.
    /// Returns how many still matched on the last look.
    #[cfg(target_os = "macos")]
    async fn wait_until_no_files_under(
        root: &Path,
        counts: impl Fn(&std::fs::Metadata) -> bool + Sync,
    ) -> Result<usize, Error> {
        let mut files_left = usize::MAX;
        for _ in 0..500 {
            files_left = 0;
            let mut pending = vec![root.to_path_buf()];
            while let Some(dir) = pending.pop() {
                let mut entries = fs::read_dir(&dir).await?;
                while let Some(entry) = entries.next_entry().await? {
                    if entry.file_type().await?.is_dir() {
                        pending.push(entry.path());
                    } else if counts(&entry.metadata().await?) {
                        files_left += 1;
                    }
                }
            }
            if files_left == 0 {
                break;
            }
            tokio::time::sleep(core::time::Duration::from_millis(10)).await;
        }
        Ok(files_left)
    }

    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_executable_clone_survives_cas_eviction() -> Result<(), Error> {
        use nativelink_util::store_trait::StoreDriver;

        let temp_dir = TempDir::new().unwrap();
        let (cas_store, dir_digest, content, cas_path) = setup_executable_store(&temp_dir).await;
        let file_digest = DigestInfo::new([21u8; 32], content.len() as u64);

        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                max_entries: 10,
                max_size_bytes: 1024 * 1024,
                cache_root: temp_dir.path().join("cache"),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store.clone(),
        )
        .await?;
        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;
        assert_eq!(cache.stats().await.executable_clone_hits, 1);

        // Evict the blob through the store itself (rename to the temp
        // directory, unlink once the entry drops), and wait for the file to
        // really leave the disk.
        let filesystem_store = cas_store
            .fast_store()
            .downcast_ref::<FilesystemStore>(None)
            .unwrap()
            .get_arc()
            .unwrap();
        assert!(
            Pin::new(filesystem_store.as_ref())
                .remove(file_digest.into())
                .await?,
            "the blob must have been in the filesystem store"
        );
        assert!(
            filesystem_store
                .get_file_entry_for_digest(&file_digest)
                .await
                .is_err()
        );
        assert!(!cas_path.exists(), "eviction must move the CAS blob away");
        let blob_files_left = wait_until_no_files_under(&temp_dir.path().join("cas_temp"), |m| {
            m.len() == content.len() as u64
        })
        .await?;
        assert_eq!(blob_files_left, 0, "the evicted blob must be unlinked");

        for file in [
            cache.get_cache_path(&dir_digest).join("tool"),
            dest.join("tool"),
        ] {
            let got = stat_blob(&file).await;
            assert_eq!(got.content, content, "{}", file.display());
            assert_eq!(got.mode, 0o555, "{}", file.display());
        }
        Ok(())
    }

    /// Clones racing the store's own eviction of the same blob: the clone is
    /// taken under the entry path lock, so each attempt either clones the
    /// complete blob (fetched back into the fast tier if the eviction got
    /// there first) or finds it gone and falls back to the copy. Every
    /// materialized executable must be byte-exact and 0o555 either way.
    ///
    /// The copy fallback reads through `FastSlowStore::get_part`, which
    /// retries when the fast tier is evicted out from under it. That retry
    /// used to recurse and overflow this test's stack.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_executable_clone_races_cas_eviction() -> Result<(), Error> {
        use nativelink_util::store_trait::StoreDriver;

        const ROUNDS: usize = 200;
        const CLONES_PER_ROUND: usize = 8;

        let temp_dir = TempDir::new().unwrap();
        let (cas_store, _dir_digest, content, _cas_path) = setup_executable_store(&temp_dir).await;
        let file_digest = DigestInfo::new([21u8; 32], content.len() as u64);
        let filesystem_store = cas_store
            .fast_store()
            .downcast_ref::<FilesystemStore>(None)
            .unwrap()
            .get_arc()
            .unwrap();
        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                cache_root: temp_dir.path().join("cache"),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store,
        )
        .await?;
        let file_node = FileNode {
            name: "tool".to_string(),
            digest: Some(file_digest.into()),
            is_executable: true,
            ..Default::default()
        };

        for round in 0..ROUNDS {
            let mut parents = Vec::new();
            for i in 0..CLONES_PER_ROUND {
                let parent = temp_dir.path().join(format!("r{round}-{i}"));
                fs::create_dir_all(&parent).await?;
                parents.push(parent);
            }
            // One eviction per round, swept across the windows of
            // `create_file` by a delay that varies with the round.
            let evict = async {
                tokio::time::sleep(core::time::Duration::from_micros((round % 25) as u64 * 40))
                    .await;
                Pin::new(filesystem_store.as_ref())
                    .remove(file_digest.into())
                    .await
            };
            let creates = futures::future::join_all(
                parents
                    .iter()
                    .map(|parent| cache.create_file_inode(parent, &file_node)),
            );
            let (evicted, created) = tokio::join!(evict, creates);
            evicted?;
            for (parent, result) in parents.iter().zip(created) {
                result?;
                let got = stat_blob(&parent.join("tool")).await;
                assert_eq!(got.mode, 0o555, "round {round}");
                assert_eq!(got.nlink, 1, "round {round}");
                assert!(got.content == content, "round {round}: wrong bytes");
                fs::remove_dir_all(parent).await?;
            }
        }

        // Every file was built by one path or the other, never neither.
        let stats = cache.stats().await;
        assert_eq!(
            stats.executable_clone_hits + stats.file_copy_hits,
            (ROUNDS * CLONES_PER_ROUND) as u64
        );
        assert!(stats.executable_clone_hits > 0, "{stats:?}");
        Ok(())
    }

    /// When `clonefile(2)` fails — here because the destination already
    /// exists (EEXIST) — the executable is built by the fetch+write copy
    /// instead, with the same bytes and mode, and the CAS blob is still
    /// untouched.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_executable_clone_failure_falls_back_to_copy() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let (cas_store, _dir_digest, content, cas_path) = setup_executable_store(&temp_dir).await;
        let cas_before = stat_blob(&cas_path).await;

        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                cache_root: temp_dir.path().join("cache"),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store,
        )
        .await?;

        // A leftover at the destination: clonefile(2) refuses to replace
        // it and leaves it alone, and the copy overwrites it as it always
        // has.
        let parent = temp_dir.path().join("parent");
        fs::create_dir_all(&parent).await?;
        let dst = parent.join("tool");
        fs::write(&dst, b"stale").await?;

        let file_node = FileNode {
            name: "tool".to_string(),
            digest: Some(DigestInfo::new([21u8; 32], content.len() as u64).into()),
            is_executable: true,
            ..Default::default()
        };
        cache.create_file_inode(&parent, &file_node).await?;

        let stats = cache.stats().await;
        assert_eq!(stats.executable_clone_hits, 0, "the clone must have failed");
        assert_eq!(stats.file_copy_hits, 1, "the copy must have run");
        let got = stat_blob(&dst).await;
        assert_eq!(got.content, content);
        assert_eq!(got.mode, 0o555);
        assert_ne!(got.ino, cas_before.ino);
        assert_eq!(stat_blob(&cas_path).await, cas_before);
        Ok(())
    }

    /// The default: without `experimental_clone_executables` an executable
    /// is built by the fetch+write copy, exactly as before the option
    /// existed, and nothing is cloned or probed.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_executable_copied_unless_clone_enabled() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let (cas_store, dir_digest, content, cas_path) = setup_executable_store(&temp_dir).await;
        let cas_before = stat_blob(&cas_path).await;

        let cache_root = temp_dir.path().join("cache");
        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                max_entries: 10,
                max_size_bytes: 1024 * 1024,
                cache_root: cache_root.clone(),
                ..Default::default()
            },
            cas_store,
        )
        .await?;
        assert!(!cache.config.experimental_clone_executables, "default");
        assert!(!cache.clone_executables);
        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;

        let stats = cache.stats().await;
        assert_eq!(stats.executable_clone_hits, 0, "nothing may be cloned");
        assert_eq!(stats.file_copy_hits, 1, "the executable must be copied");
        let got = stat_blob(&cache.get_cache_path(&dir_digest).join("tool")).await;
        assert_eq!(got.mode, 0o555);
        assert_eq!(got.content, content);
        assert_ne!(got.ino, cas_before.ino);
        assert_eq!(stat_blob(&cas_path).await, cas_before);
        Ok(())
    }

    /// The startup probe succeeds when the store and the cache share a
    /// volume, and cleans up after itself on both sides.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_clone_probe_succeeds_and_leaves_nothing() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let (cas_store, _slow_store) = make_fast_slow_store(&temp_dir).await;
        let cache_root = temp_dir.path().join("cache");
        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                cache_root: cache_root.clone(),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store,
        )
        .await?;
        assert!(cache.clone_executables, "same volume: probe must succeed");
        assert!(!logs_contain("executable files will be copied"));
        assert!(!cache_root.join(CLONE_PROBE_NAME).exists());

        // The store deletes its own probe file in the background.
        let files_left =
            wait_until_no_files_under(&temp_dir.path().join("cas_temp"), |_| true).await?;
        assert_eq!(files_left, 0, "probe file left in the store's temp dir");
        Ok(())
    }

    /// A failed startup probe is logged once and turns cloning off for the
    /// life of the cache: executables are copied without a clone attempt.
    /// The failure here is a `cache_root` the probe cannot write to (EACCES);
    /// a cross-volume layout (EXDEV) takes the same branch.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_clone_probe_failure_disables_cloning() -> Result<(), Error> {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // root ignores directory permissions, so the probe would succeed.
            return Ok(());
        }

        let temp_dir = TempDir::new().unwrap();
        let (cas_store, dir_digest, content, _cas_path) = setup_executable_store(&temp_dir).await;
        let cache_root = temp_dir.path().join("cache");
        fs::create_dir_all(&cache_root).await?;
        fs::set_permissions(&cache_root, std::fs::Permissions::from_mode(0o555)).await?;
        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                max_entries: 10,
                max_size_bytes: 1024 * 1024,
                cache_root: cache_root.clone(),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store,
        )
        .await;
        fs::set_permissions(&cache_root, std::fs::Permissions::from_mode(0o755)).await?;
        let cache = cache?;

        assert!(!cache.clone_executables, "the probe must have failed");
        assert!(logs_contain("cannot be cloned into the directory cache"));
        assert!(logs_contain("executable files will be copied"));

        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;
        let stats = cache.stats().await;
        assert_eq!(stats.executable_clone_hits, 0);
        assert_eq!(stats.file_copy_hits, 1);
        let got = stat_blob(&dest.join("tool")).await;
        assert_eq!(got.mode, 0o555);
        assert_eq!(got.content, content);
        Ok(())
    }

    /// The window between `populate_fast_store` and the clone: the blob is
    /// populated but gone from the filesystem tier by the time its entry is
    /// looked up. Staged deterministically by pointing the cache's
    /// `FilesystemStore` handle at a second, empty store, so the populate
    /// succeeds against the real fast tier and the lookup finds nothing. The
    /// executable must then be built, correctly, by the copy.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_executable_copied_when_blob_vanishes_before_clone() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let (cas_store, dir_digest, content, cas_path) = setup_executable_store(&temp_dir).await;
        let cas_before = stat_blob(&cas_path).await;

        let mut cache = DirectoryCache::new(
            DirectoryCacheConfig {
                max_entries: 10,
                max_size_bytes: 1024 * 1024,
                cache_root: temp_dir.path().join("cache"),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store,
        )
        .await?;
        assert!(cache.clone_executables);
        let empty_store = FilesystemStore::new(&FilesystemSpec {
            content_path: temp_dir
                .path()
                .join("empty_content")
                .to_string_lossy()
                .into_owned(),
            temp_path: temp_dir
                .path()
                .join("empty_temp")
                .to_string_lossy()
                .into_owned(),
            eviction_policy: None,
            ..Default::default()
        })
        .await?;
        cache.filesystem_store = Some(empty_store);

        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;

        let stats = cache.stats().await;
        assert_eq!(stats.executable_clone_hits, 0, "there was nothing to clone");
        assert_eq!(stats.file_copy_hits, 1, "the copy must have run");
        for file in [
            cache.get_cache_path(&dir_digest).join("tool"),
            dest.join("tool"),
        ] {
            let got = stat_blob(&file).await;
            assert_eq!(got.mode, 0o555, "{}", file.display());
            assert_eq!(got.nlink, 1, "{}", file.display());
            assert!(got.content == content, "{}: wrong bytes", file.display());
        }
        assert_eq!(stat_blob(&cas_path).await, cas_before);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    use nativelink_util::fs_util::file_metadata_for_tests::{
        set_file_flags, set_xattr, xattr_names,
    };

    /// A CAS blob carrying an extended attribute is not cloned — the clone
    /// would hand that attribute to the action — but copied, and the copy
    /// does not have it.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_executable_with_xattr_on_blob_is_copied() -> Result<(), Error> {
        let temp_dir = TempDir::new().unwrap();
        let (cas_store, dir_digest, content, cas_path) = setup_executable_store(&temp_dir).await;
        {
            use std::os::unix::fs::PermissionsExt;

            // Setting an attribute needs write permission; the blob is 0o444.
            fs::set_permissions(&cas_path, std::fs::Permissions::from_mode(0o644)).await?;
            set_xattr(&cas_path, "com.apple.quarantine", b"0081;0;test;");
            fs::set_permissions(&cas_path, std::fs::Permissions::from_mode(0o444)).await?;
        }
        assert!(xattr_names(&cas_path).contains(&"com.apple.quarantine".to_string()));

        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                max_entries: 10,
                max_size_bytes: 1024 * 1024,
                cache_root: temp_dir.path().join("cache"),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store,
        )
        .await?;
        assert!(cache.clone_executables);
        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;

        let stats = cache.stats().await;
        assert_eq!(stats.executable_clone_hits, 0, "a dirty blob is not cloned");
        assert_eq!(
            stats.executable_clone_misses, 1,
            "the failed clone is counted"
        );
        assert_eq!(stats.file_copy_hits, 1, "it is copied");
        for file in [
            cache.get_cache_path(&dir_digest).join("tool"),
            dest.join("tool"),
        ] {
            let got = stat_blob(&file).await;
            assert_eq!(got.mode, 0o555, "{}", file.display());
            assert!(got.content == content, "{}: wrong bytes", file.display());
            assert!(
                !xattr_names(&file).contains(&"com.apple.quarantine".to_string()),
                "{}: inherited the blob's attribute",
                file.display()
            );
        }
        Ok(())
    }

    /// A CAS blob carrying a BSD file flag is copied, not cloned: the clone
    /// would inherit the flag, and an immutable (`uchg`) clone could be
    /// neither chmod'd nor ever deleted from the cache. Nothing in the cache
    /// entry or the action tree carries a flag afterwards.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_executable_with_file_flags_on_blob_is_copied() -> Result<(), Error> {
        use std::os::macos::fs::MetadataExt;

        for (name, flags) in [("nodump", libc::UF_NODUMP), ("uchg", libc::UF_IMMUTABLE)] {
            let temp_dir = TempDir::new().unwrap();
            let (cas_store, dir_digest, content, cas_path) =
                setup_executable_store(&temp_dir).await;
            set_file_flags(&cas_path, flags);

            let cache_root = temp_dir.path().join("cache");
            let cache = DirectoryCache::new(
                DirectoryCacheConfig {
                    max_entries: 10,
                    max_size_bytes: 1024 * 1024,
                    cache_root: cache_root.clone(),
                    experimental_clone_executables: true,
                    ..Default::default()
                },
                cas_store,
            )
            .await?;
            let dest = temp_dir.path().join("dest");
            let result = cache.get_or_create(dir_digest, &dest).await;
            // Clear the flag before any assertion can fail, so the temp
            // directory (and the immutable blob in it) can be deleted.
            set_file_flags(&cas_path, 0);
            result?;

            let stats = cache.stats().await;
            assert_eq!(stats.executable_clone_hits, 0, "{name}: not cloned");
            assert_eq!(stats.executable_clone_misses, 1, "{name}: miss counted");
            assert_eq!(stats.file_copy_hits, 1, "{name}: copied");
            for file in [
                cache.get_cache_path(&dir_digest).join("tool"),
                dest.join("tool"),
            ] {
                let got = stat_blob(&file).await;
                assert_eq!(got.mode, 0o555, "{name}: {}", file.display());
                assert!(got.content == content, "{name}: wrong bytes");
                assert_eq!(
                    fs::metadata(&file).await?.st_flags(),
                    0,
                    "{name}: {} inherited a file flag",
                    file.display()
                );
            }
            // Nothing immutable is left behind anywhere under the cache.
            fs::remove_dir_all(&dest).await?;
            fs::remove_dir_all(&cache_root).await?;
        }
        Ok(())
    }

    /// Without a `FilesystemStore` fast tier there is no blob file to clone
    /// or hardlink, so every file is copied, executable or not, with the
    /// modes the copy path always produced.
    #[cfg(unix)]
    #[nativelink_test]
    async fn test_executable_copied_without_filesystem_store() -> Result<(), Error> {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = TempDir::new().unwrap();
        let fast_store = MemoryStore::new(&MemorySpec::default());
        let slow_store = MemoryStore::new(&MemorySpec::default());
        let cas_store = FastSlowStore::new(
            &FastSlowSpec {
                fast: StoreSpec::Memory(MemorySpec::default()),
                slow: StoreSpec::Memory(MemorySpec::default()),
                fast_direction: StoreDirection::default(),
                slow_direction: StoreDirection::default(),
                bypass_dedup_threshold_bytes: 0,
                has_slow_write_wait_timeout_s: 0,
                leader_inactivity_timeout_s: 0,
            },
            Store::new(fast_store),
            Store::new(slow_store.clone()),
        );
        let slow_store = Store::new(slow_store);

        let tool = upload_blob(&slow_store, 31, b"#!/bin/sh\necho ran\n").await;
        let data = upload_blob(&slow_store, 32, b"plain data").await;
        let directory = ProtoDirectory {
            files: vec![
                FileNode {
                    name: "data".to_string(),
                    digest: Some(data.into()),
                    is_executable: false,
                    ..Default::default()
                },
                FileNode {
                    name: "tool".to_string(),
                    digest: Some(tool.into()),
                    is_executable: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut dir_data = Vec::new();
        directory.encode(&mut dir_data).unwrap();
        let dir_digest = upload_blob(&slow_store, 33, &dir_data).await;

        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                max_entries: 10,
                max_size_bytes: 1024 * 1024,
                cache_root: temp_dir.path().join("cache"),
                experimental_clone_executables: true,
                ..Default::default()
            },
            cas_store,
        )
        .await?;
        let dest = temp_dir.path().join("dest");
        cache.get_or_create(dir_digest, &dest).await?;

        let stats = cache.stats().await;
        assert_eq!(stats.executable_clone_hits, 0);
        assert_eq!(stats.file_copy_hits, 2);
        let mode = |name: &'static str| {
            let path = dest.join(name);
            async move {
                fs::metadata(&path)
                    .await
                    .map(|m| m.permissions().mode() & 0o7777)
            }
        };
        assert_eq!(mode("tool").await?, 0o555);
        assert_eq!(mode("data").await?, 0o444);
        assert_eq!(fs::read(dest.join("tool")).await?, b"#!/bin/sh\necho ran\n");
        assert_eq!(fs::read(dest.join("data")).await?, b"plain data");
        Ok(())
    }

    /// A thin little-endian Mach-O header of `filetype`, padded like a file.
    #[cfg(target_os = "macos")]
    fn mach_o(filetype: u32, tag: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        for word in [0xfeed_facf_u32, 0x0100_000c, 0, filetype] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.resize(4096, tag);
        bytes
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_is_shareable_code_classifies_by_header() {
        const MH_OBJECT: u32 = 0x1;
        const MH_EXECUTE: u32 = 0x2;
        const MH_DYLIB: u32 = 0x6;
        const MH_BUNDLE: u32 = 0x8;
        // A universal binary whose first slice, at offset 64, is `slice`.
        let universal = |slice: &[u8]| {
            let mut bytes = Vec::new();
            for word in [0xcafe_babe_u32, 1, 0x0100_000c, 0, 64, 4096, 0] {
                bytes.extend_from_slice(&word.to_be_bytes());
            }
            bytes.resize(64, 0);
            bytes.extend_from_slice(slice);
            bytes
        };
        let java_class = [0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 52, 0, 0, 0, 0, 0, 0, 0, 0];
        let cases: Vec<(&str, Vec<u8>, bool)> = vec![
            ("dylib", mach_o(MH_DYLIB, 1), true),
            ("bundle", mach_o(MH_BUNDLE, 1), true),
            ("main executable", mach_o(MH_EXECUTE, 1), false),
            ("object", mach_o(MH_OBJECT, 1), false),
            ("universal dylib", universal(&mach_o(MH_DYLIB, 1)), true),
            (
                "universal main executable",
                universal(&mach_o(MH_EXECUTE, 1)),
                false,
            ),
            ("universal, truncated", universal(&[]), false),
            ("java class", java_class.to_vec(), false),
            ("script", b"#!/bin/sh\necho".to_vec(), true),
            ("shortest script", b"#!".to_vec(), true),
            (
                "text",
                b"# not a script, just a comment line".to_vec(),
                false,
            ),
            ("one byte", b"#".to_vec(), false),
            ("empty", Vec::new(), false),
            (
                "truncated header",
                mach_o(MH_DYLIB, 1)[..12].to_vec(),
                false,
            ),
        ];
        for (name, bytes, expected) in cases {
            let got = nl_fs::is_shareable_code(&mut std::io::Cursor::new(bytes)).unwrap();
            assert_eq!(got, expected, "{name}");
        }
    }

    /// With `experimental_hardlink_code_files`, the libraries and scripts of
    /// a cloned tree are the cache entry's own inodes in every action, and
    /// everything else, main executables included, is private to each.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_code_files_are_hardlinked_into_cloned_trees() -> Result<(), Error> {
        use std::os::unix::fs::MetadataExt;

        const MH_EXECUTE: u32 = 0x2;
        const MH_DYLIB: u32 = 0x6;

        for (hardlink_code_files, subtree_caching) in [(true, false), (true, true), (false, false)]
        {
            let temp_dir = TempDir::new().unwrap();
            let (cas_store, slow_store) = make_fast_slow_store(&temp_dir).await;
            let file = |name: &str, digest: DigestInfo, is_executable| FileNode {
                name: name.to_string(),
                digest: Some(digest.into()),
                is_executable,
                ..Default::default()
            };
            let lib = ProtoDirectory {
                files: vec![
                    // Found by its header, with or without the executable bit.
                    file(
                        "libfoo.dylib",
                        upload_blob(&slow_store, 31, &mach_o(MH_DYLIB, 31)).await,
                        false,
                    ),
                    file(
                        "libjvm.dylib",
                        upload_blob(&slow_store, 32, &mach_o(MH_DYLIB, 32)).await,
                        true,
                    ),
                ],
                ..Default::default()
            };
            let lib_digest = upload_blob(&slow_store, 33, &lib.encode_to_vec()).await;
            let root = ProtoDirectory {
                files: vec![
                    file(
                        "data.txt",
                        upload_blob(&slow_store, 34, b"data").await,
                        true,
                    ),
                    file(
                        "run.sh",
                        upload_blob(&slow_store, 35, b"#!/bin/sh\n").await,
                        true,
                    ),
                    file(
                        "tool",
                        upload_blob(&slow_store, 36, &mach_o(MH_EXECUTE, 36)).await,
                        true,
                    ),
                ],
                directories: vec![DirectoryNode {
                    name: "lib".to_string(),
                    digest: Some(lib_digest.into()),
                }],
                ..Default::default()
            };
            let root_digest = upload_blob(&slow_store, 37, &root.encode_to_vec()).await;

            let cache_root = temp_dir.path().join("cache");
            let cache = DirectoryCache::new(
                DirectoryCacheConfig {
                    cache_root: cache_root.clone(),
                    experimental_hardlink_code_files: hardlink_code_files,
                    experimental_subtree_caching: subtree_caching,
                    ..Default::default()
                },
                cas_store,
            )
            .await?;
            let first = temp_dir.path().join("first");
            let second = temp_dir.path().join("second");
            assert!(!cache.get_or_create(root_digest, &first).await?);
            assert!(cache.get_or_create(root_digest, &second).await?);
            // A different root holding the same library and script: a new
            // entry, and still the same two inodes.
            let mut other_root = root.clone();
            other_root.files.insert(
                1,
                file("extra", upload_blob(&slow_store, 39, b"extra").await, false),
            );
            let other_digest = upload_blob(&slow_store, 38, &other_root.encode_to_vec()).await;
            let third = temp_dir.path().join("third");
            assert!(!cache.get_or_create(other_digest, &third).await?);
            let stats = cache.stats().await;
            let case = format!("hardlink {hardlink_code_files}, subtrees {subtree_caching}");
            assert_eq!(stats.hardlink_hits, 0, "{case}: both trees must be clones");

            let inode = |tree: &Path, name: &str| {
                let path = tree.join(name);
                async move { fs::metadata(&path).await.map(|m| (m.ino(), m.nlink())) }
            };
            for (name, shared) in [
                ("lib/libfoo.dylib", hardlink_code_files),
                ("run.sh", hardlink_code_files),
                ("tool", false),
                ("lib/libjvm.dylib", false),
                ("data.txt", false),
            ] {
                let (first_inode, first_links) = inode(&first, name).await?;
                let (second_inode, _) = inode(&second, name).await?;
                assert_eq!(first_inode == second_inode, shared, "{case}: {name}");
                let (third_inode, _) = inode(&third, name).await?;
                assert_eq!(
                    first_inode == third_inode,
                    shared,
                    "{case}: {name} in a tree with another root"
                );
                assert_eq!(
                    first_links > 2,
                    shared,
                    "{case}: {name} has {first_links} links"
                );
                assert_eq!(
                    fs::read(first.join(name)).await?,
                    fs::read(second.join(name)).await?,
                    "{case}: {name}"
                );
            }
            // Three trees, two code files each; with subtree caching the
            // library is also linked into each of the two parent entries.
            let expected = match (hardlink_code_files, subtree_caching) {
                (false, _) => 0,
                (true, false) => 6,
                (true, true) => 8,
            };
            assert_eq!(stats.code_file_hardlinks, expected, "{case}");
            // With `experimental_hardlink_code_files`, `run.sh` is linked
            // directly from its executable variant without writing a throwaway
            // copy first. Without it, `run.sh` is copied into both entries (+2).
            let expected_copies = match (hardlink_code_files, subtree_caching) {
                (false, false) => 8, // 2 entries * (data.txt, run.sh, tool, libjvm.dylib)
                (true, false) => 6,  // 2 entries * (data.txt, tool, libjvm.dylib)
                (true, true) => 5,   // 2 roots * (data.txt, tool) + 1 lib subtree * (libjvm.dylib)
                (false, true) => unreachable!(),
            };
            assert_eq!(stats.file_copy_hits, expected_copies, "{case}");
            for tree in [&first, &second, &third] {
                for directory in [tree.clone(), tree.join("lib")] {
                    let mut entries = fs::read_dir(&directory).await?;
                    while let Some(entry) = entries.next_entry().await? {
                        let name = entry.file_name();
                        assert!(
                            !name.to_string_lossy().starts_with(".nativelink-link."),
                            "{case}: staging name left behind: {name:?}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// A code file whose filename exceeds 238 bytes pushes `.nativelink-link.<name>`
    /// past APFS's 255-byte `NAME_MAX` (`ENAMETOOLONG`). Post-clone hardlinking
    /// must treat that as best-effort: keep the valid clone in place, leave no
    /// staging files behind, and never fail materialization.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn test_long_code_file_name_falls_back_to_clone_without_error() -> Result<(), Error> {
        use std::os::unix::fs::MetadataExt;

        let temp_dir = TempDir::new().unwrap();
        let (cas_store, slow_store) = make_fast_slow_store(&temp_dir).await;
        // 245 bytes: valid on APFS (<= 255), but with the 17-byte staging
        // prefix `.nativelink-link.` it is 262 bytes (ENAMETOOLONG).
        let long_name = format!("{}.sh", "a".repeat(242));
        let script = b"#!/bin/sh\necho ok\n";
        let script_digest = upload_blob(&slow_store, 41, script).await;
        let root = ProtoDirectory {
            files: vec![FileNode {
                name: long_name.clone(),
                digest: Some(script_digest.into()),
                is_executable: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let root_digest = upload_blob(&slow_store, 42, &root.encode_to_vec()).await;

        let cache = DirectoryCache::new(
            DirectoryCacheConfig {
                cache_root: temp_dir.path().join("cache"),
                experimental_hardlink_code_files: true,
                ..Default::default()
            },
            cas_store,
        )
        .await?;

        let first = temp_dir.path().join("first");
        let second = temp_dir.path().join("second");
        assert!(!cache.get_or_create(root_digest, &first).await?);
        assert!(cache.get_or_create(root_digest, &second).await?);

        let stats = cache.stats().await;
        assert_eq!(stats.hardlink_hits, 0, "both trees must be clones");
        assert_eq!(
            stats.code_file_hardlinks, 0,
            "ENAMETOOLONG staging must fall back to keeping the clone"
        );
        assert_eq!(fs::read(first.join(&long_name)).await?, script);
        assert_eq!(fs::read(second.join(&long_name)).await?, script);
        assert_ne!(
            fs::metadata(first.join(&long_name)).await?.ino(),
            fs::metadata(second.join(&long_name)).await?.ino(),
            "fallback keeps each tree's private cloned inode"
        );
        for tree in [&first, &second] {
            let mut entries = fs::read_dir(tree).await?;
            while let Some(entry) = entries.next_entry().await? {
                let name = entry.file_name();
                assert!(
                    !name.to_string_lossy().starts_with(".nativelink-link."),
                    "staging name left behind: {name:?}"
                );
            }
        }
        Ok(())
    }
}
