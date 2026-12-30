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
//! - **Per-user secure cache root**: default cache path is scoped to the
//!   current user with mode `0o700` on Unix, and roots owned by another user,
//!   symlinks, or world-writable directories are refused.
//! - **Cross-process and in-process singleflight locking**: if multiple test
//!   actions on the same worker request the same 5 GiB baseline simultaneously,
//!   only one downloads it while the others wait and then reuse the cached file.
//! - **Crash-safe atomic verified writes**: downloads stage to `tmp/`, verify
//!   the digest while streaming, `sync_all`, mark read-only (`0o444` on Unix),
//!   atomically rename, and sync the parent shard directory.
//! - **Lease- and pin-aware LRU garbage collection**: explicitly pinned entries
//!   and entries with active shared OS leases ([`BlobLease`]) are protected
//!   from eviction, and orphaned `.part` files left by killed downloads are
//!   swept cleanly.

use core::fmt::{self, Display, Formatter};
use core::future::Future;
use core::str::FromStr;
use core::time::Duration;
use std::collections::{BTreeMap, HashMap};
use std::fs::TryLockError;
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

/// SHA-256 hex digest of an empty (0-byte) file.
const EMPTY_SHA256_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// BLAKE3 hex digest of an empty (0-byte) file.
const EMPTY_BLAKE3_HASH: &str = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";

/// Returns the default per-user disk cache root directory.
///
/// Prefers `$XDG_CACHE_HOME/nativelink-artifacts`, then
/// `$HOME/.cache/nativelink-artifacts`, and falls back to a UID-scoped
/// directory inside the system temp directory on Unix (or
/// `%LOCALAPPDATA%\nativelink-artifacts\cache` on Windows).
#[must_use]
pub fn default_cache_dir() -> PathBuf {
    #[cfg(unix)]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("nativelink-artifacts");
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join(".cache")
                .join("nativelink-artifacts");
        }
        std::env::temp_dir().join(format!("nativelink-artifacts-cache-{}", current_euid()))
    }
    #[cfg(not(unix))]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA")
            && !local.is_empty()
        {
            return PathBuf::from(local)
                .join("nativelink-artifacts")
                .join("cache");
        }
        std::env::temp_dir().join("nativelink-artifacts-cache")
    }
}

/// How a cached artifact is exposed to the consuming test action.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterializeMode {
    /// Return the read-only path inside the worker disk cache directly
    /// (zero-copy, zero extra disk space). Cannot be combined with a
    /// destination path.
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
    /// size-based LRU eviction (only expired pins and orphaned staging files
    /// are pruned when GC runs).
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

/// Shared OS-level advisory lock protecting a cached blob from eviction in
/// `Path` and `Symlink` materialization modes while a consumer holds it.
///
/// Multiple readers can hold leases on the same blob simultaneously; GC tries
/// an exclusive non-blocking lock before unlinking and skips any leased blob.
/// If the consumer exits or crashes, the OS kernel releases the lock
/// immediately.
#[derive(Clone, Debug)]
pub struct BlobLease {
    _file: Arc<std::fs::File>,
}

/// Summary of a disk cache lookup or population.
#[derive(Clone, Debug, Serialize, Deserialize)]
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
    /// Shared OS lease protecting the cached blob in `Path` and `Symlink`
    /// modes for as long as this handle (or a clone of the lease) stays alive.
    #[serde(skip)]
    lease: Option<BlobLease>,
}

impl PartialEq for CachedArtifact {
    fn eq(&self, other: &Self) -> bool {
        self.artifact == other.artifact
            && self.cache_path == other.cache_path
            && self.materialized_path == other.materialized_path
            && self.cache_hit == other.cache_hit
    }
}

impl Eq for CachedArtifact {}

impl CachedArtifact {
    /// Returns a reference to the active [`BlobLease`], if this result holds one.
    #[must_use]
    pub const fn lease(&self) -> Option<&BlobLease> {
        self.lease.as_ref()
    }

