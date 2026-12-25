// Copyright 2026 Trace Machina, Inc. All rights reserved.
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

use std::borrow::Cow;
use std::fs::Metadata;
use std::io;
use std::path::Path;

use nativelink_error::{Error, ResultExt};

/// No `posix_fadvise`; the page cache is left alone.
pub(crate) const fn advise_dontneed(_file: &tokio::fs::File) {}

/// No `IP_FREEBIND`; binding needs the address to exist.
pub const fn set_freebind<F>(_socket: &F) -> Result<(), io::Error> {
    Ok(())
}

/// There is no O(1) tree clone, so the caller hardlinks file by file.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn try_clone_dir_tree(_src_dir: &Path, _dst_dir: &Path) -> Result<bool, Error> {
    Ok(false)
}

pub async fn clone_file_pristine(_src: &Path, _dst: &Path, _mode: u32) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "clone_file_pristine needs APFS clonefile(2)",
    ))
}

/// Every file shares one inode.
#[allow(clippy::unnecessary_wraps)]
pub(crate) const fn requires_private_executable_inode(
    _file: &mut (impl io::Read + io::Seek),
) -> io::Result<bool> {
    Ok(false)
}

/// Only macOS classifies libraries and scripts for post-clone hardlinking.
#[allow(clippy::unnecessary_wraps)]
pub(crate) const fn is_shareable_code(_file: &mut (impl io::Read + io::Seek)) -> io::Result<bool> {
    Ok(false)
}

/// Zero-sized no-op code-file list on Windows.
#[derive(Clone, Debug)]
#[allow(
    missing_copy_implementations,
    reason = "macOS implementation wraps Arc<Vec<PathBuf>>"
)]
pub struct CodeFileList;

impl CodeFileList {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        true
    }
}

/// Zero-sized no-op code-file collector on Windows.
#[derive(Debug)]
#[allow(
    missing_copy_implementations,
    reason = "macOS implementation wraps PathBuf and Mutex"
)]
pub struct CodeFileCollector;

impl CodeFileCollector {
    #[must_use]
    pub const fn new(_root: &Path) -> Self {
        Self
    }

    pub const fn push(&self, _path: &Path) {}

    pub const fn extend_from_subtree(&self, _dir_path: &Path, _subtree: &CodeFileList) {}

    #[must_use]
    pub const fn finish(self) -> CodeFileList {
        CodeFileList
    }
}

/// Zero-sized no-op code-digest cache on Windows.
#[derive(Debug, Default)]
#[allow(
    missing_copy_implementations,
    reason = "macOS implementation wraps Mutex<HashMap<..>>"
)]
pub struct CodeDigestCache;

impl CodeDigestCache {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    #[must_use]
    pub const fn get(&self, _digest: &crate::common::DigestInfo) -> Option<bool> {
        None
    }

    pub const fn insert(&self, _digest: crate::common::DigestInfo, _is_code: bool) {}
}

/// No-op on Windows: trees are never materialized via APFS `clonefile(2)`.
#[must_use]
pub const fn relink_cloned_code_files(
    _cache_path: &Path,
    _dest_path: &Path,
    _code_files: &CodeFileList,
) -> u64 {
    0
}

/// Makes `dst` a new file with `src`'s bytes and its own inode by copying.
pub(crate) fn clone_file_blocking(src: &Path, dst: &Path) -> io::Result<()> {
    crate::fs::copy_to_new_file(src, dst)
}

pub(crate) async fn create_symlink(target: &Path, dst: &Path) -> Result<(), Error> {
    // Windows distinguishes directory symlinks from file symlinks at creation
    // time. Resolve relative targets against `dst`'s parent rather than the
    // process CWD; if the target does not exist yet (e.g. a dangling link),
    // default to a file symlink.
    let resolved = if !target.is_absolute()
        && let Some(parent) = dst.parent()
    {
        Cow::Owned(parent.join(target))
    } else {
        Cow::Borrowed(target)
    };
    if tokio::fs::metadata(resolved.as_ref())
        .await
        .is_ok_and(|meta| meta.is_dir())
    {
        tokio::fs::symlink_dir(target, dst)
            .await
            .err_tip(|| format!("Failed to create directory symlink: {}", dst.display()))
    } else {
        tokio::fs::symlink_file(target, dst)
            .await
            .err_tip(|| format!("Failed to create file symlink: {}", dst.display()))
    }
}

/// On Windows directories are already writable; no-op.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn ensure_dir_writable_mode(_dir: &Path) -> Result<(), Error> {
    Ok(())
}

