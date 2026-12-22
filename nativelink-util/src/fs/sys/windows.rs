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

/// Windows has no Unix directory mode to seal a cache entry with.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn set_dir_readonly(_dir: &Path) -> Result<(), Error> {
    Ok(())
}

/// Windows has no BSD `UF_IMMUTABLE` flag; no-op.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn set_immutable(_path: &Path) -> Result<(), Error> {
    Ok(())
}

/// Windows has no BSD `UF_IMMUTABLE` flag; no-op.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn clear_immutable(_path: &Path) -> Result<(), Error> {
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

/// Stock recursive removal on Windows.
pub(crate) fn remove_dir_all(path: &Path) -> Result<(), Error> {
    std::fs::remove_dir_all(path)?;
    Ok(())
}