    /// Takes ownership of the active [`BlobLease`], if present.
    #[must_use]
    pub const fn take_lease(&mut self) -> Option<BlobLease> {
        self.lease.take()
    }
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
    /// Number of blob bytes freed.
    pub evicted_bytes: u64,
    /// Number of pinned blobs retained and protected from LRU eviction.
    pub protected_pins: usize,
    /// Number of unpinned blobs skipped because an active [`BlobLease`] was held.
    #[serde(default)]
    pub protected_leases: usize,
    /// Expired pin records removed from the local pin manifest.
    pub expired_pins_removed: usize,
    /// Orphaned `.part` staging files cleaned from `tmp/`.
    #[serde(default)]
    pub orphaned_tmp_files: usize,
    /// Bytes reclaimed from orphaned `.part` staging files in `tmp/`.
    #[serde(default)]
    pub orphaned_tmp_bytes: u64,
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

    /// Syncs the staging file to durable storage, verifies its computed hash
    /// (and expected size, if provided) against `expected`, creates the shard
    /// parent directory, and sets read-only permissions so the file is ready
    /// for atomic rename.
    async fn verify_and_prepare(
        mut self,
        expected: &ArtifactRef,
        final_path: Option<&Path>,
    ) -> Result<VerifiedStaging, Error> {
        if let Some(mut file) = self.file.take() {
            file.flush().await.map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to flush staging file '{}': {err}",
                    self.tmp_path.display()
                )
            })?;
            file.sync_all().await.map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to fsync staging file '{}': {err}",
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

        if let Some(final_path) = final_path {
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
        }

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
        if let Some(parent) = final_path.parent() {
            sync_dir(parent).await;
        }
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

/// Temporary verified artifact spooled on disk without entering `blobs/`.
///
/// Used by bulk `migrate` so migrated blobs do not accumulate in the local
/// worker cache; the backing file is removed immediately (or on drop).
pub(crate) struct TempSpool {
    pub(crate) artifact: ArtifactRef,
    pub(crate) file: Option<tokio::fs::File>,
    tmp_path: PathBuf,
    _file_lock: FileLockGuard,
}

