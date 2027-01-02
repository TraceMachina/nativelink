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

use core::fmt;
use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::{Context, Poll};
use std::fs::{Metadata, Permissions};
use std::io::{self, IoSlice, Seek};
use std::path::{Path, PathBuf};

pub(crate) mod sys;

use nativelink_error::{Code, Error, ResultExt, make_err};
use rlimit::increase_nofile_limit;
pub use sys::{
    CodeDigestCache, CodeFileCollector, CodeFileList, LOCK_EMPTY_INPUT_FILES,
    SEPARATES_MAIN_EXECUTABLES, SUPPORTS_CLONEFILE, relink_cloned_code_files, set_freebind,
};
/// We wrap all `tokio::fs` items in our own wrapper so we can limit the number of outstanding
/// open files at any given time. This will greatly reduce the chance we'll hit open file limit
/// issues.
pub use tokio::fs::DirEntry;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncWrite, ReadBuf, SeekFrom, Take};
use tokio::sync::{Semaphore, SemaphorePermit};
use tracing::{error, info, trace, warn};

use crate::spawn_blocking;

/// Default read buffer size when reading to/from disk.
pub const DEFAULT_READ_BUFF_SIZE: usize = 0x4000;

#[derive(Debug)]
pub struct FileSlot {
    // We hold the permit because once it is dropped it goes back into the queue.
    _permit: SemaphorePermit<'static>,
    inner: tokio::fs::File,
}

impl FileSlot {
    /// Advise the kernel to drop page cache for this file's contents.
    /// Only available on Linux; no-op on other platforms.
    #[allow(clippy::missing_const_for_fn)]
    pub fn advise_dontneed(&self) {
        sys::advise_dontneed(&self.inner);
    }
}

impl AsRef<tokio::fs::File> for FileSlot {
    fn as_ref(&self) -> &tokio::fs::File {
        &self.inner
    }
}

impl AsMut<tokio::fs::File> for FileSlot {
    fn as_mut(&mut self) -> &mut tokio::fs::File {
        &mut self.inner
    }
}

impl AsyncRead for FileSlot {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<(), tokio::io::Error>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncSeek for FileSlot {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> Result<(), tokio::io::Error> {
        Pin::new(&mut self.inner).start_seek(position)
    }

    fn poll_complete(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<u64, tokio::io::Error>> {
        Pin::new(&mut self.inner).poll_complete(cx)
    }
}

impl AsyncWrite for FileSlot {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, tokio::io::Error>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), tokio::io::Error>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), tokio::io::Error>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<Result<usize, tokio::io::Error>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

// Note: If the default changes make sure you update the documentation in
// `config/cas_server.rs`.
pub const DEFAULT_OPEN_FILE_LIMIT: usize = 24 * 1024; // 24k.
static OPEN_FILE_LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_OPEN_FILE_LIMIT);
pub static OPEN_FILE_SEMAPHORE: Semaphore = Semaphore::const_new(DEFAULT_OPEN_FILE_LIMIT);

