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

use std::ffi::CString;
use std::fs::Permissions;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::Path;

use nativelink_error::{Error, ResultExt};

/// Advise the kernel to drop page cache for this file's contents.
pub(crate) fn advise_dontneed(file: &tokio::fs::File) {
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is an open descriptor owned by `file`; `posix_fadvise` has
    // no memory safety preconditions and ignores unsupported filesystems.
    let ret = unsafe { libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED) };
    if ret != 0 {
        tracing::debug!(
            fd,
            ret,
            "posix_fadvise(DONTNEED) returned non-zero (best-effort, ignoring)",
        );
    }
}

/// Enable [`IP_FREEBIND`](`libc::IP_FREEBIND`) before binding a socket.
pub fn set_freebind<F: AsRawFd>(socket: &F) -> Result<(), io::Error> {
    let enable = 1;
    let optlen = libc::socklen_t::try_from(size_of::<libc::c_int>())
        .expect("size of c_int always fits in socklen_t");

    // SAFETY: we pass in a valid fd, initialized optval, and matching optlen.
    let ret = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_FREEBIND,
            core::ptr::addr_of!(enable).cast(),
            optlen,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Mode for a newly written zero-byte input file: a non-executable one keeps
/// the mode from `fs::write`, and an executable one becomes `0o755` so an
/// empty wrapper script can exec while staying owner-writable.
pub(crate) async fn set_empty_input_file_mode(path: &Path, executable: bool) -> Result<(), Error> {
    if executable {
        crate::fs::set_permissions(path, Permissions::from_mode(0o755))
            .await
            .err_tip(|| format!("Failed to set permissions for: {}", path.display()))?;
    }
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

/// Zero-sized no-op code-file list on Linux (trees are hardlinked directly).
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

/// Zero-sized no-op code-file collector on Linux.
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

/// Zero-sized no-op code-digest cache on Linux.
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

/// No-op on Linux: trees are never materialized via APFS `clonefile(2)`.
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

fn positive_u64<T: TryInto<u64>>(value: T) -> Option<u64> {
    value.try_into().ok().filter(|&v| v > 0)
}

/// Probes the filesystem backing `path` using Linux `statfs(2)` and `stat(2)`.
pub(crate) fn probe_filesystem_sync(path: &Path) -> io::Result<crate::fs::FilesystemInfo> {
    let path_c = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path contains interior NUL byte: {}", path.display()),
        )
    })?;
    let mut stat = core::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `path_c` is a NUL-terminated C string and `stat` points to a
    // valid writable `libc::statfs` buffer.
    let rc = unsafe { libc::statfs(path_c.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `statfs` returned 0 and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    // Linux kernel `kstatfs.f_type` is a 32-bit magic stored in a word-sized
    // field (`c_long` on glibc, `c_ulong` on musl).
    #[allow(
        clippy::cast_possible_truncation,
        clippy::unnecessary_cast,
        trivial_numeric_casts
    )]
    let fs_magic = u64::from(stat.f_type as u32);
    let optimal_io_size = positive_u64(stat.f_bsize);
    let block_size = positive_u64(stat.f_frsize).or(optimal_io_size);
    let device_id = std::fs::metadata(path).ok().map(|meta| meta.dev());
    Ok(crate::fs::FilesystemInfo {
        kind: crate::fs::classify_linux_fs_magic(fs_magic),
        fs_magic: Some(fs_magic),
        block_size,
        optimal_io_size,
        device_id,
    })
}
