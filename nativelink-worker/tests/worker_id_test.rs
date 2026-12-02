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

//! The worker id kept beside the work directory. In a test binary of its
//! own: a test that spawns a process forks a copy of every open file, the
//! id file's lock included, and holds it until the child execs, so a
//! parallel test's fork could hold a lock these tests expect released.

use std::sync::Arc;

use nativelink_config::cas_server::LocalWorkerConfig;
use nativelink_config::stores::{
    FastSlowSpec, FilesystemSpec, MemorySpec, StoreDirection, StoreSpec,
};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::filesystem_store::FilesystemStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_util::store_trait::Store;
use nativelink_worker::local_worker::new_local_worker;
use nativelink_worker::worker_id::kept_beside;
use pretty_assertions::{assert_eq, assert_ne};
use tempfile::TempDir;

#[nativelink_test]
async fn a_restarted_process_keeps_the_id_and_a_second_live_one_does_not() -> Result<(), Error> {
    let dir = TempDir::new()?;
    let work = dir.path().join("work");
    let (first, lock) = kept_beside(&work, "w-");
    assert!(lock.is_some());
    assert!(first.starts_with("w-"));

    let (second, second_lock) = kept_beside(&work, "w-");
    assert_ne!(second, first, "a second live process shares the id");
    assert!(second_lock.is_none());
    assert!(logs_contain("Another live worker process keeps its id"));

    drop(lock);
    let (restarted, _lock) = kept_beside(&work, "w-");
    assert_eq!(restarted, first, "a restarted process took a new id");
    Ok(())
}

#[nativelink_test]
async fn an_unusable_file_gives_a_fresh_id_with_a_warning() -> Result<(), Error> {
    let dir = TempDir::new()?;
    // A file where the directory should be: nobody, root included, can
    // create a file under it.
    std::fs::write(dir.path().join("not-a-dir"), b"")?;
    let work = dir.path().join("not-a-dir").join("work");
    let (first, lock) = kept_beside(&work, "w-");
    assert!(lock.is_none());
    assert!(logs_contain("Could not keep the worker id in this file"));
    let (second, _) = kept_beside(&work, "w-");
    assert_ne!(first, second);
    Ok(())
}

#[nativelink_test]
async fn a_file_with_another_workers_id_is_written_anew() -> Result<(), Error> {
    let dir = TempDir::new()?;
    let work = dir.path().join("work");
    let file = dir.path().join("work.worker_id");
    std::fs::write(&file, b"other-name-and-no-uuid")?;
    let (id, lock) = kept_beside(&work, "w-");
    assert!(id.starts_with("w-"));
    drop(lock);
    let (again, _lock) = kept_beside(&work, "w-");
    assert_eq!(again, id);
    Ok(())
}

/// A worker process restarted in place names itself as the one before it
/// did, so the scheduler can requeue what that one ran at once; one started
/// beside a live process takes a new name.
#[nativelink_test]
async fn new_local_worker_keeps_its_id_across_a_restart() -> Result<(), Error> {
    let dir = TempDir::new()?;
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let cas_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(
            <FilesystemStore>::new(&FilesystemSpec {
                content_path: path("content"),
                temp_path: path("temp"),
                ..Default::default()
            })
            .await?,
        ),
        Store::new(MemoryStore::new(&MemorySpec::default())),
    ));
    let config = Arc::new(LocalWorkerConfig {
        work_directory: path("work"),
        ..Default::default()
    });
    let ac_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let start = || {
        new_local_worker(
            config.clone(),
            cas_store.clone(),
            Some(ac_store.clone()),
            cas_store.clone(),
        )
    };

    let first = start().await?;
    let beside = start().await?;
    assert_ne!(beside.worker_id(), first.worker_id());
    let first_id = first.worker_id().to_string();
    // Nothing in this binary forks, so the lock goes with the last worker.
    drop(beside);
    drop(first);

    let restarted = start().await?;
    assert_eq!(restarted.worker_id(), first_id);
    Ok(())
}

/// An id file written on another host (a volume copied from another
/// machine) is not this process's predecessor's: it takes a new id.
#[nativelink_test]
async fn an_id_kept_on_another_host_is_not_reused() -> Result<(), Error> {
    let dir = TempDir::new()?;
    let work = dir.path().join("work");
    let (id, lock) = kept_beside(&work, "w-");
    drop(lock);
    std::fs::write(
        dir.path().join("work.worker_id"),
        format!("another-host\n{id}"),
    )?;
    let (copied, _lock) = kept_beside(&work, "w-");
    assert_ne!(copied, id);
    assert!(logs_contain("kept on another host"));
    Ok(())
}
