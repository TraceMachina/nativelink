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
use std::io::{Read, Seek, SeekFrom};
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use nativelink_error::{Error, ResultExt};
use tokio::fs;
use tracing::debug;

/// Attempts to materialize `src_dir` to `dst_dir` in O(1) using APFS
/// `clonefile(2)`.
///
/// Returns `Ok(true)` if `clonefile(2)` succeeded (with `dst_dir` root
/// guaranteed writable at `0o755`), or `Ok(false)` if `clonefile(2)` failed
/// and the caller should fall back to a per-file hardlink walk.
pub(crate) async fn try_clone_dir_tree(src_dir: &Path, dst_dir: &Path) -> Result<bool, Error> {
    // clonefile(2) requires dst's parent to exist but dst itself must NOT
    // exist. Make sure the parent is present without creating dst.
    if let Some(parent) = dst_dir.parent() {
        fs::create_dir_all(parent).await.err_tip(|| {
            format!(
                "Failed to create parent of destination: {}",
                parent.display()
            )
        })?;
    }

    match try_clonefile(src_dir, dst_dir).await {
        Ok(()) => {
            // `clonefile(2)` copies the source's modes verbatim. A directory
            // cache entry locked down by `set_readonly_recursive` already has
            // writable directories (0o755) and read-only files (0o555), so the
            // clone is immediately usable. The root is still chmod'd here as a
            // defensive guarantee for callers that pass a source whose root was
            // not pre-marked writable.
            super::unix::ensure_dir_writable_mode(dst_dir)
                .await
                .err_tip(|| "Failed to chmod cloned tree root")?;
            Ok(true)
        }
        Err(e) => {
            debug!(
                src = %src_dir.display(),
                dst = %dst_dir.display(),
                error = %e,
                "clonefile failed, falling back to per-file hardlinks"
            );
            // clonefile(2) is atomic — on failure dst should not exist —
            // but be defensive in case a partial tree was left behind.
            let _cleanup = fs::remove_dir_all(dst_dir).await;
            Ok(false)
        }
    }
}

/// Recursively clones a directory tree using APFS `clonefile(2)`. On success
/// the destination shares data blocks with the source via copy-on-write; the
/// operation is O(1) in tree size regardless of file count.
async fn try_clonefile(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_c = path_to_cstring(src)?;
    let dst_c = path_to_cstring(dst)?;
    crate::spawn_blocking!("clonefile", move || clonefile_nofollow(&src_c, &dst_c))
        .await
        .map_err(std::io::Error::other)?
}

fn path_to_cstring(path: &Path) -> std::io::Result<std::ffi::CString> {
    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path contains interior NUL byte: {}", path.display()),
        )
    })
}

/// Locks a newly written zero-byte input file read-only: `0o555` if
/// `executable`, else `0o444`.
pub(crate) async fn set_empty_input_file_mode(path: &Path, executable: bool) -> Result<(), Error> {
    super::unix::set_file_mode_readonly(path, executable).await
}

/// Sets `UF_IMMUTABLE` on `path` (regular file or directory, never following
/// symlinks) so `touch`, `utimensat`, `chmod`, rename and writes fail with
/// `EPERM` without moving `ctime`.
pub(crate) async fn set_immutable(path: &Path) -> Result<(), Error> {
    let path = path.to_path_buf();
    let display = path.display().to_string();
    crate::spawn_blocking!("set_immutable", move || set_immutable_sync(&path))
        .await
        .err_tip(|| format!("Joining set_immutable for {display}"))?
        .err_tip(|| format!("Setting UF_IMMUTABLE on {display}"))
}

/// Clears `UF_IMMUTABLE` on `path` when set (never following symlinks, and
/// leaving entries without `UF_IMMUTABLE` untouched).
pub(crate) async fn clear_immutable(path: &Path) -> Result<(), Error> {
    let path = path.to_path_buf();
    let display = path.display().to_string();
    crate::spawn_blocking!("clear_immutable", move || clear_immutable_sync(&path))
        .await
        .err_tip(|| format!("Joining clear_immutable for {display}"))?
        .err_tip(|| format!("Clearing UF_IMMUTABLE on {display}"))
}

