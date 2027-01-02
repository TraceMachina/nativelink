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
use core::fmt::{Debug, Display, Formatter};
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::borrow::Cow;
#[cfg(unix)]
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::SystemTime;

#[cfg(unix)]
use async_lock::Mutex;
use async_lock::RwLock;
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::Future;
use futures::stream::{StreamExt, TryStreamExt};
use jiff::Timestamp;
use nativelink_config::stores::FilesystemSpec;
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_util::background_spawn;
use nativelink_util::buf_channel::{
    DropCloserReadHalf, DropCloserWriteHalf, make_buf_channel_pair,
};
use nativelink_util::common::{DigestInfo, fs};
use nativelink_util::evicting_map::{EvictingMap, EvictionSnapshot, LenEntry};
use nativelink_util::fs::FileSlot;
use nativelink_util::health_utils::{HealthRegistryBuilder, HealthStatus, HealthStatusIndicator};
#[cfg(unix)]
use nativelink_util::spawn_blocking;
#[cfg(unix)]
use nativelink_util::store_trait::RemoveItemCallback;
use nativelink_util::store_trait::{
    RemoveCallback, StoreDriver, StoreKey, StoreKeyBorrow, StoreOptimizations, UploadSizeInfo,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, Take};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_stream::wrappers::ReadDirStream;
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

use crate::callback_utils::RemoveCallbackHolder;
use crate::cas_utils::is_zero_digest;
use crate::durability::DurabilityBarrier;
use crate::filesystem_profile::{
    ResolvedFilesystemProfile, is_hex_shard_dir, is_ignored_special_entry,
    resolve_filesystem_profile, validate_filesystem_spec,
};

// Default block size of all major filesystems is 4KB
const DEFAULT_BLOCK_SIZE: u64 = 4 * 1024;

pub const STR_FOLDER_V1: &str = "s";
pub const DIGEST_FOLDER_V1: &str = "d";

pub const STR_FOLDER_V2: &str = "s2";
pub const DIGEST_FOLDER_V2: &str = "d2";

pub const STR_FOLDER_SHARED_V2: &str = "ss2";
pub const DIGEST_FOLDER_SHARED_V2: &str = "sd2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Version {
    Flat,
    V1,
    /// Single-node versioned layout (`d2/` & `s2/` with `-{generation}` suffix),
    /// optionally hash-prefix sharded (`shard_depth` = 0, 1, or 2).
    V2 {
        shard_depth: u8,
    },
    /// Multi-node shared layout (`sd2/` & `ss2/` without per-process generation
    /// suffix), optionally hash-prefix sharded (`shard_depth` = 0, 1, or 2).
    SharedV2 {
        shard_depth: u8,
    },
}

impl Version {
    const fn shard_depth(self) -> u8 {
        match self {
            Self::Flat | Self::V1 => 0,
            Self::V2 { shard_depth } | Self::SharedV2 { shard_depth } => shard_depth,
        }
    }
}

/// Computes the first two shard bytes for `key`: the first two bytes of a
/// digest's hash, or the first two bytes of `blake3(str)` for string keys.
fn shard_bytes_for_key(key: &StoreKey<'_>) -> [u8; 2] {
    match key {
        StoreKey::Digest(digest) => {
            let hash = digest.packed_hash();
            [hash[0], hash[1]]
        }
        StoreKey::Str(s) => {
            let hash = blake3::hash(s.as_bytes());
            let bytes = hash.as_bytes();
            [bytes[0], bytes[1]]
        }
    }
}

/// Formats the relative hash-prefix subdirectory for `key` at `shard_depth`
/// (`0` -> `None`, `1` -> `Some("ab")`, `2` -> `Some("ab/cd")`).
fn shard_prefix_for_key(key: &StoreKey<'_>, shard_depth: u8) -> Option<String> {
    match shard_depth {
        0 => None,
        1 => {
            let [b0, _] = shard_bytes_for_key(key);
            Some(format!("{b0:02x}"))
        }
        _ => {
            let [b0, b1] = shard_bytes_for_key(key);
            Some(format!("{b0:02x}/{b1:02x}"))
        }
    }
}

/// Suffix for the sibling directory that holds per-digest read-only
/// **executable** (0o555) variants of CAS blobs (see
/// [`FilesystemStore::get_executable_source`]). It is a sibling of
/// `content_path` rather than a child so the normal content/temp scan and prune
/// logic never touches it. Cleared on writable startup; entries are
/// regenerable. If the wipe is blocked by a read-only filesystem, executable
/// variants are disabled so surviving files are never trusted.
#[cfg(unix)]
const EXECUTABLE_DIR_SUFFIX: &str = ".exec";

/// The folder of the executable directory that holds the variants of Mach-O
/// main executables, beside [`DIGEST_FOLDER_V2`] for every other variant. The
/// folder a variant is in says how callers materialize it (see
/// [`ExecutableSource`]), so that knowledge is created, wiped and evicted with
/// the file itself. Only used on macOS.
#[cfg(unix)]
const MAIN_EXECUTABLE_FOLDER: &str = "main";

/// Path of `digest`'s executable variant in `folder` under `exec_root`.
#[cfg(unix)]
fn executable_variant_path(
    exec_root: &str,
    folder: &str,
    digest: &DigestInfo,
    exec_shard_depth: u8,
) -> OsString {
    if exec_shard_depth == 0 {
        format!("{exec_root}/{folder}/{digest}").into()
    } else {
        let bucket = digest.packed_hash()[0];
        format!("{exec_root}/{folder}/{bucket:02x}/{digest}").into()
    }
}

/// The executable variant to materialize an input from, and how.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutableSource {
    /// Hardlink it into the input tree; every action shares its inode.
    Shared(OsString),
    /// Clone it into the input tree, giving the action a private inode,
    /// because it is a Mach-O main executable. dyld resolves `@executable_path`
    /// from the name the kernel last associated with the executable's vnode,
    /// not from the path that was exec'd, so through a shared inode a tool can
    /// look for its libraries next to the variant, or in another action's tree,
    /// which that action may already have deleted. Libraries are unaffected,
    /// since dyld resolves `@loader_path` from the path it opened; and every
    /// other input has to keep sharing its inode, because clang tells two paths
    /// to one header apart by inode. Only macOS produces this.
    Private(OsString),
}

impl ExecutableSource {
    pub fn path(&self) -> &OsStr {
        match self {
            Self::Shared(path) | Self::Private(path) => path,
        }
    }
}

const MAX_CONCURRENT_VARIANT_LOOKUPS: usize = 32;

#[derive(Clone, Copy, Debug)]
pub enum FileType {
    Digest,
    String,
}

#[derive(Debug, MetricsComponent)]
pub struct SharedContext {
    // Used in testing to know how many active drop() spawns are running.
    // TODO(palfrey) It is probably a good idea to use a spin lock during
    // destruction of the store to ensure that all files are actually
    // deleted (similar to how it is done in tests).
    #[metric(help = "Number of active drop spawns")]
    pub active_drop_spawns: AtomicU64,
    #[metric(help = "Path to the configured temp path")]
    temp_path: String,
    #[metric(help = "Path to the configured content path")]
    content_path: String,
    /// Hash-prefix sharding depth used under `temp_path` (`0` or `1`).
    temp_sharding_depth: u8,
    /// Treat `chmod` failures (`Unsupported` / `PermissionDenied`) as non-fatal
    /// and latch off redundant `chmod` syscalls after a single warning.
    tolerant_chmod: bool,
    /// Latches to `false` after the first unsupported/denied `chmod`.
    chmod_supported: AtomicBool,
}

impl SharedContext {
    async fn set_blob_readonly(&self, path: &OsStr) {
        if !self.chmod_supported.load(Ordering::Relaxed) {
            return;
        }
        if let Err(err) = fs::set_file_mode_readonly(path, false).await {
            let latch_off = matches!(err.code, Code::Unimplemented)
                || (self.tolerant_chmod
                    && matches!(err.code, Code::PermissionDenied | Code::Unknown));
            if latch_off {
                if self.chmod_supported.swap(false, Ordering::Relaxed) {
                    warn!(
                        ?err,
                        ?path,
                        "Filesystem rejected chmod on CAS blob; disabling further blob chmod calls for this store"
                    );
                }
            } else {
                warn!(?err, ?path, "Failed to set CAS blob read-only");
            }
        }
    }
}

#[derive(Eq, PartialEq, Debug)]
enum PathType {
    Content,
    /// Content stored on a multi-node shared mount (`shared_storage: true`).
    /// Never renamed to temp or unlinked by local `unref()` / `Drop`.
    SharedContent,
    Temp,
    Custom(OsString),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Generation(u64);

impl Generation {
    pub const fn new(generation: u64) -> Self {
        Self(generation)
    }

    pub const fn inner(&self) -> u64 {
        self.0
    }
}

impl Display for Generation {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// [`EncodedFilePath`] stores the path to the file
/// including the context, path type and key to the file.
/// The whole [`StoreKey`] is stored as opposed to solely
/// the [`DigestInfo`] so that it is more usable for things
/// such as BEP -see Issue #1108
#[derive(Debug)]
pub struct EncodedFilePath {
    shared_context: Arc<SharedContext>,
    path_type: PathType,
    key: StoreKey<'static>,
    generation: Generation,
    version: Version,
}

impl EncodedFilePath {
    #[inline]
    fn get_file_path(&self) -> Cow<'_, OsStr> {
        get_file_path_raw(
            &self.path_type,
            self.shared_context.as_ref(),
            &self.key,
            self.generation,
            self.version,
        )
    }
}

#[inline]
fn get_file_path_raw<'a>(
    path_type: &'a PathType,
    shared_context: &SharedContext,
    key: &StoreKey<'a>,
    generation: Generation,
    version: Version,
) -> Cow<'a, OsStr> {
    let folder = match path_type {
        PathType::Content | PathType::SharedContent => &shared_context.content_path,
        PathType::Temp => &shared_context.temp_path,
        PathType::Custom(path) => return Cow::Borrowed(path),
    };
    Cow::Owned(to_full_path_from_key(folder, key, generation, version))
}

impl Drop for EncodedFilePath {
    fn drop(&mut self) {
        // `drop()` can be called during shutdown, so we use `path_type` flag to know if the
        // file actually needs to be deleted.
        if matches!(self.path_type, PathType::Content | PathType::SharedContent) {
            return;
        }

        let file_path = self.get_file_path().to_os_string();
        let shared_context = self.shared_context.clone();
        // .fetch_add returns previous value, so we add one to get approximate current value
        let current_active_drop_spawns = shared_context
            .active_drop_spawns
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        debug!(
            %current_active_drop_spawns,
            ?file_path,
            "Spawned a filesystem_delete_file"
        );
        background_spawn!("filesystem_delete_file", async move {
            match fs::remove_file(&file_path).await {
                Ok(()) => debug!(?file_path, "File deleted"),
                // The file already being gone is the desired end state of a
                // delete, not a failure — e.g. an entry marked Temp after an
                // already-gone unref points at a path that was never created.
                Err(err) if err.code == Code::NotFound => {
                    debug!(?file_path, "File already gone, nothing to delete");
                }
                Err(err) => error!(?file_path, ?err, "Failed to delete file"),
            }
            // .fetch_sub returns previous value, so we subtract one to get approximate current value
            let current_active_drop_spawns = shared_context
                .active_drop_spawns
                .fetch_sub(1, Ordering::Relaxed)
                - 1;
            debug!(
                ?current_active_drop_spawns,
                ?file_path,
                "Dropped a filesystem_delete_file"
            );
        });
    }
}

/// This creates the file path from the [`StoreKey`]. If
/// it is a string, the string, prefixed with [`STR_FOLDER_V2`]
/// (or [`STR_FOLDER_SHARED_V2`] in shared mode), is stored.
///
/// If it is a [`DigestInfo`], it is placed under [`DIGEST_FOLDER_V2`]
/// (or [`DIGEST_FOLDER_SHARED_V2`] in shared mode) followed by any
/// hash-prefix shard directories and the string representation of a digest -
/// the hash in hex, a hyphen, then the size in bytes.
///
/// Previously, only the string representation of the [`DigestInfo`] was
/// used with no prefix.
#[inline]
fn to_full_path_from_key(
    folder: &str,
    key: &StoreKey<'_>,
    generation: Generation,
    version: Version,
) -> OsString {
    match (key, version) {
        (StoreKey::Digest(digest_info), Version::Flat) => format!("{folder}/{digest_info}"),
        (StoreKey::Str(str), Version::Flat) => format!("{folder}/{str}"),
        (StoreKey::Str(str), Version::V1) => format!("{folder}/{STR_FOLDER_V1}/{str}"),
        (StoreKey::Digest(digest_info), Version::V1) => {
            format!("{folder}/{DIGEST_FOLDER_V1}/{digest_info}")
        }
        (StoreKey::Str(str), Version::V2 { shard_depth }) => {
            if let Some(shard) = shard_prefix_for_key(key, shard_depth) {
                format!("{folder}/{STR_FOLDER_V2}/{shard}/{str}-{generation}")
            } else {
                format!("{folder}/{STR_FOLDER_V2}/{str}-{generation}")
            }
        }
        (StoreKey::Digest(digest_info), Version::V2 { shard_depth }) => {
            if let Some(shard) = shard_prefix_for_key(key, shard_depth) {
                format!("{folder}/{DIGEST_FOLDER_V2}/{shard}/{digest_info}-{generation}")
            } else {
                format!("{folder}/{DIGEST_FOLDER_V2}/{digest_info}-{generation}")
            }
        }
        (StoreKey::Str(str), Version::SharedV2 { shard_depth }) => {
            if let Some(shard) = shard_prefix_for_key(key, shard_depth) {
                format!("{folder}/{STR_FOLDER_SHARED_V2}/{shard}/{str}")
            } else {
                format!("{folder}/{STR_FOLDER_SHARED_V2}/{str}")
            }
        }
        (StoreKey::Digest(digest_info), Version::SharedV2 { shard_depth }) => {
            if let Some(shard) = shard_prefix_for_key(key, shard_depth) {
                format!("{folder}/{DIGEST_FOLDER_SHARED_V2}/{shard}/{digest_info}")
            } else {
                format!("{folder}/{DIGEST_FOLDER_SHARED_V2}/{digest_info}")
            }
        }
    }
    .into()
}

