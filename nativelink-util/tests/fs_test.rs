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

#![cfg(not(target_family = "windows"))]
// Because windows does permissions differently

use std::env;
use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use nativelink_error::{Code, ResultExt};
use nativelink_macro::nativelink_test;
use nativelink_util::fs::{
    DetectedFilesystem, classify_linux_fs_magic, classify_macos_fstype, classify_windows_path,
    clone_file, clone_file_many, create_dir_all_many, create_dir_many, exists_many, hard_link_many,
    metadata_len_many, probe_filesystem, remove_dir_all,
};

/// `hard_link_many` trades one `spawn_blocking` dispatch per link for one per
/// batch, so its whole contract is that the batch still behaves like N
/// independent `hard_link` calls: real hardlinks (shared inode, not copies),
/// one result per input, positionally aligned, with a failing link neither
/// aborting the batch nor shifting its neighbours' results.
#[nativelink_test]
async fn hard_link_many_links_in_order_and_isolates_failures()
-> Result<(), Box<dyn core::error::Error>> {
    let dir = env::temp_dir().join("hard_link_many_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(&dir)?;

    let (src_a, src_b) = (dir.join("a.src"), dir.join("b.src"));
    fs::write(&src_a, "a")?;
    fs::write(&src_b, "b")?;

    // Middle entry's source does not exist, so only it may fail.
    let links = vec![
        (src_a.clone(), dir.join("a.dst")),
        (dir.join("missing.src"), dir.join("missing.dst")),
        (src_b.clone(), dir.join("b.dst")),
    ];
    let results = hard_link_many(links).await?;

    assert_eq!(results.len(), 3, "one result per input");
    assert!(results[0].is_ok(), "first link should succeed");
    assert!(results[1].is_err(), "missing source should fail");
    assert!(
        results[2].is_ok(),
        "a failed link must not abort the rest of the batch"
    );

    // A hardlink shares the source inode; a copy would not.
    for (src, dst) in [(&src_a, "a.dst"), (&src_b, "b.dst")] {
        assert_eq!(
            fs::metadata(src)?.ino(),
            fs::metadata(dir.join(dst))?.ino(),
            "{dst} should share an inode with its source",
        );
    }
    assert!(!fs::exists(dir.join("missing.dst"))?);

    assert!(
        hard_link_many(Vec::new()).await?.is_empty(),
        "empty batch is a no-op"
    );

    remove_dir_all(&dir).await?;
    Ok(())
}

/// A file at its filesystem's link limit (65,000 on ext4) still gets its
/// inputs: `hard_link` and `hard_link_many` copy it, with its mode, instead of
/// failing. Linux only, and a no-op where links never run out, as on tmpfs;
/// APFS takes hundreds of thousands of links to one file.
#[cfg(target_os = "linux")]
#[nativelink_test]
async fn hard_link_copies_a_file_at_its_link_limit() -> Result<(), Box<dyn core::error::Error>> {
    use nativelink_util::fs::hard_link;

    let dir = env::temp_dir().join("hard_link_limit_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(&dir)?;
    let src = dir.join("src");
    fs::write(&src, "export { default } from '@mui/material/SvgIcon';")?;
    fs::set_permissions(&src, Permissions::from_mode(0o555))?;

    let mut at_limit = false;
    for i in 0..70_000 {
        match fs::hard_link(&src, dir.join(format!("fill{i}"))) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::TooManyLinks => {
                at_limit = true;
                break;
            }
            Err(err) => return Err(err.into()),
        }
    }
    if !at_limit {
        remove_dir_all(&dir).await?;
        return Ok(());
    }

    hard_link(&src, dir.join("one.dst")).await?;
    let results = hard_link_many(vec![
        (src.clone(), dir.join("many_a.dst")),
        (src.clone(), dir.join("many_b.dst")),
    ])
    .await?;
    assert!(results.iter().all(Result::is_ok), "{results:?}");

    for dst in ["one.dst", "many_a.dst", "many_b.dst"] {
        let meta = fs::metadata(dir.join(dst))?;
        assert_ne!(meta.ino(), fs::metadata(&src)?.ino(), "{dst} is a copy");
        assert_eq!(meta.mode() & 0o777, 0o555, "{dst} keeps the mode");
        assert_eq!(fs::read(dir.join(dst))?, fs::read(&src)?);
    }

    remove_dir_all(&dir).await?;
    Ok(())
}

/// `clone_file_many` is the batch for files that must not share an inode: each
/// destination is a file of its own with its source's contents and mode, one
/// result per input, positionally aligned. A missing source is `NotFound`,
/// which is what tells a caller its source was evicted.
#[nativelink_test]
async fn clone_file_many_gives_each_file_its_own_inode() -> Result<(), Box<dyn core::error::Error>>
{
    let dir = env::temp_dir().join("clone_file_many_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(&dir)?;

    let (src_a, src_b) = (dir.join("a.src"), dir.join("b.src"));
    fs::write(&src_a, "a")?;
    fs::write(&src_b, "b")?;
    fs::set_permissions(&src_a, Permissions::from_mode(0o555))?;

    let files = vec![
        (src_a.clone(), dir.join("a.dst")),
        (dir.join("missing.src"), dir.join("missing.dst")),
        (src_b.clone(), dir.join("b.dst")),
    ];
    let results = clone_file_many(files).await?;

    assert_eq!(results.len(), 3, "one result per input");
    assert!(results[0].is_ok(), "first clone should succeed");
    assert_eq!(
        results[1].as_ref().map_err(|err| err.code),
        Err(Code::NotFound),
        "a missing source is NotFound"
    );
    assert!(
        results[2].is_ok(),
        "a failed clone must not abort the rest of the batch"
    );

    for (src, dst, content) in [(&src_a, "a.dst", "a"), (&src_b, "b.dst", "b")] {
        let (src_meta, dst_meta) = (fs::metadata(src)?, fs::metadata(dir.join(dst))?);
        assert_ne!(
            src_meta.ino(),
            dst_meta.ino(),
            "{dst} must be its own inode"
        );
        assert_eq!(dst_meta.nlink(), 1, "{dst} must not be a hardlink");
        assert_eq!(src_meta.nlink(), 1, "cloning must not link the source");
        assert_eq!(dst_meta.mode() & 0o777, src_meta.mode() & 0o777);
        assert_eq!(fs::read_to_string(dir.join(dst))?, content);
    }
    assert!(!fs::exists(dir.join("missing.dst"))?);

    remove_dir_all(&dir).await?;
    Ok(())
}

/// A destination that already exists is refused, never written through: it
/// could be a hardlink to a read-only CAS blob that other actions share.
#[nativelink_test]
async fn clone_file_refuses_an_existing_destination() -> Result<(), Box<dyn core::error::Error>> {
    let dir = env::temp_dir().join("clone_file_existing_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(&dir)?;

    let (src, blob, dst) = (dir.join("src"), dir.join("blob"), dir.join("dst"));
    fs::write(&src, "new")?;
    fs::write(&blob, "shared")?;
    fs::hard_link(&blob, &dst)?;

    let err = clone_file(&src, &dst)
        .await
        .expect_err("an existing destination must be an error");
    assert_eq!(err.code, Code::AlreadyExists, "{err:?}");
    assert_eq!(fs::read_to_string(&blob)?, "shared");

    remove_dir_all(&dir).await?;
    Ok(())
}

/// `exists_many` answers positionally and reports every failure mode as
/// `false`, and `create_dir_many` creates parents before children while
/// refusing to swallow a directory that already exists.
#[nativelink_test]
async fn exists_many_and_create_dir_many_answer_positionally()
-> Result<(), Box<dyn core::error::Error>> {
    let dir = env::temp_dir().join("exists_many_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(&dir)?;

    let present = dir.join("present");
    fs::write(&present, "x")?;

    let answers = exists_many(vec![
        dir.join("absent"),
        present.clone(),
        dir.join("nonexistent-parent/child"),
    ])
    .await?;
    assert_eq!(
        answers,
        vec![false, true, false],
        "answers must line up with the paths asked about"
    );
    assert_eq!(exists_many(Vec::new()).await?, Vec::<bool>::new());

    // A child may be listed before its parent; the batch sorts them itself.
    let parent = dir.join("parent");
    create_dir_many(vec![parent.join("child"), parent.clone()]).await?;
    assert!(fs::exists(parent.join("child"))?);

    // An existing directory is an error, not silent success. Tolerating it
    // would merge two trees into one wherever sibling names collide, which is
    // any pair differing only in case on a case-insensitive filesystem.
    assert!(
        create_dir_many(vec![parent.clone()]).await.is_err(),
        "an already-existing directory must surface an error"
    );

    assert!(
        create_dir_many(vec![dir.join("no/such/parent")])
            .await
            .is_err(),
        "missing parent must surface an error"
    );

    remove_dir_all(&dir).await?;
    Ok(())
}

#[nativelink_test]
async fn remove_files_with_bad_permissions() -> Result<(), Box<dyn core::error::Error>> {
    let temp_dir = env::temp_dir();
    let bad_perms_directory = temp_dir.join("bad_perms_directory");
    if fs::exists(&bad_perms_directory)? {
        remove_dir_all(&bad_perms_directory)
            .await
            .err_tip(|| format!("first remove_dir_all for {bad_perms_directory:?}"))?;
    }
    fs::create_dir(&bad_perms_directory)?;
    let bad_perms_file = bad_perms_directory.join("bad_perms_file");
    if !fs::exists(&bad_perms_file)? {
        fs::write(&bad_perms_file, "").err_tip(|| "Can't create file")?;
    }

    fs::set_permissions(&bad_perms_directory, Permissions::from_mode(0o100)) // execute owner only
        .err_tip(|| "Can't set perms on directory")?;

    fs::set_permissions(&bad_perms_file, Permissions::from_mode(0o400)) // read owner only
        .err_tip(|| "Can't set perms on file")?;

    remove_dir_all(&bad_perms_directory)
        .await
        .err_tip(|| format!("second remove_dir_all for {bad_perms_directory:?}"))?;

    assert!(!fs::exists(&bad_perms_directory)?);
    Ok(())
}

/// A worker's tree is hardlinks to blobs other actions share. Clearing a
/// tree with a read-only directory in it must not change those inodes: an
/// executable variant keeps its execute bit for the actions still running
/// it, and the tree is still gone.
#[nativelink_test]
async fn remove_dir_all_leaves_shared_inodes_alone() -> Result<(), Box<dyn core::error::Error>> {
    let dir = env::temp_dir().join("remove_dir_all_shared_inodes_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(dir.join("tree/readonly"))?;
    // The blob lives outside the tree, as a CAS blob does, linked into it.
    let blob = dir.join("blob.exe");
    fs::write(&blob, "#!/bin/sh\n")?;
    fs::set_permissions(&blob, Permissions::from_mode(0o555))?;
    fs::hard_link(&blob, dir.join("tree/readonly/tool"))?;
    fs::hard_link(&blob, dir.join("tree/tool"))?;
    fs::set_permissions(dir.join("tree/readonly"), Permissions::from_mode(0o500))?;

    remove_dir_all(dir.join("tree")).await?;

    assert!(!fs::exists(dir.join("tree"))?, "the tree is gone");
    assert_eq!(
        fs::metadata(&blob)?.permissions().mode() & 0o777,
        0o555,
        "the shared blob keeps its mode"
    );
    remove_dir_all(&dir).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[nativelink_test]
async fn freebind_allows_binding_unassigned_address() -> Result<(), Box<dyn core::error::Error>> {
    use std::io::ErrorKind;

    use nativelink_util::fs::set_freebind;
    use tokio::net::TcpSocket;

    let addr = "192.0.2.1:0".parse()?;

    // Without `IP_FREEBIND` the kernel refuses to bind an unassigned address.
    let err = TcpSocket::new_v4()?.bind(addr).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AddrNotAvailable);

    // With IP_FREEBIND the same bind succeeds.
    let socket = TcpSocket::new_v4()?;
    set_freebind(&socket)?;
    socket.bind(addr)?;

    Ok(())
}

// Regression test: `fs::read_dir` must complete with a single blocking-pool
// thread. The pre-fix implementation `block_on`ed `tokio::fs::read_dir`
// (itself a `spawn_blocking`) from inside a blocking-pool thread, so each
// call needed two pool threads at once; enough concurrent callers parked
// every thread on inner tasks that could never run, freezing all `fs::` ops
// process-wide. On a one-thread pool the old code deadlocks and the timeout
// below fires.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test needs a runtime with a one-thread blocking pool; no util wrapper exposes max_blocking_threads"
)]
fn read_dir_needs_only_one_blocking_thread() -> Result<(), Box<dyn core::error::Error>> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()?;
    rt.block_on(async {
        let read_dir = tokio::time::timeout(
            core::time::Duration::from_secs(5),
            nativelink_util::fs::read_dir(env::temp_dir()),
        )
        .await
        .expect("read_dir deadlocked: it required a second blocking-pool thread")?;
        drop(read_dir);
        Ok(())
    })
}

#[nativelink_test]
async fn ensure_dir_writable_mode_repairs_readonly_dir() -> Result<(), Box<dyn core::error::Error>>
{
    let dir = env::temp_dir().join("ensure_dir_writable_mode_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, Permissions::from_mode(0o500))?;

    nativelink_util::fs::ensure_dir_writable_mode(&dir).await?;

    assert_eq!(fs::metadata(&dir)?.permissions().mode() & 0o777, 0o755);
    remove_dir_all(&dir).await?;
    Ok(())
}

#[nativelink_test]
async fn set_file_mode_readonly_async_and_sync_set_expected_modes()
-> Result<(), Box<dyn core::error::Error>> {
    let dir = env::temp_dir().join("set_file_mode_readonly_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(&dir)?;

    let async_ro = dir.join("async_ro");
    let async_exec = dir.join("async_exec");
    let sync_ro = dir.join("sync_ro");
    let sync_exec = dir.join("sync_exec");
    for path in [&async_ro, &async_exec, &sync_ro, &sync_exec] {
        fs::write(path, "data")?;
    }

    nativelink_util::fs::set_file_mode_readonly(&async_ro, false).await?;
    nativelink_util::fs::set_file_mode_readonly(&async_exec, true).await?;
    nativelink_util::fs::set_file_mode_readonly_sync(&sync_ro, false)?;
    nativelink_util::fs::set_file_mode_readonly_sync(&sync_exec, true)?;

    assert_eq!(fs::metadata(&async_ro)?.permissions().mode() & 0o777, 0o444);
    assert_eq!(
        fs::metadata(&async_exec)?.permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(fs::metadata(&sync_ro)?.permissions().mode() & 0o777, 0o444);
    assert_eq!(
        fs::metadata(&sync_exec)?.permissions().mode() & 0o777,
        0o555
    );

    // Exercise `FileSlot::advise_dontneed` (no-op on non-Linux, posix_fadvise on Linux).
    let slot = nativelink_util::fs::open_file(&async_ro, 0, u64::MAX)
        .await?
        .into_inner();
    slot.advise_dontneed();
    drop(slot);

    remove_dir_all(&dir).await?;
    Ok(())
}

#[nativelink_test]
async fn symlink_creates_file_and_dir_links() -> Result<(), Box<dyn core::error::Error>> {
    let dir = env::temp_dir().join("fs_symlink_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(dir.join("target_dir"))?;
    let target_file = dir.join("target.txt");
    fs::write(&target_file, "hello")?;

    let file_link = dir.join("link_to_file");
    let dir_link = dir.join("link_to_dir");
    nativelink_util::fs::symlink("target.txt", &file_link).await?;
    nativelink_util::fs::symlink("target_dir", &dir_link).await?;

    assert_eq!(fs::read_to_string(&file_link)?, "hello");
    assert!(fs::metadata(&dir_link)?.is_dir());
    assert!(fs::symlink_metadata(&file_link)?.is_symlink());
    assert!(fs::symlink_metadata(&dir_link)?.is_symlink());

    remove_dir_all(&dir).await?;
    Ok(())
}

#[test]
fn classify_linux_fs_magic_recognizes_parallel_network_and_local_filesystems() {
    assert_eq!(
        classify_linux_fs_magic(0x0BD0_0BD0),
        DetectedFilesystem::Lustre
    );
    assert_eq!(classify_linux_fs_magic(0x6969), DetectedFilesystem::Nfs);
    assert_eq!(
        classify_linux_fs_magic(0x00C3_6400),
        DetectedFilesystem::CephFs
    );
    assert_eq!(
        classify_linux_fs_magic(0x4750_4653),
        DetectedFilesystem::Gpfs
    );
    assert_eq!(
        classify_linux_fs_magic(0x1983_0326),
        DetectedFilesystem::BeeGfs
    );
    assert_eq!(
        classify_linux_fs_magic(0x7765_6B61),
        DetectedFilesystem::Weka
    );
    assert_eq!(
        classify_linux_fs_magic(0x616B_6577),
        DetectedFilesystem::Weka
    );
    assert_eq!(
        classify_linux_fs_magic(0x6573_5546),
        DetectedFilesystem::Fuse
    );
    assert_eq!(
        classify_linux_fs_magic(0x0102_1997),
        DetectedFilesystem::Fuse
    );
    assert_eq!(
        classify_linux_fs_magic(0xFE53_4D42),
        DetectedFilesystem::Smb
    );
    assert_eq!(
        classify_linux_fs_magic(0xFF53_4D42),
        DetectedFilesystem::Smb
    );
    // Verify 32-bit sign-extended high-bit magic values classify identically.
    assert_eq!(
        classify_linux_fs_magic(0xFFFF_FFFF_FF53_4D42),
        DetectedFilesystem::Smb
    );
    assert_eq!(
        classify_linux_fs_magic(0x0102_1994),
        DetectedFilesystem::Tmpfs
    );
    assert_eq!(
        classify_linux_fs_magic(0x8584_58F6),
        DetectedFilesystem::Tmpfs
    );
    for local_magic in [
        0xEF53,      // ext4
        0x5846_5342, // XFS
        0x9123_683E, // Btrfs
        0x2FC1_2FC1, // ZFS
        0x794C_7630, // OverlayFS
        0xF2F5_2010, // F2FS
    ] {
        assert_eq!(
            classify_linux_fs_magic(local_magic),
            DetectedFilesystem::Local,
            "magic {local_magic:#x} should classify as local"
        );
    }
    assert_eq!(
        classify_linux_fs_magic(0xDEAD_BEEF),
        DetectedFilesystem::Unknown
    );
}

#[test]
fn classify_macos_and_windows_filesystems() {
    assert_eq!(classify_macos_fstype("apfs"), DetectedFilesystem::Local);
    assert_eq!(classify_macos_fstype("HFS"), DetectedFilesystem::Local);
    assert_eq!(classify_macos_fstype("tmpfs"), DetectedFilesystem::Tmpfs);
    assert_eq!(classify_macos_fstype("lustre"), DetectedFilesystem::Lustre);
    assert_eq!(classify_macos_fstype("nfs"), DetectedFilesystem::Nfs);
    assert_eq!(classify_macos_fstype("cephfs"), DetectedFilesystem::CephFs);
    assert_eq!(classify_macos_fstype("gpfs"), DetectedFilesystem::Gpfs);
    assert_eq!(classify_macos_fstype("beegfs"), DetectedFilesystem::BeeGfs);
    assert_eq!(classify_macos_fstype("wekafs"), DetectedFilesystem::Weka);
    assert_eq!(classify_macos_fstype("smbfs"), DetectedFilesystem::Smb);
    assert_eq!(classify_macos_fstype("macfuse"), DetectedFilesystem::Fuse);
    assert_eq!(classify_macos_fstype("virtiofs"), DetectedFilesystem::Fuse);
    assert_eq!(
        classify_macos_fstype("mystery"),
        DetectedFilesystem::Unknown
    );

    assert_eq!(
        classify_windows_path(r"C:\nativelink\cas"),
        DetectedFilesystem::Local
    );
    assert_eq!(
        classify_windows_path(r"\\?\C:\nativelink\cas"),
        DetectedFilesystem::Local
    );
    assert_eq!(
        classify_windows_path(r"\\.\pipe\nativelink"),
        DetectedFilesystem::Local
    );
    assert_eq!(
        classify_windows_path(r"\\fileserver\cas"),
        DetectedFilesystem::Smb
    );
    assert_eq!(
        classify_windows_path(r"\\?\UNC\fileserver\cas"),
        DetectedFilesystem::Smb
    );

    assert_eq!(DetectedFilesystem::Lustre.as_str(), "lustre");
    assert_eq!(format!("{}", DetectedFilesystem::CephFs), "cephfs");
}

#[nativelink_test]
async fn probe_filesystem_reports_mounted_temp_dir_and_errors_on_missing()
-> Result<(), Box<dyn core::error::Error>> {
    let dir = env::temp_dir().join("probe_filesystem_test");
    drop(remove_dir_all(&dir).await);
    fs::create_dir_all(&dir)?;

    let info = probe_filesystem(&dir).await?;
    assert!(
        info.block_size.is_some_and(|b| b > 0),
        "Unix statfs should report a positive block_size: {info:?}"
    );
    assert!(
        info.device_id.is_some(),
        "Unix stat should report device_id: {info:?}"
    );

    let err = probe_filesystem(dir.join("does-not-exist"))
        .await
        .expect_err("missing path must return an error");
    assert_eq!(err.code, Code::NotFound, "{err:?}");

    remove_dir_all(&dir).await?;
    Ok(())
}

#[nativelink_test]
async fn metadata_len_many_and_create_dir_all_many() -> Result<(), Box<dyn core::error::Error>> {
    let dir = env::temp_dir().join("metadata_len_many_test");
    drop(remove_dir_all(&dir).await);

    create_dir_all_many(vec![dir.join("a/b"), dir.join("c"), dir.join("a/b")]).await?;
    assert!(fs::metadata(dir.join("a/b"))?.is_dir());
    assert!(fs::metadata(dir.join("c"))?.is_dir());
    create_dir_all_many(Vec::new()).await?;

    let small = dir.join("a/b/small");
    let empty = dir.join("c/empty");
    fs::write(&small, b"hello world")?;
    fs::write(&empty, b"")?;

    let lengths = metadata_len_many(vec![
        small.clone(),
        dir.join("missing"),
        dir.join("a/b"),
        empty.clone(),
    ])
    .await?;
    assert_eq!(lengths, vec![Some(11), None, None, Some(0)]);
    assert_eq!(
        metadata_len_many(Vec::new()).await?,
        Vec::<Option<u64>>::new()
    );

    remove_dir_all(&dir).await?;
    Ok(())
}