fn set_immutable_sync(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    let flags = metadata.st_flags();
    if flags & libc::UF_IMMUTABLE != 0 {
        return Ok(());
    }
    let path_c = path_to_cstring(path)?;
    // SAFETY: `path_c` is a NUL-terminated C string that outlives the call.
    let res = unsafe { libc::chflags(path_c.as_ptr(), flags | libc::UF_IMMUTABLE) };
    if res == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub(crate) fn clear_immutable_sync(path: &Path) -> std::io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    let flags = metadata.st_flags();
    if flags & libc::UF_IMMUTABLE == 0 {
        return Ok(());
    }
    let path_c = path_to_cstring(path)?;
    // SAFETY: `path_c` is a NUL-terminated C string that outlives the call.
    let res = unsafe { libc::chflags(path_c.as_ptr(), flags & !libc::UF_IMMUTABLE) };
    if res == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// No `posix_fadvise`; the page cache is left alone.
pub(crate) const fn advise_dontneed(_file: &fs::File) {}

/// No `IP_FREEBIND`; binding needs the address to exist.
pub const fn set_freebind<F>(_socket: &F) -> Result<(), std::io::Error> {
    Ok(())
}

/// Makes `dst` a new file with `src`'s bytes and its own inode: an APFS
/// `clonefile(2)` with no flags, or a copy when the volume cannot clone
/// (`ENOTSUP`). An existing `dst` is an error.
pub(crate) fn clone_file_blocking(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_c = path_to_cstring(src)?;
    let dst_c = path_to_cstring(dst)?;
    match clonefile(&src_c, &dst_c, 0) {
        Err(err) if err.raw_os_error() == Some(libc::ENOTSUP) => {
            crate::fs::copy_to_new_file(src, dst)
        }
        result => result,
    }
}

/// Blocking `clonefile(src, dst, CLONE_NOFOLLOW)`. `dst` must not exist; the
/// call is atomic, so a failure leaves no `dst` behind.
fn clonefile_nofollow(src: &core::ffi::CStr, dst: &core::ffi::CStr) -> std::io::Result<()> {
    // From <sys/clonefile.h>: don't follow symlinks at the top level. Symlinks
    // *within* the cloned tree are cloned as symlinks regardless. The `libc`
    // crate exposes `clonefile` but not this flag constant.
    const CLONE_NOFOLLOW: u32 = 0x0001;
    clonefile(src, dst, CLONE_NOFOLLOW)
}

/// `clonefile(2)`, with `flags` from `<sys/clonefile.h>`.
fn clonefile(src: &core::ffi::CStr, dst: &core::ffi::CStr, flags: u32) -> std::io::Result<()> {
    // SAFETY: both arguments are NUL-terminated strings that outlive the call.
    let res = unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), flags) };
    if res == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Gives `dst` a private inode holding the bytes of the regular file `src`