/// Try to acquire a permit from the open file semaphore.
#[inline]
pub async fn get_permit() -> Result<SemaphorePermit<'static>, Error> {
    trace!(
        available_permits = OPEN_FILE_SEMAPHORE.available_permits(),
        "getting FS permit"
    );
    OPEN_FILE_SEMAPHORE
        .acquire()
        .await
        .map_err(|e| make_err!(Code::Internal, "Open file semaphore closed {:?}", e))
}
/// Acquire a permit from the open file semaphore and call a raw function.
///
/// `f` runs on the blocking pool, so it must be *purely* blocking `std::fs`
/// work. It must never `block_on` an async operation: `tokio::fs` is itself
/// implemented with `spawn_blocking`, so a nested `block_on` needs a second
/// pool thread while already holding one. Enough concurrent callers then park
/// every pool thread on inner tasks that can never be scheduled, freezing all
/// `fs::` operations in the process. Use [`get_permit`] plus a direct `.await`
/// for anything already async (see [`read_dir`], [`symlink`]).
#[inline]
pub async fn call_with_permit<F, T>(f: F) -> Result<T, Error>
where
    F: FnOnce(SemaphorePermit<'static>) -> Result<T, Error> + Send + 'static,
    T: Send + 'static,
{
    let permit = get_permit().await?;
    spawn_blocking!("fs_call_with_permit", move || f(permit))
        .await
        .unwrap_or_else(|e| {
            Err(Error::from_std_err(Code::Internal, &e).append("background task failed"))
        })
}

/// Sets the soft nofile limit to `desired_open_file_limit` and adjusts
/// `OPEN_FILE_SEMAPHORE` accordingly.
///
/// # Panics
///
/// If any type conversion fails. This can't happen if `usize` is smaller than
/// `u64`.
pub fn set_open_file_limit(desired_open_file_limit: usize) {
    // Tokio semaphores have a max of 2^61 - 1 permits. On some platforms
    // (e.g. macOS) the kernel reports an "unlimited" file limit that exceeds
    // this, causing a panic when we try to add permits. Cap at a generous but
    // safe value.
    const MAX_SAFE_LIMIT: usize = 1 << 30; // ~1 billion

    let new_open_file_limit = {
        match increase_nofile_limit(
            u64::try_from(desired_open_file_limit)
                .expect("desired_open_file_limit is too large to convert to u64."),
        ) {
            Ok(open_file_limit) => {
                info!("set_open_file_limit() assigns new open file limit {open_file_limit}.",);
                usize::try_from(open_file_limit)
                    .expect("open_file_limit is too large to convert to usize.")
                    .min(MAX_SAFE_LIMIT)
            }
            Err(e) => {
                error!(
                    "set_open_file_limit() failed to assign open file limit. Maybe system does not have ulimits, continuing anyway. - {e:?}",
                );
                DEFAULT_OPEN_FILE_LIMIT
            }
        }
    };
    // TODO(jaroeichler): Can we give a better estimate?
    if new_open_file_limit < DEFAULT_OPEN_FILE_LIMIT {
        warn!(
            "The new open file limit ({new_open_file_limit}) is below the recommended value of {DEFAULT_OPEN_FILE_LIMIT}. Consider raising max_open_files.",
        );
    }

    // Use only 80% of the open file limit for permits from OPEN_FILE_SEMAPHORE
    // to give extra room for other file descriptors like sockets, pipes, and
    // other things.
    let reduced_open_file_limit = new_open_file_limit.saturating_sub(new_open_file_limit / 5);
    let previous_open_file_limit = OPEN_FILE_LIMIT.load(Ordering::Acquire);
    // No permit should be acquired yet, so this warning should not occur.
    if (OPEN_FILE_SEMAPHORE.available_permits() + reduced_open_file_limit)
        < previous_open_file_limit
    {
        warn!(
            "There are not enough available permits to remove {previous_open_file_limit} - {reduced_open_file_limit} permits.",
        );
    }
    if previous_open_file_limit <= reduced_open_file_limit {
        OPEN_FILE_LIMIT.fetch_add(
            reduced_open_file_limit - previous_open_file_limit,
            Ordering::Release,
        );
        OPEN_FILE_SEMAPHORE.add_permits(reduced_open_file_limit - previous_open_file_limit);
    } else {
        OPEN_FILE_LIMIT.fetch_sub(
            previous_open_file_limit - reduced_open_file_limit,
            Ordering::Release,
        );
        OPEN_FILE_SEMAPHORE.forget_permits(previous_open_file_limit - reduced_open_file_limit);
    }
}

pub fn get_open_files_for_test() -> usize {
    OPEN_FILE_LIMIT.load(Ordering::Acquire) - OPEN_FILE_SEMAPHORE.available_permits()
}

pub async fn open_file(
    path: impl AsRef<Path>,
    start: u64,
    limit: u64,
) -> Result<Take<FileSlot>, Error> {
    let path = path.as_ref().to_owned();
    let (permit, os_file) = call_with_permit(move |permit| {
        let mut os_file =
            std::fs::File::open(&path).err_tip(|| format!("Could not open {}", path.display()))?;
        if start > 0 {
            os_file
                .seek(SeekFrom::Start(start))
                .err_tip(|| format!("Could not seek to {start} in {}", path.display()))?;
        }
        Ok((permit, os_file))
    })
    .await?;
    Ok(FileSlot {
        _permit: permit,
        inner: tokio::fs::File::from_std(os_file),
    }
    .take(limit))
}

pub async fn create_file(path: impl AsRef<Path>) -> Result<FileSlot, Error> {
    let path = path.as_ref().to_owned();
    let (permit, os_file) = call_with_permit(move |permit| {
        Ok((
            permit,
            std::fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .err_tip(|| format!("Could not open {}", path.display()))?,
        ))
    })
    .await?;
    Ok(FileSlot {
        _permit: permit,
        inner: tokio::fs::File::from_std(os_file),
    })
}

/// Hardlinks `src` to `dst`, or copies it as [`clone_file`] does once `src` has
/// as many links as its filesystem allows (65,000 on ext4).
pub async fn hard_link(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Result<(), Error> {
    let src = src.as_ref().to_owned();
    let dst = dst.as_ref().to_owned();
    call_with_permit(move |_| hard_link_blocking(&src, &dst).map_err(Into::<Error>::into)).await
}

/// One blob can back thousands of one action's inputs (a package's identical
/// stub files), so a few such actions at once on one worker reach the link
/// limit; a copy of the file costs far less than failing the action.
fn hard_link_blocking(src: &Path, dst: &Path) -> io::Result<()> {
    match std::fs::hard_link(src, dst) {
        Err(err) if err.kind() == io::ErrorKind::TooManyLinks => sys::clone_file_blocking(src, dst),
        result => result,
    }
}

/// Hardlinks many files under a single permit and a single `spawn_blocking`
/// dispatch, returning one result per input in the same order.
///
/// [`hard_link`] pays a semaphore acquire plus a `spawn_blocking` hop per call,
/// and both dwarf the `hard_link(2)` syscall itself, which is a few microseconds
/// on tmpfs. Staging an input tree of thousands of small files therefore spends
/// most of its wall time in the tokio scheduler rather than in the kernel.
/// Batching amortizes the acquire and the dispatch over the whole batch.
///
/// A single permit covers the batch because `hard_link(2)` is a metadata
/// operation that never leaves a file descriptor open, so it does not consume
/// the open-file budget [`OPEN_FILE_SEMAPHORE`] exists to protect.
///
/// This does change the backpressure profile; the permit no longer paces
/// individual syscalls, only whole batches, and one blocking thread is held for
/// the length of a batch rather than for one syscall. On Linux and tmpfs, where
/// this was measured, that trades well because the per-call dispatch was the
/// cost. A filesystem that serializes metadata operations internally, as APFS
/// does on a per-volume lock, gets a different bargain: less parallel
/// contention, but a long batch occupies its thread throughout. Size batches
/// accordingly.
pub async fn hard_link_many(
    links: Vec<(PathBuf, PathBuf)>,
) -> Result<Vec<Result<(), Error>>, Error> {
    call_with_permit(move |_| {
        Ok(links
            .into_iter()
            .map(|(src, dst)| hard_link_blocking(&src, &dst).map_err(Into::<Error>::into))
            .collect())
    })
    .await
}

/// Makes `dst` a new file with the contents and mode of `src` but an inode of
/// its own: an APFS clone, which shares `src`'s data blocks until either file
/// is written, or a copy on a volume that cannot clone. An existing `dst` is an
/// error, as it is for [`hard_link`], so this never writes through a file that
/// might itself be a hardlink to a CAS blob.
pub async fn clone_file(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Result<(), Error> {
    let src = src.as_ref().to_owned();
    let dst = dst.as_ref().to_owned();
    call_with_permit(move |_| sys::clone_file_blocking(&src, &dst).map_err(Into::<Error>::into))
        .await
}

/// [`clone_file`] for many files under a single permit and a single
/// `spawn_blocking` dispatch, for the reasons [`hard_link_many`] gives,
/// returning one result per input in the same order.
pub async fn clone_file_many(
    files: Vec<(PathBuf, PathBuf)>,
) -> Result<Vec<Result<(), Error>>, Error> {
    call_with_permit(move |_| {
        Ok(files
            .into_iter()
            .map(|(src, dst)| sys::clone_file_blocking(&src, &dst).map_err(Into::<Error>::into))
            .collect())
    })
    .await
}

/// Copies `src` into `dst`, which must not exist yet, and gives it `src`'s mode.
pub(crate) fn copy_to_new_file(src: &Path, dst: &Path) -> io::Result<()> {
    let mut reader = std::fs::File::open(src)?;
    let permissions = reader.metadata()?.permissions();
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    io::copy(&mut reader, &mut writer)?;
    writer.set_permissions(permissions)
}

pub async fn set_permissions(src: impl AsRef<Path>, perm: Permissions) -> Result<(), Error> {
    let src = src.as_ref().to_owned();
    call_with_permit(move |_| std::fs::set_permissions(src, perm).map_err(Into::<Error>::into))
        .await
}

/// Creates many directories under a single permit and a single `spawn_blocking`
/// dispatch, each parent before its children.
///
/// An existing directory is an error, exactly as [`create_dir`] reports it.
///
/// See [`hard_link_many`] for why batching matters here: the `mkdir(2)` syscall
/// is dwarfed by the semaphore acquire and `spawn_blocking` hop, and an input
/// tree contributes hundreds of directories.
pub async fn create_dir_many(mut dirs: Vec<PathBuf>) -> Result<(), Error> {
    // Sorting puts every parent ahead of its children, since a parent's path is
    // a prefix of theirs. We do this instead of using `create_dir_all` below
    // because we want to fail on existing directories: on case-insensitive
    // filesystems, that will ensure that we don't silently merge two trees in
    // the event of a different-in-case-only collision.
    dirs.sort_unstable();
    call_with_permit(move |_| {
        for dir in dirs {
            std::fs::create_dir(&dir).map_err(|e| {
                Error::from(e).append(format!("Could not create directory {}", dir.display()))
            })?;
        }
        Ok(())
    })
    .await
}

pub async fn create_dir(path: impl AsRef<Path>) -> Result<(), Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| std::fs::create_dir(path).map_err(Into::<Error>::into)).await
}

pub async fn create_dir_all(path: impl AsRef<Path>) -> Result<(), Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| std::fs::create_dir_all(path).map_err(Into::<Error>::into)).await
}

