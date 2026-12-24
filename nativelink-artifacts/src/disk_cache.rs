// Copyright 2026 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Business Source License, Version 1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may request a copy of the License by emailing contact@nativelink.com.
//
// Use of this module requires an enterprise license agreement, which can be
// attained by emailing contact@nativelink.com or signing up for Nativelink
// Cloud at app.nativelink.com.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Worker-local content-addressed disk cache for multi-gigabyte artifacts.
//!
//! Designed for remote execution workers running concurrent test actions:
//!
//! - **Sharded content-addressed layout** (`blobs/<algo>/<h0..2>/<h2..4>/<hash>`).
//! - **Cross-process and in-process singleflight locking**: if multiple test
//!   actions on the same worker request the same 5 GiB baseline simultaneously,
//!   only one downloads it while the others wait and then reuse the cached file.
//! - **Atomic verified writes**: downloads stage to `tmp/`, verify the digest
//!   while streaming, mark read-only (`0o444` on Unix), and atomically rename.
//! - **Pin-aware LRU garbage collection**: explicitly pinned entries are
//!   protected from LRU eviction until unpinned or expired.

use core::fmt::{self, Display, Formatter};
use core::future::Future;
use core::str::FromStr;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nativelink_error::{Code, Error, make_err, make_input_err};
use nativelink_util::digest_hasher::DigestHasher;
use nativelink_util::spawn_blocking;
use parking_lot::Mutex as SyncMutex;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::digest::{ArtifactRef, HashAlgorithm};
use crate::retention::{PinManifest, RetentionPolicy};

/// How a cached artifact is exposed to the consuming test action.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterializeMode {
    /// Return the read-only path inside the worker disk cache directly
    /// (zero-copy, zero extra disk space).
    #[default]
    Path,
    /// Create a hardlink at the requested destination path (zero-copy, instant;
    /// falls back to copying if source and destination are on different
    /// filesystems).
    Hardlink,
    /// Create a symbolic link at the requested destination path.
    Symlink,
    /// Copy the file to the requested destination path (for tests that need a
    /// writable local copy).
    Copy,
}

impl Display for MaterializeMode {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path => f.write_str("path"),
            Self::Hardlink => f.write_str("hardlink"),
            Self::Symlink => f.write_str("symlink"),
            Self::Copy => f.write_str("copy"),
        }
    }
}

impl FromStr for MaterializeMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "path" => Ok(Self::Path),
            "hardlink" => Ok(Self::Hardlink),
            "symlink" => Ok(Self::Symlink),
            "copy" => Ok(Self::Copy),
            other => Err(make_input_err!(
                "Unsupported materialize mode '{other}'; expected path, hardlink, symlink, or copy"
            )),
        }
    }
}

/// Configuration for a worker-local [`DiskCache`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiskCacheConfig {
    /// Root directory for cached blobs, staging files, lockfiles, and pin
    /// metadata.
    pub root_dir: PathBuf,
    /// Maximum target size in bytes for the local cache during GC. `0` disables
    /// size-based LRU eviction (only expired pins are pruned when explicitly
    /// requested).
    pub max_bytes: u64,
    /// If `true`, automatically runs pin-aware LRU eviction after populating a
    /// new entry when `max_bytes > 0`.
    pub auto_evict: bool,
}

impl DiskCacheConfig {
    /// Creates a new configuration rooted at `root_dir` with `max_bytes` (0 =
    /// unlimited) and automatic eviction enabled when `max_bytes > 0`.
    #[must_use]
    pub const fn new(root_dir: PathBuf, max_bytes: u64) -> Self {
        Self {
            root_dir,
            max_bytes,
            auto_evict: max_bytes > 0,
        }
    }
}

/// Summary of a disk cache lookup or population.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CachedArtifact {
    /// Verified artifact reference with exact `size_bytes`.
    pub artifact: ArtifactRef,
    /// Read-only path inside the worker disk cache.
    pub cache_path: PathBuf,
    /// Final path materialized for the caller (equals `cache_path` when
    /// [`MaterializeMode::Path`] is used).
    pub materialized_path: PathBuf,
    /// `true` if served from the local worker disk cache without downloading.
    pub cache_hit: bool,
}

/// Summary returned by [`DiskCache::gc`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CacheGcReport {
    /// Total cached bytes before GC.
    pub bytes_before: u64,
    /// Total cached bytes after GC.
    pub bytes_after: u64,
    /// Number of blob files removed.
    pub evicted_blobs: usize,
    /// Number of bytes freed.
    pub evicted_bytes: u64,
    /// Number of pinned blobs retained and protected from LRU eviction.
    pub protected_pins: usize,
    /// Expired pin records removed from the local pin manifest.
    pub expired_pins_removed: usize,
}

