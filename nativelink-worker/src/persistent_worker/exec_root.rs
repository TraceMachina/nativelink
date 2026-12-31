// Copyright 2024 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Business Source License, Version 1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may request a copy of the License by emailing contact@nativelink.com.
//
// Use of this module requires an enterprise license agreement, which can be
// attained by emailing contact@nativelink.com or signing up for Nativelink
// Cloud at app.nativelink.com.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `ExecRoot`: the directory one persistent worker process runs in.
//!
//! Bazel runs a worker in an exec root holding the action's inputs, and
//! worker tools are written for that: `java -jar external/.../JavaBuilder_deploy.jar`
//! names its jar relative to the process's working directory, and a request's
//! paths are relative to it too. A process outlives the action that started
//! it and serves others, each in its own action directory, so it cannot run
//! in any one of them. It runs in an exec root of its own instead, which is
//! made to hold exactly the inputs of the action it is serving before each
//! request: hard links to the action directory's files, which are themselves
//! links to the CAS, so staging copies no data. What the tool writes to an
//! output path is moved into the action directory afterwards, where the
//! action's results are uploaded from.
//!
//! The tool's own files are in every request's inputs unchanged (the pool's
//! key includes their hash), so they stay the same inodes from request to
//! request and the process never sees them move, even after the action
//! directory it started from is gone.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{fs, io};

use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_util::{background_spawn, spawn_blocking};
use tracing::warn;

/// Where under the worker's root action directory exec roots live. The
/// orphan sweep skips it: these are not action directories.
pub const EXEC_ROOTS_DIR: &str = ".persistent-workers";

/// One persistent worker process's working directory. Removed when dropped.
#[derive(Debug)]
pub struct ExecRoot {
    path: PathBuf,
    #[cfg(test)]
    stages: core::sync::atomic::AtomicUsize,
}