/// Ensures every directory in `dirs` exists (creating missing ancestors),
/// amortizing the semaphore acquire and `spawn_blocking` dispatch across the
/// batch. Existing directories are accepted.
pub async fn create_dir_all_many(dirs: Vec<PathBuf>) -> Result<(), Error> {
    if dirs.is_empty() {
        return Ok(());
    }
    call_with_permit(move |_| {
        for dir in dirs {
            std::fs::create_dir_all(&dir).map_err(|e| {
                Error::from(e).append(format!("Could not create directory {}", dir.display()))
            })?;
        }
        Ok(())
    })
    .await
}

pub async fn symlink(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Result<(), Error> {
    // TODO: add a test for #2051: deadlock with large number of files
    let _permit = get_permit().await?;
    sys::create_symlink(src.as_ref(), dst.as_ref()).await
}

/// Ensures `dir` has a stable writable mode (`0o755` on Unix, no-op on Windows).
pub async fn ensure_dir_writable_mode(dir: impl AsRef<Path>) -> Result<(), Error> {
    sys::ensure_dir_writable_mode(dir.as_ref()).await
}

/// Whether `file`'s executable variant must be a private inode.
///
/// macOS returns true for a Mach-O main executable. Every other file, and
/// every other host, shares one inode.
///
/// Not `const`: the macOS implementation reads `file`.
#[allow(clippy::missing_const_for_fn)]
pub fn requires_private_executable_inode(file: &mut (impl io::Read + Seek)) -> io::Result<bool> {
    sys::requires_private_executable_inode(file)
}

/// Whether `file` is a dynamic library, a loadable bundle, or a `#!` script
/// whose inode can be shared across cloned action trees on macOS.
///
/// Other hosts always return `false`.
///
/// Not `const`: the macOS implementation reads `file`.
#[allow(clippy::missing_const_for_fn)]
pub fn is_shareable_code(file: &mut (impl io::Read + Seek)) -> io::Result<bool> {
    sys::is_shareable_code(file)
}

/// Applies the platform mode for a newly written zero-byte input file.
///
/// macOS locks it read-only (`0o555` if `executable`, else `0o444`). Other
/// Unix hosts leave a non-executable file at the mode from `fs::write` and
/// set an executable one to `0o755` so an empty wrapper script can exec
/// while staying owner-writable. Windows is a no-op.
pub async fn set_empty_input_file_mode(
    path: impl AsRef<Path>,
    executable: bool,
) -> Result<(), Error> {
    sys::set_empty_input_file_mode(path.as_ref(), executable).await
}

/// Sets a private file read-only (`0o555` if `executable`, else `0o444` on Unix;
/// no-op on Windows).
pub async fn set_file_mode_readonly(path: impl AsRef<Path>, executable: bool) -> Result<(), Error> {
    sys::set_file_mode_readonly(path.as_ref(), executable).await
}

/// Blocking counterpart to [`set_file_mode_readonly`] for `spawn_blocking` call sites.
#[allow(clippy::missing_const_for_fn)]
pub fn set_file_mode_readonly_sync(path: impl AsRef<Path>, executable: bool) -> io::Result<()> {
    sys::set_file_mode_readonly_sync(path.as_ref(), executable)
}

pub async fn read_link(path: impl AsRef<Path>) -> Result<PathBuf, Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| std::fs::read_link(path).map_err(Into::<Error>::into)).await
}

