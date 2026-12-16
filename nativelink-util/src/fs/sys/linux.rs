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

use std::fs::Permissions;
use std::io;
use std::os::unix::fs::PermissionsExt;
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

/// No user-settable BSD `UF_IMMUTABLE` flag on Linux; no-op.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn set_immutable(_path: &Path) -> Result<(), Error> {
    Ok(())
}

/// No user-settable BSD `UF_IMMUTABLE` flag on Linux; no-op.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn clear_immutable(_path: &Path) -> Result<(), Error> {
    Ok(())
}

/// Blocking counterpart to [`clear_immutable`].
#[allow(clippy::unnecessary_wraps)]
pub(crate) const fn clear_immutable_sync(_path: &Path) -> io::Result<()> {
    Ok(())
}