pub trait FileEntry: LenEntry + Send + Sync + Debug + 'static {
    /// Responsible for creating the underlying `FileEntry`.
    fn create(
        data_size: u64,
        block_size: u64,
        generation: Generation,
        encoded_file_path: RwLock<EncodedFilePath>,
    ) -> Self;

    /// Creates a (usually) temp file, opens it and returns the path to the temp file.
    fn make_and_open_file(
        block_size: u64,
        generation: Generation,
        encoded_file_path: EncodedFilePath,
    ) -> impl Future<Output = Result<(Self, FileSlot, OsString), Error>> + Send
    where
        Self: Sized;

    /// Returns the file generation.
    fn generation(&self) -> Generation;

    /// Returns the underlying size of the data in bytes
    fn data_size(&self) -> u64;

    /// Returns the underlying reference to the size of the data in bytes
    fn data_size_mut(&mut self) -> &mut u64;

    /// Returns the actual size of the underlying file on the disk after accounting for filesystem block size.
    fn size_on_disk(&self) -> u64;

    /// Gets the underlying `EncodedfilePath`.
    fn get_encoded_file_path(&self) -> &RwLock<EncodedFilePath>;

    /// Returns a reader that will read part of the underlying file.
    fn read_file_part(
        &self,
        offset: u64,
        length: u64,
    ) -> impl Future<Output = Result<Take<FileSlot>, Error>> + Send;

    /// This function is a safe way to extract the file name of the underlying file. To protect users from
    /// accidentally creating undefined behavior we encourage users to do the logic they need to do with
    /// the filename inside this function instead of extracting the filename and doing the logic outside.
    /// This is because the filename is not guaranteed to exist after this function returns, however inside
    /// the callback the file is always guaranteed to exist and immutable.
    /// DO NOT USE THIS FUNCTION TO EXTRACT THE FILENAME AND STORE IT FOR LATER USE.
    fn get_file_path_locked<
        T,
        Fut: Future<Output = Result<T, Error>> + Send,
        F: FnOnce(OsString) -> Fut + Send,
    >(
        &self,
        handler: F,
    ) -> impl Future<Output = Result<T, Error>> + Send;
}

pub struct FileEntryImpl {
    data_size: u64,
    block_size: u64,
    // We lock around this as it gets rewritten when we move between temp and content types
    encoded_file_path: RwLock<EncodedFilePath>,
    generation: Generation,
}

impl FileEntryImpl {
    pub fn get_shared_context_for_test(&mut self) -> Arc<SharedContext> {
        self.encoded_file_path.get_mut().shared_context.clone()
    }
}

impl FileEntry for FileEntryImpl {
    fn create(
        data_size: u64,
        block_size: u64,
        generation: Generation,
        encoded_file_path: RwLock<EncodedFilePath>,
    ) -> Self {
        Self {
            data_size,
            block_size,
            encoded_file_path,
            generation,
        }
    }

    /// This encapsulates the logic for the edge case of if the file fails to create
    /// the cleanup of the file is handled without creating a `FileEntry`, which would
    /// try to cleanup the file as well during `drop()`.
    async fn make_and_open_file(
        block_size: u64,
        generation: Generation,
        encoded_file_path: EncodedFilePath,
    ) -> Result<(Self, FileSlot, OsString), Error> {
        let temp_full_path = encoded_file_path.get_file_path().to_os_string();
        let temp_file_result = match fs::create_file(temp_full_path.clone()).await {
            Ok(file) => file,
            Err(err)
                if err.code == Code::NotFound && encoded_file_path.version.shard_depth() > 0 =>
            {
                if let Some(parent) = Path::new(&temp_full_path).parent() {
                    fs::create_dir_all(parent).await.err_tip(|| {
                        format!(
                            "Failed to create sharded temp directory {}",
                            parent.display()
                        )
                    })?;
                }
                fs::create_file(temp_full_path.clone()).await.err_tip(|| {
                    format!(
                        "Failed to create {} in filesystem store",
                        temp_full_path.display()
                    )
                })?
            }
            Err(mut err) => {
                let remove_result = fs::remove_file(&temp_full_path).await.err_tip(|| {
                    format!(
                        "Failed to remove file {} in filesystem store",
                        temp_full_path.display()
                    )
                });
                if let Err(remove_err) = remove_result {
                    err = err.merge(remove_err);
                }
                warn!(?err, ?block_size, ?temp_full_path, "Failed to create file",);
                return Err(err).err_tip(|| {
                    format!(
                        "Failed to create {} in filesystem store",
                        temp_full_path.display()
                    )
                });
            }
        };

        Ok((
            <Self as FileEntry>::create(
                0, /* Unknown yet, we will fill it in later */
                block_size,
                generation,
                RwLock::new(encoded_file_path),
            ),
            temp_file_result,
            temp_full_path,
        ))
    }

    fn data_size(&self) -> u64 {
        self.data_size
    }

    fn generation(&self) -> Generation {
        self.generation
    }

    fn data_size_mut(&mut self) -> &mut u64 {
        &mut self.data_size
    }

    fn size_on_disk(&self) -> u64 {
        self.data_size.div_ceil(self.block_size) * self.block_size
    }

    fn get_encoded_file_path(&self) -> &RwLock<EncodedFilePath> {
        &self.encoded_file_path
    }

    fn read_file_part(
        &self,
        offset: u64,
        length: u64,
    ) -> impl Future<Output = Result<Take<FileSlot>, Error>> + Send {
        self.get_file_path_locked(move |full_content_path| async move {
            let file = fs::open_file(&full_content_path, offset, length)
                .await
                .err_tip(|| {
                    format!(
                        "Failed to open file in filesystem store {}",
                        full_content_path.display()
                    )
                })?;
            Ok(file)
        })
    }

    async fn get_file_path_locked<
        T,
        Fut: Future<Output = Result<T, Error>> + Send,
        F: FnOnce(OsString) -> Fut + Send,
    >(
        &self,
        handler: F,
    ) -> Result<T, Error> {
        let encoded_file_path = self.get_encoded_file_path().read().await;
        handler(encoded_file_path.get_file_path().to_os_string()).await
    }
}

impl Debug for FileEntryImpl {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), core::fmt::Error> {
        f.debug_struct("FileEntryImpl")
            .field("data_size", &self.data_size)
            .field("encoded_file_path", &"<behind mutex>")
            .finish()
    }
}

fn make_temp_digest(mut digest: DigestInfo) -> DigestInfo {
    static DELETE_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hash = *digest.packed_hash();
    hash[24..].clone_from_slice(
        &DELETE_FILE_COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .to_le_bytes(),
    );
    digest.set_packed_hash(*hash);
    digest
}

pub fn make_temp_key(key: &StoreKey) -> StoreKey<'static> {
    StoreKey::Digest(make_temp_digest(key.borrow().into_digest()))
}

