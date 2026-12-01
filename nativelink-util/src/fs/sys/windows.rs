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

use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::Path;

use nativelink_error::{Error, ResultExt};

pub const fn advise_dontneed(_file: &tokio::fs::File) {
    // No-op: posix_fadvise is not available on Windows.
}

pub const fn set_freebind<F>(_socket: &F) -> Result<(), std::io::Error> {
    Ok(())
}

pub async fn try_clone_dir_tree(_src_dir: &Path, _dst_dir: &Path) -> Result<bool, Error> {
    Ok(false)
}

pub async fn clone_file_pristine(_src: &Path, _dst: &Path, _mode: u32) -> std::io::Result<()> {
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "clone_file_pristine is only supported on macOS",
    ))
}

pub async fn create_symlink(target: &Path, dst: &Path) -> Result<(), Error> {
    if target.is_dir() {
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
pub async fn ensure_dir_writable_mode(_dir: &Path) -> Result<(), Error> {
    Ok(())
}

/// Clears `FILE_ATTRIBUTE_READONLY` on `path`.
#[allow(clippy::permissions_set_readonly_false)]
pub async fn set_dir_writable(path: &Path, metadata: &Metadata) -> Result<(), Error> {
    let mut perms = metadata.permissions();
    perms.set_readonly(false);
    tokio::fs::set_permissions(path, perms)
        .await
        .err_tip(|| format!("Failed to set permissions for: {}", path.display()))
}

/// Marks a cache-tree file read-only via `FILE_ATTRIBUTE_READONLY`.
pub async fn set_file_readonly_for_cache(path: &Path, metadata: &Metadata) -> Result<(), Error> {
    let mut perms = metadata.permissions();
    perms.set_readonly(true);
    tokio::fs::set_permissions(path, perms)
        .await
        .err_tip(|| format!("Failed to set permissions for: {}", path.display()))
}

/// Windows has no Unix mode bits to apply to a zero-byte input file.
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn set_empty_input_file_mode(_path: &Path, _executable: bool) -> Result<(), Error> {
    Ok(())
}

/// Windows has no Unix execute/read-only permission bits to stamp on individual
/// CAS blobs or private copies.
pub async fn set_file_mode_readonly(_path: &Path, _executable: bool) -> Result<(), Error> {
    Ok(())
}

/// Blocking counterpart to [`set_file_mode_readonly`].
pub const fn set_file_mode_readonly_sync(_path: &Path, _executable: bool) -> std::io::Result<()> {
    Ok(())
}

/// Stock recursive removal on Windows.
pub fn remove_dir_all(path: &Path) -> Result<(), Error> {
    std::fs::remove_dir_all(path)?;
    Ok(())
}