impl Drop for TempSpool {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.tmp_path.as_os_str().is_empty() {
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
    /// Initializes a [`DiskCache`] and ensures its directory structure exists
    /// with safe per-user permissions (`0o700` on Unix).
    ///
    /// On Unix, refuses any root or cache subdirectory that is a symlink, owned
    /// by a different user, or world-writable.
    pub fn new(config: DiskCacheConfig) -> Result<Self, Error> {
        ensure_secure_dir(&config.root_dir)?;
        for subdir in ["blobs", "tmp", "locks"] {
            ensure_secure_dir(&config.root_dir.join(subdir))?;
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

    fn lease_lock_path(&self, artifact: &ArtifactRef) -> PathBuf {
        self.config
            .root_dir
            .join("locks")
            .join(format!("{}-{}.lease", artifact.algorithm, artifact.hash))
    }

    /// Returns the cached blob reference and byte size if present on disk
    /// (touching its modification time for LRU tracking).
    ///
    /// Rejects symlinks, non-regular files, writable files, and unexpected
    /// 0-byte truncated files.
    pub async fn get_if_present(
        &self,
        artifact: &ArtifactRef,
    ) -> Result<Option<ArtifactRef>, Error> {
        let path = self.blob_path(artifact);
        let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
            return Ok(None);
        };
        if !meta.file_type().is_file() {
            warn!(
                path = %path.display(),
                "Cached blob path is not a regular file; treating as cache miss"
            );
            return Ok(None);
        }
        if !meta.permissions().readonly() {
            warn!(
                path = %path.display(),
                "Cached blob is unexpectedly writable; removing and treating as cache miss"
            );
            drop(tokio::fs::remove_file(&path).await);
            return Ok(None);
        }
        let actual_size = meta.len();
        if actual_size == 0 && !is_empty_digest(artifact) {
            warn!(
                path = %path.display(),
                %artifact,
                "Cached blob is 0 bytes for a non-empty digest (truncated); removing and treating as cache miss"
            );
            drop(remove_readonly_file(&path));
            return Ok(None);
        }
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
    /// existence check, optional local pinning/lease, shared OS lease
    /// acquisition (for `Path` / `Symlink` modes), and metadata materialization
    /// are atomic with respect to concurrent GC. Returns `Ok(None)` if the blob
    /// is absent or was evicted before the lock was acquired.
    pub async fn try_materialize_cached(
        &self,
        artifact: &ArtifactRef,
        destination: Option<&Path>,
        mode: MaterializeMode,
        pin_local: Option<RetentionPolicy>,
    ) -> Result<Option<CachedArtifact>, Error> {
        self.try_materialize_cached_with_lease(artifact, destination, mode, pin_local, None)
            .await
    }

    /// Same as [`Self::try_materialize_cached`], with an optional monotonic TTL
    /// `lease_ttl` recorded in `pins.json` to protect `Path` / `Symlink`
    /// consumers across separate process lifetimes.
    pub async fn try_materialize_cached_with_lease(
        &self,
        artifact: &ArtifactRef,
        destination: Option<&Path>,
        mode: MaterializeMode,
        pin_local: Option<RetentionPolicy>,
        lease_ttl: Option<Duration>,
    ) -> Result<Option<CachedArtifact>, Error> {
        validate_materialization_args(destination, mode)?;
        let Some((cached, _reader)) = self
            .try_materialize_cached_inner(artifact, destination, mode, pin_local, lease_ttl, false)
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
        lease_ttl: Option<Duration>,
        open_reader: bool,
    ) -> Result<Option<(CachedArtifact, Option<tokio::fs::File>)>, Error> {
        validate_materialization_args(destination, mode)?;

        // Quick lock-free miss check so cold fetches never touch `pins.lock`.
        let cache_path = self.blob_path(artifact);
        if tokio::fs::symlink_metadata(&cache_path).await.is_err() {
            return Ok(None);
        }

        let pins_lock_path = self.config.root_dir.join("locks").join("pins.lock");
        let pins_guard = acquire_file_lock(pins_lock_path).await?;

        let Some(verified) = self.get_if_present(artifact).await? else {
            return Ok(None);
        };

        self.apply_pin_or_lease_locked(&verified, pin_local, lease_ttl)
            .await?;

        let lease = if matches!(mode, MaterializeMode::Path | MaterializeMode::Symlink) {
            Some(acquire_shared_lease(self.lease_lock_path(&verified)).await?)
        } else {
            None
        };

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
                lease,
            },
            reader,
        )))
    }

    /// Fetches `artifact` from the local disk cache, or invokes `populate`
    /// under a per-digest cross-process + in-process lock to stream it into the
    /// cache once.
    ///
    /// When `destination` is `Some(path)`, `mode` must be `Hardlink`,
    /// `Symlink`, or `Copy`. When `destination` is `None`, `mode` must be
    /// `Path`.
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
            .get_or_populate_with_options(artifact, destination, mode, None, None, false, populate)
            .await?;
        Ok(cached)
    }

    /// Fetches `artifact` from the local disk cache or populates it once,
    /// atomically applying `pin_local` / `lease_ttl`, acquiring a shared
    /// [`BlobLease`] for `Path`/`Symlink` modes, materializing, and optionally
    /// returning an open read-only file handle before auto-eviction or any
    /// concurrent GC can observe the newly published blob.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn get_or_populate_with_options<F, Fut>(
        &self,
        artifact: &ArtifactRef,
        destination: Option<&Path>,
        mode: MaterializeMode,
        pin_local: Option<RetentionPolicy>,
        lease_ttl: Option<Duration>,
        open_reader: bool,
        populate: F,
    ) -> Result<(CachedArtifact, Option<tokio::fs::File>), Error>
    where
        F: FnOnce(StagingWriter) -> Fut,
        Fut: Future<Output = Result<StagingWriter, Error>>,
    {
        validate_materialization_args(destination, mode)?;

        // Fast path: already cached on disk.
        if let Some(hit) = self
            .try_materialize_cached_inner(
                artifact,
                destination,
                mode,
                pin_local,
                lease_ttl,
                open_reader,
            )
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
            .try_materialize_cached_inner(
                artifact,
                destination,
                mode,
                pin_local,
                lease_ttl,
                open_reader,
            )
            .await?
        {
            return Ok(hit);
        }

        // Stream download and verify checksum outside `pins.lock`.
        let staging = self.create_staging_writer(artifact).await?;
        let finished_staging = populate(staging).await?;
        let cache_path = self.blob_path(artifact);
        let prepared = finished_staging
            .verify_and_prepare(artifact, Some(&cache_path))
            .await?;

        // Lock order: `in_proc_lock` -> per-digest `file_lock` -> `pins.lock`.
        // Publish, optional pin/lease, metadata materialization / fd open, and
        // protected auto-eviction all execute atomically with respect to GC.
        let pins_lock_path = self.config.root_dir.join("locks").join("pins.lock");
        let pins_guard = acquire_file_lock(pins_lock_path).await?;

        let verified = prepared.publish_to(&cache_path).await?;
        self.apply_pin_or_lease_locked(&verified, pin_local, lease_ttl)
            .await?;

        let lease = if matches!(mode, MaterializeMode::Path | MaterializeMode::Symlink) {
            Some(acquire_shared_lease(self.lease_lock_path(&verified)).await?)
        } else {
            None
        };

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
                lease,
            },
            reader,
        ))
    }

    /// Streams an artifact into a temporary staging file under `tmp/`, verifies
    /// its checksum and size, and returns an open read-only file handle without
    /// publishing the blob into `blobs/`.
    ///
    /// On Unix the staging file is unlinked immediately after opening so even a
    /// `SIGKILL` during the subsequent upload leaves zero bytes behind on disk;
    /// on all platforms [`TempSpool::drop`] removes any remaining temp path.
    pub(crate) async fn stage_temp_verified<F, Fut>(
        &self,
        artifact: &ArtifactRef,
        populate: F,
    ) -> Result<TempSpool, Error>
    where
        F: FnOnce(StagingWriter) -> Fut,
        Fut: Future<Output = Result<StagingWriter, Error>>,
    {
        let lock_path = self
            .config
            .root_dir
            .join("locks")
            .join(format!("{}-{}.lock", artifact.algorithm, artifact.hash));
        let file_lock = acquire_file_lock(lock_path).await?;

        let staging = self.create_staging_writer(artifact).await?;
        let finished = populate(staging).await?;
        let mut prepared = finished.verify_and_prepare(artifact, None).await?;
        let tmp_path = core::mem::take(&mut prepared.tmp_path);
        prepared.published = true;

        let file = open_readonly_handle(&tmp_path).await.inspect_err(|_| {
            drop(remove_readonly_file(&tmp_path));
        })?;

        #[cfg(unix)]
        let remaining_path = {
            drop(remove_readonly_file(&tmp_path));
            PathBuf::new()
        };
        #[cfg(not(unix))]
        let remaining_path = tmp_path;

        Ok(TempSpool {
            artifact: prepared.verified.clone(),
            file: Some(file),
            tmp_path: remaining_path,
            _file_lock: file_lock,
        })
    }

    async fn apply_pin_or_lease_locked(
        &self,
        verified: &ArtifactRef,
        pin_local: Option<RetentionPolicy>,
        lease_ttl: Option<Duration>,
    ) -> Result<(), Error> {
        let now = SystemTime::now();
        if let Some(policy) = pin_local {
            self.record_pin_locked(verified, policy, now, BTreeMap::new(), false)
                .await?;
        }
        if let Some(ttl) = lease_ttl
            && !ttl.is_zero()
        {
            self.record_pin_locked(
                verified,
                RetentionPolicy::from_ttl(ttl),
                now,
                BTreeMap::new(),
                true,
            )
            .await?;
        }
        Ok(())
    }

    async fn record_pin_locked(
        &self,
        artifact: &ArtifactRef,
        policy: RetentionPolicy,
        now: SystemTime,
        metadata: BTreeMap<String, String>,
        monotonic: bool,
    ) -> Result<(), Error> {
        let manifest_path = self.pins_manifest_path();
        let artifact = artifact.clone();
        spawn_blocking!("disk_cache_pin", move || {
            let mut manifest = PinManifest::load_or_default(&manifest_path)?;
            if monotonic {
                manifest.record_pin_monotonic(artifact, policy, now, metadata);
            } else {
                manifest.record_pin(artifact, policy, now, metadata);
            }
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
        self.record_pin_locked(artifact, policy, now, metadata, false)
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

    /// Runs pin- and lease-aware garbage collection on the local disk cache.
    ///
    /// 1. Sweeps orphaned `.part` staging files from `tmp/` whose per-digest
    ///    download lock is not currently held by any live process.
    /// 2. Evaluates the local `pins.json` manifest against `now` (and optional
    ///    `keep_last`), removing expired pin entries.
    /// 3. Scans cached blobs, always keeping active pinned entries and blobs
    ///    with an active shared [`BlobLease`].
    /// 4. If `max_bytes > 0` and total size exceeds `max_bytes`, evicts the
    ///    least-recently-used unpinned, unleased blobs until within budget (or
    ///    no evictable blobs remain).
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
            let (orphaned_tmp_files, orphaned_tmp_bytes) =
                sweep_orphaned_staging_files(&root_dir, protected_key.as_deref());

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
            let mut protected_leases = 0_usize;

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
                if is_blob_leased(&root_dir, &entry.algo_name, &entry.hash) {
                    protected_leases += 1;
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
                protected_leases,
                expired_pins_removed,
                orphaned_tmp_files,
                orphaned_tmp_bytes,
                "Disk cache GC completed"
            );

            Ok(CacheGcReport {
                bytes_before,
                bytes_after: current_bytes,
                evicted_blobs,
                evicted_bytes,
                protected_pins,
                protected_leases,
                expired_pins_removed,
                orphaned_tmp_files,
                orphaned_tmp_bytes,
            })
        })
        .await
        .map_err(|err| make_err!(Code::Internal, "GC task join error: {err}"))?
    }

    async fn create_staging_writer(&self, artifact: &ArtifactRef) -> Result<StagingWriter, Error> {
        let tmp_name = format!(
            "{}-{}.{}.part",
            artifact.algorithm,
            artifact.hash,
            Uuid::new_v4()
        );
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

fn is_empty_digest(artifact: &ArtifactRef) -> bool {
    match artifact.algorithm {
        HashAlgorithm::Sha256 => artifact.hash == EMPTY_SHA256_HASH,
        HashAlgorithm::Blake3 => artifact.hash == EMPTY_BLAKE3_HASH,
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `libc::geteuid` is thread-safe and has no preconditions.
    unsafe { libc::geteuid() }
}

fn ensure_secure_dir(path: &Path) -> Result<(), Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

        let verify_existing = |target: &Path| -> Result<(), Error> {
            let meta = std::fs::symlink_metadata(target).map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to inspect disk cache directory '{}': {err}",
                    target.display()
                )
            })?;
            if meta.file_type().is_symlink() {
                return Err(make_err!(
                    Code::PermissionDenied,
                    "Refusing to use symlink '{}' as disk cache directory",
                    target.display()
                ));
            }
            if !meta.is_dir() {
                return Err(make_err!(
                    Code::InvalidArgument,
                    "Disk cache path '{}' exists and is not a directory",
                    target.display()
                ));
            }
            let expected_uid = current_euid();
            if meta.uid() != expected_uid {
                return Err(make_err!(
                    Code::PermissionDenied,
                    "Refusing to use disk cache directory '{}' owned by uid {} (expected uid {expected_uid})",
                    target.display(),
                    meta.uid()
                ));
            }
            if (meta.mode() & 0o002) != 0 {
                return Err(make_err!(
                    Code::PermissionDenied,
                    "Refusing to use world-writable disk cache directory '{}' (mode {:04o})",
                    target.display(),
                    meta.mode() & 0o7777
                ));
            }
            Ok(())
        };

        match std::fs::symlink_metadata(path) {
            Ok(_) => verify_existing(path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent).map_err(|err| {
                        make_err!(
                            Code::Internal,
                            "Failed to create parent directory '{}': {err}",
                            parent.display()
                        )
                    })?;
                }
                let mut builder = std::fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(path) {
                    Ok(()) => {
                        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                            .map_err(|err| {
                                make_err!(
                                    Code::Internal,
                                    "Failed to set mode 0700 on '{}': {err}",
                                    path.display()
                                )
                            })?;
                        verify_existing(path)
                    }
                    Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                        verify_existing(path)
                    }
                    Err(create_err) => Err(make_err!(
                        Code::Internal,
                        "Failed to create disk cache directory '{}': {create_err}",
                        path.display()
                    )),
                }
            }
            Err(err) => Err(make_err!(
                Code::Internal,
                "Failed to inspect disk cache directory '{}': {err}",
                path.display()
            )),
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path).map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to initialize disk cache directory '{}': {err}",
                path.display()
            )
        })
    }
}