#[cfg(unix)]
fn remove_dir_all_collect_first(path: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if !meta.file_type().is_dir() {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
    }

    // Collect all directory entries and close the directory stream BEFORE
    // unlinking or rmdir'ing children. On NFSv4.1 filesystems such as Amazon
    // EFS, deleting >128 entries while iterating an open `readdir()` cursor
    // can invalidate the server's READDIR cookie and cause `std::fs::remove_dir_all`
    // to leave behind entries and fail with ENOTEMPTY.
    let mut children = Vec::new();
    let read_dir = match std::fs::read_dir(path) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in read_dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
        children.push((entry.path(), is_dir));
    }

    for (child_path, is_dir) in children {
        if is_dir {
            remove_dir_all_collect_first(&child_path)?;
        } else {
            match std::fs::remove_file(&child_path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }

    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn remove_dir_all_nfs_safe(path: &Path) -> std::io::Result<()> {
    for attempt in 0..8 {
        match remove_dir_all_collect_first(path) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < 7 && err.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn prepare_executable_dir(exec_root: &str, clear_existing: bool) -> Result<bool, Error> {
    fn is_non_writable_error(err: &std::io::Error) -> bool {
        matches!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        )
    }

    let executable_dir = exec_root.to_owned();
    let mut variant_dirs = vec![format!("{executable_dir}/{DIGEST_FOLDER_V2}")];
    if fs::SEPARATES_MAIN_EXECUTABLES {
        variant_dirs.push(format!("{executable_dir}/{MAIN_EXECUTABLE_FOLDER}"));
    }
    spawn_blocking!("filesystem_store_prepare_executable_dir", move || {
        if clear_existing {
            match remove_dir_all_nfs_safe(Path::new(&executable_dir)) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                // A read-only cache must remain available for ordinary reads. Do
                // not reuse the directory, though: a surviving executable variant
                // may be stale or torn after an unclean shutdown.
                Err(err) if is_non_writable_error(&err) => return Ok(false),
                Err(err) => {
                    return Err(Error::from(err)
                        .append(format!("Failed to clear executable dir {executable_dir}")));
                }
            }
        }

        for variant_dir in variant_dirs {
            match std::fs::create_dir_all(&variant_dir) {
                Ok(()) => {}
                Err(err) if is_non_writable_error(&err) => return Ok(false),
                Err(err) => {
                    return Err(Error::from(err)
                        .append(format!("Failed to create executable dir {variant_dir}")));
                }
            }
        }
        Ok(true)
    })
    .await
    .err_tip(|| "Failed to join executable-dir preparation task")?
}

impl LenEntry for FileEntryImpl {
    #[inline]
    fn len(&self) -> u64 {
        self.size_on_disk()
    }

    /// The file's actual length; `len()` is rounded up to whole blocks.
    #[inline]
    fn content_len(&self) -> u64 {
        self.data_size
    }

    fn is_empty(&self) -> bool {
        self.data_size == 0
    }

    // unref() only triggers when an item is removed from the eviction_map. It is possible
    // that another place in code has a reference to `FileEntryImpl` and may later read the
    // file. To support this edge case, we first move the file to a temp file and point
    // target file location to the new temp file. `unref()` should only ever be called once.
    #[inline]
    async fn unref(&self) {
        let mut encoded_file_path = self.encoded_file_path.write().await;
        if encoded_file_path.path_type == PathType::SharedContent {
            // Shared-storage entries belong to a shared mount accessed by
            // multiple nodes. Local eviction drops only this node's in-memory
            // index entry and must never rename or unlink the shared blob.
            return;
        }
        if encoded_file_path.path_type == PathType::Temp {
            // We are already a temp file that is now marked for deletion on drop.
            // This is very rare, but most likely the rename into the content path failed.
            warn!(
                key = ?encoded_file_path.key,
                "File is already a temp file",
            );
            return;
        }
        let from_path = encoded_file_path.get_file_path();
        let new_key = make_temp_key(&encoded_file_path.key);
        let temp_version = Version::V2 {
            shard_depth: encoded_file_path.shared_context.temp_sharding_depth,
        };

        let to_path = to_full_path_from_key(
            &encoded_file_path.shared_context.temp_path,
            &new_key,
            encoded_file_path.generation,
            // Legacy files may survive a failed migration, but only the new
            // temporary directories are guaranteed to exist on this startup.
            temp_version,
        );

        if let Err(err) = fs::rename(&from_path, &to_path).await {
            // ENOENT from rename is ambiguous: the source may be gone, or
            // a directory component of the destination (the temp dir) may
            // be missing. Confirm the source is genuinely gone before
            // treating it as benign — otherwise a removed temp dir would
            // flip an intact content file to Temp and orphan it on disk.
            let source_gone = err.code == Code::NotFound
                && matches!(
                    fs::metadata(&from_path).await,
                    Err(meta_err) if meta_err.code == Code::NotFound
                );
            if source_gone {
                // The file is already gone — typically another thread's
                // eviction beat us, or the entry never got its file on
                // disk. Benign here, and it dominates log volume under
                // heavy write+evict concurrency, so keep it at `debug`.
                // Mark the entry Temp (as a successful rename would) so a
                // repeat unref is a no-op and drop stops claiming the
                // content path.
                debug!(
                    key = ?encoded_file_path.key,
                    "Failed to rename file (already gone, treating as benign)",
                );
                encoded_file_path.path_type = PathType::Temp;
                encoded_file_path.key = new_key;
                encoded_file_path.version = temp_version;
            } else {
                // Either a non-ENOENT failure (EACCES, EXDEV, EBUSY, …) or
                // ENOENT with the source still present (missing temp dir).
                // The content file is intact; leave the entry as Content.
                warn!(
                    key = ?encoded_file_path.key,
                    ?from_path,
                    ?to_path,
                    ?err,
                    "Failed to rename file",
                );
            }
        } else {
            debug!(
                key = ?encoded_file_path.key,
                ?from_path,
                ?to_path,
                "Renamed file (unref)",
            );
            encoded_file_path.path_type = PathType::Temp;
            encoded_file_path.key = new_key;
            encoded_file_path.version = temp_version;
        }
    }
}

#[inline]
fn digest_from_filename(file_name: &str) -> Result<DigestInfo, Error> {
    let (hash, size) = file_name.split_once('-').err_tip(|| "")?;
    let size = size.parse::<i64>()?;
    DigestInfo::try_new(hash, size)
}

fn key_from_file_v1(file_name: &str, file_type: FileType) -> Result<StoreKey<'_>, Error> {
    match file_type {
        FileType::String => Ok(StoreKey::new_str(file_name)),
        FileType::Digest => digest_from_filename(file_name).map(StoreKey::Digest),
    }
}

pub fn key_and_generation_from_file_v2(
    file_name: &str,
    file_type: FileType,
) -> Result<(StoreKey<'_>, Generation), Error> {
    let (key, generation) = file_name.rsplit_once('-').err_tip(|| "")?;
    let generation = Generation::new(generation.parse::<u64>()?);

    let key = match file_type {
        FileType::String => StoreKey::new_str(key),
        FileType::Digest => digest_from_filename(key).map(StoreKey::Digest)?,
    };

    Ok((key, generation))
}

type FsEvictingMap<'a, Fe> =
    EvictingMap<StoreKeyBorrow, StoreKey<'a>, Arc<Fe>, SystemTime, RemoveCallbackHolder>;

struct DirEntryInfo {
    file_name: String,
    atime: SystemTime,
    data_size: u64,
    is_dir: bool,
}

struct ScannedV2File {
    file_name: String,
    rel_dir: Option<String>,
    shard_depth: u8,
    atime: SystemTime,
    data_size: u64,
}

async fn add_files_to_cache<Fe: FileEntry>(
    evicting_map: &FsEvictingMap<'_, Fe>,
    anchor_time: &SystemTime,
    shared_context: &Arc<SharedContext>,
    block_size: u64,
    rename_fn: fn(&OsStr, &OsStr) -> Result<(), std::io::Error>,
    migrate: bool,
    profile: &ResolvedFilesystemProfile,
) -> Result<Generation, Error> {
    #[expect(clippy::too_many_arguments)]
    async fn process_entry<Fe: FileEntry>(
        evicting_map: &FsEvictingMap<'_, Fe>,
        file_name: &str,
        expected_rel_dir: Option<&str>,
        file_type: FileType,
        version: Version,
        atime: SystemTime,
        data_size: u64,
        block_size: u64,
        anchor_time: &SystemTime,
        shared_context: &Arc<SharedContext>,
    ) -> Result<Generation, Error> {
        let (key, generation) = match version {
            Version::Flat | Version::V1 => {
                (key_from_file_v1(file_name, file_type)?, Generation::new(0))
            }
            Version::V2 { shard_depth } => {
                let (key, generation) = key_and_generation_from_file_v2(file_name, file_type)?;
                let actual_prefix = shard_prefix_for_key(&key, shard_depth);
                if actual_prefix.as_deref() != expected_rel_dir {
                    return Err(make_err!(
                        Code::InvalidArgument,
                        "File {file_name} is in shard {expected_rel_dir:?} but expected {actual_prefix:?}"
                    ));
                }
                (key, generation)
            }
            Version::SharedV2 { .. } => {
                return Err(make_err!(
                    Code::Internal,
                    "Unexpected SharedV2 version during non-shared startup scan"
                ));
            }
        };

        let file_entry = Arc::new(Fe::create(
            data_size,
            block_size,
            generation,
            RwLock::new(EncodedFilePath {
                shared_context: shared_context.clone(),
                path_type: PathType::Content,
                key: key.borrow().into_owned(),
                generation,
                version,
            }),
        ));
        let time_since_anchor = if let Ok(d) = anchor_time.duration_since(atime) {
            d
        } else {
            warn!(
                %file_name,
                atime = %Timestamp::try_from(atime)?,
                anchor_time = %Timestamp::try_from(*anchor_time)?,
                "File access time newer than FilesystemStore start time",
            );
            Duration::ZERO
        };
        let (inserted, _) = evicting_map
            .insert_with_time_if(
                key.into_owned().into(),
                file_entry.clone(),
                |present_entry, new_entry| present_entry.generation() < new_entry.generation(),
                i32::try_from(time_since_anchor.as_secs()).unwrap_or(i32::MAX),
            )
            .await;
        if !inserted {
            // Older generations can survive a crash before deferred cleanup.
            // Retire rejected files too so the next restart cannot revive them.
            file_entry.unref().await;
        }
        Ok(generation)
    }

    async fn read_dir_entries(
        dir_path: String,
        metadata_scan_concurrency: usize,
        ignore_nfs_silly_renames: bool,
    ) -> Result<Vec<DirEntryInfo>, Error> {
        let (_permit, dir_handle) = match fs::read_dir(&dir_path).await {
            Ok(dir_handle) => dir_handle.into_inner(),
            Err(err) if err.code == Code::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err).err_tip(|| {
                    format!(
                        "Failed opening content directory {dir_path} for iterating in filesystem store"
                    )
                });
            }
        };

        let read_dir_stream = ReadDirStream::new(dir_handle);
        let entries: Vec<Option<DirEntryInfo>> = read_dir_stream
            .map(|dir_entry| async move {
                let dir_entry = match dir_entry {
                    Ok(entry) => entry,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(err) => {
                        return Err(Error::from(err)
                            .append("Failed reading directory entry in filesystem store"));
                    }
                };
                let Ok(file_name) = dir_entry.file_name().into_string() else {
                    warn!(
                        file_name = ?dir_entry.file_name(),
                        "Skipping non-UTF-8 entry in filesystem store"
                    );
                    return Ok(None);
                };
                if is_ignored_special_entry(&file_name, ignore_nfs_silly_renames) {
                    debug!(%file_name, "Skipping filesystem-internal entry during scan");
                    return Ok(None);
                }
                let metadata = match dir_entry.metadata().await {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(err) => {
                        return Err(
                            Error::from(err).append("Failed to get metadata in filesystem store")
                        );
                    }
                };
                // Using access time is not perfect, but better than random. We do not update the
                // atime when a file is actually "touched", we rely on whatever the filesystem does
                // when we read the file (usually update on read).
                let atime = metadata
                    .accessed()
                    .or_else(|_| metadata.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                Ok(Some(DirEntryInfo {
                    file_name,
                    atime,
                    data_size: metadata.len(),
                    is_dir: metadata.is_dir(),
                }))
            })
            .buffer_unordered(metadata_scan_concurrency.max(1))
            .try_collect()
            .await?;

        Ok(entries.into_iter().flatten().collect())
    }

    async fn read_files(
        folder: Option<&str>,
        shared_context: &SharedContext,
        metadata_scan_concurrency: usize,
        ignore_nfs_silly_renames: bool,
    ) -> Result<Vec<(String, SystemTime, u64, bool)>, Error> {
        // Note: In Dec 2024 this is for backwards compatibility with the old
        // way files were stored on disk. Previously all files were in a single
        // folder regardless of the StoreKey type. This allows old versions of
        // nativelink file version to be upgraded at startup time.
        // This logic can be removed once more time has passed.
        let read_dir = folder.map_or_else(
            || format!("{}/", shared_context.content_path),
            |folder| format!("{}/{folder}/", shared_context.content_path),
        );
        let entries = read_dir_entries(
            read_dir,
            metadata_scan_concurrency,
            ignore_nfs_silly_renames,
        )
        .await?;
        Ok(entries
            .into_iter()
            .map(|entry| {
                // We need to filter out known per-version folders so we do not
                // attempt to cache them as blobs.
                let is_file = !entry.is_dir
                    || ![
                        STR_FOLDER_V2,
                        DIGEST_FOLDER_V2,
                        STR_FOLDER_V1,
                        DIGEST_FOLDER_V1,
                        STR_FOLDER_SHARED_V2,
                        DIGEST_FOLDER_SHARED_V2,
                    ]
                    .contains(&entry.file_name.as_str());
                (entry.file_name, entry.atime, entry.data_size, is_file)
            })
            .collect())
    }

    /// Best effort: a failure leaves the source where it is, so the loader
    /// still picks it up and a later startup retries.
    fn migrate_file(
        from_file: &OsStr,
        to_file: &OsStr,
        rename_fn: fn(&OsStr, &OsStr) -> Result<(), std::io::Error>,
    ) {
        if let Err(err) = rename_fn(from_file, to_file) {
            warn!(?from_file, ?to_file, ?err, "Failed to migrate file");
        } else {
            debug!(?from_file, ?to_file, "Migrated file");
        }
    }

    /// Note: In Dec 2024 this is for backwards compatibility with the old
    /// way files were stored on disk. Previously all files were in a single
    /// folder regardless of the [`StoreKey`] type.
    async fn migrate_old_cache_1(
        shared_context: &Arc<SharedContext>,
        rename_fn: fn(&OsStr, &OsStr) -> Result<(), std::io::Error>,
        metadata_scan_concurrency: usize,
        ignore_nfs_silly_renames: bool,
    ) -> Result<(), Error> {
        let file_infos = read_files(
            None,
            shared_context,
            metadata_scan_concurrency,
            ignore_nfs_silly_renames,
        )
        .await?;
        let from_path = &shared_context.content_path;
        let to_path = format!("{}/{DIGEST_FOLDER_V2}", shared_context.content_path);

        for (file_name, _, _, _) in file_infos.into_iter().filter(|x| x.3) {
            migrate_file(
                &OsString::from(format!("{from_path}/{file_name}")),
                &OsString::from(format!("{to_path}/{file_name}-0")),
                rename_fn,
            );
        }
        Ok(())
    }

    /// Moves [`Version::V1`] folders into [`Version::V2`].
    async fn migrate_old_cache_2(
        shared_context: &Arc<SharedContext>,
        rename_fn: fn(&OsStr, &OsStr) -> Result<(), std::io::Error>,
        metadata_scan_concurrency: usize,
        ignore_nfs_silly_renames: bool,
    ) -> Result<(), Error> {
        for (legacy_folder, folder) in [
            (DIGEST_FOLDER_V1, DIGEST_FOLDER_V2),
            (STR_FOLDER_V1, STR_FOLDER_V2),
        ] {
            let file_infos = read_files(
                Some(legacy_folder),
                shared_context,
                metadata_scan_concurrency,
                ignore_nfs_silly_renames,
            )
            .await?;
            let from_path = format!("{}/{legacy_folder}", shared_context.content_path);
            let to_path = format!("{}/{folder}", shared_context.content_path);

            for (file_name, _, _, _) in file_infos.into_iter().filter(|x| x.3) {
                migrate_file(
                    &OsString::from(format!("{from_path}/{file_name}")),
                    &OsString::from(format!("{to_path}/{file_name}-0")),
                    rename_fn,
                );
            }
        }
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    async fn add_legacy_folder_to_cache<Fe: FileEntry>(
        evicting_map: &FsEvictingMap<'_, Fe>,
        anchor_time: &SystemTime,
        shared_context: &Arc<SharedContext>,
        block_size: u64,
        folder: &str,
        file_type: FileType,
        version: Version,
        metadata_scan_concurrency: usize,
        ignore_nfs_silly_renames: bool,
    ) -> Result<Generation, Error> {
        let file_infos = read_files(
            Some(folder),
            shared_context,
            metadata_scan_concurrency,
            ignore_nfs_silly_renames,
        )
        .await?;

        let path_root = format!("{}/{folder}", shared_context.content_path);
        let mut max_generation = 0;

        for (file_name, atime, data_size, _) in file_infos.into_iter().filter(|x| x.3) {
            let result = process_entry(
                evicting_map,
                &file_name,
                None,
                file_type,
                version,
                atime,
                data_size,
                block_size,
                anchor_time,
                shared_context,
            )
            .await;

            match result {
                Ok(generation) => {
                    max_generation = cmp::max(max_generation, generation.inner());
                }
                Err(err) => {
                    warn!(?file_name, ?err, "Failed to add file to eviction cache",);
                    drop(fs::remove_file(format!("{path_root}/{file_name}")).await);
                }
            }
        }
        Ok(Generation::new(max_generation))
    }

    /// Scans a `V2` content folder (`d2` or `s2`) across flat (`shard_depth = 0`)
    /// and hash-prefix sharded (`shard_depth = 1` or `2`) subdirectories so
    /// caches seamlessly adopt existing entries across sharding depth changes.
    #[expect(clippy::too_many_arguments)]
    async fn add_v2_folder_to_cache<Fe: FileEntry>(
        evicting_map: &FsEvictingMap<'_, Fe>,
        anchor_time: &SystemTime,
        shared_context: &Arc<SharedContext>,
        block_size: u64,
        folder: &str,
        file_type: FileType,
        metadata_scan_concurrency: usize,
        ignore_nfs_silly_renames: bool,
    ) -> Result<Generation, Error> {
        let path_root = format!("{}/{folder}", shared_context.content_path);
        let mut scanned_files = Vec::new();
        let mut level1_dirs = Vec::new();

        for entry in read_dir_entries(
            path_root.clone(),
            metadata_scan_concurrency,
            ignore_nfs_silly_renames,
        )
        .await?
        {
            if entry.is_dir && is_hex_shard_dir(&entry.file_name) {
                level1_dirs.push(entry.file_name);
            } else if !entry.is_dir {
                scanned_files.push(ScannedV2File {
                    file_name: entry.file_name,
                    rel_dir: None,
                    shard_depth: 0,
                    atime: entry.atime,
                    data_size: entry.data_size,
                });
            }
        }

        let dir_concurrency = metadata_scan_concurrency.clamp(1, 16);
        let level1_results: Vec<(String, Vec<DirEntryInfo>)> = futures::stream::iter(level1_dirs)
            .map(|b0| {
                let dir_path = format!("{path_root}/{b0}");
                async move {
                    let entries = read_dir_entries(
                        dir_path,
                        metadata_scan_concurrency,
                        ignore_nfs_silly_renames,
                    )
                    .await?;
                    Result::<(String, Vec<DirEntryInfo>), Error>::Ok((b0, entries))
                }
            })
            .buffer_unordered(dir_concurrency)
            .try_collect()
            .await?;

        let mut level2_dirs = Vec::new();
        for (b0, entries) in level1_results {
            for entry in entries {
                if entry.is_dir && is_hex_shard_dir(&entry.file_name) {
                    level2_dirs.push(format!("{b0}/{}", entry.file_name));
                } else if !entry.is_dir {
                    scanned_files.push(ScannedV2File {
                        file_name: entry.file_name,
                        rel_dir: Some(b0.clone()),
                        shard_depth: 1,
                        atime: entry.atime,
                        data_size: entry.data_size,
                    });
                }
            }
        }

        let level2_results: Vec<(String, Vec<DirEntryInfo>)> = futures::stream::iter(level2_dirs)
            .map(|rel_dir| {
                let dir_path = format!("{path_root}/{rel_dir}");
                async move {
                    let entries = read_dir_entries(
                        dir_path,
                        metadata_scan_concurrency,
                        ignore_nfs_silly_renames,
                    )
                    .await?;
                    Result::<(String, Vec<DirEntryInfo>), Error>::Ok((rel_dir, entries))
                }
            })
            .buffer_unordered(dir_concurrency)
            .try_collect()
            .await?;

        for (rel_dir, entries) in level2_results {
            for entry in entries {
                if !entry.is_dir {
                    scanned_files.push(ScannedV2File {
                        file_name: entry.file_name,
                        rel_dir: Some(rel_dir.clone()),
                        shard_depth: 2,
                        atime: entry.atime,
                        data_size: entry.data_size,
                    });
                }
            }
        }

        // Load older generations first across all shard depths. Otherwise
        // cache pressure could evict a newer generation before an older file
        // for that key is encountered.
        scanned_files.sort_by_cached_key(|file| {
            key_and_generation_from_file_v2(&file.file_name, file_type)
                .map_or(Generation::new(0), |(_, generation)| generation)
        });

        let mut max_generation = 0;
        for file in scanned_files {
            let result = process_entry(
                evicting_map,
                &file.file_name,
                file.rel_dir.as_deref(),
                file_type,
                Version::V2 {
                    shard_depth: file.shard_depth,
                },
                file.atime,
                file.data_size,
                block_size,
                anchor_time,
                shared_context,
            )
            .await;

            match result {
                Ok(generation) => {
                    max_generation = cmp::max(max_generation, generation.inner());
                }
                Err(err) => {
                    warn!(
                        file_name = %file.file_name,
                        rel_dir = ?file.rel_dir,
                        ?err,
                        "Failed to add file to eviction cache",
                    );
                    let remove_path = file.rel_dir.as_deref().map_or_else(
                        || format!("{path_root}/{}", file.file_name),
                        |rel| format!("{path_root}/{rel}/{}", file.file_name),
                    );
                    drop(fs::remove_file(remove_path).await);
                }
            }
        }
        Ok(Generation::new(max_generation))
    }

    let metadata_scan_concurrency = profile.metadata_scan_concurrency;
    let ignore_nfs_silly_renames = profile.ignore_nfs_silly_renames;

    if migrate {
        migrate_old_cache_1(
            shared_context,
            rename_fn,
            metadata_scan_concurrency,
            ignore_nfs_silly_renames,
        )
        .await?;
        migrate_old_cache_2(
            shared_context,
            rename_fn,
            metadata_scan_concurrency,
            ignore_nfs_silly_renames,
        )
        .await?;
    }

    let mut max_generation = 0;
    for (folder, file_type, version) in [
        ("", FileType::Digest, Version::Flat),
        (DIGEST_FOLDER_V1, FileType::Digest, Version::V1),
        (STR_FOLDER_V1, FileType::String, Version::V1),
    ] {
        let generation = add_legacy_folder_to_cache(
            evicting_map,
            anchor_time,
            shared_context,
            block_size,
            folder,
            file_type,
            version,
            metadata_scan_concurrency,
            ignore_nfs_silly_renames,
        )
        .await?;
        max_generation = cmp::max(max_generation, generation.inner());
    }

    for (folder, file_type) in [
        (DIGEST_FOLDER_V2, FileType::Digest),
        (STR_FOLDER_V2, FileType::String),
    ] {
        let generation = add_v2_folder_to_cache(
            evicting_map,
            anchor_time,
            shared_context,
            block_size,
            folder,
            file_type,
            metadata_scan_concurrency,
            ignore_nfs_silly_renames,
        )
        .await?;
        max_generation = cmp::max(max_generation, generation.inner());
    }

    Ok(Generation::new(max_generation.checked_add(1).ok_or_else(
        || {
            make_err!(
                Code::ResourceExhausted,
                "Filesystem generation counter exhausted"
            )
        },
    )?))
}

async fn prune_temp_path(temp_path: &str, ignore_nfs_silly_renames: bool) -> Result<(), Error> {
    async fn prune_dir_files(
        dir_path: String,
        remaining_shard_depth: u8,
        ignore_nfs_silly_renames: bool,
    ) -> Result<(), Error> {
        let mut shard_subdirs = Vec::new();
        let mut files_to_remove = Vec::new();
        // Finish reading and close the directory stream BEFORE unlinking any
        // entries: on NFSv4.1 (e.g. Amazon EFS), unlinking >128 files during an
        // open `readdir()` stream invalidates the READDIR cookie and skips files.
        {
            let (_permit, dir_handle) = match fs::read_dir(&dir_path).await {
                Ok(dir_handle) => dir_handle.into_inner(),
                Err(err) if err.code == Code::NotFound => return Ok(()),
                Err(err) => {
                    return Err(err).err_tip(|| {
                        "Failed opening temp directory to prune partial downloads in filesystem store"
                    });
                }
            };

            let mut read_dir_stream = ReadDirStream::new(dir_handle);
            while let Some(dir_entry) = read_dir_stream.next().await {
                let dir_entry = match dir_entry {
                    Ok(entry) => entry,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err.into()),
                };
                let path = dir_entry.path();
                if let Ok(name) = dir_entry.file_name().into_string() {
                    if is_ignored_special_entry(&name, ignore_nfs_silly_renames) {
                        debug!(
                            ?path,
                            "Skipping filesystem-internal entry during temp prune"
                        );
                        continue;
                    }
                    if remaining_shard_depth > 0
                        && is_hex_shard_dir(&name)
                        && dir_entry.metadata().await.is_ok_and(|meta| meta.is_dir())
                    {
                        shard_subdirs.push(format!("{dir_path}/{name}"));
                        continue;
                    }
                }
                files_to_remove.push(path);
            }
        }

        for path in files_to_remove {
            match fs::remove_file(&path).await {
                Ok(()) => {}
                Err(err) if err.code == Code::NotFound => {}
                Err(err) => warn!(?path, ?err, "Failed to delete file"),
            }
        }

        for subdir in shard_subdirs {
            Box::pin(prune_dir_files(
                subdir,
                remaining_shard_depth.saturating_sub(1),
                ignore_nfs_silly_renames,
            ))
            .await?;
        }
        Ok(())
    }

    for folder in [
        STR_FOLDER_V2,
        DIGEST_FOLDER_V2,
        STR_FOLDER_V1,
        DIGEST_FOLDER_V1,
    ] {
        prune_dir_files(format!("{temp_path}/{folder}"), 2, ignore_nfs_silly_renames).await?;
    }
    Ok(())
}