/// Clears `FILE_ATTRIBUTE_READONLY` on `path`.
#[allow(clippy::permissions_set_readonly_false)]
pub(crate) async fn set_dir_writable(path: &Path, metadata: &Metadata) -> Result<(), Error> {
    let mut perms = metadata.permissions();
    perms.set_readonly(false);
    tokio::fs::set_permissions(path, perms)
        .await
        .err_tip(|| format!("Failed to set permissions for: {}", path.display()))
}

/// Marks a cache-tree file read-only via `FILE_ATTRIBUTE_READONLY`.
pub(crate) async fn set_file_readonly_for_cache(
    path: &Path,
    metadata: &Metadata,
) -> Result<(), Error> {
    let mut perms = metadata.permissions();
    perms.set_readonly(true);
    tokio::fs::set_permissions(path, perms)
        .await
        .err_tip(|| format!("Failed to set permissions for: {}", path.display()))
}

/// Windows has no Unix mode bits to apply to a zero-byte input file.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn set_empty_input_file_mode(
    _path: &Path,
    _executable: bool,
) -> Result<(), Error> {
    Ok(())
}

/// Windows has no Unix execute/read-only permission bits to stamp on individual
/// CAS blobs or private copies.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn set_file_mode_readonly(_path: &Path, _executable: bool) -> Result<(), Error> {
    Ok(())
}

/// Blocking counterpart to [`set_file_mode_readonly`].
#[allow(clippy::unnecessary_wraps)]
pub(crate) const fn set_file_mode_readonly_sync(_path: &Path, _executable: bool) -> io::Result<()> {
    Ok(())
}