/// Streaming writer into a staging file inside [`DiskCache`] that hashes data
/// on the fly and verifies the digest before atomic publication.
#[derive(Debug)]
pub struct StagingWriter {
    tmp_path: PathBuf,
    file: Option<tokio::fs::File>,
    hasher: nativelink_util::digest_hasher::DigestHasherImpl,
    algorithm: HashAlgorithm,
    bytes_written: u64,
    committed: bool,
}

impl StagingWriter {
    /// Appends a chunk to the staging file and updates the running hash.
    pub async fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), Error> {
        let file = self.file.as_mut().ok_or_else(|| {
            make_err!(
                Code::Internal,
                "Staging file '{}' is already closed",
                self.tmp_path.display()
            )
        })?;
        file.write_all(chunk).await.map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to write chunk to staging file '{}': {err}",
                self.tmp_path.display()
            )
        })?;
        self.hasher.update(chunk);
        self.bytes_written = self
            .bytes_written
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| make_err!(Code::OutOfRange, "Staged artifact size overflow"))?;
        Ok(())
    }

    /// Returns the number of bytes written so far.
    #[must_use]
    pub const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Flushes the staging file, verifies its computed hash (and expected size,
    /// if provided) against `expected`, creates the shard parent directory, and
    /// sets read-only permissions so the file is ready for atomic rename.
    async fn verify_and_prepare(
        mut self,
        expected: &ArtifactRef,
        final_path: &Path,
    ) -> Result<VerifiedStaging, Error> {
        if let Some(mut file) = self.file.take() {
            file.flush().await.map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to flush staging file '{}': {err}",
                    self.tmp_path.display()
                )
            })?;
        }

        let actual_digest = self.hasher.finalize_digest();
        let actual_hash = hex::encode(actual_digest.packed_hash().as_slice());
        if actual_hash != expected.hash {
            drop(tokio::fs::remove_file(&self.tmp_path).await);
            return Err(make_err!(
                Code::DataLoss,
                "Artifact checksum mismatch for {}: expected {}, got {}",
                self.algorithm,
                expected.hash,
                actual_hash
            ));
        }
        if let Some(expected_size) = expected.size_bytes
            && self.bytes_written != expected_size
        {
            drop(tokio::fs::remove_file(&self.tmp_path).await);
            return Err(make_err!(
                Code::DataLoss,
                "Artifact size mismatch for {}: expected {expected_size} bytes, got {} bytes",
                expected,
                self.bytes_written
            ));
        }

        if let Some(parent) = final_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to create cache shard directory '{}': {err}",
                    parent.display()
                )
            })?;
        }

        set_readonly(&self.tmp_path).await?;
        let verified = ArtifactRef::new(self.algorithm, actual_hash, Some(self.bytes_written))?;
        let tmp_path = core::mem::take(&mut self.tmp_path);
        self.committed = true;

        Ok(VerifiedStaging {
            tmp_path,
            verified,
            published: false,
        })
    }
}

impl Drop for StagingWriter {
    fn drop(&mut self) {
        if !self.committed && !self.tmp_path.as_os_str().is_empty() {
            drop(std::fs::remove_file(&self.tmp_path));
        }
    }
}

struct VerifiedStaging {
    tmp_path: PathBuf,
    verified: ArtifactRef,
    published: bool,
}

impl VerifiedStaging {
    async fn publish_to(mut self, final_path: &Path) -> Result<ArtifactRef, Error> {
        tokio::fs::rename(&self.tmp_path, final_path)
            .await
            .map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to publish cached blob '{}' -> '{}': {err}",
                    self.tmp_path.display(),
                    final_path.display()
                )
            })?;
        self.published = true;
        Ok(self.verified.clone())
    }
}

impl Drop for VerifiedStaging {
    fn drop(&mut self) {
        if !self.published && !self.tmp_path.as_os_str().is_empty() {
            drop(remove_readonly_file(&self.tmp_path));
        }
    }
}

/// Worker-local content-addressed disk cache.
#[derive(Debug, Clone)]
pub struct DiskCache {
    config: DiskCacheConfig,
    in_process_locks: Arc<SyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
}