// Sometimes we get files to emplace that are identical to the existing files
// Due to the evict/remove/replace cycle taking some amount of time, we actually
// want to drop these
// Return value is "is duplicate"
pub async fn check_duplicate_files<Fe>(
    evicting_map: &Arc<FsEvictingMap<'_, Fe>>,
    key: &StoreKey<'static>,
    entry: &Arc<Fe>,
) -> Result<bool, Error>
where
    Fe: FileEntry,
{
    let temp_file_encoded_file_path = entry.get_encoded_file_path().write().await;
    let maybe_existing_item = evicting_map.get(&key.borrow().into_owned()).await;
    if let Some(existing_item) = maybe_existing_item {
        if Arc::ptr_eq(entry, &existing_item) {
            warn!("Tried to check duplicate of an entry we already have!");
            return Ok(true);
        }
        let existing_item_encoded_file_path = existing_item.get_encoded_file_path().write().await;
        if entry.data_size() == existing_item.data_size() {
            const CHUNK_SIZE: usize = 16 * 1024; // 16kb chunks, kinda picked out of the air
            let file_length = entry.data_size();
            let existing_path = existing_item_encoded_file_path.get_file_path();
            let temp_path = temp_file_encoded_file_path.get_file_path();
            trace!(?existing_path, ?temp_path, "Checking duplicate files");
            let mut temp_file = fs::open_file(&temp_path, 0, file_length).await?;
            let mut existing_file = match fs::open_file(&existing_path, 0, file_length).await {
                Ok(file) => file,
                Err(err) if err.code == Code::NotFound => {
                    warn!(
                        ?key,
                        ?err,
                        "Map/disk divergence in check_duplicate_files: dropping stale entry",
                    );
                    // Removal calls unref(), which needs the path lock. Release
                    // both locks and the open file before running callbacks.
                    drop(temp_file);
                    drop(existing_item_encoded_file_path);
                    drop(temp_file_encoded_file_path);
                    evicting_map
                        .remove_if(key, |map_entry| Arc::ptr_eq(map_entry, &existing_item))
                        .await;
                    return Ok(false);
                }
                Err(err) => return Err(err),
            };

            let mut temp_buffer: [u8; CHUNK_SIZE] = [0; CHUNK_SIZE];
            let mut existing_buffer: [u8; CHUNK_SIZE] = [0; CHUNK_SIZE];
            for offset in (0..file_length).step_by(CHUNK_SIZE) {
                let buffer_size = if offset + (CHUNK_SIZE as u64) <= file_length {
                    CHUNK_SIZE
                } else if file_length < CHUNK_SIZE as u64 {
                    usize::try_from(file_length)
                        .expect("Always succeeds because file_length < 16384")
                } else {
                    usize::try_from(file_length - offset).expect("Always succeeds because offset < file_length, and offset-file_length must be < 16384")
                };
                if let Err(err) = temp_file.read_exact(&mut temp_buffer[0..buffer_size]).await {
                    warn!(
                        ?err,
                        ?temp_path,
                        file_length,
                        offset,
                        buffer_size,
                        "Failed to read temp file, skipping duplicate check"
                    );
                    return Ok(false);
                }
                if let Err(err) = existing_file
                    .read_exact(&mut existing_buffer[0..buffer_size])
                    .await
                {
                    warn!(
                        ?err,
                        ?existing_path,
                        file_length,
                        offset,
                        buffer_size,
                        "Failed to read existing, skipping duplicate check"
                    );
                    return Ok(false);
                }
                if temp_buffer.ne(&existing_buffer) {
                    trace!(
                        ?existing_path,
                        ?temp_path,
                        "Files are different, so non-duplicate"
                    );
                    return Ok(false);
                }
            }
            trace!(
                ?existing_path,
                ?temp_path,
                "Identical files, so don't need to edit, skipping emplace"
            );
            drop(existing_file);
            drop(temp_file);
            drop(existing_item_encoded_file_path);
            drop(temp_file_encoded_file_path);
            // Comparison can overlap eviction. An identical retired file no
            // longer satisfies this upload unless it is still the mapped entry.
            return Ok(evicting_map
                .get(key)
                .await
                .is_some_and(|current| Arc::ptr_eq(&current, &existing_item)));
        }
        trace!(
            entry_data_size = entry.data_size(),
            existing_data_size = existing_item.data_size(),
            existing_path = ?existing_item_encoded_file_path.get_file_path(),
            "Different data sizes, so non-duplicate"
        );
    } else {
        trace!(
            temp_file = ?temp_file_encoded_file_path.get_file_path(),
            "No existing entry, so not duplicate"
        );
    }
    Ok(false)
}

/// Reference-counted per-digest lock entry shared between
/// `get_executable_source` and [`ExecutableVariantRemover`].
#[cfg(unix)]
#[derive(Debug)]
struct ExecutableLockEntry {
    lock: Arc<Mutex<()>>,
    refs: usize,
}

#[cfg(unix)]
type ExecutableLockMap = std::sync::Mutex<HashMap<DigestInfo, ExecutableLockEntry>>;

/// Releases a digest's entry in [`ExecutableLockMap`] on drop (including if
/// cancelled while awaiting the async mutex), removing the map entry only when
/// zero waiters remain.
#[cfg(unix)]
struct ExecutableLockRef {
    locks: Arc<ExecutableLockMap>,
    digest: DigestInfo,
}

#[cfg(unix)]
impl Drop for ExecutableLockRef {
    fn drop(&mut self) {
        let mut map = self.locks.lock().expect("executable_locks poisoned");
        if let Some(entry) = map.get_mut(&self.digest) {
            entry.refs -= 1;
            if entry.refs == 0 {
                map.remove(&self.digest);
            }
        }
    }
}

/// RAII per-digest guard serializing executable-variant creation and eviction
/// removal without breaking mutual exclusion across queued waiters.
#[cfg(unix)]
struct ExecutableLockGuard {
    // Field drop order is declaration order: `_ref` decrements/removes under
    // the map lock while `_guard` is still held, then `_guard` wakes any
    // queued waiter.
    _ref: ExecutableLockRef,
    _guard: async_lock::MutexGuardArc<()>,
}

#[cfg(unix)]
impl ExecutableLockGuard {
    async fn acquire(locks: Arc<ExecutableLockMap>, digest: DigestInfo) -> Self {
        let lock = {
            let mut map = locks.lock().expect("executable_locks poisoned");
            let entry = map.entry(digest).or_insert_with(|| ExecutableLockEntry {
                lock: Arc::new(Mutex::new(())),
                refs: 0,
            });
            entry.refs += 1;
            entry.lock.clone()
        };
        let lock_ref = ExecutableLockRef { locks, digest };
        let guard = lock.lock_arc().await;
        Self {
            _ref: lock_ref,
            _guard: guard,
        }
    }
}

/// Deletes a digest's `.exec` variant (see
/// [`FilesystemStore::get_executable_source`]) when that digest is
/// evicted or replaced in the primary CAS `evicting_map`. Without this, the
/// `.exec` directory is invisible to `max_bytes` and is only ever cleared by
/// the startup `remove_dir_all`, so it grows without bound at runtime (#2474).
/// Tying its lifetime to the primary entry instead bounds total disk use to
/// roughly `2 * max_bytes` in the worst case (every blob also executable).
#[cfg(unix)]
#[derive(Debug)]
struct ExecutableVariantRemover<Fe: FileEntry> {
    exec_root: String,
    exec_shard_depth: u8,
    evicting_map: Weak<FsEvictingMap<'static, Fe>>,
    executable_locks: Arc<ExecutableLockMap>,
}