impl ExecRoot {
    /// Make a new, empty exec root under `root_action_directory`.
    pub fn create(root_action_directory: &Path) -> Result<Self, Error> {
        let path = root_action_directory
            .join(EXEC_ROOTS_DIR)
            .join(uuid::Uuid::new_v4().simple().to_string());
        fs::create_dir_all(&path)
            .err_tip(|| format!("Creating persistent worker exec root {}", path.display()))?;
        Ok(Self {
            path,
            #[cfg(test)]
            stages: core::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub(crate) fn stages(&self) -> usize {
        self.stages.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Make the exec root hold exactly the contents of `action_directory`:
    /// entries it lacks are removed, files are hard-linked (copied where a
    /// link cannot be made), symlinks recreated. A file already linked to
    /// the same inode is left alone, so the tool's files are untouched.
    pub async fn stage(&self, action_directory: &Path) -> Result<(), Error> {
        #[cfg(test)]
        self.stages
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let src = action_directory.to_path_buf();
        let dst = self.path.clone();
        spawn_blocking!("persistent_worker_stage", move || mirror(&src, &dst))
            .await
            .map_err(|err| make_err!(Code::Internal, "Staging exec root panicked: {err}"))?
            .err_tip(|| {
                format!(
                    "Staging {} into persistent worker exec root {}",
                    action_directory.display(),
                    self.path.display()
                )
            })
    }

    /// Move what the tool wrote to `output_paths` (relative to the exec
    /// root) into `action_directory`, replacing anything there. A path the
    /// tool did not write is skipped: it may have written into the action
    /// directory itself through the request's `sandbox_dir`, or failed.
    pub async fn collect_outputs(
        &self,
        action_directory: &Path,
        output_paths: &[String],
    ) -> Result<(), Error> {
        let src_root = self.path.clone();
        let dst_root = action_directory.to_path_buf();
        let output_paths = output_paths.to_vec();
        spawn_blocking!("persistent_worker_collect_outputs", move || {
            for output in &output_paths {
                let src = src_root.join(output);
                let dst = dst_root.join(output);
                if fs::symlink_metadata(&src).is_err() {
                    continue;
                }
                // Staged from the action directory and not written since:
                // already where it belongs.
                if same_file(&src, &dst) {
                    continue;
                }
                if fs::symlink_metadata(&dst).is_ok() {
                    remove_any(&dst)?;
                }
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::rename(&src, &dst)?;
            }
            Ok::<(), io::Error>(())
        })
        .await
        .map_err(|err| make_err!(Code::Internal, "Collecting outputs panicked: {err}"))?
        .err_tip(|| {
            format!(
                "Moving persistent worker outputs from {} into {}",
                self.path.display(),
                action_directory.display()
            )
        })
    }
}

impl Drop for ExecRoot {
    fn drop(&mut self) {
        let path = core::mem::take(&mut self.path);
        // Off the caller's thread when there is a runtime: a large tree
        // takes a while to remove.
        if tokio::runtime::Handle::try_current().is_ok() {
            background_spawn!("persistent_worker_exec_root_removal", async move {
                remove_exec_root(&path).await;
            });
        } else if let Err(err) = fs::remove_dir_all(&path)
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!(path = %path.display(), ?err, "Could not remove persistent worker exec root");
        }
    }
}

async fn remove_exec_root(path: &Path) {
    if let Err(err) = nativelink_util::fs::remove_dir_all(path).await
        && err.code != Code::NotFound
    {
        warn!(path = %path.display(), ?err, "Could not remove persistent worker exec root");
    }
}

/// Remove whatever is at `path`, a directory with its contents or anything
/// else, without following a symlink.
fn remove_any(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
const fn same_file(_a: &Path, _b: &Path) -> bool {
    false
}

/// Make `dst` hold exactly what `src` holds. See [`ExecRoot::stage`].
fn mirror(src: &Path, dst: &Path) -> io::Result<()> {
    let mut wanted: Vec<(OsString, fs::FileType)> = Vec::new();
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        wanted.push((entry.file_name(), entry.file_type()?));
    }
    let wanted_names: HashSet<&OsString> = wanted.iter().map(|(name, _)| name).collect();
    for entry in fs::read_dir(dst)? {
        let entry = entry?;
        if !wanted_names.contains(&entry.file_name()) {
            remove_any(&entry.path())?;
        }
    }
    drop(wanted_names);
    for (name, file_type) in wanted {
        let from = src.join(&name);
        let to = dst.join(&name);
        let existing = fs::symlink_metadata(&to).ok();
        if file_type.is_dir() {
            match existing {
                Some(metadata) if metadata.is_dir() => {}
                Some(_) => {
                    remove_any(&to)?;
                    fs::create_dir(&to)?;
                }
                None => fs::create_dir(&to)?,
            }
            mirror(&from, &to)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(&from)?;
            if existing
                .as_ref()
                .is_some_and(|m| m.file_type().is_symlink())
                && fs::read_link(&to)? == target
            {
                continue;
            }
            if existing.is_some() {
                remove_any(&to)?;
            }
            symlink(&target, &to)?;
        } else {
            if existing.is_some() {
                if same_file(&from, &to) {
                    continue;
                }
                remove_any(&to)?;
            }
            if fs::hard_link(&from, &to).is_err() {
                fs::copy(&from, &to)?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(test)]
mod tests {
    use nativelink_macro::nativelink_test;

    use super::*;

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[nativelink_test]
    async fn stage_mirrors_each_action_and_keeps_unchanged_tool_files() {
        let root = tempfile::tempdir().unwrap();
        let exec_root = ExecRoot::create(root.path()).unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        // The tool's file is the same inode in both actions, as it is when
        // both are hard links to one CAS entry.
        write(&first.join("external/tool/tool.jar"), "tool");
        fs::create_dir_all(second.join("external/tool")).unwrap();
        fs::hard_link(
            first.join("external/tool/tool.jar"),
            second.join("external/tool/tool.jar"),
        )
        .unwrap();
        write(&first.join("src/A.java"), "a");
        write(&second.join("src/B.java"), "b");
        fs::create_dir_all(second.join("bazel-out/bin")).unwrap();

        exec_root.stage(&first).await.unwrap();
        let tool = exec_root.path().join("external/tool/tool.jar");
        assert!(same_file(&tool, &first.join("external/tool/tool.jar")));
        assert_eq!(
            fs::read_to_string(exec_root.path().join("src/A.java")).unwrap(),
            "a"
        );
        // The first action is gone before the second is served, as an
        // action directory is once its action ends.
        fs::remove_dir_all(&first).unwrap();

        exec_root.stage(&second).await.unwrap();
        assert!(same_file(&tool, &second.join("external/tool/tool.jar")));
        assert!(!exec_root.path().join("src/A.java").exists());
        assert_eq!(
            fs::read_to_string(exec_root.path().join("src/B.java")).unwrap(),
            "b"
        );
        assert!(exec_root.path().join("bazel-out/bin").is_dir());
    }

    #[nativelink_test]
    async fn outputs_move_into_the_action_directory() {
        let root = tempfile::tempdir().unwrap();
        let exec_root = ExecRoot::create(root.path()).unwrap();
        let action = root.path().join("action");
        fs::create_dir_all(action.join("bazel-out/bin")).unwrap();
        exec_root.stage(&action).await.unwrap();

        write(&exec_root.path().join("bazel-out/bin/out.jar"), "jar");
        write(&exec_root.path().join("bazel-out/bin/tree/x"), "x");
        exec_root
            .collect_outputs(
                &action,
                &[
                    "bazel-out/bin/out.jar".to_string(),
                    "bazel-out/bin/tree".to_string(),
                    "bazel-out/bin/never-written".to_string(),
                ],
            )
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(action.join("bazel-out/bin/out.jar")).unwrap(),
            "jar"
        );
        assert_eq!(
            fs::read_to_string(action.join("bazel-out/bin/tree/x")).unwrap(),
            "x"
        );
        assert!(!action.join("bazel-out/bin/never-written").exists());
    }

    #[nativelink_test]
    async fn dropping_removes_the_exec_root() {
        let root = tempfile::tempdir().unwrap();
        let exec_root = ExecRoot::create(root.path()).unwrap();
        let path = exec_root.path().to_path_buf();
        write(&path.join("a/b"), "c");
        drop(exec_root);
        let mut removed = false;
        for _ in 0..100 {
            removed = !path.exists();
            if removed {
                break;
            }
            tokio::time::sleep(core::time::Duration::from_millis(10)).await;
        }
        assert!(removed, "{} was not removed", path.display());
    }
}