fn validate_materialization_args(
    destination: Option<&Path>,
    mode: MaterializeMode,
) -> Result<(), Error> {
    match (destination, mode) {
        (Some(dst), MaterializeMode::Path) => Err(make_input_err!(
            "MaterializeMode::Path cannot write to destination '{}'; use Hardlink, Symlink, or Copy",
            dst.display()
        )),
        (None, other) if other != MaterializeMode::Path => Err(make_input_err!(
            "MaterializeMode::{other} requires a destination path"
        )),
        _ => Ok(()),
    }
}

/// Checks whether a live consumer holds a shared [`BlobLease`] on `(algo, hash)`.
///
/// Uses a non-blocking exclusive `try_lock` so GC can never deadlock with
/// readers or block waiting on long-running tests.
fn is_blob_leased(root_dir: &Path, algo_name: &str, hash: &str) -> bool {
    let lease_path = root_dir
        .join("locks")
        .join(format!("{algo_name}-{hash}.lease"));
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lease_path)
    else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            // Acquired exclusive lock immediately => no active shared lease.
            drop(file);
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(err) => {
            warn!(
                path = %lease_path.display(),
                ?err,
                "Failed to probe blob lease lock; treating blob as leased"
            );
            true
        }
    }
}

/// Removes orphaned `*.part` staging files from `tmp/` whose per-digest
/// download lock is not held by any live process.
fn sweep_orphaned_staging_files(root_dir: &Path, protected_key: Option<&str>) -> (usize, u64) {
    let tmp_dir = root_dir.join("tmp");
    let Ok(entries) = std::fs::read_dir(&tmp_dir) else {
        return (0, 0);
    };

    let mut removed_files = 0_usize;
    let mut removed_bytes = 0_u64;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("part"))
        {
            continue;
        }
        let Some((prefix, _rest)) = name.split_once('.') else {
            continue;
        };

        // Determine the per-digest lock file(s) corresponding to this `.part`
        // file. New staging files are named `<algo>-<hash>.<uuid>.part`; also
        // support legacy `<hash>.<uuid>.part` files.
        let candidate_locks: Vec<(String, PathBuf)> = if let Some((algo, hash)) =
            prefix.split_once('-')
            && algo.parse::<HashAlgorithm>().is_ok()
        {
            vec![(
                format!("{algo}:{hash}"),
                root_dir.join("locks").join(format!("{algo}-{hash}.lock")),
            )]
        } else {
            vec![
                (
                    format!("sha256:{prefix}"),
                    root_dir.join("locks").join(format!("sha256-{prefix}.lock")),
                ),
                (
                    format!("blake3:{prefix}"),
                    root_dir.join("locks").join(format!("blake3-{prefix}.lock")),
                ),
            ]
        };

        if let Some(protected) = protected_key
            && candidate_locks.iter().any(|(key, _)| key == protected)
        {
            continue;
        }

        // Try a non-blocking exclusive lock on every candidate per-digest lock.
        // If any is held (`WouldBlock`), a live download is actively writing to
        // this staging file; keep it untouched.
        let mut held_locks = Vec::with_capacity(candidate_locks.len());
        let mut in_use = false;
        for (_key, lock_path) in &candidate_locks {
            let Ok(lock_file) = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(lock_path)
            else {
                in_use = true;
                break;
            };
            if lock_file.try_lock().is_ok() {
                held_locks.push(lock_file);
            } else {
                in_use = true;
                break;
            }
        }

        if in_use {
            continue;
        }

        let size = meta.len();
        if remove_readonly_file(&path).is_ok() {
            removed_files += 1;
            removed_bytes = removed_bytes.saturating_add(size);
        }
        drop(held_locks);
    }

    (removed_files, removed_bytes)
}

