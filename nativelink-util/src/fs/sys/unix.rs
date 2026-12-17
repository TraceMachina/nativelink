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

pub(crate) async fn create_symlink(target: &Path, dst: &Path) -> Result<(), Error> {
    tokio::fs::symlink(target, dst).await.map_err(Into::into)
}

/// Sets `dir` to mode `0o755` so it is writable regardless of process umask.
pub(crate) async fn ensure_dir_writable_mode(dir: &Path) -> Result<(), Error> {
    tokio::fs::set_permissions(dir, Permissions::from_mode(0o755))
        .await
        .err_tip(|| format!("Failed to set directory mode: {}", dir.display()))
}

/// Makes `dir` read-only (`0o555`) so a sealed cache entry cannot gain or lose
/// names. File modes are left alone.
pub(crate) async fn set_dir_readonly(dir: &Path) -> Result<(), Error> {
    tokio::fs::set_permissions(dir, Permissions::from_mode(0o555))
        .await
        .err_tip(|| format!("Failed to seal directory: {}", dir.display()))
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

/// Removes `path` recursively, clearing `UF_IMMUTABLE` where set and repairing
/// read-only directory modes (`0o700`) without touching non-immutable file
/// permissions so shared CAS-hardlinked inodes are never mutated.
pub(crate) fn remove_dir_all(path: &Path) -> Result<(), Error> {
    for entry in WalkDir::new(path) {
        let Ok(entry) = &entry else {
            debug!(?entry, "Can't get entry, assuming already deleted");
            continue;
        };
        if !entry.file_type().is_symlink() {
            super::clear_immutable_sync(entry.path())
                .err_tip(|| format!("Clearing immutable flag for {}", entry.path().display()))?;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err)
                if err
                    .io_error()
                    .is_some_and(|io_err| io_err.kind() == ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(err) => return Err(err.into()),
        };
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