#[derive(Debug)]
pub struct ReadDir {
    // We hold the permit because once it is dropped it goes back into the queue.
    permit: SemaphorePermit<'static>,
    inner: tokio::fs::ReadDir,
}

impl ReadDir {
    pub fn into_inner(self) -> (SemaphorePermit<'static>, tokio::fs::ReadDir) {
        (self.permit, self.inner)
    }
}

impl AsRef<tokio::fs::ReadDir> for ReadDir {
    fn as_ref(&self) -> &tokio::fs::ReadDir {
        &self.inner
    }
}

impl AsMut<tokio::fs::ReadDir> for ReadDir {
    fn as_mut(&mut self) -> &mut tokio::fs::ReadDir {
        &mut self.inner
    }
}

pub async fn read_dir(path: impl AsRef<Path>) -> Result<ReadDir, Error> {
    let path = path.as_ref().to_owned();
    // Deliberately NOT `call_with_permit`: `tokio::fs::read_dir` is already
    // async, so it must be awaited directly rather than `block_on`ed from a
    // blocking-pool thread. See `call_with_permit` for why.
    let permit = get_permit().await?;
    let inner = tokio::fs::read_dir(path)
        .await
        .map_err(Into::<Error>::into)?;
    Ok(ReadDir { permit, inner })
}

