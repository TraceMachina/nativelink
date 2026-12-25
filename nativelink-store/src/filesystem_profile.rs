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

//! Filesystem capability profiles for [`crate::filesystem_store::FilesystemStore`].
//!
//! Resolves a [`FilesystemSpec`] plus optional OS probe metadata
//! ([`FilesystemInfo`]) into concrete I/O, durability, sharding, and
//! compatibility settings tailored for local block disks, `tmpfs`, parallel HPC
//! filesystems (Lustre, `CephFS`, `GPFS`, `BeeGFS`, WEKA), and network/FUSE
//! mounts (NFS, SMB, FUSE).

use core::fmt;
use core::time::Duration;

use nativelink_config::stores::{FilesystemSpec, FilesystemSyncMode, FilesystemType};
use nativelink_error::{Error, make_input_err};
use nativelink_util::fs::{DetectedFilesystem, FilesystemInfo};

/// Default read buffer size for local block filesystems and `tmpfs` (32 KiB).
pub const DEFAULT_READ_BUFF_SIZE: usize = 32 * 1024;

/// Maximum supported two-hex-character hash-prefix directory sharding depth.
///
/// - `0`: flat (`d2/<key>`)
/// - `1`: 256 buckets (`d2/<ab>/<key>`)
/// - `2`: 65,536 buckets (`d2/<ab>/<cd>/<key>`)
pub const MAX_DIRECTORY_SHARDING_DEPTH: u8 = 2;

/// Concrete durability sync mode after resolving [`FilesystemSyncMode::Auto`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ResolvedSyncMode {
    /// Flush both file data and metadata (`sync_all` or coalesced
    /// `F_FULLFSYNC` on macOS).
    Full,
    /// Flush file data only (`sync_data` / `fdatasync`).
    Data,
    /// Skip explicit `fsync` / `fdatasync` calls.
    None,
}

impl ResolvedSyncMode {
    /// Canonical lowercase label for logs and metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Data => "data",
            Self::None => "none",
        }
    }
}

impl fmt::Display for ResolvedSyncMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Concrete filesystem profile family after resolving [`FilesystemType::Auto`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ResolvedFilesystemType {
    Local,
    Tmpfs,
    Lustre,
    Nfs,
    CephFs,
    Gpfs,
    BeeGfs,
    Weka,
    Fuse,
    Smb,
}

impl ResolvedFilesystemType {
    /// Canonical lowercase label matching config `filesystem_type` values.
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
        }
    }

    const fn from_detected(detected: DetectedFilesystem) -> Self {
        match detected {
            DetectedFilesystem::Local | DetectedFilesystem::Unknown => Self::Local,
            DetectedFilesystem::Tmpfs => Self::Tmpfs,
            DetectedFilesystem::Lustre => Self::Lustre,
            DetectedFilesystem::Nfs => Self::Nfs,
            DetectedFilesystem::CephFs => Self::CephFs,
            DetectedFilesystem::Gpfs => Self::Gpfs,
            DetectedFilesystem::BeeGfs => Self::BeeGfs,
            DetectedFilesystem::Weka => Self::Weka,
            DetectedFilesystem::Fuse => Self::Fuse,
            DetectedFilesystem::Smb => Self::Smb,
        }
    }
}