impl DiskCache {
    /// Initializes a [`DiskCache`] and ensures its directory structure exists.
    pub fn new(config: DiskCacheConfig) -> Result<Self, Error> {
        for subdir in ["blobs", "tmp", "locks"] {
            std::fs::create_dir_all(config.root_dir.join(subdir)).map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to initialize disk cache directory '{}/{subdir}': {err}",
                    config.root_dir.display()
                )
            })?;
        }
        Ok(Self {
            config,
            in_process_locks: Arc::new(SyncMutex::new(HashMap::new())),
        })
    }

    /// Returns the configuration of this cache.
    #[must_use]
    pub const fn config(&self) -> &DiskCacheConfig {
        &self.config
    }

    /// Returns the path of the local pin manifest file.
    #[must_use]
    pub fn pins_manifest_path(&self) -> PathBuf {
        self.config.root_dir.join("pins.json")
    }

    /// Computes the sharded on-disk path for `artifact`.
    #[must_use]
    pub fn blob_path(&self, artifact: &ArtifactRef) -> PathBuf {
        let h = &artifact.hash;
        self.config
            .root_dir
            .join("blobs")
            .join(artifact.algorithm.as_str())
            .join(&h[0..2])
            .join(&h[2..4])
            .join(h)
    }

    /// Returns the cached blob path and byte size if present on disk (touching
    /// its modification time for LRU tracking).
    pub async fn get_if_present(
        &self,
        artifact: &ArtifactRef,
    ) -> Result<Option<ArtifactRef>, Error> {
        let path = self.blob_path(artifact);
        let Ok(meta) = tokio::fs::metadata(&path).await else {
            return Ok(None);
        };
        let actual_size = meta.len();
        if let Some(expected_size) = artifact.size_bytes
            && actual_size != expected_size
        {
            warn!(
                path = %path.display(),
                expected_size,
                actual_size,
                "Cached blob size mismatch; treating as cache miss"
            );
            return Ok(None);
        }
        touch_mtime(&path).await;
        Ok(Some(artifact.with_size(actual_size)))
    }

    /// Attempts to serve and materialize `artifact` directly from the local
    /// disk cache without downloading.
    ///
    /// Acquires `locks/pins.lock` only after observing the blob on disk so
    /// existence check, optional local pinning, and metadata materialization
    /// (`hardlink`/`symlink`, or opening an fd for `copy`) are atomic with
    /// respect to concurrent GC. Returns `Ok(None)` if the blob is absent or
    /// was evicted before the lock was acquired.
    pub async fn try_materialize_cached(
        &self,
        artifact: &ArtifactRef,
        destination: Option<&Path>,
        mode: MaterializeMode,
        pin_local: Option<RetentionPolicy>,
    ) -> Result<Option<CachedArtifact>, Error> {
        let Some((cached, _reader)) = self
            .try_materialize_cached_inner(artifact, destination, mode, pin_local, false)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(cached))
    }

    async fn try_materialize_cached_inner(
        &self,
        artifact: &ArtifactRef,
        destination: Option<&Path>,
        mode: MaterializeMode,
        pin_local: Option<RetentionPolicy>,
        open_reader: bool,
    ) -> Result<Option<(CachedArtifact, Option<tokio::fs::File>)>, Error> {
        // Quick lock-free miss check so cold fetches never touch `pins.lock`.
        let cache_path = self.blob_path(artifact);
        if tokio::fs::metadata(&cache_path).await.is_err() {
            return Ok(None);
        }

        let pins_lock_path = self.config.root_dir.join("locks").join("pins.lock");
        let pins_guard = acquire_file_lock(pins_lock_path).await?;

        let Some(verified) = self.get_if_present(artifact).await? else {
            return Ok(None);
        };

        if let Some(policy) = pin_local {
            self.record_pin_locked(&verified, policy, SystemTime::now(), BTreeMap::new())
                .await?;
        }

        let reader = if open_reader {
            Some(open_readonly_handle(&cache_path).await?)
        } else {
            None
        };

        let deferred_copy = prepare_materialization_locked(&cache_path, destination, mode).await?;
        drop(pins_guard);

        let materialized_path = finish_materialization(deferred_copy).await?;
        Ok(Some((
            CachedArtifact {
                artifact: verified,
                cache_path,
                materialized_path,
                cache_hit: true,
            },
            reader,
        )))
    }

    /// Fetches `artifact` from the local disk cache, or invokes `populate`
    /// under a per-digest cross-process + in-process lock to stream it into the
    /// cache once.
    ///
    /// When `destination` is `Some(path)`, materializes the blob at `path`
    /// according to `mode`. When `destination` is `None`, returns the read-only
    /// cache path directly.
    pub async fn get_or_populate<F, Fut>(
        &self,
        artifact: &ArtifactRef,
        destination: Option<&Path>,
        mode: MaterializeMode,
        populate: F,
    ) -> Result<CachedArtifact, Error>
    where
        F: FnOnce(StagingWriter) -> Fut,
        Fut: Future<Output = Result<StagingWriter, Error>>,
    {
        let (cached, _reader) = self
            .get_or_populate_with_options(artifact, destination, mode, None, false, populate)
            .await?;
        Ok(cached)
    }

    /// Fetches `artifact` from the local disk cache or populates it once,
    /// atomically applying `pin_local`, materializing, and optionally returning
    /// an open read-only file handle before auto-eviction or any concurrent GC
    /// can observe the newly published blob.
    pub(crate) async fn get_or_populate_with_options<F, Fut>(
        &self,
        artifact: &ArtifactRef,
        destination: Option<&Path>,
        mode: MaterializeMode,
        pin_local: Option<RetentionPolicy>,
        open_reader: bool,
        populate: F,
    ) -> Result<(CachedArtifact, Option<tokio::fs::File>), Error>
    where
        F: FnOnce(StagingWriter) -> Fut,
        Fut: Future<Output = Result<StagingWriter, Error>>,
    {
        // Fast path: already cached on disk.
        if let Some(hit) = self
            .try_materialize_cached_inner(artifact, destination, mode, pin_local, open_reader)
            .await?
        {
            return Ok(hit);
        }

        // Slow path: acquire in-process single-flight lock, then cross-process
        // file lock so parallel worker actions never duplicate a 5 GiB download.
        let lock_key = format!("{}:{}", artifact.algorithm, artifact.hash);
        let in_proc_lock = {
            let mut map = self.in_process_locks.lock();
            map.entry(lock_key)
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let _in_proc_guard = in_proc_lock.lock().await;
        let lock_path = self
            .config
            .root_dir
            .join("locks")
            .join(format!("{}-{}.lock", artifact.algorithm, artifact.hash));
        let _file_lock = acquire_file_lock(lock_path).await?;

        // Re-check after acquiring the per-digest lock: another process or task
        // may have completed the download while we waited.
        if let Some(hit) = self
            .try_materialize_cached_inner(artifact, destination, mode, pin_local, open_reader)
            .await?
        {
            return Ok(hit);
        }

        // Stream download and verify checksum outside `pins.lock`.
        let staging = self.create_staging_writer(artifact).await?;
        let finished_staging = populate(staging).await?;
        let cache_path = self.blob_path(artifact);
        let prepared = finished_staging
            .verify_and_prepare(artifact, &cache_path)
            .await?;

        // Lock order: `in_proc_lock` -> per-digest `file_lock` -> `pins.lock`.
        // Publish, optional pin, metadata materialization / fd open, and
        // protected auto-eviction all execute atomically with respect to GC.
        let pins_lock_path = self.config.root_dir.join("locks").join("pins.lock");
        let pins_guard = acquire_file_lock(pins_lock_path).await?;

        let verified = prepared.publish_to(&cache_path).await?;
        if let Some(policy) = pin_local {
            self.record_pin_locked(&verified, policy, SystemTime::now(), BTreeMap::new())
                .await?;
        }
        let reader = if open_reader {
            Some(open_readonly_handle(&cache_path).await?)
        } else {
            None
        };
        let deferred_copy = prepare_materialization_locked(&cache_path, destination, mode).await?;

        if self.config.auto_evict && self.config.max_bytes > 0 {
            let protected_key = PinManifest::entry_key(&verified);
            drop(
                self.gc_locked(SystemTime::now(), None, Some(protected_key))
                    .await,
            );
        }
        drop(pins_guard);

        let materialized_path = finish_materialization(deferred_copy).await?;
        Ok((
            CachedArtifact {
                artifact: verified,
                cache_path,
                materialized_path,
                cache_hit: false,
            },
            reader,
        ))
    }

    async fn record_pin_locked(
        &self,
        artifact: &ArtifactRef,
        policy: RetentionPolicy,
        now: SystemTime,
        metadata: BTreeMap<String, String>,
    ) -> Result<(), Error> {
        let manifest_path = self.pins_manifest_path();
        let artifact = artifact.clone();
        spawn_blocking!("disk_cache_pin", move || {
            let mut manifest = PinManifest::load_or_default(&manifest_path)?;
            manifest.record_pin(artifact, policy, now, metadata);
            manifest.save_atomic(&manifest_path)
        })
        .await
        .map_err(|err| make_err!(Code::Internal, "Pin task join error: {err}"))?
    }

    /// Explicitly pins `artifact` in the local worker disk cache so LRU GC will
    /// not evict it until unpinned or expired.
    pub async fn pin(
        &self,
        artifact: &ArtifactRef,
        policy: RetentionPolicy,
        now: SystemTime,
        metadata: BTreeMap<String, String>,
    ) -> Result<(), Error> {
        let lock_path = self.config.root_dir.join("locks").join("pins.lock");
        let _guard = acquire_file_lock(lock_path).await?;
        self.record_pin_locked(artifact, policy, now, metadata)
            .await
    }

    /// Explicitly unpins `artifact` in the local worker disk cache, making it
    /// eligible for LRU eviction.
    pub async fn unpin(&self, artifact: &ArtifactRef) -> Result<bool, Error> {
        let lock_path = self.config.root_dir.join("locks").join("pins.lock");
        let _guard = acquire_file_lock(lock_path).await?;
        let manifest_path = self.pins_manifest_path();
        let artifact = artifact.clone();
        spawn_blocking!("disk_cache_unpin", move || {
            let mut manifest = PinManifest::load_or_default(&manifest_path)?;
            let existed = manifest.unpin(&artifact).is_some();
            if existed {
                manifest.save_atomic(&manifest_path)?;
            }
            Ok(existed)
        })
        .await
        .map_err(|err| make_err!(Code::Internal, "Unpin task join error: {err}"))?
    }

    /// Runs pin-aware garbage collection on the local disk cache.
    ///
    /// 1. Evaluates the local `pins.json` manifest against `now` (and optional
    ///    `keep_last`), removing expired pin entries.
    /// 2. Scans cached blobs, always keeping active pinned entries.
    /// 3. If `max_bytes > 0` and total size exceeds `max_bytes`, evicts the
    ///    least-recently-used unpinned blobs until within budget (or no
    ///    unpinned blobs remain).
    pub async fn gc(
        &self,
        now: SystemTime,
        keep_last: Option<usize>,
    ) -> Result<CacheGcReport, Error> {
        let lock_path = self.config.root_dir.join("locks").join("pins.lock");
        let _guard = acquire_file_lock(lock_path).await?;
        self.gc_locked(now, keep_last, None).await
    }

    async fn gc_locked(
        &self,
        now: SystemTime,
        keep_last: Option<usize>,
        protected_key: Option<String>,
    ) -> Result<CacheGcReport, Error> {
        let root_dir = self.config.root_dir.clone();
        let max_bytes = self.config.max_bytes;
        let manifest_path = self.pins_manifest_path();

        spawn_blocking!("disk_cache_gc", move || {
            let mut manifest = PinManifest::load_or_default(&manifest_path)?;
            let plan = manifest.plan_eviction(now, keep_last);
            let expired_pins_removed = plan.evictable.len();
            if expired_pins_removed > 0 {
                manifest.apply_eviction_plan(&plan);
                manifest.save_atomic(&manifest_path)?;
            }

            let pinned_keys: std::collections::HashSet<String> =
                manifest.entries.keys().cloned().collect();

            let mut entries = scan_cached_blobs(&root_dir.join("blobs"))?;
            let bytes_before: u64 = entries.iter().map(|e| e.size).sum();

            // Sort oldest sub-second mtime first for deterministic LRU eviction.
            entries.sort_by(|a, b| {
                a.mtime_nanos
                    .cmp(&b.mtime_nanos)
                    .then_with(|| a.key.cmp(&b.key))
            });

            let mut current_bytes = bytes_before;
            let mut evicted_blobs = 0_usize;
            let mut evicted_bytes = 0_u64;
            let mut protected_pins = 0_usize;

            for entry in &entries {
                if pinned_keys.contains(&entry.key) {
                    protected_pins += 1;
                    continue;
                }
                if protected_key.as_deref() == Some(entry.key.as_str()) {
                    continue;
                }
                if max_bytes == 0 || current_bytes <= max_bytes {
                    continue;
                }
                if let Err(err) = remove_readonly_file(&entry.path) {
                    warn!(
                        path = %entry.path.display(),
                        ?err,
                        "Failed to evict cached blob during GC"
                    );
                    continue;
                }
                current_bytes = current_bytes.saturating_sub(entry.size);
                evicted_blobs += 1;
                evicted_bytes = evicted_bytes.saturating_add(entry.size);
            }

            debug!(
                bytes_before,
                bytes_after = current_bytes,
                evicted_blobs,
                evicted_bytes,
                protected_pins,
                expired_pins_removed,
                "Disk cache GC completed"
            );

            Ok(CacheGcReport {
                bytes_before,
                bytes_after: current_bytes,
                evicted_blobs,
                evicted_bytes,
                protected_pins,
                expired_pins_removed,
            })
        })
        .await
        .map_err(|err| make_err!(Code::Internal, "GC task join error: {err}"))?
    }

    async fn create_staging_writer(&self, artifact: &ArtifactRef) -> Result<StagingWriter, Error> {
        let tmp_name = format!("{}.{}.part", artifact.hash, Uuid::new_v4());
        let tmp_path = self.config.root_dir.join("tmp").join(tmp_name);
        let file = tokio::fs::File::create(&tmp_path).await.map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to create staging file '{}': {err}",
                tmp_path.display()
            )
        })?;
        Ok(StagingWriter {
            tmp_path,
            file: Some(file),
            hasher: artifact.algorithm.to_hasher_func().hasher(),
            algorithm: artifact.algorithm,
            bytes_written: 0,
            committed: false,
        })
    }
}