pub async fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<(), Error> {
    let from = from.as_ref().to_owned();
    let to = to.as_ref().to_owned();
    call_with_permit(move |_| std::fs::rename(from, to).map_err(Into::<Error>::into)).await
}

pub async fn remove_file(path: impl AsRef<Path>) -> Result<(), Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| std::fs::remove_file(path).map_err(Into::<Error>::into)).await
}

/// Removes an empty directory. Errors if the directory is not empty; use
/// [`remove_dir_all`] when the contents should be removed too.
pub async fn remove_dir(path: impl AsRef<Path>) -> Result<(), Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| std::fs::remove_dir(path).map_err(Into::<Error>::into)).await
}

pub async fn canonicalize(path: impl AsRef<Path>) -> Result<PathBuf, Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| std::fs::canonicalize(path).map_err(Into::<Error>::into)).await
}

pub async fn metadata(path: impl AsRef<Path>) -> Result<Metadata, Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| std::fs::metadata(path).map_err(Into::<Error>::into)).await
}

/// Tests many paths for existence under a single permit and a single
/// `spawn_blocking` dispatch, returning one answer per input in the same order.
///
/// A `stat(2)` on a warm tmpfs costs far less than the permit acquisition and
/// thread hop needed to dispatch it, so callers checking a whole input tree pay
/// almost entirely dispatch overhead when they ask one path at a time.
///
/// Any error is reported as `false`, since every failure mode (absent,
/// dangling, unreadable parent) answers "can I use this path" the same way.
pub async fn exists_many(paths: Vec<PathBuf>) -> Result<Vec<bool>, Error> {
    call_with_permit(move |_| {
        Ok(paths
            .into_iter()
            .map(|path| std::fs::metadata(path).is_ok())
            .collect())
    })
    .await
}