impl fmt::Display for ResolvedFilesystemType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolved runtime behavior for a [`crate::filesystem_store::FilesystemStore`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResolvedFilesystemProfile {
    /// Active filesystem profile family.
    pub effective_type: ResolvedFilesystemType,
    /// Raw filesystem family reported by the OS probe (or `Unknown` if unavailable).
    pub detected: DetectedFilesystem,
    /// Effective durability sync mode for blob writes and executable publishing.
    pub sync_mode: ResolvedSyncMode,
    /// Effective read buffer size in bytes.
    pub read_buffer_size: usize,
    /// Hash-prefix directory sharding depth under `content_path` (`0`, `1`, or `2`).
    pub directory_sharding_depth: u8,
    /// Hash-prefix directory sharding depth under `temp_path` (`0` or `1`).
    pub temp_sharding_depth: u8,
    /// Hash-prefix directory sharding depth under `{content_path}.exec` (`0` or `1`).
    pub exec_sharding_depth: u8,
    /// Maximum concurrent metadata operations during startup content scans.
    pub metadata_scan_concurrency: usize,
    /// Timeout for store health checks.
    pub health_check_timeout: Duration,
    /// Skip `.nfs*` silly-rename placeholders during scans and temp pruning.
    pub ignore_nfs_silly_renames: bool,
    /// Treat `chmod` (`Unsupported` / `PermissionDenied`) failures as non-fatal.
    pub tolerant_chmod: bool,
    /// Multi-node shared-mount mode.
    pub shared_storage: bool,
}

#[derive(Clone, Copy)]
struct ProfileDefaults {
    sync_mode: ResolvedSyncMode,
    read_buffer_size: usize,
    directory_sharding_depth: u8,
    metadata_scan_concurrency: usize,
    health_check_timeout: Duration,
    ignore_nfs_silly_renames: bool,
    tolerant_chmod: bool,
}

const fn defaults_for(kind: ResolvedFilesystemType) -> ProfileDefaults {
    match kind {
        ResolvedFilesystemType::Local => ProfileDefaults {
            sync_mode: ResolvedSyncMode::Full,
            read_buffer_size: DEFAULT_READ_BUFF_SIZE,
            directory_sharding_depth: 0,
            metadata_scan_concurrency: 200,
            health_check_timeout: Duration::from_secs(2),
            ignore_nfs_silly_renames: false,
            tolerant_chmod: false,
        },
        ResolvedFilesystemType::Tmpfs => ProfileDefaults {
            sync_mode: ResolvedSyncMode::None,
            read_buffer_size: DEFAULT_READ_BUFF_SIZE,
            directory_sharding_depth: 0,
            metadata_scan_concurrency: 200,
            health_check_timeout: Duration::from_secs(2),
            ignore_nfs_silly_renames: false,
            tolerant_chmod: false,
        },
        ResolvedFilesystemType::Lustre => ProfileDefaults {
            sync_mode: ResolvedSyncMode::Data,
            read_buffer_size: 1024 * 1024,
            directory_sharding_depth: 1,
            metadata_scan_concurrency: 32,
            health_check_timeout: Duration::from_secs(5),
            ignore_nfs_silly_renames: false,
            tolerant_chmod: true,
        },
        ResolvedFilesystemType::Nfs => ProfileDefaults {
            sync_mode: ResolvedSyncMode::None,
            read_buffer_size: 1024 * 1024,
            directory_sharding_depth: 1,
            metadata_scan_concurrency: 64,
            health_check_timeout: Duration::from_secs(5),
            ignore_nfs_silly_renames: true,
            tolerant_chmod: true,
        },
        ResolvedFilesystemType::CephFs
        | ResolvedFilesystemType::Gpfs
        | ResolvedFilesystemType::BeeGfs => ProfileDefaults {
            sync_mode: ResolvedSyncMode::Data,
            read_buffer_size: 1024 * 1024,
            directory_sharding_depth: 1,
            metadata_scan_concurrency: 64,
            health_check_timeout: Duration::from_secs(5),
            ignore_nfs_silly_renames: false,
            tolerant_chmod: true,
        },
        ResolvedFilesystemType::Weka => ProfileDefaults {
            sync_mode: ResolvedSyncMode::Data,
            read_buffer_size: 512 * 1024,
            directory_sharding_depth: 1,
            metadata_scan_concurrency: 128,
            health_check_timeout: Duration::from_secs(5),
            ignore_nfs_silly_renames: false,
            tolerant_chmod: true,
        },
        ResolvedFilesystemType::Fuse => ProfileDefaults {
            sync_mode: ResolvedSyncMode::Data,
            read_buffer_size: 512 * 1024,
            directory_sharding_depth: 1,
            metadata_scan_concurrency: 32,
            health_check_timeout: Duration::from_secs(5),
            ignore_nfs_silly_renames: false,
            tolerant_chmod: true,
        },
        ResolvedFilesystemType::Smb => ProfileDefaults {
            sync_mode: ResolvedSyncMode::Data,
            read_buffer_size: 256 * 1024,
            directory_sharding_depth: 1,
            metadata_scan_concurrency: 32,
            health_check_timeout: Duration::from_secs(5),
            ignore_nfs_silly_renames: false,
            tolerant_chmod: true,
        },
    }
}

/// Validates static [`FilesystemSpec`] bounds before creating directories.
pub fn validate_filesystem_spec(spec: &FilesystemSpec) -> Result<(), Error> {
    if let Some(depth) = spec.directory_sharding_depth
        && depth > MAX_DIRECTORY_SHARDING_DEPTH
    {
        return Err(make_input_err!(
            "directory_sharding_depth must be between 0 and {MAX_DIRECTORY_SHARDING_DEPTH}, got {depth}"
        ));
    }
    Ok(())
}

/// Resolves a [`FilesystemSpec`] and optional [`FilesystemInfo`] probe into a
/// validated [`ResolvedFilesystemProfile`].
pub fn resolve_filesystem_profile(
    spec: &FilesystemSpec,
    probed: Option<FilesystemInfo>,
) -> Result<ResolvedFilesystemProfile, Error> {
    validate_filesystem_spec(spec)?;

    let detected = probed.map_or(DetectedFilesystem::Unknown, |info| info.kind);
    let effective_type = match spec.filesystem_type {
        FilesystemType::Auto => ResolvedFilesystemType::from_detected(detected),
        FilesystemType::Local => ResolvedFilesystemType::Local,
        FilesystemType::Tmpfs => ResolvedFilesystemType::Tmpfs,
        FilesystemType::Lustre => ResolvedFilesystemType::Lustre,
        FilesystemType::Nfs => ResolvedFilesystemType::Nfs,
        FilesystemType::CephFs => ResolvedFilesystemType::CephFs,
        FilesystemType::Gpfs => ResolvedFilesystemType::Gpfs,
        FilesystemType::BeeGfs => ResolvedFilesystemType::BeeGfs,
        FilesystemType::Weka => ResolvedFilesystemType::Weka,
        FilesystemType::Fuse => ResolvedFilesystemType::Fuse,
        FilesystemType::Smb => ResolvedFilesystemType::Smb,
    };

    let defaults = defaults_for(effective_type);
    let sync_mode = match spec.sync_mode {
        FilesystemSyncMode::Auto => defaults.sync_mode,
        FilesystemSyncMode::Full => ResolvedSyncMode::Full,
        FilesystemSyncMode::Data => ResolvedSyncMode::Data,
        FilesystemSyncMode::None => ResolvedSyncMode::None,
    };
    let read_buffer_size = if spec.read_buffer_size == 0 {
        defaults.read_buffer_size
    } else {
        spec.read_buffer_size as usize
    };
    let directory_sharding_depth = spec
        .directory_sharding_depth
        .unwrap_or(defaults.directory_sharding_depth);

    Ok(ResolvedFilesystemProfile {
        effective_type,
        detected,
        sync_mode,
        read_buffer_size,
        directory_sharding_depth,
        temp_sharding_depth: directory_sharding_depth.min(1),
        exec_sharding_depth: directory_sharding_depth.min(1),
        metadata_scan_concurrency: defaults.metadata_scan_concurrency,
        health_check_timeout: defaults.health_check_timeout,
        ignore_nfs_silly_renames: defaults.ignore_nfs_silly_renames,
        tolerant_chmod: defaults.tolerant_chmod,
        shared_storage: spec.shared_storage,
    })
}

/// Returns `true` if `file_name` is a filesystem-internal or NFS silly-rename
/// entry that startup scans and temp pruning must leave untouched.
#[must_use]
pub fn is_ignored_special_entry(file_name: &str, ignore_nfs_silly_renames: bool) -> bool {
    if matches!(
        file_name,
        ".lustre" | ".snapshot" | ".snapshots" | ".zfs" | "lost+found" | ".DS_Store"
    ) {
        return true;
    }
    ignore_nfs_silly_renames && file_name.starts_with(".nfs")
}

/// Returns `true` if `name` is a two-lowercase-hex-character shard bucket
/// directory (`"00"`..=`"ff"`).
#[must_use]
pub fn is_hex_shard_dir(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 2
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use nativelink_config::stores::{FilesystemSpec, FilesystemSyncMode, FilesystemType};
    use nativelink_error::Code;
    use nativelink_util::fs::{DetectedFilesystem, FilesystemInfo};

    use super::{
        DEFAULT_READ_BUFF_SIZE, ResolvedFilesystemType, ResolvedSyncMode, is_hex_shard_dir,
        is_ignored_special_entry, resolve_filesystem_profile,
    };

    fn probed(kind: DetectedFilesystem) -> FilesystemInfo {
        FilesystemInfo {
            kind,
            fs_magic: None,
            block_size: Some(4096),
            optimal_io_size: Some(1024 * 1024),
            device_id: Some(1),
        }
    }

    #[test]
    fn default_spec_stays_local_even_on_non_local_mounts() {
        let spec = FilesystemSpec::default();
        assert_eq!(spec.filesystem_type, FilesystemType::Local);

        for detected in [
            DetectedFilesystem::Local,
            DetectedFilesystem::Tmpfs,
            DetectedFilesystem::Lustre,
            DetectedFilesystem::Nfs,
            DetectedFilesystem::CephFs,
            DetectedFilesystem::Gpfs,
            DetectedFilesystem::BeeGfs,
            DetectedFilesystem::Weka,
            DetectedFilesystem::Fuse,
            DetectedFilesystem::Smb,
            DetectedFilesystem::Unknown,
        ] {
            let profile = resolve_filesystem_profile(&spec, Some(probed(detected))).unwrap();
            assert_eq!(profile.effective_type, ResolvedFilesystemType::Local);
            assert_eq!(profile.sync_mode, ResolvedSyncMode::Full);
            assert_eq!(profile.read_buffer_size, DEFAULT_READ_BUFF_SIZE);
            assert_eq!(profile.directory_sharding_depth, 0);
            assert!(!profile.tolerant_chmod);
            assert!(!profile.ignore_nfs_silly_renames);
            assert!(!profile.shared_storage);
        }
    }

    #[test]
    fn auto_detects_each_filesystem_family() {
        let spec = FilesystemSpec {
            filesystem_type: FilesystemType::Auto,
            ..Default::default()
        };

        let local =
            resolve_filesystem_profile(&spec, Some(probed(DetectedFilesystem::Local))).unwrap();
        assert_eq!(local.effective_type, ResolvedFilesystemType::Local);
        assert_eq!(local.sync_mode, ResolvedSyncMode::Full);
        assert_eq!(local.read_buffer_size, DEFAULT_READ_BUFF_SIZE);
        assert_eq!(local.directory_sharding_depth, 0);
        assert!(!local.tolerant_chmod);
        assert!(!local.ignore_nfs_silly_renames);

        let lustre =
            resolve_filesystem_profile(&spec, Some(probed(DetectedFilesystem::Lustre))).unwrap();
        assert_eq!(lustre.effective_type, ResolvedFilesystemType::Lustre);
        assert_eq!(lustre.sync_mode, ResolvedSyncMode::Data);
        assert_eq!(lustre.read_buffer_size, 1024 * 1024);
        assert_eq!(lustre.directory_sharding_depth, 1);
        assert_eq!(lustre.temp_sharding_depth, 1);
        assert_eq!(lustre.exec_sharding_depth, 1);
        assert_eq!(lustre.metadata_scan_concurrency, 32);
        assert!(lustre.tolerant_chmod);
        assert!(!lustre.ignore_nfs_silly_renames);

        let nfs = resolve_filesystem_profile(&spec, Some(probed(DetectedFilesystem::Nfs))).unwrap();
        assert_eq!(nfs.effective_type, ResolvedFilesystemType::Nfs);
        assert_eq!(nfs.sync_mode, ResolvedSyncMode::None);
        assert_eq!(nfs.read_buffer_size, 1024 * 1024);
        assert_eq!(nfs.directory_sharding_depth, 1);
        assert!(nfs.ignore_nfs_silly_renames);
        assert!(nfs.tolerant_chmod);

        let tmpfs =
            resolve_filesystem_profile(&spec, Some(probed(DetectedFilesystem::Tmpfs))).unwrap();
        assert_eq!(tmpfs.effective_type, ResolvedFilesystemType::Tmpfs);
        assert_eq!(tmpfs.sync_mode, ResolvedSyncMode::None);
        assert_eq!(tmpfs.directory_sharding_depth, 0);
        assert_eq!(tmpfs.read_buffer_size, DEFAULT_READ_BUFF_SIZE);

        let unknown = resolve_filesystem_profile(&spec, None).unwrap();
        assert_eq!(unknown.effective_type, ResolvedFilesystemType::Local);
        assert_eq!(unknown.detected, DetectedFilesystem::Unknown);
        assert_eq!(unknown.sync_mode, ResolvedSyncMode::Full);
    }

    #[test]
    fn explicit_overrides_win_over_profile_defaults() {
        let spec = FilesystemSpec {
            filesystem_type: FilesystemType::Lustre,
            sync_mode: FilesystemSyncMode::Full,
            read_buffer_size: 64 * 1024,
            directory_sharding_depth: Some(2),
            shared_storage: true,
            ..Default::default()
        };
        let profile =
            resolve_filesystem_profile(&spec, Some(probed(DetectedFilesystem::Local))).unwrap();
        assert_eq!(profile.effective_type, ResolvedFilesystemType::Lustre);
        assert_eq!(profile.detected, DetectedFilesystem::Local);
        assert_eq!(profile.sync_mode, ResolvedSyncMode::Full);
        assert_eq!(profile.read_buffer_size, 64 * 1024);
        assert_eq!(profile.directory_sharding_depth, 2);
        assert_eq!(profile.temp_sharding_depth, 1);
        assert_eq!(profile.exec_sharding_depth, 1);
        assert!(profile.shared_storage);
    }

    #[test]
    fn rejects_invalid_sharding_depth() {
        let spec = FilesystemSpec {
            directory_sharding_depth: Some(3),
            ..Default::default()
        };
        let err = resolve_filesystem_profile(&spec, None).unwrap_err();
        assert_eq!(err.code, Code::InvalidArgument);
    }

    #[test]
    fn special_entry_and_hex_shard_predicates() {
        assert!(is_ignored_special_entry(".lustre", false));
        assert!(is_ignored_special_entry(".snapshot", false));
        assert!(is_ignored_special_entry(".snapshots", false));
        assert!(is_ignored_special_entry(".zfs", false));
        assert!(is_ignored_special_entry("lost+found", false));
        assert!(is_ignored_special_entry(".DS_Store", false));
        assert!(!is_ignored_special_entry(".nfs000001", false));
        assert!(is_ignored_special_entry(".nfs000001", true));
        assert!(!is_ignored_special_entry("deadbeef-1", true));

        assert!(is_hex_shard_dir("00"));
        assert!(is_hex_shard_dir("ab"));
        assert!(is_hex_shard_dir("ff"));
        assert!(!is_hex_shard_dir("AB"));
        assert!(!is_hex_shard_dir("a"));
        assert!(!is_hex_shard_dir("abc"));
        assert!(!is_hex_shard_dir("zz"));
    }
}