/// without reading or writing them: an APFS `clonefile(2)` clone of `src`,
/// `chmod`'d to `mode`. Unlike a hardlink the clone has its own inode, so
/// neither the `chmod` nor any later write to `dst` can reach `src`; its data
/// blocks are shared copy-on-write.
///
/// A clone also inherits what a byte copy would not: the source's extended
/// attributes and BSD file flags (`chflags(2)`). The clone is therefore
/// inspected before it is kept, and it is kept only if it is a regular file
/// with no file flags and no extended attributes (other than the
/// kernel-assigned `com.apple.provenance`, which a file the same process
/// writes carries as well). ACLs need no check: without `CLONE_ACL` the
/// clone does not take the source's ACL but inherits the target
/// directory's, exactly as the byte copy would. The check runs on the
/// clone, not on `src`: the clone is a private snapshot, so what is checked
/// is exactly what is kept and nothing can change between the check and the
/// use. A source that already carries file flags is refused before it is
/// cloned, since a clone carrying a system flag such as `SF_IMMUTABLE` is
/// one a non-root process could not remove again.
pub async fn clone_file_pristine(src: &Path, dst: &Path, mode: u32) -> std::io::Result<()> {
    let src_c = path_to_cstring(src)?;
    let dst_c = path_to_cstring(dst)?;
    let dst = dst.to_path_buf();
    let src = src.to_path_buf();
    crate::spawn_blocking!("clone_file_pristine", move || {
        check_no_file_flags(&std::fs::symlink_metadata(&src)?, "source")?;
        clonefile_nofollow(&src_c, &dst_c)?;
        let Err(rejected) = check_clone_is_pristine(&dst, &dst_c)
            .and_then(|()| std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(mode)))
        else {
            return Ok(());
        };
        // A flag set on the source after the check above would stop the
        // unlink. Only a regular file is touched: `chflags` follows symlinks.
        if std::fs::symlink_metadata(&dst).is_ok_and(|m| m.is_file()) {
            // SAFETY: `dst_c` is a NUL-terminated C string that outlives
            // the call.
            unsafe { libc::chflags(dst_c.as_ptr(), 0) };
        }
        match std::fs::remove_file(&dst) {
            Err(remove_err) if remove_err.kind() != std::io::ErrorKind::NotFound => {
                Err(std::io::Error::new(
                    remove_err.kind(),
                    format!(
                        "{rejected}; the rejected clone could not be removed and is left at {}: {remove_err}",
                        dst.display()
                    ),
                ))
            }
            _ => Err(rejected),
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Refuses a file carrying BSD file flags; `what` names it in the error.
fn check_no_file_flags(metadata: &Metadata, what: &str) -> std::io::Result<()> {
    match metadata.st_flags() {
        0 => Ok(()),
        flags => Err(std::io::Error::other(format!(
            "{what} carries file flags {flags:#x}"
        ))),
    }
}

/// The check behind [`clone_file_pristine`]: `path` is a regular file with
/// no BSD file flags and no extended attributes beyond
/// `com.apple.provenance`.
fn check_clone_is_pristine(path: &Path, path_c: &core::ffi::CStr) -> std::io::Result<()> {
    /// Stamped by the kernel on files a provenance-tracked process creates,
    /// so the byte copy this clone stands in for would carry it too.
    const KERNEL_ASSIGNED_XATTR: &[u8] = b"com.apple.provenance";

    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(std::io::Error::other("clone is not a regular file"));
    }
    check_no_file_flags(&metadata, "clone")?;

    // The names come back as consecutive NUL-terminated strings. Almost
    // always there are none, which the first call answers on its own.
    // SAFETY: a null buffer of size 0 asks only for the size needed.
    let size = unsafe {
        libc::listxattr(
            path_c.as_ptr(),
            core::ptr::null_mut(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if size < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if size == 0 {
        return Ok(());
    }
    let mut names = vec![0u8; size.unsigned_abs()];
    // SAFETY: `names` is a writable buffer of exactly the length passed.
    let size = unsafe {
        libc::listxattr(
            path_c.as_ptr(),
            names.as_mut_ptr().cast(),
            names.len(),
            libc::XATTR_NOFOLLOW,
        )
    };
    if size < 0 {
        // Includes ERANGE if an attribute appeared in between: not pristine.
        return Err(std::io::Error::last_os_error());
    }
    names.truncate(size.unsigned_abs());
    match names
        .split(|byte| *byte == 0)
        .find(|name| !name.is_empty() && *name != KERNEL_ASSIGNED_XATTR)
    {
        None => Ok(()),
        Some(name) => Err(std::io::Error::other(format!(
            "clone inherited extended attribute {}",
            String::from_utf8_lossy(name)
        ))),
    }
}

/// `MH_MAGIC` and `MH_MAGIC_64` from `<mach-o/loader.h>`. A thin header is in
/// the byte order of its architecture, and these are read little-endian: the
/// only byte order a current Mac executes.
const MH_MAGIC: u32 = 0xfeed_face;
const MH_MAGIC_64: u32 = 0xfeed_facf;

/// `FAT_MAGIC` and `FAT_MAGIC_64` from `<mach-o/fat.h>`. A universal binary's
/// header is big-endian on every architecture.
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;

/// The file type of a main executable, as opposed to a dylib, bundle or object.
const MH_EXECUTE: u32 = 0x2;

/// A Java class file also starts with `FAT_MAGIC`, followed by its version,
/// which reads as 45 architectures or more. A universal binary has a handful,
/// so, as LLVM's `identify_magic` does, a count from 43 up is not one.
const MAX_FAT_ARCHS: u32 = 42;

/// Whether `file` is a Mach-O main executable (`MH_EXECUTE`), on its own or as
/// the first slice of a universal binary, which is stored as its own inode and
/// cloned per action rather than hardlinked. A file too short to hold the
/// headers is not one.
pub(crate) fn requires_private_executable_inode(
    file: &mut (impl Read + Seek),
) -> std::io::Result<bool> {
    // A thin header up to its file type, or a universal header and its first
    // architecture up to the end of a 64-bit slice offset.
    let mut header = [0; 24];
    if !read_at(file, 0, &mut header)? {
        return Ok(false);
    }
    let magic = be_u32(&header, 0);
    if magic != FAT_MAGIC && magic != FAT_MAGIC_64 {
        return Ok(is_thin_main_executable(&header));
    }
    if !(1..=MAX_FAT_ARCHS).contains(&be_u32(&header, 4)) {
        return Ok(false);
    }
    let slice_offset = if magic == FAT_MAGIC {
        u64::from(be_u32(&header, 16))
    } else {
        (u64::from(be_u32(&header, 16)) << 32) | u64::from(be_u32(&header, 20))
    };
    let mut slice = [0; 16];
    Ok(read_at(file, slice_offset, &mut slice)? && is_thin_main_executable(&slice))
}

const fn is_thin_main_executable(header: &[u8]) -> bool {
    let magic = le_u32(header, 0);
    (magic == MH_MAGIC || magic == MH_MAGIC_64) && le_u32(header, 12) == MH_EXECUTE
}

/// Fills `buf` from `offset`, or reports that the file ends first.
fn read_at(file: &mut (impl Read + Seek), offset: u64, buf: &mut [u8]) -> std::io::Result<bool> {
    file.seek(SeekFrom::Start(offset))?;
    match file.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(err),
    }
}

const fn be_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

const fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Helpers for tests that need a file carrying the metadata a clone would
/// inherit. Shared so this crate's tests and the worker's directory cache
/// tests set and read it the same way.
#[doc(hidden)]
pub mod file_metadata_for_tests {
    use std::ffi::CString;
    use std::path::Path;

    pub fn path_cstring(path: &Path) -> CString {
        super::path_to_cstring(path).unwrap()
    }

    pub fn set_xattr(path: &Path, name: &str, value: &[u8]) {
        let path_c = path_cstring(path);
        let name_c = CString::new(name).unwrap();
        // SAFETY: both C strings and the value buffer outlive the call.
        let rc = unsafe {
            libc::setxattr(
                path_c.as_ptr(),
                name_c.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        assert_eq!(rc, 0, "setxattr: {}", std::io::Error::last_os_error());
    }

    /// Names of the extended attributes on `path`.
    pub fn xattr_names(path: &Path) -> Vec<String> {
        let path_c = path_cstring(path);
        // SAFETY: a null buffer of size 0 asks only for the size needed.
        let size = unsafe {
            libc::listxattr(
                path_c.as_ptr(),
                core::ptr::null_mut(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        assert!(size >= 0, "listxattr: {}", std::io::Error::last_os_error());
        let mut names = vec![0u8; size.unsigned_abs()];
        // SAFETY: `names` is a writable buffer of exactly the length passed.
        let size = unsafe {
            libc::listxattr(
                path_c.as_ptr(),
                names.as_mut_ptr().cast(),
                names.len(),
                libc::XATTR_NOFOLLOW,
            )
        };
        assert!(size >= 0, "listxattr: {}", std::io::Error::last_os_error());
        names.truncate(size.unsigned_abs());
        names
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect()
    }

    pub fn set_file_flags(path: &Path, flags: u32) {
        let path_c = path_cstring(path);
        // SAFETY: `path_c` is a NUL-terminated C string that outlives the call.
        let rc = unsafe { libc::chflags(path_c.as_ptr(), flags) };
        assert_eq!(rc, 0, "chflags: {}", std::io::Error::last_os_error());
    }

    /// Whether `path` has an ACL with extended entries.
    pub fn has_extended_acl(path: &Path) -> bool {
        use core::ffi::{c_char, c_int, c_void};

        /// From `<sys/acl.h>`; the libc crate exposes none of the ACL API.
        const ACL_TYPE_EXTENDED: c_int = 0x0000_0100;
        unsafe extern "C" {
            fn acl_get_link_np(path_p: *const c_char, acl_type: c_int) -> *mut c_void;
            fn acl_free(obj_p: *mut c_void) -> c_int;
        }

        let path_c = path_cstring(path);
        // SAFETY: `path_c` is a NUL-terminated C string that outlives the
        // call.
        let acl = unsafe { acl_get_link_np(path_c.as_ptr(), ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            // ENOENT is how a file with no extended ACL answers.
            let err = std::io::Error::last_os_error();
            assert_eq!(
                err.raw_os_error(),
                Some(libc::ENOENT),
                "acl_get_link_np: {err}"
            );
            return false;
        }
        // SAFETY: `acl` came from `acl_get_link_np` and is freed exactly once.
        unsafe { acl_free(acl) };
        true
    }

    /// Adds an ACL entry to `path`, written as `chmod +a` takes it, such as
    /// `"everyone deny execute"`.
    pub fn add_acl_entry(path: &Path, entry: &str) {
        let status = std::process::Command::new("/bin/chmod")
            .arg("+a")
            .arg(entry)
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "chmod +a {entry}: {status}");
    }
}

#[cfg(test)]
mod mach_o_tests {
    use std::io::Cursor;

    use super::{
        FAT_MAGIC, FAT_MAGIC_64, MH_EXECUTE, MH_MAGIC, MH_MAGIC_64,
        requires_private_executable_inode,
    };

    const MH_OBJECT: u32 = 0x1;
    const MH_DYLIB: u32 = 0x6;
    const MH_DYLINKER: u32 = 0x7;
    const MH_BUNDLE: u32 = 0x8;

    const CPU_TYPE_ARM64: u32 = 0x0100_000c;
    const SLICE_OFFSET: u32 = 0x4000;

    /// The start of a thin Mach-O file of `filetype`.
    fn thin(magic: u32, filetype: u32) -> Vec<u8> {
        let mut file: Vec<u8> = [magic, CPU_TYPE_ARM64, 0, filetype]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        file.resize(64, 0);
        file
    }

    /// A universal binary whose header claims `archs` architectures, the first of
    /// them `slice`.
    fn universal(magic: u32, archs: u32, slice: &[u8]) -> Vec<u8> {
        let mut file = Vec::new();
        file.extend(magic.to_be_bytes());
        file.extend(archs.to_be_bytes());
        file.extend(CPU_TYPE_ARM64.to_be_bytes());
        file.extend(0u32.to_be_bytes());
        if magic == FAT_MAGIC_64 {
            file.extend(u64::from(SLICE_OFFSET).to_be_bytes());
        } else {
            file.extend(SLICE_OFFSET.to_be_bytes());
        }
        file.resize(usize::try_from(SLICE_OFFSET).unwrap(), 0);
        file.extend(slice);
        file
    }

    fn is_main(file: &[u8]) -> bool {
        requires_private_executable_inode(&mut Cursor::new(file)).unwrap()
    }

    #[test]
    fn thin_main_executables_are_main_executables() {
        assert!(is_main(&thin(MH_MAGIC_64, MH_EXECUTE)));
        assert!(is_main(&thin(MH_MAGIC, MH_EXECUTE)));
    }

    /// dyld resolves `@loader_path` from the path it opened, so libraries and
    /// everything else may keep sharing an inode.
    #[test]
    fn other_mach_o_file_types_are_not_main_executables() {
        for filetype in [MH_OBJECT, MH_DYLIB, MH_DYLINKER, MH_BUNDLE] {
            assert!(!is_main(&thin(MH_MAGIC_64, filetype)), "{filetype:#x}");
        }
    }

    #[test]
    fn universal_binaries_are_judged_by_their_first_slice() {
        for magic in [FAT_MAGIC, FAT_MAGIC_64] {
            assert!(is_main(&universal(
                magic,
                1,
                &thin(MH_MAGIC_64, MH_EXECUTE)
            )));
            assert!(!is_main(&universal(magic, 1, &thin(MH_MAGIC_64, MH_DYLIB))));
        }
    }

    /// A Java class file starts with `FAT_MAGIC` and its version, here 65 (Java
    /// 21), in place of the architecture count. Whatever its bytes happen to
    /// point at, it is not a universal binary.
    #[test]
    fn implausible_architecture_counts_are_not_universal_binaries() {
        let main = thin(MH_MAGIC_64, MH_EXECUTE);
        for archs in [0, 65] {
            assert!(!is_main(&universal(FAT_MAGIC, archs, &main)), "{archs}");
        }
    }

    #[test]
    fn files_that_end_before_a_header_are_not_main_executables() {
        assert!(!is_main(&[]));
        let universal = universal(FAT_MAGIC, 1, &thin(MH_MAGIC_64, MH_EXECUTE));
        assert!(!is_main(&universal[..universal.len() - 60]));
    }

    #[test]
    fn scripts_and_sources_are_not_main_executables() {
        assert!(!is_main(b"#!/usr/bin/env python3\nprint('hello, world')\n"));
        assert!(!is_main(
            b"#import <Foundation/Foundation.h>\n@interface Tool : NSObject\n@end\n"
        ));
    }

    #[test]
    fn system_binaries() -> Result<(), std::io::Error> {
        use std::fs::File;

        // Both are universal binaries; `ls` is a main executable, dyld a dynamic
        // linker.
        assert!(requires_private_executable_inode(&mut File::open(
            "/bin/ls"
        )?)?);
        assert!(!requires_private_executable_inode(&mut File::open(
            "/usr/lib/dyld"
        )?)?);
        Ok(())
    }
}
