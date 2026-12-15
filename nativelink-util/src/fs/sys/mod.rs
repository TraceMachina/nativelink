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

//! OS-specific filesystem primitives and capability flags.
//!
//! High-level modules (`fs`, `fs_util`, `FilesystemStore`, `DirectoryCache`)
//! call into this layer instead of branching on inline `#[cfg(target_os = ...)]`
//! blocks or calling `libc` / Win32 APIs directly. This is the only place that
//! selects a platform: `linux`, `macos` and `windows` each define the whole
//! surface, and `unix` holds the helpers Linux and macOS share.

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("nativelink supports Linux, macOS and Windows");

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use linux::*;
#[cfg(target_os = "linux")]
pub use linux::{
    CodeDigestCache, CodeFileCollector, CodeFileList, clone_file_pristine,
    relink_cloned_code_files, set_freebind,
};
#[cfg(target_os = "macos")]
pub(crate) use macos::*;
#[cfg(target_os = "macos")]
pub use macos::{
    CodeDigestCache, CodeFileCollector, CodeFileList, clone_file_pristine, file_metadata_for_tests,
    relink_cloned_code_files, set_freebind,
};
#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
pub(crate) use windows::*;
#[cfg(windows)]
pub use windows::{
    CodeDigestCache, CodeFileCollector, CodeFileList, clone_file_pristine,
    relink_cloned_code_files, set_freebind,
};

/// Whether the host platform supports copy-on-write cloning (`clonefile(2)` on
/// APFS). Callers can gate startup probes and warnings on this constant instead
/// of scattering `#[cfg(target_os = "macos")]`.
pub const SUPPORTS_CLONEFILE: bool = cfg!(target_os = "macos");

/// Whether newly materialized zero-byte input files should be explicitly
/// `chmod`'d to read-only (`0o444`/`0o555`). Currently enabled on macOS only.
/// Other Unix hosts leave non-executable empty files at the mode from
/// `fs::write` and only chmod an executable one to `0o755`.
pub const LOCK_EMPTY_INPUT_FILES: bool = cfg!(target_os = "macos");

/// Whether a Mach-O main executable is stored apart from the shared
/// executable variant, because callers clone it per action instead of
/// hardlinking one inode. Enabled on macOS only.
pub const SEPARATES_MAIN_EXECUTABLES: bool = cfg!(target_os = "macos");