struct ScannedBlob {
    key: String,
    path: PathBuf,
    size: u64,
    mtime_nanos: u128,
}

fn scan_cached_blobs(blobs_root: &Path) -> Result<Vec<ScannedBlob>, Error> {
    let mut results = Vec::new();
    let Ok(algo_dirs) = std::fs::read_dir(blobs_root) else {
        return Ok(results);
    };
    for algo_entry in algo_dirs.flatten() {
        let algo_path = algo_entry.path();
        if !algo_path.is_dir() {
            continue;
        }
        let Some(algo_name) = algo_entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if algo_name.parse::<HashAlgorithm>().is_err() {
            continue;
        }
        collect_shard_files(&algo_path, &algo_name, &mut results)?;
    }
    Ok(results)
}

fn collect_shard_files(
    dir: &Path,
    algo_name: &str,
    out: &mut Vec<ScannedBlob>,
) -> Result<(), Error> {
    let entries = std::fs::read_dir(dir).map_err(|err| {
        make_err!(
            Code::Internal,
            "Failed to read cache directory '{}': {err}",
            dir.display()
        )
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_shard_files(&path, algo_name, out)?;
        } else if path.is_file() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let Some(hash) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let mtime_nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            out.push(ScannedBlob {
                key: format!("{algo_name}:{hash}"),
                path,
                size: meta.len(),
                mtime_nanos,
            });
        }
    }
    Ok(())
}