#[cfg(unix)]
impl<Fe: FileEntry> RemoveItemCallback for ExecutableVariantRemover<Fe> {
    fn callback<'a>(
        &'a self,
        store_key: StoreKey<'a>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let StoreKey::Digest(digest) = store_key else {
                return;
            };
            let _lock = ExecutableLockGuard::acquire(self.executable_locks.clone(), digest).await;
            // Eviction callbacks run outside the `EvictingMap` lock, so by the
            // time this callback executes, another task may have re-inserted or
            // leased `digest`. Never unlink a variant whose digest is live!
            if let Some(map) = self.evicting_map.upgrade()
                && map.is_present_or_leased(&StoreKey::Digest(digest))
            {
                debug!(
                    %digest,
                    "Skipping executable variant deletion because digest is resident or leased"
                );
                return;
            }
            // A digest's variant is in one folder at most. macOS also keeps
            // main executables in their own folder.
            let folders: &[&str] = if fs::SEPARATES_MAIN_EXECUTABLES {
                &[DIGEST_FOLDER_V2, MAIN_EXECUTABLE_FOLDER]
            } else {
                &[DIGEST_FOLDER_V2]
            };
            for folder in folders {
                let variant_path = executable_variant_path(
                    &self.exec_root,
                    folder,
                    &digest,
                    self.exec_shard_depth,
                );
                match fs::remove_file(&variant_path).await {
                    Ok(()) => {
                        debug!(
                            ?variant_path,
                            "Deleted executable variant for evicted digest"
                        );
                        return;
                    }
                    // Common case: no variant was ever materialized for this digest.
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => {
                        warn!(
                            ?variant_path,
                            ?err,
                            "Failed to delete executable variant for evicted digest"
                        );
                        return;
                    }
                }
            }
        })
    }
}

#[derive(Debug, MetricsComponent)]
pub struct FilesystemStore<Fe: FileEntry = FileEntryImpl> {
    #[metric]
    shared_context: Arc<SharedContext>,
    #[metric(group = "evicting_map")]
    evicting_map: Arc<FsEvictingMap<'static, Fe>>,
    #[metric(help = "Block size of the configured filesystem")]
    block_size: u64,
    #[metric(help = "Size of the configured read buffer size")]
    read_buffer_size: usize,
    #[metric(help = "Active filesystem profile")]
    filesystem_type: String,
    #[metric(help = "OS-detected backing filesystem")]
    detected_filesystem: String,
    #[metric(help = "Active durability sync mode")]
    sync_mode: String,
    #[metric(help = "Hash-prefix directory sharding depth")]
    directory_sharding_depth: u64,
    #[metric(help = "Whether multi-node shared storage mode is enabled")]
    shared_storage: bool,
    /// Resolved filesystem profile (Copy snapshot for fast runtime checks).
    profile: ResolvedFilesystemProfile,
    /// See [`FilesystemSpec::evict_page_cache`]. When false (the default) the
    /// per-blob `posix_fadvise(DONTNEED)` calls are skipped.
    evict_page_cache: bool,
    weak_self: Weak<Self>,
    rename_fn: fn(&OsStr, &OsStr) -> Result<(), std::io::Error>,
    /// Limits concurrent write operations to prevent disk I/O saturation.
    write_semaphore: Option<Semaphore>,
    /// A monotonic counter by which we stamp newly added files.
    next_generation: AtomicU64,
    /// See [`DurabilityBarrier`]: amortizes device-wide durability barriers on
    /// platforms that require it (macOS) and compiles to a zero-sized `sync_all`
    /// wrapper elsewhere.
    durability: DurabilityBarrier,
    /// Root directory for this instance's `.exec` variants (`{content_path}.exec`
    /// in single-node mode, `{content_path}.exec/{instance_id}` in shared mode).
    #[cfg(unix)]
    exec_root: String,
    /// Per-digest single-flight locks guarding creation and eviction removal of
    /// the executable variant in `{exec_root}`, so each variant's writable fd
    /// is opened at most once and deferred eviction callbacks never unlink a
    /// freshly re-indexed or leased variant. The outer lock is sync and only
    /// ever held to get/insert/remove the per-digest async lock — never across I/O.
    #[cfg(unix)]
    executable_locks: Arc<ExecutableLockMap>,
    /// False when the startup wipe could not safely remove old executable
    /// variants from a read-only filesystem. Ordinary CAS reads remain
    /// available, but executable hardlink sources must not reuse stale files.
    #[cfg(unix)]
    executable_variants_enabled: bool,
}

impl<Fe: FileEntry> FilesystemStore<Fe> {
    pub async fn new(spec: &FilesystemSpec) -> Result<Arc<Self>, Error> {
        Self::new_with_timeout_and_rename_fn(spec, |from, to| std::fs::rename(from, to)).await
    }

    pub async fn new_with_timeout_and_rename_fn(
        spec: &FilesystemSpec,
        rename_fn: fn(&OsStr, &OsStr) -> Result<(), std::io::Error>,
    ) -> Result<Arc<Self>, Error> {
        fn is_non_writable_io_err(err: &std::io::Error) -> bool {
            matches!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            )
        }

        async fn ensure_dir_writable(dir: String) -> Result<bool, Error> {
            fs::call_with_permit(move |_| match std::fs::create_dir_all(&dir) {
                Ok(()) => Ok(true),
                Err(err) if is_non_writable_io_err(&err) => {
                    warn!(
                        %dir,
                        ?err,
                        "Cannot create directory on read-only volume; retaining legacy files"
                    );
                    Ok(false)
                }
                Err(err) => {
                    Err(Error::from(err).append(format!("Failed to create directory {dir}")))
                }
            })
            .await
        }

        async fn create_subdirs(path: &str, folders: &[&str]) -> Result<bool, Error> {
            let mut writable = true;
            for folder in folders {
                writable &= ensure_dir_writable(format!("{path}/{folder}")).await?;
            }
            Ok(writable)
        }