/// Removes `path` recursively on Windows without mutating `FILE_ATTRIBUTE_READONLY`
/// on shared hardlinked inodes, and retrying transient pending child deletions
/// (`STATUS_DELETE_PENDING` / `ERROR_DIR_NOT_EMPTY` / `ERROR_ACCESS_DENIED`).
///
/// Uses `SetFileInformationByHandle(FileDispositionInfoEx)` with
/// `FILE_DISPOSITION_DELETE | FILE_DISPOSITION_POSIX_SEMANTICS | FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE`
/// on NTFS/ReFS (falling back to clearing read-only + standard deletion only on
/// filesystems that do not support `FileDispositionInfoEx`).
pub(crate) fn remove_dir_all(path: &Path) -> Result<(), Error> {
    use std::ffi::OsStr;
    use std::io::ErrorKind;
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    const DELETE_ACCESS: u32 = 0x0001_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_DISPOSITION_INFO_EX: u32 = 21;
    const FILE_DISPOSITION_DELETE: u32 = 0x0000_0001;
    const FILE_DISPOSITION_POSIX_SEMANTICS: u32 = 0x0000_0002;
    const FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE: u32 = 0x0000_0010;
    const INVALID_HANDLE_VALUE: isize = -1;

    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PATH_NOT_FOUND: i32 = 3;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    const ERROR_DIR_NOT_EMPTY: i32 = 145;
    const ERROR_DELETE_PENDING: i32 = 303;

    const MAX_PENDING_DELETE_WAIT: Duration = Duration::from_secs(5);

    #[repr(C)]
    struct FileDispositionInfoEx {
        flags: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const core::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn SetFileInformationByHandle(
            h_file: isize,
            file_information_class: u32,
            lp_file_information: *const core::ffi::c_void,
            dw_buffer_size: u32,
        ) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    struct HandleGuard(isize);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if self.0 != INVALID_HANDLE_VALUE && self.0 != 0 {
                // SAFETY: Handle was returned by CreateFileW and owned exclusively.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn is_not_found(err: &io::Error) -> bool {
        err.kind() == ErrorKind::NotFound
            || matches!(
                err.raw_os_error(),
                Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
            )
    }

    fn is_pending_or_retryable(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(
                ERROR_DIR_NOT_EMPTY
                    | ERROR_DELETE_PENDING
                    | ERROR_ACCESS_DENIED
                    | ERROR_SHARING_VIOLATION
            )
        )
    }

    fn is_unsupported_disposition_ex(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER)
        )
    }

    fn posix_delete_entry(target: &Path, is_dir: bool) -> io::Result<()> {
        let wide: Vec<u16> = OsStr::new(target)
            .encode_wide()
            .chain(core::iter::once(0))
            .collect();
        let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
        if is_dir {
            flags |= FILE_FLAG_BACKUP_SEMANTICS;
        }
        // SAFETY: `wide` is NUL-terminated UTF-16 and lives across the call.
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                DELETE_ACCESS,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                core::ptr::null(),
                OPEN_EXISTING,
                flags,
                0,
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let handle = HandleGuard(raw);
        let info = FileDispositionInfoEx {
            flags: FILE_DISPOSITION_DELETE
                | FILE_DISPOSITION_POSIX_SEMANTICS
                | FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE,
        };
        let deadline = Instant::now() + MAX_PENDING_DELETE_WAIT;
        let mut backoff = Duration::from_millis(1);
        loop {
            // SAFETY: `handle.0` is a valid handle and `info` matches FileDispositionInfoEx.
            let ok = unsafe {
                SetFileInformationByHandle(
                    handle.0,
                    FILE_DISPOSITION_INFO_EX,
                    (&raw const info).cast(),
                    u32::try_from(core::mem::size_of::<FileDispositionInfoEx>()).unwrap_or(4),
                )
            };
            if ok != 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if is_not_found(&err) {
                return Ok(());
            }
            if is_dir && is_pending_or_retryable(&err) && Instant::now() < deadline {
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(100));
                continue;
            }
            return Err(err);
        }
    }

    fn delete_one(target: &Path, is_dir: bool) -> Result<(), Error> {
        let deadline = Instant::now() + MAX_PENDING_DELETE_WAIT;
        let mut backoff = Duration::from_millis(1);
        loop {
            match posix_delete_entry(target, is_dir) {
                Ok(()) => return Ok(()),
                Err(err) if is_not_found(&err) => return Ok(()),
                Err(err) if is_unsupported_disposition_ex(&err) => {
                    // Fallback for filesystems that do not implement FileDispositionInfoEx.
                    let remove_res = if is_dir {
                        std::fs::remove_dir(target)
                    } else {
                        std::fs::remove_file(target).or_else(|e| {
                            if e.kind() == ErrorKind::PermissionDenied {
                                if let Ok(meta) = std::fs::symlink_metadata(target) {
                                    let mut perms = meta.permissions();
                                    perms.set_readonly(false);
                                    let _ = std::fs::set_permissions(target, perms);
                                }
                                std::fs::remove_file(target)
                            } else {
                                Err(e)
                            }
                        })
                    };
                    match remove_res {
                        Ok(()) => return Ok(()),
                        Err(e) if is_not_found(&e) => return Ok(()),
                        Err(e) if is_pending_or_retryable(&e) && Instant::now() < deadline => {
                            std::thread::sleep(backoff);
                            backoff = (backoff * 2).min(Duration::from_millis(100));
                        }
                        Err(e) => {
                            return Err(e)
                                .err_tip(|| format!("Removing {} on Windows", target.display()));
                        }
                    }
                }
                Err(err) if is_pending_or_retryable(&err) && Instant::now() < deadline => {
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_millis(100));
                }
                Err(err) => {
                    return Err(err)
                        .err_tip(|| format!("Removing {} on Windows", target.display()));
                }
            }
        }
    }

    fn remove_recursive(target: &Path) -> Result<(), Error> {
        let meta = match std::fs::symlink_metadata(target) {
            Ok(meta) => meta,
            Err(err) if is_not_found(&err) => return Ok(()),
            Err(err) => {
                return Err(err)
                    .err_tip(|| format!("Reading metadata for {} on Windows", target.display()));
            }
        };
        // Never traverse through symlinks/junctions/reparse points.
        let is_real_dir = meta.is_dir() && !meta.is_symlink();
        if is_real_dir {
            match std::fs::read_dir(target) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(err) if is_not_found(&err) => continue,
                            Err(err) => {
                                return Err(err).err_tip(|| {
                                    format!("Iterating {} on Windows", target.display())
                                });
                            }
                        };
                        remove_recursive(&entry.path())?;
                    }
                }
                Err(err) if is_not_found(&err) => return Ok(()),
                Err(err) => {
                    return Err(err)
                        .err_tip(|| format!("Reading directory {} on Windows", target.display()));
                }
            }
        }
        delete_one(target, meta.is_dir())
    }

    remove_recursive(path)
}

/// Probes the filesystem backing `path` on Windows.
pub(crate) fn probe_filesystem_sync(path: &Path) -> io::Result<crate::fs::FilesystemInfo> {
    drop(std::fs::metadata(path)?);
    let kind = crate::fs::classify_windows_path(&path.to_string_lossy());
    Ok(crate::fs::FilesystemInfo {
        kind,
        fs_magic: None,
        block_size: None,
        optimal_io_size: None,
        device_id: None,
    })
}