struct ScannedBlob {
    key: String,
    algo_name: String,
    hash: String,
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
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_dir() {
            collect_shard_files(&path, algo_name, out)?;
        } else if meta.file_type().is_file() {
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
                algo_name: algo_name.to_owned(),
                hash,
                path,
                size: meta.len(),
                mtime_nanos,
            });
        }
    }
    Ok(())
}

/// Guard holding an OS-level exclusive advisory file lock (`std::fs::File::lock`).
pub(crate) struct FileLockGuard {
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

async fn acquire_shared_lease(lease_path: PathBuf) -> Result<BlobLease, Error> {
    spawn_blocking!("disk_cache_lease_flock", move || {
        if let Some(parent) = lease_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to create lease directory '{}': {err}",
                    parent.display()
                )
            })?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lease_path)
            .map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to open lease lockfile '{}': {err}",
                    lease_path.display()
                )
            })?;
        file.lock_shared().map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to acquire shared lease lock '{}': {err}",
                lease_path.display()
            )
        })?;
        Ok(BlobLease {
            _file: Arc::new(file),
        })
    })
    .await
    .map_err(|err| make_err!(Code::Internal, "Lease lock task join error: {err}"))?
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

async fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        let dir = dir.to_path_buf();
        drop(
            spawn_blocking!("disk_cache_sync_dir", move || {
                if let Ok(handle) = std::fs::File::open(&dir) {
                    drop(handle.sync_all());
                }
            })
            .await,
        );
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