/// Guard holding an OS-level exclusive advisory file lock (`std::fs::File::lock`).
struct FileLockGuard {
    _file: std::fs::File,
}

async fn acquire_file_lock(lock_path: PathBuf) -> Result<FileLockGuard, Error> {
    spawn_blocking!("disk_cache_flock", move || {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to create lock directory '{}': {err}",
                    parent.display()
                )
            })?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to open lockfile '{}': {err}",
                    lock_path.display()
                )
            })?;
        file.lock().map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to acquire lockfile '{}': {err}",
                lock_path.display()
            )
        })?;
        Ok(FileLockGuard { _file: file })
    })
    .await
    .map_err(|err| make_err!(Code::Internal, "Lock task join error: {err}"))?
}

async fn set_readonly(path: &Path) -> Result<(), Error> {
    let path = path.to_path_buf();
    spawn_blocking!("disk_cache_readonly", move || {
        let mut perms = std::fs::metadata(&path)
            .map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to read metadata for '{}': {err}",
                    path.display()
                )
            })?
            .permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to mark '{}' read-only: {err}",
                path.display()
            )
        })
    })
    .await
    .map_err(|err| make_err!(Code::Internal, "Readonly task join error: {err}"))?
}

fn remove_readonly_file(path: &Path) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            drop(std::fs::set_permissions(path, perms));
        }
    }
    std::fs::remove_file(path)
}