/// Queries regular-file lengths for many paths under a single permit and a
/// single `spawn_blocking` dispatch, returning one answer per input in order.
///
/// Returns `Some(len)` for each path that resolves to a regular file, and
/// `None` for any missing path, directory, or inaccessible entry.
pub async fn metadata_len_many(paths: Vec<PathBuf>) -> Result<Vec<Option<u64>>, Error> {
    call_with_permit(move |_| {
        Ok(paths
            .into_iter()
            .map(|path| {
                std::fs::metadata(path)
                    .ok()
                    .filter(Metadata::is_file)
                    .map(|meta| meta.len())
            })
            .collect())
    })
    .await
}

/// High-level filesystem family detected for a storage directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DetectedFilesystem {
    /// Local block-backed filesystem (`ext4`, `XFS`, `Btrfs`, `ZFS`, `APFS`, `NTFS`, etc.).
    Local,
    /// In-memory filesystem (`tmpfs`, `ramfs`).
    Tmpfs,
    /// Lustre parallel filesystem (including Amazon `FSx` for Lustre and Azure Managed Lustre).
    Lustre,
    /// NFS (`NFSv3`/`NFSv4`, Amazon EFS, GCP Filestore, Azure Files NFS).
    Nfs,
    /// `CephFS` distributed filesystem.
    CephFs,
    /// IBM Storage Scale (`GPFS`).
    Gpfs,
    /// `BeeGFS` parallel filesystem.
    BeeGfs,
    /// WEKA (`WekaFS`) parallel filesystem.
    Weka,
    /// FUSE, `virtiofs`, or `9p` mount (for example `JuiceFS`, `s3fs`, `gcsfuse`).
    Fuse,
    /// SMB / CIFS network share.
    Smb,
    /// Unrecognized filesystem type.
    Unknown,
}

impl DetectedFilesystem {
    /// Canonical lowercase identifier matching config `filesystem_type` values.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Tmpfs => "tmpfs",
            Self::Lustre => "lustre",
            Self::Nfs => "nfs",
            Self::CephFs => "cephfs",
            Self::Gpfs => "gpfs",
            Self::BeeGfs => "beegfs",
            Self::Weka => "weka",
            Self::Fuse => "fuse",
            Self::Smb => "smb",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for DetectedFilesystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Metadata returned by [`probe_filesystem`] for a path's underlying mount.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FilesystemInfo {
    /// Classified filesystem family.
    pub kind: DetectedFilesystem,
    /// Raw OS filesystem magic number when reported by the kernel (Linux `statfs::f_type`).
    pub fs_magic: Option<u64>,
    /// Fundamental filesystem block size in bytes, if reported.
    pub block_size: Option<u64>,
    /// Optimal I/O transfer block size in bytes, if reported.
    pub optimal_io_size: Option<u64>,
    /// OS device identifier (`st_dev` on Unix), used to detect cross-device mounts.
    pub device_id: Option<u64>,
}