        async fn precreate_level1_shard_dirs(
            base_dir: &str,
            concurrency: usize,
        ) -> Result<(), Error> {
            const CHUNK_SIZE: usize = 64;
            let chunks: Vec<Vec<PathBuf>> = (0u8..=u8::MAX)
                .map(|bucket| PathBuf::from(format!("{base_dir}/{bucket:02x}")))
                .collect::<Vec<_>>()
                .chunks(CHUNK_SIZE)
                .map(<[PathBuf]>::to_vec)
                .collect();

            let max_parallel = concurrency.clamp(1, 8);
            let results: Vec<Result<(), Error>> = futures::stream::iter(chunks)
                .map(|dirs| {
                    fs::call_with_permit(move |_| {
                        for dir in dirs {
                            // `base_dir` was already created above; `create_dir`
                            // avoids walking and re-statting every ancestor
                            // component across all 256 buckets on network/parallel
                            // filesystems.
                            let res = match std::fs::create_dir(&dir) {
                                Ok(()) => Ok(()),
                                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                                    Ok(())
                                }
                                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                    std::fs::create_dir_all(&dir)
                                }
                                Err(err) => Err(err),
                            };
                            match res {
                                Ok(()) => {}
                                Err(err) if is_non_writable_io_err(&err) => {
                                    warn!(
                                        dir = %dir.display(),
                                        ?err,
                                        "Cannot create shard directory on read-only volume"
                                    );
                                    return Ok(());
                                }
                                Err(err) => {
                                    return Err(Error::from(err).append(format!(
                                        "Failed to create shard directory {}",
                                        dir.display()
                                    )));
                                }
                            }
                        }
                        Ok(())
                    })
                })
                .buffer_unordered(max_parallel)
                .collect()
                .await;

            for result in results {
                result?;
            }
            Ok(())
        }

        // Validate static config bounds (e.g. directory_sharding_depth <= 2)
        // before creating any directories on disk.
        validate_filesystem_spec(spec)?;

        let now = SystemTime::now();

        // Ensure root directories exist before probing their underlying mounts.
        let content_root_writable = ensure_dir_writable(spec.content_path.clone()).await?;
        let temp_root_writable = ensure_dir_writable(spec.temp_path.clone()).await?;

        let content_probe = match fs::probe_filesystem(&spec.content_path).await {
            Ok(info) => Some(info),
            Err(err) => {
                debug!(
                    content_path = %spec.content_path,
                    ?err,
                    "Could not probe content_path filesystem; falling back to defaults"
                );
                None
            }
        };
        let temp_probe = fs::probe_filesystem(&spec.temp_path).await.ok();
        if let (
            Some(fs::FilesystemInfo {
                device_id: Some(content_dev),
                ..
            }),
            Some(fs::FilesystemInfo {
                device_id: Some(temp_dev),
                ..
            }),
        ) = (content_probe, temp_probe)
            && content_dev != temp_dev
        {
            warn!(
                content_path = %spec.content_path,
                temp_path = %spec.temp_path,
                content_device_id = content_dev,
                temp_device_id = temp_dev,
                "content_path and temp_path reside on different devices/mounts; atomic rename(2) between them will fail with EXDEV"
            );
        }

        let profile = resolve_filesystem_profile(spec, content_probe)?;

        let block_size = if spec.block_size == 0 {
            if let Some(probed_block_size) = content_probe.and_then(|info| info.block_size)
                && probed_block_size > DEFAULT_BLOCK_SIZE * 4
            {
                info!(
                    content_path = %spec.content_path,
                    default_block_size = DEFAULT_BLOCK_SIZE,
                    probed_block_size,
                    "Backing filesystem reports a large block size; using 4 KiB for eviction accounting (set block_size explicitly to match mount stripe/block size)"
                );
            }
            DEFAULT_BLOCK_SIZE
        } else {
            spec.block_size
        };

        let empty_policy = nativelink_config::stores::EvictionPolicy::default();
        let eviction_policy = spec.eviction_policy.as_ref().unwrap_or(&empty_policy);
        let evicting_map = Arc::new(EvictingMap::new(eviction_policy, now));

        let instance_id = profile.shared_storage.then(|| Uuid::new_v4().to_string());
        let effective_temp_path = instance_id.as_deref().map_or_else(
            || spec.temp_path.clone(),
            |id| format!("{}/{id}", spec.temp_path),
        );

        let content_folders: [&str; 2] = if profile.shared_storage {
            [STR_FOLDER_SHARED_V2, DIGEST_FOLDER_SHARED_V2]
        } else {
            [STR_FOLDER_V2, DIGEST_FOLDER_V2]
        };
        let digest_content_folder = content_folders[1];

        let temp_dirs_writable = temp_root_writable
            && create_subdirs(&effective_temp_path, &[STR_FOLDER_V2, DIGEST_FOLDER_V2]).await?;
        let content_dirs_writable =
            content_root_writable && create_subdirs(&spec.content_path, &content_folders).await?;

        if profile.directory_sharding_depth >= 1 && content_dirs_writable {
            precreate_level1_shard_dirs(
                &format!("{}/{digest_content_folder}", spec.content_path),
                profile.metadata_scan_concurrency,
            )
            .await?;
        }
        if profile.temp_sharding_depth >= 1 && temp_dirs_writable {
            precreate_level1_shard_dirs(
                &format!("{effective_temp_path}/{DIGEST_FOLDER_V2}"),
                profile.metadata_scan_concurrency,
            )
            .await?;
        }

        // Nothing to migrate into; skip the scan rather than warn per file.
        let migrate = !profile.shared_storage && temp_dirs_writable && content_dirs_writable;

        // Executable-variant directory: a sibling of `content_path` holding
        // per-digest 0o555 copies used as link sources for executable
        // inputs (see `get_executable_source`). Cleared on writable single-node
        // startup, or isolated under `{content_path}.exec/{instance_id}` in
        // shared-storage mode so restarting one node never removes variants
        // another live node is hardlinking from.
        #[cfg(unix)]
        let exec_root = instance_id.as_deref().map_or_else(
            || format!("{}{EXECUTABLE_DIR_SUFFIX}", spec.content_path),
            |id| format!("{}{EXECUTABLE_DIR_SUFFIX}/{id}", spec.content_path),
        );
        #[cfg(unix)]
        let executable_locks = Arc::new(std::sync::Mutex::new(HashMap::new()));
        #[cfg(unix)]
        let executable_variants_enabled = {
            let enabled = prepare_executable_dir(&exec_root, !profile.shared_storage).await?;
            if !enabled {
                warn!(
                    executable_dir = %exec_root,
                    "Executable directory is not writable; serving CAS reads with executable variants disabled"
                );
            }
            if enabled {
                // Only register cleanup when executable variants are enabled.
                // Otherwise surviving variants are deliberately quarantined,
                // and repeated deletion warnings would obscure the fallback.
                evicting_map.add_remove_callback(RemoveCallbackHolder::new(Arc::new(
                    ExecutableVariantRemover {
                        exec_root: exec_root.clone(),
                        exec_shard_depth: profile.exec_sharding_depth,
                        evicting_map: Arc::downgrade(&evicting_map),
                        executable_locks: executable_locks.clone(),
                    },
                )));
            }
            enabled
        };

        let shared_context = Arc::new(SharedContext {
            active_drop_spawns: AtomicU64::new(0),
            temp_path: effective_temp_path,
            content_path: spec.content_path.clone(),
            temp_sharding_depth: profile.temp_sharding_depth,
            tolerant_chmod: profile.tolerant_chmod,
            chmod_supported: AtomicBool::new(true),
        });

        let next_generation = if profile.shared_storage {
            Generation::new(1)
        } else {
            let next_generation = add_files_to_cache(
                evicting_map.as_ref(),
                &now,
                &shared_context,
                block_size,
                rename_fn,
                migrate,
                &profile,
            )
            .await?;
            prune_temp_path(&shared_context.temp_path, profile.ignore_nfs_silly_renames).await?;
            next_generation
        };

        let read_buffer_size = profile.read_buffer_size;
        let write_semaphore = if spec.max_concurrent_writes > 0 {
            Some(Semaphore::new(spec.max_concurrent_writes))
        } else {
            None
        };
        let durability = DurabilityBarrier::for_content_path_with_mode(
            &shared_context.content_path,
            profile.sync_mode,
        )
        .await;

        info!(
            content_path = %shared_context.content_path,
            temp_path = %shared_context.temp_path,
            filesystem_type = profile.effective_type.as_str(),
            detected_filesystem = profile.detected.as_str(),
            sync_mode = profile.sync_mode.as_str(),
            read_buffer_size,
            directory_sharding_depth = profile.directory_sharding_depth,
            shared_storage = profile.shared_storage,
            "Initialized FilesystemStore"
        );

        Ok(Arc::new_cyclic(|weak_self| Self {
            shared_context,
            evicting_map,
            block_size,
            read_buffer_size,
            filesystem_type: profile.effective_type.as_str().to_owned(),
            detected_filesystem: profile.detected.as_str().to_owned(),
            sync_mode: profile.sync_mode.as_str().to_owned(),
            directory_sharding_depth: u64::from(profile.directory_sharding_depth),
            shared_storage: profile.shared_storage,
            profile,
            evict_page_cache: spec.evict_page_cache,
            weak_self: weak_self.clone(),
            rename_fn,
            next_generation: AtomicU64::new(next_generation.inner()),
            write_semaphore,
            durability,
            #[cfg(unix)]
            exec_root,
            #[cfg(unix)]
            executable_locks,
            #[cfg(unix)]
            executable_variants_enabled,
        }))
    }

    /// Returns the resolved filesystem profile active for this store.
    #[must_use]
    pub const fn profile(&self) -> ResolvedFilesystemProfile {
        self.profile
    }

    const fn content_version(&self) -> Version {
        if self.profile.shared_storage {
            Version::SharedV2 {
                shard_depth: self.profile.directory_sharding_depth,
            }
        } else {
            Version::V2 {
                shard_depth: self.profile.directory_sharding_depth,
            }
        }
    }

    const fn content_path_type(&self) -> PathType {
        if self.profile.shared_storage {
            PathType::SharedContent
        } else {
            PathType::Content
        }
    }

    /// Discovers a blob written by a peer node (or prior process) on a shared
    /// mount (`shared_storage: true`) and caches it in this node's local
    /// eviction map.
    async fn discover_shared_entry(
        &self,
        key: &StoreKey<'static>,
    ) -> Result<Option<Arc<Fe>>, Error> {
        let version = self.content_version();
        let full_path = to_full_path_from_key(
            &self.shared_context.content_path,
            key,
            Generation::new(0),
            version,
        );
        let metadata = match fs::metadata(&full_path).await {
            Ok(meta) => meta,
            Err(err) if err.code == Code::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).err_tip(|| {
                    format!(
                        "Failed to stat shared file {} in filesystem store",
                        full_path.display()
                    )
                });
            }
        };
        if !metadata.is_file() {
            return Ok(None);
        }
        let data_size = metadata.len();
        let generation = self.get_and_update_generation()?;
        let entry = Arc::new(Fe::create(
            data_size,
            self.block_size,
            generation,
            RwLock::new(EncodedFilePath {
                shared_context: self.shared_context.clone(),
                path_type: PathType::SharedContent,
                key: key.clone(),
                generation,
                version,
            }),
        ));
        // Keep an existing shared entry with the same size so concurrent
        // discovery/uploads never replace a live entry and spuriously trigger
        // `ExecutableVariantRemover` on a leased executable digest.
        drop(
            self.evicting_map
                .insert_if(key.clone().into(), entry.clone(), |present, new| {
                    present.data_size() != new.data_size()
                        && present.generation() < new.generation()
                })
                .await,
        );
        Ok(Some(entry))
    }

    pub fn get_arc(&self) -> Option<Arc<Self>> {
        self.weak_self.upgrade()
    }

    /// Reserve a digest before it is populated so active action inputs cannot
    /// be evicted while they are being materialized.
    pub fn lease_digest(&self, digest: &DigestInfo) {
        let key: StoreKey<'static> = (*digest).into();
        self.evicting_map.lease_key(StoreKeyBorrow::from(key));
    }

    /// Release a batch of action-input leases and trim retained entries once.
    pub async fn release_digests(&self, digests: &[DigestInfo]) {
        self.evicting_map
            .release_keys(digests.iter().map(|digest| StoreKey::Digest(*digest)))
            .await;
    }

    fn get_and_update_generation(&self) -> Result<Generation, Error> {
        self.next_generation
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |generation| {
                generation.checked_add(1)
            })
            .map(Generation::new)
            .map_err(|_| {
                make_err!(
                    Code::ResourceExhausted,
                    "Filesystem generation counter exhausted"
                )
            })
    }

    /// Path of the read-only executable (0o555) variant for `digest` in
    /// `folder`.
    #[cfg(unix)]
    fn variant_path(&self, folder: &str, digest: &DigestInfo) -> OsString {
        executable_variant_path(
            &self.exec_root,
            folder,
            digest,
            self.profile.exec_sharding_depth,
        )
    }

    /// Resolves the executable variant for many digests at once, batching the
    /// warm path's existence checks into a single dispatch.
    ///
    /// Every input file carrying the executable bit resolves through here, and
    /// in a toolchain-heavy input tree that is nearly all of them. The `stat(2)`
    /// this needs costs single-digit microseconds on tmpfs, while the permit
    /// acquisition and thread hop to dispatch one cost tens: asking per path
    /// spent ~4.6s per action on a 15k-file tree, and asking once for the tree
    /// spends ~37ms.
    ///
    /// A hit also counts as a use of the blob. The variant lives outside the
    /// eviction index, so a toolchain binary that every action hardlinks from
    /// its variant would otherwise never move in the LRU and be evicted as the
    /// coldest entry of a full store, taking its variant with it under the
    /// next action's batch. One batched lookup refreshes every hit's position.
    /// A variant whose blob is no longer indexed is reported `NotFound`, not
    /// handed out: the caller then fills the fast store again, which puts the
    /// blob back in the index so its next eviction deletes the variant too.
    pub async fn get_executable_sources(
        &self,
        digests: &[DigestInfo],
    ) -> Vec<Result<ExecutableSource, Error>> {
        let hits = self.materialized_variants(digests).await;
        let hit_keys: Vec<StoreKey<'static>> = digests
            .iter()
            .zip(&hits)
            .filter(|(_, hit)| hit.is_some())
            .map(|(digest, _)| StoreKey::Digest(*digest))
            .collect();
        let mut indexed = vec![None; hit_keys.len()];
        if !hit_keys.is_empty() {
            self.evicting_map
                .sizes_for_keys(hit_keys.iter(), &mut indexed, false /* peek */)
                .await;
        }
        let mut indexed = indexed.into_iter();

        let in_flight = self.active_executable_locks(digests);
        let mut tasks = Vec::with_capacity(digests.len());
        for ((digest, hit), has_lock) in digests.iter().copied().zip(hits).zip(in_flight) {
            let orphaned = hit.is_some() && indexed.next().flatten().is_none();
            tasks.push(async move {
                match hit {
                    Some(source) if orphaned => {
                        if self.profile.shared_storage {
                            if self
                                .discover_shared_entry(&digest.into())
                                .await?
                                .is_some_and(|entry| entry.data_size() == digest.size_bytes())
                            {
                                return self.get_executable_source(&digest).await;
                            }
                            #[cfg(unix)]
                            let _lock = ExecutableLockGuard::acquire(
                                self.executable_locks.clone(),
                                digest,
                            )
                            .await;
                            if !self.evicting_map.is_present_or_leased(&digest.into()) {
                                drop(fs::remove_file(source.path()).await);
                            }
                        }
                        Err(make_err!(
                            Code::NotFound,
                            "{digest} has an executable variant on disk but no indexed blob; fill the fast store again"
                        ))
                    }
                    Some(source) if !has_lock => Ok(source),
                    Some(_) | None => self.get_executable_source(&digest).await,
                }
            });
        }
        futures::stream::iter(tasks)
            .buffered(MAX_CONCURRENT_VARIANT_LOOKUPS)
            .collect()
            .await
    }

    /// Reports which digests already have an executable variant on disk, and
    /// where, in one batched existence check per folder: the shared folder for
    /// every digest, then, on macOS, the main-executable folder for the few
    /// that missed.
    #[cfg(unix)]
    async fn materialized_variants(&self, digests: &[DigestInfo]) -> Vec<Option<ExecutableSource>> {
        let mut found = vec![None; digests.len()];
        // Variants disabled and a failed batch are the same situation: nothing
        // is known to exist, so every digest takes the per-digest path, which
        // reports real errors per file.
        if !self.executable_variants_enabled {
            return found;
        }
        self.find_variants(
            digests,
            &mut found,
            DIGEST_FOLDER_V2,
            ExecutableSource::Shared,
        )
        .await;
        if fs::SEPARATES_MAIN_EXECUTABLES {
            self.find_variants(
                digests,
                &mut found,
                MAIN_EXECUTABLE_FOLDER,
                ExecutableSource::Private,
            )
            .await;
        }
        found
    }

    /// Fills in each digest `found` has no variant for whose variant is in
    /// `folder`. A failed batch finds nothing.
    #[cfg(unix)]
    async fn find_variants(
        &self,
        digests: &[DigestInfo],
        found: &mut [Option<ExecutableSource>],
        folder: &str,
        source: fn(OsString) -> ExecutableSource,
    ) {
        let candidates: Vec<(usize, OsString)> = found
            .iter()
            .zip(digests)
            .enumerate()
            .filter(|(_, (hit, _))| hit.is_none())
            .map(|(index, (_, digest))| (index, self.variant_path(folder, digest)))
            .collect();
        if candidates.is_empty() {
            return;
        }
        let exists = fs::exists_many(candidates.iter().map(|(_, path)| path.into()).collect())
            .await
            .unwrap_or_default();
        for ((index, path), hit) in candidates.into_iter().zip(exists) {
            if hit {
                found[index] = Some(source(path));
            }
        }
    }

    /// Non-unix never builds executable variants, so there is never one on disk
    /// to find and nothing to batch.
    #[cfg(not(unix))]
    async fn materialized_variants(&self, digests: &[DigestInfo]) -> Vec<Option<ExecutableSource>> {
        vec![None; digests.len()]
    }

    /// The executable variant for `digest` already on disk, if there is one.
    #[cfg(unix)]
    async fn materialized_variant(&self, digest: &DigestInfo) -> Option<ExecutableSource> {
        self.materialized_variants(core::slice::from_ref(digest))
            .await
            .pop()
            .flatten()
    }

    /// Returns the path to a private, read-only **executable** (0o555) copy of
    /// the blob for `digest`, creating it at most once. Callers **hardlink**
    /// the returned path into action input trees instead of copying the
    /// executable per action, or, for a Mach-O main executable on macOS, clone
    /// it (see [`ExecutableSource::Private`]).
    ///
    /// Why this exists: a CAS blob is stored read-only **0o444** and shared
    /// across actions by hardlink, so it cannot carry the executable bit and
    /// must never be `chmod`'d (that mutates the shared inode — the #2347
    /// corruption class). Materializing an executable input therefore needs a
    /// separate 0o555 inode. Doing that copy *per action* opens a writable fd
    /// in the worker's hot path; under fork-heavy concurrency a child can
    /// inherit that fd and a concurrent `execve` of the executable then fails
    /// with `ETXTBSY` ("Text file busy", os error 26). Creating the 0o555 inode
    /// **once** — writer fd fsync'd and closed, then atomically renamed into
    /// place before the inode is ever hardlinked or executed — and hardlinking
    /// it thereafter keeps the per-action path hardlink-only. A clone opens no
    /// file descriptor either.
    #[cfg(unix)]
    pub async fn get_executable_source(
        &self,
        digest: &DigestInfo,
    ) -> Result<ExecutableSource, Error> {
        if !self.executable_variants_enabled {
            return Err(make_err!(
                Code::FailedPrecondition,
                "Executable hardlink sources are disabled because the startup wipe could not safely clear the read-only executable directory"
            ));
        }

        // Fast path: the variant already exists and no creator or eviction
        // remover is currently in-flight for this digest, so the caller can
        // link it with no writable fd anywhere in sight.
        if let Some(source) = self.materialized_variant(digest).await
            && !self.has_active_executable_lock(digest)
        {
            return Ok(source);
        }

        // Resolve the backing CAS blob *before* taking the per-digest
        // executable lock. In `shared_storage` mode `get_file_entry_for_digest`
        // may insert into `evicting_map` and trigger `ExecutableVariantRemover`
        // for a different evicted digest; keeping `ExecutableLockGuard` strictly
        // below `evicting_map` mutations in lock order prevents ABBA deadlocks.
        let file_entry = self
            .get_file_entry_for_digest(digest)
            .await
            .err_tip(|| "Resolving CAS blob for executable variant")?;
        let src_path = file_entry
            .get_file_path_locked(|p| async move { Ok(p) })
            .await?;

        // Single-flight: serialize creation and deferred eviction removal for
        // this digest so each variant's writable fd is opened at most once and
        // an in-flight removal cannot unlink a freshly published variant.
        let guard = ExecutableLockGuard::acquire(self.executable_locks.clone(), *digest).await;

        // Re-check: another task may have constructed it while we waited.
        if let Some(source) = self.materialized_variant(digest).await {
            return Ok(source);
        }

        let result = self.create_executable_variant(digest, src_path).await;
        let still_present = self.evicting_map.is_present_or_leased(&digest.into());

        // Release the per-digest executable lock before any `evicting_map`
        // mutation that could fire remove callbacks.
        drop(guard);

        if let Err(err) = &result
            && err.code == Code::NotFound
        {
            // Backing CAS blob disappeared (evicted or externally GC'd) before
            // copy started; drop the stale index entry so callers fall back
            // cleanly to repopulate from the slow store.
            self.evicting_map
                .remove_if(&digest.into(), |map_entry| {
                    Arc::ptr_eq(map_entry, &file_entry)
                })
                .await;
        }

        // The digest may have been evicted mid-copy: its eviction callback ran
        // before the rename published the variant, so nothing owns the file
        // anymore. This orphans the variant from eviction accounting, but the
        // race is rare enough (needs an eviction to land in the narrow window
        // between rename and this check, on a digest's first-ever variant
        // materialization) that it's a self-limiting leak, not a systemic one
        // — cheaper to log and let this action succeed with the still-valid
        // file than to fail an otherwise-successful action over it.
        if let Ok(source) = &result
            && !still_present
        {
            warn!(
                %digest,
                variant_path = ?source.path(),
                "Digest evicted while materializing its executable variant; \
                 variant is now untracked by eviction accounting"
            );
        }

        result
    }

    /// Non-unix has no executable bit and no `ETXTBSY`, so just hardlink the
    /// CAS blob directly.
    #[cfg(not(unix))]
    pub async fn get_executable_source(
        &self,
        digest: &DigestInfo,
    ) -> Result<ExecutableSource, Error> {
        let file_entry = self.get_file_entry_for_digest(digest).await?;
        file_entry
            .get_file_path_locked(|p| async move { Ok(ExecutableSource::Shared(p)) })
            .await
    }

    #[cfg(unix)]
    fn active_executable_locks(&self, digests: &[DigestInfo]) -> Vec<bool> {
        let locks = self
            .executable_locks
            .lock()
            .expect("executable_locks poisoned");
        digests.iter().map(|d| locks.contains_key(d)).collect()
    }

    #[cfg(not(unix))]
    fn active_executable_locks(&self, digests: &[DigestInfo]) -> Vec<bool> {
        vec![false; digests.len()]
    }

    #[cfg(unix)]
    fn has_active_executable_lock(&self, digest: &DigestInfo) -> bool {
        self.executable_locks
            .lock()
            .expect("executable_locks poisoned")
            .contains_key(digest)
    }

    /// Materializes the 0o555 executable variant for `digest`, in the folder
    /// that says how callers materialize it. Must be called under the
    /// per-digest single-flight guard; performs only filesystem I/O (never
    /// mutates `evicting_map`).
    #[cfg(unix)]
    async fn create_executable_variant(
        &self,
        digest: &DigestInfo,
        src_path: OsString,
    ) -> Result<ExecutableSource, Error> {
        let shared_path = self.variant_path(DIGEST_FOLDER_V2, digest);
        let private_path = self.variant_path(MAIN_EXECUTABLE_FOLDER, digest);
        let mut temp_owned = shared_path.clone();
        temp_owned.push(".tmp");
        let rename_fn = self.rename_fn;
        let exec_shard_depth = self.profile.exec_sharding_depth;
        let sync_mode = self.profile.sync_mode;
        let tolerant_chmod = self.profile.tolerant_chmod;

        // All of this is blocking std::fs; run it off the async runtime. The
        // writable fd opened by `copy` is fully closed before the `rename`
        // publishes the inode, so no reachable hardlink of the variant ever has
        // an open writer.
        spawn_blocking!(
            "filesystem_store_executable_variant",
            move || -> Result<ExecutableSource, Error> {
                if exec_shard_depth > 0
                    && let Some(parent) = Path::new(&temp_owned).parent()
                {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        make_err!(
                            Code::Internal,
                            "executable-variant shard dir creation failed: {e:?}"
                        )
                    })?;
                }
                let publish = || -> Result<ExecutableSource, Error> {
                    std::fs::copy(&src_path, &temp_owned).map_err(|e| {
                        let code = if e.kind() == std::io::ErrorKind::NotFound {
                            Code::NotFound
                        } else {
                            Code::Internal
                        };
                        make_err!(code, "executable-variant copy failed: {e:?}")
                    })?;
                    match fs::set_file_mode_readonly_sync(&temp_owned, true) {
                        Ok(()) => {}
                        Err(e)
                            if tolerant_chmod && e.kind() == std::io::ErrorKind::Unsupported =>
                        {
                            warn!(
                                ?e,
                                ?temp_owned,
                                "Filesystem does not support chmod on executable variant; continuing"
                            );
                        }
                        Err(e) => {
                            return Err(make_err!(
                                Code::Internal,
                                "executable-variant chmod 0o555 failed: {e:?}"
                            ));
                        }
                    }
                    // Belt-and-suspenders flush before publish. The `.exec`
                    // directory is cleared before executable variants are enabled,
                    // so durability is not needed across process restarts. The
                    // flush still ensures a published variant is complete for the
                    // current process.
                    let f = std::fs::File::open(&temp_owned).map_err(|e| {
                        make_err!(Code::Internal, "executable-variant reopen: {e:?}")
                    })?;
                    // Decided before the variant is published, so it is only ever
                    // found in the folder that says how to materialize it.
                    let main_executable = fs::requires_private_executable_inode(&mut &f).map_err(
                        |e| make_err!(Code::Internal, "executable-variant header read: {e:?}"),
                    )?;
                    DurabilityBarrier::sync_for_publish_with_mode(&f, sync_mode).map_err(|e| {
                        make_err!(Code::Internal, "executable-variant fsync: {e:?}")
                    })?;
                    drop(f);
                    let source = if main_executable {
                        if exec_shard_depth > 0
                            && let Some(parent) = Path::new(&private_path).parent()
                        {
                            std::fs::create_dir_all(parent).map_err(|e| {
                                make_err!(
                                    Code::Internal,
                                    "executable-variant main shard dir creation failed: {e:?}"
                                )
                            })?;
                        }
                        ExecutableSource::Private(private_path)
                    } else {
                        ExecutableSource::Shared(shared_path)
                    };
                    rename_fn(temp_owned.as_os_str(), source.path()).map_err(|e| {
                        make_err!(Code::Internal, "executable-variant rename failed: {e:?}")
                    })?;
                    Ok(source)
                };
                let res = publish();
                if res.is_err() {
                    drop(std::fs::remove_file(&temp_owned));
                }
                res
            }
        )
        .await
        .err_tip(|| "executable-variant spawn_blocking join failed")?
    }

    pub async fn get_file_entry_for_digest(&self, digest: &DigestInfo) -> Result<Arc<Fe>, Error> {
        // Zero-digest blobs have no backing file on disk (FilesystemStore
        // never persists zero-byte content). The previous implementation
        // returned a synthetic FileEntry whose content_path did not exist,
        // which downstream callers would then try to hard_link from,
        // silently producing missing or empty output files in worker
        // execution directories. Return NotFound so callers are forced to
        // take the explicit zero-digest path (e.g. fs::create_file).
        if is_zero_digest(digest) {
            return Err(make_err!(
                Code::NotFound,
                "{digest} is a zero-digest; FilesystemStore does not persist zero-byte files. \
                 Callers must materialise empty files directly rather than going through get_file_entry_for_digest."
            ));
        }
        let key = digest.into();
        let entry = match self.evicting_map.get(&key).await {
            Some(entry) => entry,
            None if self.profile.shared_storage => self
                .discover_shared_entry(&key)
                .await?
                .ok_or_else(|| make_err!(Code::NotFound, "{digest} not found in filesystem store. This may indicate the file was evicted due to cache pressure. Consider increasing 'max_bytes' in your filesystem store's eviction_policy configuration."))?,
            None => {
                return Err(make_err!(Code::NotFound, "{digest} not found in filesystem store. This may indicate the file was evicted due to cache pressure. Consider increasing 'max_bytes' in your filesystem store's eviction_policy configuration."));
            }
        };
        // Writes check their length, so an entry indexed short came from the
        // startup scan or an external shared-mount file. Dropped here, not by
        // the scan: an action cache keys values of any length by digest.
        if entry.data_size() != digest.size_bytes() {
            warn!(%digest, data_size = entry.data_size(), "Dropping a file that is not its digest's length");
            self.evicting_map
                .remove_if(&key, |map_entry| Arc::ptr_eq(map_entry, &entry))
                .await;
            return Err(make_err!(
                Code::NotFound,
                "{digest} was {} bytes in filesystem store and was dropped",
                entry.data_size()
            ));
        }
        Ok(entry)
    }

    async fn update_file(
        self: Pin<&Self>,
        mut entry: Fe,
        mut temp_file: FileSlot,
        final_key: StoreKey<'static>,
        mut reader: DropCloserReadHalf,
        upload_size: UploadSizeInfo,
    ) -> Result<u64, Error> {
        let mut data_size = 0;
        loop {
            let mut data = reader
                .recv()
                .await
                .err_tip(|| "Failed to receive data in filesystem store")?;
            let data_len = data.len();
            if data_len == 0 {
                break; // EOF.
            }
            temp_file
                .write_all_buf(&mut data)
                .await
                .err_tip(|| "Failed to write data into filesystem store")?;
            data_size += data_len as u64;
        }

        upload_size.validate_size(data_size)?;
        let permit = if let Some(sem) = &self.write_semaphore {
            Some(sem.acquire().await.map_err(|err| {
                Error::from_std_err(Code::Internal, &err).append("Write semaphore closed")
            })?)
        } else {
            None
        };

        // tokio defers write errors to the next write or flush call, so without an explicit flush
        // the final write's failure is silently swallowed by `sync_all`, and a truncated file would
        // be renamed into the content path.
        temp_file
            .flush()
            .await
            .err_tip(|| "Failed to flush in filesystem store")?;
        self.flush_durably(&temp_file)
            .await
            .err_tip(|| "Failed to sync in filesystem store")?;

        drop(permit);

        if self.evict_page_cache {
            temp_file.advise_dontneed();
        }
        trace!(?temp_file, "Dropping file to update_file");
        drop(temp_file);

        *entry.data_size_mut() = data_size;
        self.emplace_file(final_key, Arc::new(entry)).await?;
        Ok(data_size)
    }

    async fn emplace_file(&self, key: StoreKey<'static>, entry: Arc<Fe>) -> Result<(), Error> {
        // Each generation owns a distinct content path in single-node mode, or
        // a deterministic shared path in `shared_storage` mode. Publish the
        // file before inserting it into the map, so readers only observe
        // completed renames.
        let evicting_map = self.evicting_map.clone();
        let rename_fn = self.rename_fn;
        let target_version = self.content_version();
        let target_path_type = self.content_path_type();
        let shared_storage = self.profile.shared_storage;

        // We need to guarantee that this will get to the end even if the parent future is dropped.
        // See: https://github.com/TraceMachina/nativelink/issues/495
        background_spawn!("filesystem_store_emplace_file", async move {
            // In single-node mode, skip emplacing identical duplicate uploads.
            // In shared-storage mode we avoid full-file byte reads over the
            // network and instead deduplicate immutable digest keys by stat.
            if !shared_storage && check_duplicate_files(&evicting_map, &key, &entry).await? {
                return Ok(());
            }

            let mut encoded_file_path = entry.get_encoded_file_path().write().await;

            let final_path = get_file_path_raw(
                &target_path_type,
                encoded_file_path.shared_context.as_ref(),
                &key,
                encoded_file_path.generation,
                target_version,
            );

            let from_path = encoded_file_path.get_file_path();

            // Always publish via atomic `rename(2)` in shared-storage mode as
            // well: it costs a single metadata RPC (cheaper than `stat` +
            // `unlink`), keeps open reader FDs on the old inode untouched on
            // POSIX, and ensures mutable Action Cache entries keyed by
            // `StoreKey::Digest` are never silently dropped when an overwrite
            // has the same byte length as the previous `ActionResult`.

            // Lock the blob down as read-only *before* it lands at its final
            // content path, so every hardlink of it (the worker directory cache
            // and `download_to_directory`) inherits an immutable, read-only
            // inode. On filesystems that reject chmod (e.g. Lustre nodemaps,
            // NFS root_squash, SMB, FUSE), `set_blob_readonly` warns once and
            // latches off further chmod syscalls.
            encoded_file_path
                .shared_context
                .set_blob_readonly(&from_path)
                .await;

            let result = match (rename_fn)(&from_path, &final_path) {
                Ok(()) => Ok(()),
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        && target_version.shard_depth() > 0 =>
                {
                    // Check that the source temp file exists rather than whether
                    // `parent` is still absent: a concurrent writer racing on
                    // the same cold shard bucket can create `parent` between our
                    // failed rename and this check, and `create_dir_all` is
                    // idempotent.
                    if let Some(parent) = Path::new(&final_path).parent()
                        && fs::metadata(&from_path).await.is_ok()
                    {
                        fs::create_dir_all(parent).await.err_tip(|| {
                            format!(
                                "Failed to create sharded content directory {}",
                                parent.display()
                            )
                        })?;
                        (rename_fn)(&from_path, &final_path).err_tip(|| {
                            format!(
                                "Failed to rename temp file to final path {}",
                                final_path.display()
                            )
                        })
                    } else {
                        Err(Error::from(err)).err_tip(|| {
                            format!(
                                "Failed to rename temp file to final path {}",
                                final_path.display()
                            )
                        })
                    }
                }
                Err(err) => Err(Error::from(err)).err_tip(|| {
                    format!(
                        "Failed to rename temp file to final path {}",
                        final_path.display()
                    )
                }),
            };

            if let Err(err) = result {
                error!(?err, ?from_path, ?final_path, "Failed to rename file",);
                // This entry was never visible in the map. Drop cleans up its
                // temporary file and the previous generation remains usable.
                return Err(err);
            }
            trace!(?key, "Finished emplace file");
            encoded_file_path.path_type = target_path_type;
            encoded_file_path.key = key.clone();
            encoded_file_path.version = target_version;
            // Insertion can unref this entry immediately under cache pressure.
            drop(encoded_file_path);
            let (inserted, _) = evicting_map
                .insert_if(key.clone().into(), entry.clone(), |present, new| {
                    if shared_storage {
                        // In shared mode every generation points to the same
                        // deterministic path; avoid replacing an equal-size
                        // entry so we never fire remove callbacks (such as
                        // `ExecutableVariantRemover`) on unchanged blobs.
                        present.data_size() != new.data_size()
                            && present.generation() < new.generation()
                    } else {
                        present.generation() < new.generation()
                    }
                })
                .await;
            if !inserted {
                // A newer upload completed first (or in shared mode an equal-size
                // entry already points at the same deterministic path). Retire our
                // unindexed content file (a no-op for `PathType::SharedContent`).
                if shared_storage {
                    debug!(%key, "Retaining existing equal-size shared map entry");
                } else {
                    info!(%key, "Newer generation already emplaced, dropping");
                }
                entry.unref().await;
            }
            Ok(())
        })
        .await
        .err_tip(|| "Failed to create spawn in filesystem store update_file")?
    }

    /// Makes `file`'s contents durable according to the active sync mode.
    async fn flush_durably(&self, file: &FileSlot) -> Result<(), Error> {
        self.durability.flush_file(file).await
    }

    pub fn get_eviction_snapshot(&self) -> EvictionSnapshot {
        self.evicting_map.get_snapshot()
    }

    // Only for tests, so we can run check_duplicate_files
    pub fn get_evicting_map(&self) -> Arc<FsEvictingMap<'static, Fe>> {
        self.evicting_map.clone()
    }

    /// Returns the number of device-wide durability barriers issued by this
    /// store's flush coalescer, or `None` on platforms without one.
    pub fn full_flush_count_for_test(&self) -> Option<u64> {
        self.durability.full_flush_count_for_test()
    }

    // Separated out so tests can use this
    pub async fn make_temp_file(
        &self,
        temp_key: StoreKey<'static>,
    ) -> Result<(Fe, FileSlot, OsString), Error> {
        let generation = self.get_and_update_generation()?;

        Fe::make_and_open_file(
            self.block_size,
            generation,
            EncodedFilePath {
                shared_context: self.shared_context.clone(),
                path_type: PathType::Temp,
                key: temp_key,
                generation,
                version: Version::V2 {
                    shard_depth: self.profile.temp_sharding_depth,
                },
            },
        )
        .await
    }
}