async fn touch_mtime(path: &Path) {
    let path = path.to_path_buf();
    drop(
        spawn_blocking!("disk_cache_touch", move || {
            if let Ok(file) = std::fs::OpenOptions::new().read(true).open(&path) {
                drop(file.set_modified(SystemTime::now()));
            }
        })
        .await,
    );
}

async fn open_readonly_handle(path: &Path) -> Result<tokio::fs::File, Error> {
    tokio::fs::File::open(path).await.map_err(|err| {
        make_err!(
            Code::NotFound,
            "Failed to open cached blob '{}': {err}",
            path.display()
        )
    })
}

enum PreparedMaterialization {
    Ready(PathBuf),
    CopyFromHandle { src: tokio::fs::File, dst: PathBuf },
}

/// Runs fast metadata materialization (`path`, `hardlink`, `symlink`) while
/// holding `pins.lock`, or opens a read-only handle so a large `copy` can run
/// outside `pins.lock` without racing against concurrent GC.
async fn prepare_materialization_locked(
    cache_path: &Path,
    destination: Option<&Path>,
    mode: MaterializeMode,
) -> Result<PreparedMaterialization, Error> {
    let Some(dst) = destination else {
        return Ok(PreparedMaterialization::Ready(cache_path.to_path_buf()));
    };
    if mode == MaterializeMode::Path {
        return Ok(PreparedMaterialization::Ready(cache_path.to_path_buf()));
    }
    if let Some(parent) = dst.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to create destination directory '{}': {err}",
                parent.display()
            )
        })?;
    }
    // Remove any stale destination before materializing.
    drop(tokio::fs::remove_file(dst).await);

    match mode {
        MaterializeMode::Path => Ok(PreparedMaterialization::Ready(cache_path.to_path_buf())),
        MaterializeMode::Hardlink => match tokio::fs::hard_link(cache_path, dst).await {
            Ok(()) => Ok(PreparedMaterialization::Ready(dst.to_path_buf())),
            Err(err) => {
                debug!(
                    src = %cache_path.display(),
                    dst = %dst.display(),
                    %err,
                    "Hardlink failed (likely cross-filesystem); falling back to copy"
                );
                let src = open_readonly_handle(cache_path).await?;
                Ok(PreparedMaterialization::CopyFromHandle {
                    src,
                    dst: dst.to_path_buf(),
                })
            }
        },
        MaterializeMode::Symlink => {
            #[cfg(unix)]
            {
                tokio::fs::symlink(cache_path, dst).await.map_err(|err| {
                    make_err!(
                        Code::Internal,
                        "Failed to symlink '{}' -> '{}': {err}",
                        cache_path.display(),
                        dst.display()
                    )
                })?;
                Ok(PreparedMaterialization::Ready(dst.to_path_buf()))
            }
            #[cfg(not(unix))]
            {
                let src = open_readonly_handle(cache_path).await?;
                Ok(PreparedMaterialization::CopyFromHandle {
                    src,
                    dst: dst.to_path_buf(),
                })
            }
        }
        MaterializeMode::Copy => {
            let src = open_readonly_handle(cache_path).await?;
            Ok(PreparedMaterialization::CopyFromHandle {
                src,
                dst: dst.to_path_buf(),
            })
        }
    }
}