fn remove_readonly_file(path: &Path) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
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
    validate_materialization_args(destination, mode)?;
    let Some(dst) = destination else {
        return Ok(PreparedMaterialization::Ready(cache_path.to_path_buf()));
    };
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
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
        MaterializeMode::Path => unreachable!("validated above"),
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

    #[nativelink_test]
    async fn rejects_destination_with_path_mode_and_missing_destination_for_copy()
    -> Result<(), Error> {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(DiskCacheConfig::new(dir.path().to_path_buf(), 0))?;
        let artifact = ArtifactRef::new(HashAlgorithm::Sha256, "11".repeat(32), Some(4)).unwrap();

        let err = cache
            .get_or_populate(
                &artifact,
                Some(&dir.path().join("out.bin")),
                MaterializeMode::Path,
                |w| async move { Ok(w) },
            )
            .await
            .expect_err("Path mode with destination must fail");
        assert_eq!(err.code, Code::InvalidArgument);

        let err = cache
            .get_or_populate(
                &artifact,
                None,
                MaterializeMode::Copy,
                |w| async move { Ok(w) },
            )
            .await
            .expect_err("Copy mode without destination must fail");
        assert_eq!(err.code, Code::InvalidArgument);
        Ok(())
    }

    #[nativelink_test]
    async fn gc_sweeps_orphaned_part_files_and_skips_active_downloads() -> Result<(), Error> {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(DiskCacheConfig::new(dir.path().to_path_buf(), 0))?;

        let dead_hash = "aa".repeat(32);
        let live_hash = "bb".repeat(32);
        let orphan_part = dir
            .path()
            .join("tmp")
            .join(format!("sha256-{dead_hash}.orphan.part"));
        let live_part = dir
            .path()
            .join("tmp")
            .join(format!("sha256-{live_hash}.active.part"));
        tokio::fs::write(&orphan_part, vec![0_u8; 512])
            .await
            .unwrap();
        tokio::fs::write(&live_part, vec![1_u8; 256]).await.unwrap();

        // Simulate a live download holding the per-digest lock for `live_hash`.
        let live_lock = acquire_file_lock(
            dir.path()
                .join("locks")
                .join(format!("sha256-{live_hash}.lock")),
        )
        .await?;

        let report = cache.gc(SystemTime::now(), None).await?;
        assert_eq!(report.orphaned_tmp_files, 1);
        assert_eq!(report.orphaned_tmp_bytes, 512);
        assert!(!orphan_part.exists());
        assert!(live_part.exists());

        // Once the live download lock is released (e.g., process killed), GC
        // cleans up the remaining `.part` file too.
        drop(live_lock);
        let report2 = cache.gc(SystemTime::now(), None).await?;
        assert_eq!(report2.orphaned_tmp_files, 1);
        assert_eq!(report2.orphaned_tmp_bytes, 256);
        assert!(!live_part.exists());
        Ok(())
    }

    #[nativelink_test]
    async fn blob_lease_protects_path_mode_artifact_from_gc_until_dropped() -> Result<(), Error> {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(DiskCacheConfig {
            root_dir: dir.path().to_path_buf(),
            max_bytes: 10,
            auto_evict: false,
        })?;

        let data = vec![b'Z'; 100];
        let src = dir.path().join("z.bin");
        tokio::fs::write(&src, &data).await.unwrap();
        let artifact = hash_file(&src, HashAlgorithm::Sha256).await?;

        let cached = cache
            .get_or_populate(&artifact, None, MaterializeMode::Path, |mut w| async move {
                w.write_chunk(&data).await?;
                Ok(w)
            })
            .await?;
        assert!(cached.lease().is_some());

        // While `cached` (holding its BlobLease) is alive, GC must NOT evict it.
        let report_while_leased = cache.gc(SystemTime::now(), None).await?;
        assert_eq!(report_while_leased.protected_leases, 1);
        assert_eq!(report_while_leased.evicted_blobs, 0);
        assert!(cached.cache_path.exists());

        // Dropping `cached` releases the lease; GC now evicts the blob.
        drop(cached);
        let report_after_drop = cache.gc(SystemTime::now(), None).await?;
        assert_eq!(report_after_drop.protected_leases, 0);
        assert_eq!(report_after_drop.evicted_blobs, 1);
        assert!(cache.get_if_present(&artifact).await?.is_none());
        Ok(())
    }

    #[nativelink_test]
    async fn truncated_zero_byte_blob_is_rejected_as_cache_miss() -> Result<(), Error> {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(DiskCacheConfig::new(dir.path().to_path_buf(), 0))?;

        let non_empty = ArtifactRef::new(HashAlgorithm::Sha256, "22".repeat(32), None)?;
        let blob_path = cache.blob_path(&non_empty);
        tokio::fs::create_dir_all(blob_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&blob_path, b"").await.unwrap();
        set_readonly(&blob_path).await?;

        // Checksum-only lookup must reject a 0-byte file for a non-empty digest.
        assert!(cache.get_if_present(&non_empty).await?.is_none());
        assert!(!blob_path.exists());

        // An actual empty-file digest IS allowed to be 0 bytes.
        let empty = ArtifactRef::new(HashAlgorithm::Sha256, EMPTY_SHA256_HASH, None)?;
        let res = cache
            .get_or_populate(
                &empty,
                None,
                MaterializeMode::Path,
                |w| async move { Ok(w) },
            )
            .await?;
        assert_eq!(res.artifact.size_bytes, Some(0));
        assert!(cache.get_if_present(&empty).await?.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[nativelink_test]
    async fn unix_cache_root_enforces_0700_and_rejects_symlinks_and_world_writable()
    -> Result<(), Error> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let created_root = dir.path().join("fresh-cache");
        let _cache = DiskCache::new(DiskCacheConfig::new(created_root.clone(), 0))?;
        let mode = std::fs::symlink_metadata(&created_root)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o700);

        // Reject symlink as cache root.
        let symlink_root = dir.path().join("symlink-cache");
        std::os::unix::fs::symlink(&created_root, &symlink_root).unwrap();
        let err = DiskCache::new(DiskCacheConfig::new(symlink_root, 0))
            .expect_err("symlink cache root must be rejected");
        assert_eq!(err.code, Code::PermissionDenied);

        // Reject world-writable cache root.
        let wide_root = dir.path().join("world-writable");
        std::fs::create_dir(&wide_root).unwrap();
        std::fs::set_permissions(&wide_root, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = DiskCache::new(DiskCacheConfig::new(wide_root, 0))
            .expect_err("world-writable cache root must be rejected");
        assert_eq!(err.code, Code::PermissionDenied);
        Ok(())
    }
}
