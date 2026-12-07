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

use std::fs::{Metadata, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use nativelink_error::{Error, ResultExt};
use tracing::debug;
use walkdir::WalkDir;

#[cfg(target_os = "linux")]
pub(crate) use super::linux::advise_dontneed;
#[cfg(target_os = "linux")]
pub use super::linux::set_freebind;
#[cfg(target_os = "macos")]
pub(crate) use super::macos::try_clone_dir_tree;
#[cfg(target_os = "macos")]
pub use super::macos::{clone_file_pristine, file_metadata_for_tests};

#[cfg(not(target_os = "linux"))]
pub(crate) const fn advise_dontneed(_file: &tokio::fs::File) {
    // No-op: posix_fadvise is not available on non-Linux Unix targets.
}

#[cfg(not(target_os = "linux"))]
pub const fn set_freebind<F>(_socket: &F) -> Result<(), std::io::Error> {
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::unnecessary_wraps)]
pub(crate) async fn try_clone_dir_tree(_src_dir: &Path, _dst_dir: &Path) -> Result<bool, Error> {
    Ok(false)
}

#[cfg(not(target_os = "macos"))]
pub async fn clone_file_pristine(_src: &Path, _dst: &Path, _mode: u32) -> std::io::Result<()> {
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "clone_file_pristine is only supported on macOS",
    ))
}

pub(crate) async fn create_symlink(target: &Path, dst: &Path) -> Result<(), Error> {
    tokio::fs::symlink(target, dst).await.map_err(Into::into)
}

/// Whether `file` must be stored as its own inode rather than hardlinked.
///
/// macOS does this for a Mach-O main executable, which callers then clone per
/// action. Every other file, and every other Unix host, shares one inode.
#[cfg(target_os = "macos")]
pub(crate) fn requires_private_executable_inode(
    file: &mut (impl std::io::Read + std::io::Seek),
) -> std::io::Result<bool> {
    super::mach_o::is_main_executable(file)
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::unnecessary_wraps)]
pub(crate) const fn requires_private_executable_inode(
    _file: &mut (impl std::io::Read + std::io::Seek),
) -> std::io::Result<bool> {
    Ok(false)
}

/// Makes `dst` a new file with `src`'s bytes and its own inode. On macOS that
/// is an APFS clone, copied when the volume cannot clone. Elsewhere it is a
/// copy.
pub(crate) fn clone_file_blocking(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        super::macos::clone_file_blocking(src, dst)
    }
    #[cfg(not(target_os = "macos"))]
    {
        crate::fs::copy_to_new_file(src, dst)
    }
}

/// Sets `dir` to mode `0o755` so it is writable regardless of process umask.
pub(crate) async fn ensure_dir_writable_mode(dir: &Path) -> Result<(), Error> {
    tokio::fs::set_permissions(dir, Permissions::from_mode(0o755))
        .await
        .err_tip(|| format!("Failed to set directory mode: {}", dir.display()))
}

/// Makes `path` (which must be a directory) writable (`0o755`).
pub(crate) async fn set_dir_writable(path: &Path, metadata: &Metadata) -> Result<(), Error> {
    let mut perms = metadata.permissions();
    perms.set_mode(0o755);
    tokio::fs::set_permissions(path, perms)
        .await
        .err_tip(|| format!("Failed to set permissions for: {}", path.display()))
}

/// Locks a cache-tree file read-only at `0o555` so the execute bit survives on
/// cached executables while keeping the write bit cleared.
pub(crate) async fn set_file_readonly_for_cache(
    path: &Path,
    metadata: &Metadata,
) -> Result<(), Error> {
    let mut perms = metadata.permissions();
    perms.set_mode(0o555);
    tokio::fs::set_permissions(path, perms)
        .await
        .err_tip(|| format!("Failed to set permissions for: {}", path.display()))
}

/// Mode for a newly written zero-byte input file.
///
/// macOS locks it read-only (`0o555` if `executable`, else `0o444`). Other
/// Unix hosts leave a non-executable file at the mode from `fs::write` and
/// set an executable one to `0o755` so an empty wrapper script can exec
/// while staying owner-writable.
pub(crate) async fn set_empty_input_file_mode(path: &Path, executable: bool) -> Result<(), Error> {
    // `#[cfg]` rather than `if cfg!`: each branch is dead on the other OS, and
    // `-Wunused` rejects that unreachable code.
    #[cfg(target_os = "macos")]
    {
        set_file_mode_readonly(path, executable).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        if executable {
            crate::fs::set_permissions(path, Permissions::from_mode(0o755))
                .await
                .err_tip(|| format!("Failed to set permissions for: {}", path.display()))?;
        }
        Ok(())
    }
}

/// Sets a private file read-only: `0o555` if `executable`, else `0o444`.
pub(crate) async fn set_file_mode_readonly(path: &Path, executable: bool) -> Result<(), Error> {
    let mode = if executable { 0o555 } else { 0o444 };
    crate::fs::set_permissions(path, Permissions::from_mode(mode))
        .await
        .err_tip(|| format!("Failed to set permissions for: {}", path.display()))
}

/// Blocking counterpart to [`set_file_mode_readonly`] for `spawn_blocking`
/// call sites.
pub(crate) fn set_file_mode_readonly_sync(path: &Path, executable: bool) -> std::io::Result<()> {
    let mode = if executable { 0o555 } else { 0o444 };
    std::fs::set_permissions(path, Permissions::from_mode(mode))
}

/// Removes `path` recursively, repairing read-only directory modes (`0o700`)
/// without touching file permissions so shared CAS-hardlinked inodes are never
/// mutated.
pub(crate) fn remove_dir_all(path: &Path) -> Result<(), Error> {
    for entry in WalkDir::new(path) {
        let Ok(entry) = &entry else {
            debug!(?entry, "Can't get entry, assuming already deleted");
            continue;
        };
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            match std::fs::remove_dir_all(entry.path()) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    std::fs::set_permissions(entry.path(), Permissions::from_mode(0o700)).err_tip(
                        || format!("Setting permissions for {}", entry.path().display()),
                    )?;
                }
                e @ Err(_) => e.err_tip(|| format!("Removing {}", entry.path().display()))?,
            }
        }
    }

    match std::fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        e @ Err(_) => {
            e.err_tip(|| format!("Removing {} after permissions fixes", path.display()))?;
        }
    }
    Ok(())
}
