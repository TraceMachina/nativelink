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

use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_util::fs::FileSlot;
use nativelink_util::spawn_blocking;
use tracing::warn;

use super::coalescer::{DEFAULT_ACCUMULATION_WINDOW, FlushCoalescer};

/// macOS durability barrier: splits `sync_all` (`F_FULLFSYNC`) into per-file
/// `fsync(2)` plus a shared device-wide `F_FULLFSYNC` round via
/// [`FlushCoalescer`].
///
/// `None` when the sentinel could not be created (e.g. read-only content
/// volume); uploads then fall back to per-file `sync_all`.
#[derive(Debug)]
pub(in crate::durability) struct DurabilityBarrierImpl {
    coalescer: Option<Arc<FlushCoalescer>>,
}

impl DurabilityBarrierImpl {
    pub(in crate::durability) async fn for_content_path(content_path: &str) -> Self {
        let coalescer = open_flush_coalescer(content_path)
            .await
            .inspect_err(|err| {
                warn!(
                    ?err,
                    "Failed to create flush coalescer; falling back to per-file sync_all"
                );
            })
            .ok();
        Self { coalescer }
    }

    pub(in crate::durability) async fn flush_file(&self, file: &FileSlot) -> Result<(), Error> {
        let Some(coalescer) = &self.coalescer else {
            return file.as_ref().sync_all().await.map_err(Into::into);
        };
        flush_file_data(file).await?;
        coalescer.commit().await
    }

    pub(in crate::durability) fn full_flush_count_for_test(&self) -> Option<u64> {
        self.coalescer
            .as_ref()
            .map(|coalescer| coalescer.full_flush_count())
    }
}

/// Flushes file data on macOS using plain `fsync(2)` instead of `File::sync_data()`
/// (which macOS/Rust stdlib maps to an uncoalesced device-wide `F_FULLFSYNC`).
pub(in crate::durability) async fn flush_file_data(file: &FileSlot) -> Result<(), Error> {
    // Dup the handle so the blocking task owns its own fd: if this future
    // is cancelled mid-await, the temp file's fd can close and be reused,
    // and an already-started blocking task must never fsync an unrelated
    // descriptor.
    let file_dup = file
        .as_ref()
        .try_clone()
        .await
        .err_tip(|| "Failed to dup fd for fsync in filesystem store")?
        .into_std()
        .await;
    // Deliberately NOT via `fs::call_with_permit`: the caller's `FileSlot`
    // already holds an open-file permit, so requiring a second one here
    // deadlocks when the semaphore is drained (the #2051 regression test
    // pins at one permit).
    spawn_blocking!("filesystem_store_fsync", move || {
        fsync_file(&file_dup)
            .map_err(|err| Error::from(err).append("fsync failed in filesystem store"))
    })
    .await
    .err_tip(|| "Failed to join fsync task in filesystem store")?
}

/// Flushes `file` using plain `fsync(2)` (no multi-ms `F_FULLFSYNC`
/// device-cache drain), retrying `EINTR`.
pub(in crate::durability) fn sync_for_publish(file: &std::fs::File) -> std::io::Result<()> {
    fsync_file(file)
}

/// Flushes a published file in `ResolvedSyncMode::Data` using plain `fsync(2)`
/// on macOS (avoiding stdlib's `F_FULLFSYNC` mapping of `sync_data`).
pub(in crate::durability) fn sync_data_for_publish(file: &std::fs::File) -> std::io::Result<()> {
    fsync_file(file)
}

fn fsync_file(file: &std::fs::File) -> std::io::Result<()> {
    loop {
        // SAFETY: `file` owns an open fd for the duration of the call.
        if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        // std's sync_all retries EINTR (cvt_r); match it.
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

async fn open_flush_coalescer(content_path: &str) -> Result<Arc<FlushCoalescer>, Error> {
    // Sibling of `content_path` (never inside it): the startup scan and
    // `move_old_cache` sweep everything under the content root.
    let sentinel_path = format!("{content_path}.flush_sentinel");
    let sentinel = spawn_blocking!("filesystem_store_flush_sentinel_open", move || {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&sentinel_path)
            .map_err(|e| {
                make_err!(
                    Code::Internal,
                    "Failed to create flush sentinel {sentinel_path}: {e:?}"
                )
            })
    })
    .await
    .err_tip(|| "Failed to join flush sentinel open task")??;

    let sentinel = Arc::new(sentinel);
    Ok(FlushCoalescer::spawn(
        Arc::new(move || {
            // Keep the sentinel dirty so the flush is never a no-op.
            // Best-effort: a failed write (e.g. ENOSPC on a full CoW volume)
            // must not fail the whole round — the fcntl below is what provides
            // the device-cache drain.
            if let Err(err) = sentinel.write_at(b"f", 0) {
                warn!(?err, "Flush sentinel write failed; issuing flush anyway");
            }
            loop {
                // SAFETY: `sentinel` owns an open fd for the duration of the call.
                if unsafe { libc::fcntl(sentinel.as_raw_fd(), libc::F_FULLFSYNC) } != -1 {
                    return Ok(());
                }
                let err = std::io::Error::last_os_error();
                // std's sync_all retries EINTR (cvt_r); match it.
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(Error::from(err).append("F_FULLFSYNC failed in flush coalescer"));
                }
            }
        }),
        DEFAULT_ACCUMULATION_WINDOW,
    ))
}