#[async_trait]
impl<Fe: FileEntry> StoreDriver for FilesystemStore<Fe> {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn shutdown(self: Pin<&Self>) -> Result<(), Error> {
        const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
        let deadline = tokio::time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
        while self
            .shared_context
            .active_drop_spawns
            .load(Ordering::Acquire)
            > 0
        {
            if tokio::time::Instant::now() >= deadline {
                warn!(
                    remaining = self.shared_context.active_drop_spawns.load(Ordering::Acquire),
                    content_path = %self.shared_context.content_path,
                    "Timed out waiting for background filesystem store deletions to drain on shutdown"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(())
    }

    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        let owned_key = key.into_owned();
        let removed_from_map = self.evicting_map.remove(&owned_key).await;
        if !self.profile.shared_storage {
            return Ok(removed_from_map);
        }
        let full_path = to_full_path_from_key(
            &self.shared_context.content_path,
            &owned_key,
            Generation::new(0),
            self.content_version(),
        );
        match fs::remove_file(&full_path).await {
            Ok(()) => Ok(true),
            Err(err) if err.code == Code::NotFound => Ok(removed_from_map),
            Err(err) => Err(err).err_tip(|| {
                format!(
                    "Failed to remove shared file {} in filesystem store",
                    full_path.display()
                )
            }),
        }
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        let own_keys = keys
            .iter()
            .map(|sk| sk.borrow().into_owned())
            .collect::<Vec<_>>();

        if self.profile.shared_storage {
            // In shared-storage mode, verify ground-truth existence against the
            // shared filesystem in one batched `stat` dispatch so external GC or
            // peer deletes never produce false-positive `FindMissingBlobs` hits.
            results.fill(None);
            let non_zero_indices: Vec<usize> = keys
                .iter()
                .enumerate()
                .filter(|(_, key)| !is_zero_digest(key.borrow()))
                .map(|(idx, _)| idx)
                .collect();
            if !non_zero_indices.is_empty() {
                let version = self.content_version();
                let paths: Vec<PathBuf> = non_zero_indices
                    .iter()
                    .map(|&idx| {
                        PathBuf::from(to_full_path_from_key(
                            &self.shared_context.content_path,
                            &own_keys[idx],
                            Generation::new(0),
                            version,
                        ))
                    })
                    .collect();
                let lengths = fs::metadata_len_many(paths).await?;
                // Check local index state for the entire batch under one lock
                // instead of acquiring the eviction-map mutex per key.
                let mut cached_sizes = vec![None; non_zero_indices.len()];
                self.evicting_map
                    .sizes_for_keys(
                        non_zero_indices.iter().map(|&idx| &own_keys[idx]),
                        &mut cached_sizes,
                        false, /* peek */
                    )
                    .await;
                for ((idx, maybe_len), cached_len) in
                    non_zero_indices.into_iter().zip(lengths).zip(cached_sizes)
                {
                    if let Some(data_size) = maybe_len {
                        results[idx] = Some(data_size);
                        if cached_len != Some(data_size) {
                            let generation = self.get_and_update_generation()?;
                            let entry = Arc::new(Fe::create(
                                data_size,
                                self.block_size,
                                generation,
                                RwLock::new(EncodedFilePath {
                                    shared_context: self.shared_context.clone(),
                                    path_type: PathType::SharedContent,
                                    key: own_keys[idx].clone(),
                                    generation,
                                    version,
                                }),
                            ));
                            drop(
                                self.evicting_map
                                    .insert_if(
                                        own_keys[idx].clone().into(),
                                        entry,
                                        |present, new| {
                                            present.data_size() != new.data_size()
                                                && present.generation() < new.generation()
                                        },
                                    )
                                    .await,
                            );
                        }
                    } else if cached_len.is_some() {
                        let _removed = self.evicting_map.remove(&own_keys[idx]).await;
                    }
                }
            }
        } else {
            self.evicting_map
                .sizes_for_keys(own_keys.iter(), results, false /* peek */)
                .await;
        }

        // We need to do a special pass to ensure our zero files exist.
        // If our results failed and the result was a zero file, we need to
        // create the file by spec.
        for (key, result) in keys.iter().zip(results.iter_mut()) {
            if result.is_some() || !is_zero_digest(key.borrow()) {
                continue;
            }
            let (mut tx, rx) = make_buf_channel_pair();
            let send_eof_result = tx.send_eof();
            self.update(key.borrow(), rx, UploadSizeInfo::ExactSize(0))
                .await
                .err_tip(|| format!("Failed to create zero file for key {}", key.as_str()))
                .merge(
                    send_eof_result
                        .err_tip(|| "Failed to send zero file EOF in filesystem store has"),
                )?;

            *result = Some(0);
        }
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        upload_size: UploadSizeInfo,
    ) -> Result<u64, Error> {
        if is_zero_digest(key.borrow()) {
            let size = reader.drain().await?;
            UploadSizeInfo::ExactSize(0).validate_size(size)?;
            upload_size.validate_size(size)?;
            return Ok(0);
        }

        let temp_key = make_temp_key(&key);

        // There's a possibility of deadlock here where we take all of the
        // file semaphores with make_and_open_file and the semaphores for
        // whatever is populating reader is exhasted on the threads that
        // have the FileSlots and not on those which can't.  To work around
        // this we don't take the FileSlot until there's something on the
        // reader available to know that the populator is active.
        reader.peek().await?;

        let (entry, temp_file, temp_full_path) = self.make_temp_file(temp_key).await?;

        self.update_file(entry, temp_file, key.into_owned(), reader, upload_size)
            .await
            .err_tip(|| {
                format!(
                    "While processing with temp file {}",
                    temp_full_path.display()
                )
            })
    }

    fn optimized_for(&self, optimization: StoreOptimizations) -> bool {
        matches!(
            optimization,
            StoreOptimizations::FileUpdates | StoreOptimizations::SubscribesToUpdateOneshot
        )
    }

    async fn update_oneshot(self: Pin<&Self>, key: StoreKey<'_>, data: Bytes) -> Result<(), Error> {
        if is_zero_digest(key.borrow()) {
            UploadSizeInfo::ExactSize(0).validate_size(data.len() as u64)?;
            return Ok(());
        }

        let temp_key = make_temp_key(&key);
        let (mut entry, mut temp_file, temp_full_path) = self
            .make_temp_file(temp_key)
            .await
            .err_tip(|| "Failed to create temp file in filesystem store update_oneshot")?;

        // Write directly without channel overhead
        if !data.is_empty() {
            temp_file
                .write_all(&data)
                .await
                .err_tip(|| format!("Failed to write data to {}", temp_full_path.display()))?;
        }

        let _permit = if let Some(sem) = &self.write_semaphore {
            Some(sem.acquire().await.map_err(|err| {
                Error::from_std_err(Code::Internal, &err).append("Write semaphore closed")
            })?)
        } else {
            None
        };

        // See comment in `update_file` above.
        temp_file
            .flush()
            .await
            .err_tip(|| "Failed to flush in filesystem store update_oneshot")?;
        self.flush_durably(&temp_file)
            .await
            .err_tip(|| "Failed to sync in filesystem store update_oneshot")?;

        drop(_permit);

        if self.evict_page_cache {
            temp_file.advise_dontneed();
        }
        drop(temp_file);

        *entry.data_size_mut() = data.len() as u64;
        self.emplace_file(key.into_owned(), Arc::new(entry)).await
    }

    async fn update_with_whole_file(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        path: OsString,
        mut file: FileSlot,
        upload_size: UploadSizeInfo,
    ) -> Result<(u64, Option<FileSlot>), Error> {
        file.flush()
            .await
            .err_tip(|| "Flushing whole-file upload before checking its size")?;
        let file_size = file
            .as_ref()
            .metadata()
            .await
            .err_tip(|| format!("While reading metadata for {}", path.display()))?
            .len();
        upload_size.validate_size(file_size)?;
        if is_zero_digest(key.borrow()) {
            UploadSizeInfo::ExactSize(0).validate_size(file_size)?;
            // Empty CAS blobs are implicit; ordinary empty values still need a file.
            return Ok((0, None));
        }
        self.flush_durably(&file)
            .await
            .err_tip(|| "Failed to sync in filesystem store update_with_whole_file")?;
        let generation = self.get_and_update_generation()?;
        let entry = Fe::create(
            file_size,
            self.block_size,
            generation,
            RwLock::new(EncodedFilePath {
                shared_context: self.shared_context.clone(),
                path_type: PathType::Custom(path),
                key: key.borrow().into_owned(),
                generation,
                version: self.content_version(),
            }),
        );
        // We are done with the file, if we hold a reference to the file here, it could
        // result in a deadlock if `emplace_file()` also needs file descriptors.
        trace!(?file, "Dropping file to to update_with_whole_file");
        if self.evict_page_cache {
            file.advise_dontneed();
        }
        drop(file);
        self.emplace_file(key.into_owned(), Arc::new(entry))
            .await
            .err_tip(|| "Could not move file into store in upload_file_to_store, maybe dest is on different volume?")?;
        return Ok((file_size, None));
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        if is_zero_digest(key.borrow()) {
            self.has(key.borrow())
                .await
                .err_tip(|| "Failed to check if zero digest exists in filesystem store")?;
            writer
                .send_eof()
                .err_tip(|| "Failed to send zero EOF in filesystem store get_part")?;
            return Ok(());
        }
        let owned_key = key.into_owned();
        let entry = match self.evicting_map.get(&owned_key).await {
            Some(entry) => entry,
            None if self.profile.shared_storage => self
                .discover_shared_entry(&owned_key)
                .await?
                .ok_or_else(|| {
                    make_err!(
                        Code::NotFound,
                        "{} not found in filesystem store here",
                        owned_key.as_str()
                    )
                })?,
            None => {
                return Err(make_err!(
                    Code::NotFound,
                    "{} not found in filesystem store here",
                    owned_key.as_str()
                ));
            }
        };
        let read_limit = length.unwrap_or(u64::MAX);
        let mut temp_file = match entry.read_file_part(offset, read_limit).await {
            Ok(file) => file,
            Err(err) => {
                // If the file is not found, we need to remove it from the eviction map.
                if err.code == Code::NotFound {
                    // Map said the file was present but `open()` hit ENOENT.
                    // Self-heals: we remove the stale entry below and a
                    // fast/slow caller re-populates from the slow store, so
                    // this is a recoverable warn, not a fatal error.
                    warn!(
                        ?err,
                        key = ?owned_key,
                        "Filesystem store map/disk divergence: removing entry; reader will fall through to slow store",
                    );
                    self.evicting_map
                        .remove_if(&owned_key, |map_entry| Arc::ptr_eq(map_entry, &entry))
                        .await;
                }
                return Err(err);
            }
        };

        loop {
            let mut buf = BytesMut::with_capacity(self.read_buffer_size);
            temp_file
                .read_buf(&mut buf)
                .await
                .err_tip(|| "Failed to read data in filesystem store")?;
            if buf.is_empty() {
                break; // EOF.
            }
            writer
                .send(buf.freeze())
                .await
                .err_tip(|| "Failed to send chunk in filesystem store get_part")?;
        }
        if self.evict_page_cache {
            temp_file.get_ref().advise_dontneed();
        }
        writer
            .send_eof()
            .err_tip(|| "Filed to send EOF in filesystem store get_part")?;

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

    fn register_health(self: Arc<Self>, registry: &mut HealthRegistryBuilder) {
        registry.register_indicator(self);
    }

    fn enable_cache_size_metrics(&self, attrs: &[opentelemetry::KeyValue]) -> bool {
        self.evicting_map.enable_cache_size_metrics(attrs.to_vec());
        true
    }

    fn register_remove_callback(self: Arc<Self>, callback: RemoveCallback) -> Result<(), Error> {
        self.evicting_map
            .add_remove_callback(RemoveCallbackHolder::new(callback));
        Ok(())
    }
}

#[async_trait]
impl<Fe: FileEntry> HealthStatusIndicator for FilesystemStore<Fe> {
    fn get_name(&self) -> &'static str {
        "FilesystemStore"
    }

    /// Lightweight probe: `stat()` the `content_path` directory. No
    /// write-semaphore / eviction-map contention with production
    /// traffic, and bounded so a hung NFS / EBS mount can't wedge the
    /// indicator.
    async fn check_health(&self, _namespace: Cow<'static, str>) -> HealthStatus {
        let health_probe_timeout = self.profile.health_check_timeout;

        let content_path = &self.shared_context.content_path;
        let stat = tokio::fs::metadata(&content_path);
        match timeout(health_probe_timeout, stat).await {
            Ok(Ok(meta)) if meta.is_dir() => {
                HealthStatus::new_ok(self, "FilesystemStore::check_health: ok".into())
            }
            Ok(Ok(_)) => HealthStatus::new_failed(
                self,
                format!(
                    "FilesystemStore::check_health: content_path {content_path} is not a directory"
                )
                .into(),
            ),
            Ok(Err(e)) => {
                warn!(
                    ?e,
                    %content_path,
                    "FilesystemStore::check_health: stat errored",
                );
                HealthStatus::new_failed(
                    self,
                    format!("FilesystemStore::check_health: stat errored: {e}").into(),
                )
            }
            Err(_) => {
                warn!(
                    %content_path,
                    timeout_secs = health_probe_timeout.as_secs(),
                    "FilesystemStore::check_health: stat timed out",
                );
                HealthStatus::Timeout {
                    struct_name: self.struct_name(),
                }
            }
        }
    }
}