async fn finish_materialization(prepared: PreparedMaterialization) -> Result<PathBuf, Error> {
    match prepared {
        PreparedMaterialization::Ready(path) => Ok(path),
        PreparedMaterialization::CopyFromHandle { mut src, dst } => {
            let mut out = tokio::fs::File::create(&dst).await.map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to create destination file '{}': {err}",
                    dst.display()
                )
            })?;
            tokio::io::copy(&mut src, &mut out).await.map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to copy cached blob to '{}': {err}",
                    dst.display()
                )
            })?;
            out.flush().await.map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to flush destination file '{}': {err}",
                    dst.display()
                )
            })?;
            Ok(dst)
        }
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::time::Duration;
    use std::time::UNIX_EPOCH;

    use nativelink_macro::nativelink_test;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::digest::hash_file;

    #[nativelink_test]
    async fn singleflight_deduplicates_concurrent_downloads() -> Result<(), Error> {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(DiskCacheConfig::new(dir.path().to_path_buf(), 0))?;

        let payload = b"large-baseline-artifact-contents";
        let src_file = dir.path().join("source.bin");
        tokio::fs::write(&src_file, payload).await.unwrap();
        let artifact = hash_file(&src_file, HashAlgorithm::Sha256).await?;

        let download_calls = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache_clone = cache.clone();
            let artifact_clone = artifact.clone();
            let calls = download_calls.clone();
            handles.push(nativelink_util::spawn!("concurrent_fetch", async move {
                cache_clone
                    .get_or_populate(
                        &artifact_clone,
                        None,
                        MaterializeMode::Path,
                        |mut w| async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            w.write_chunk(payload).await?;
                            Ok(w)
                        },
                    )
                    .await
            }));
        }

        for handle in handles {
            let res = handle.await.unwrap()?;
            assert_eq!(res.artifact, artifact);
            assert_eq!(
                tokio::fs::read(&res.materialized_path).await.unwrap(),
                payload
            );
        }
        assert_eq!(download_calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[nativelink_test]
    async fn gc_protects_pinned_blobs_and_evicts_unpinned() -> Result<(), Error> {
        let dir = tempfile::tempdir().unwrap();
        // Budget large enough for 1 blob (~100 bytes), smaller than 2 blobs (~200 bytes).
        let cache = DiskCache::new(DiskCacheConfig {
            root_dir: dir.path().to_path_buf(),
            max_bytes: 120,
            auto_evict: false,
        })?;

        let data_a = vec![b'A'; 100];
        let data_b = vec![b'B'; 100];
        let file_a = dir.path().join("a.bin");
        let file_b = dir.path().join("b.bin");
        tokio::fs::write(&file_a, &data_a).await.unwrap();
        tokio::fs::write(&file_b, &data_b).await.unwrap();
        let ref_a = hash_file(&file_a, HashAlgorithm::Sha256).await?;
        let ref_b = hash_file(&file_b, HashAlgorithm::Sha256).await?;

        cache
            .get_or_populate(&ref_a, None, MaterializeMode::Path, |mut w| async move {
                w.write_chunk(&data_a).await?;
                Ok(w)
            })
            .await?;
        cache
            .get_or_populate(&ref_b, None, MaterializeMode::Path, |mut w| async move {
                w.write_chunk(&data_b).await?;
                Ok(w)
            })
            .await?;

        // Pin blob A permanently; leave blob B unpinned.
        cache
            .pin(
                &ref_a,
                RetentionPolicy::Permanent,
                UNIX_EPOCH + Duration::from_secs(100),
                BTreeMap::new(),
            )
            .await?;

        let report = cache
            .gc(UNIX_EPOCH + Duration::from_secs(200), None)
            .await?;
        assert_eq!(report.protected_pins, 1);
        assert_eq!(report.evicted_blobs, 1);
        assert_eq!(report.evicted_bytes, 100);
        assert!(cache.get_if_present(&ref_a).await?.is_some());
        assert!(cache.get_if_present(&ref_b).await?.is_none());
        Ok(())
    }

    #[nativelink_test]
    async fn rejects_corrupted_payload_without_publishing() -> Result<(), Error> {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(DiskCacheConfig::new(dir.path().to_path_buf(), 0))?;
        let expected = ArtifactRef::new(
            HashAlgorithm::Sha256,
            "0000000000000000000000000000000000000000000000000000000000000000",
            Some(5),
        )?;

        let res = cache
            .get_or_populate(&expected, None, MaterializeMode::Path, |mut w| async move {
                w.write_chunk(b"wrong").await?;
                Ok(w)
            })
            .await;
        assert!(res.is_err());
        assert!(cache.get_if_present(&expected).await?.is_none());
        Ok(())
    }

    #[nativelink_test]
    async fn auto_evict_never_self_evicts_and_materializes_cleanly() -> Result<(), Error> {
        let dir = tempfile::tempdir().unwrap();
        // Budget smaller than a single 100-byte blob with auto_evict enabled.
        let cache = DiskCache::new(DiskCacheConfig {
            root_dir: dir.path().to_path_buf(),
            max_bytes: 50,
            auto_evict: true,
        })?;

        let data_a = vec![b'A'; 100];
        let data_b = vec![b'B'; 100];
        let file_a = dir.path().join("a.bin");
        let file_b = dir.path().join("b.bin");
        tokio::fs::write(&file_a, &data_a).await.unwrap();
        tokio::fs::write(&file_b, &data_b).await.unwrap();
        let ref_a = hash_file(&file_a, HashAlgorithm::Sha256).await?;
        let ref_b = hash_file(&file_b, HashAlgorithm::Sha256).await?;

        let dst_a = dir.path().join("out/a.bin");
        let data_a_copy = data_a.clone();
        let res_a = cache
            .get_or_populate(
                &ref_a,
                Some(&dst_a),
                MaterializeMode::Hardlink,
                |mut w| async move {
                    w.write_chunk(&data_a_copy).await?;
                    Ok(w)
                },
            )
            .await?;
        assert_eq!(
            tokio::fs::read(&res_a.materialized_path).await.unwrap(),
            data_a
        );
        assert!(cache.get_if_present(&ref_a).await?.is_some());

        // Populate a second blob immediately (same wall-clock second): auto_evict
        // must evict the older blob A and keep the newly populated blob B.
        let dst_b = dir.path().join("out/b.bin");
        let data_b_copy = data_b.clone();
        let res_b = cache
            .get_or_populate(
                &ref_b,
                Some(&dst_b),
                MaterializeMode::Copy,
                |mut w| async move {
                    w.write_chunk(&data_b_copy).await?;
                    Ok(w)
                },
            )
            .await?;
        assert_eq!(
            tokio::fs::read(&res_b.materialized_path).await.unwrap(),
            data_b
        );
        assert!(cache.get_if_present(&ref_b).await?.is_some());
        assert!(cache.get_if_present(&ref_a).await?.is_none());

        // Fast-path try_materialize_cached returns None for evicted blob A.
        assert!(
            cache
                .try_materialize_cached(&ref_a, None, MaterializeMode::Path, None)
                .await?
                .is_none()
        );
        Ok(())
    }
}