/// Classifies a Linux `statfs(2)` `f_type` filesystem magic value.
#[must_use]
pub const fn classify_linux_fs_magic(fs_magic: u64) -> DetectedFilesystem {
    // Kernel filesystem magic numbers from Linux `uapi/linux/magic.h` and
    // parallel filesystem client headers. Mask to 32 bits so sign-extended
    // values from 32-bit platforms match identically.
    match fs_magic & 0xFFFF_FFFF {
        // LL_SUPER_MAGIC (Lustre, Amazon FSx for Lustre, Azure/GCP Managed Lustre)
        0x0BD0_0BD0 => DetectedFilesystem::Lustre,
        // NFS_SUPER_MAGIC (NFSv3/v4, Amazon EFS, GCP Filestore)
        0x6969 => DetectedFilesystem::Nfs,
        // CEPH_SUPER_MAGIC
        0x00C3_6400 => DetectedFilesystem::CephFs,
        // GPFS_SUPER_MAGIC ("GPFS" - IBM Storage Scale)
        0x4750_4653 => DetectedFilesystem::Gpfs,
        // BEEGFS_MAGIC / FHGFS_MAGIC
        0x1983_0326 => DetectedFilesystem::BeeGfs,
        // WEKAFS_MAGIC ("weka" / little-endian variant)
        0x7765_6B61 | 0x616B_6577 => DetectedFilesystem::Weka,
        // FUSE_SUPER_MAGIC (includes virtiofs, JuiceFS, s3fs, gcsfuse) and V9FS_MAGIC (9p)
        0x6573_5546 | 0x0102_1997 => DetectedFilesystem::Fuse,
        // SMB2_SUPER_MAGIC, CIFS_SUPER_MAGIC, SMB_SUPER_MAGIC
        0xFE53_4D42 | 0xFF53_4D42 | 0x517B => DetectedFilesystem::Smb,
        // TMPFS_MAGIC, RAMFS_MAGIC, HUGETLBFS_MAGIC
        0x0102_1994 | 0x8584_58F6 | 0x9584_58F6 => DetectedFilesystem::Tmpfs,
        // Local block/container filesystems:
        // ext2/3/4, XFS, Btrfs, ZFS, OverlayFS, F2FS, JFS, ReiserFS, UFS,
        // NTFS, NTFS3, bcachefs, EROFS, SquashFS.
        0xEF53 | 0x5846_5342 | 0x9123_683E | 0x2FC1_2FC1 | 0x794C_7630 | 0xF2F5_2010
        | 0x3153_464A | 0x5265_4973 | 0x0001_1954 | 0x5346_544E | 0x7366_746E | 0xCA45_1A4E
        | 0xE0F5_E1E2 | 0x7371_7368 => DetectedFilesystem::Local,
        _ => DetectedFilesystem::Unknown,
    }
}

/// Classifies a macOS `statfs(2)` `f_fstypename` string.
#[must_use]
pub fn classify_macos_fstype(fstype_name: &str) -> DetectedFilesystem {
    let lower = fstype_name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "apfs" | "hfs" | "ufs" | "zfs" | "msdos" | "exfat" | "ntfs" | "udf" | "cd9660" => {
            DetectedFilesystem::Local
        }
        "tmpfs" | "ramfs" => DetectedFilesystem::Tmpfs,
        "lustre" => DetectedFilesystem::Lustre,
        "nfs" | "nfs4" => DetectedFilesystem::Nfs,
        "ceph" | "cephfs" => DetectedFilesystem::CephFs,
        "gpfs" => DetectedFilesystem::Gpfs,
        "beegfs" | "fhgfs" => DetectedFilesystem::BeeGfs,
        "weka" | "wekafs" => DetectedFilesystem::Weka,
        "smbfs" | "cifs" | "afpfs" => DetectedFilesystem::Smb,
        s if s.contains("fuse") || s == "virtiofs" || s == "9p" || s == "webdav" => {
            DetectedFilesystem::Fuse
        }
        _ => DetectedFilesystem::Unknown,
    }
}

/// Classifies a Windows path string as SMB (UNC share) or local storage.
#[must_use]
pub fn classify_windows_path(path: &str) -> DetectedFilesystem {
    let trimmed = path.trim();
    if trimmed
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\?\UNC\"))
    {
        return DetectedFilesystem::Smb;
    }
    if trimmed.starts_with(r"\\") && !trimmed.starts_with(r"\\?\") && !trimmed.starts_with(r"\\.\")
    {
        return DetectedFilesystem::Smb;
    }
    DetectedFilesystem::Local
}

/// Probes the filesystem backing `path` using OS-native primitives (`statfs(2)`
/// on Linux and macOS, path inspection on Windows).
pub async fn probe_filesystem(path: impl AsRef<Path>) -> Result<FilesystemInfo, Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| sys::probe_filesystem_sync(&path).map_err(Into::<Error>::into)).await
}

pub async fn read(path: impl AsRef<Path>) -> Result<Vec<u8>, Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| std::fs::read(path).map_err(Into::<Error>::into)).await
}

pub async fn symlink_metadata(path: impl AsRef<Path>) -> Result<Metadata, Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| std::fs::symlink_metadata(path).map_err(Into::<Error>::into)).await
}

pub async fn remove_dir_all(path: impl AsRef<Path>) -> Result<(), Error> {
    let path = path.as_ref().to_owned();
    call_with_permit(move |_| sys::remove_dir_all(&path)).await
}
