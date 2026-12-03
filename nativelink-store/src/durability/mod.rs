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

//! Platform-independent durability barrier for `FilesystemStore`.
//!
//! On macOS, naive per-file `F_FULLFSYNC` serializes at the storage device and
//! dominates many-small-blob uploads, so durability is split into a per-file
//! `fsync(2)` plus a shared device-wide barrier coalesced across concurrent
//! writers. On Linux and Windows, [`DurabilityBarrier`] is zero-sized and
//! delegates directly to `sync_all`.

pub mod coalescer;
mod sys;

use nativelink_error::Error;
use nativelink_util::fs::FileSlot;

/// Amortizes device-wide durability barriers on platforms that need it
/// (macOS) and compiles to a zero-sized `sync_all` wrapper elsewhere.
#[derive(Debug)]
pub struct DurabilityBarrier(sys::DurabilityBarrierImpl);

impl DurabilityBarrier {
    /// Initializes a durability barrier for a store rooted at `content_path`.
    ///
    /// Never fails store construction: if a platform optimization (such as a
    /// flush sentinel on a read-only volume) cannot be initialized, it logs a
    /// warning and degrades to per-file `sync_all`.
    pub async fn for_content_path(content_path: &str) -> Self {
        Self(sys::DurabilityBarrierImpl::for_content_path(content_path).await)
    }

    /// Makes `file`'s contents durable with `sync_all` semantics.
    pub async fn flush_file(&self, file: &FileSlot) -> Result<(), Error> {
        self.0.flush_file(file).await
    }

    /// Flushes a regenerable published file (such as an executable variant) to
    /// the device without paying a device-wide cache drain where not required.
    pub fn sync_for_publish(file: &std::fs::File) -> std::io::Result<()> {
        sys::sync_for_publish(file)
    }

    /// Returns the number of device-wide durability barriers issued by a flush
    /// coalescer, or `None` on platforms / configurations without one.
    #[allow(clippy::missing_const_for_fn)]
    pub fn full_flush_count_for_test(&self) -> Option<u64> {
        self.0.full_flush_count_for_test()
    }
}

#[cfg(test)]
mod tests {
    use nativelink_error::Error;
    use nativelink_macro::nativelink_test;
    use nativelink_util::fs;
    use tokio::io::AsyncWriteExt;

    use super::DurabilityBarrier;

    #[nativelink_test]
    async fn flush_file_and_sync_for_publish_succeed() -> Result<(), Error> {
        let temp_dir = tempfile::tempdir()?;
        let content_path = temp_dir.path().join("content");
        fs::create_dir_all(&content_path).await?;

        let barrier = DurabilityBarrier::for_content_path(
            content_path
                .to_str()
                .expect("tempdir path should be valid UTF-8"),
        )
        .await;

        let blob_path = content_path.join("blob.bin");
        let mut file = fs::create_file(&blob_path).await?;
        file.as_mut().write_all(b"durability test payload").await?;
        barrier.flush_file(&file).await?;
        drop(file);

        #[cfg(target_os = "macos")]
        assert!(
            barrier
                .full_flush_count_for_test()
                .is_some_and(|count| count >= 1),
            "expected macOS durability barrier to execute at least one coalesced flush"
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(barrier.full_flush_count_for_test(), None);

        // Open writable because Windows' `FlushFileBuffers` (`sync_all`)
        // requires `GENERIC_WRITE` access on the handle.
        let std_file = std::fs::OpenOptions::new().write(true).open(&blob_path)?;
        DurabilityBarrier::sync_for_publish(&std_file)?;
        Ok(())
    }

    #[nativelink_test]
    async fn for_content_path_falls_back_when_sentinel_cannot_be_created() -> Result<(), Error> {
        let temp_dir = tempfile::tempdir()?;
        // Parent directory does not exist, so opening `{content_path}.flush_sentinel`
        // fails on macOS and must degrade cleanly to per-file `sync_all`.
        let missing_content_path = temp_dir.path().join("missing_parent").join("content");
        let barrier = DurabilityBarrier::for_content_path(
            missing_content_path
                .to_str()
                .expect("tempdir path should be valid UTF-8"),
        )
        .await;

        assert_eq!(barrier.full_flush_count_for_test(), None);

        let blob_path = temp_dir.path().join("fallback_blob.bin");
        let mut file = fs::create_file(&blob_path).await?;
        file.as_mut().write_all(b"fallback payload").await?;
        barrier.flush_file(&file).await?;
        Ok(())
    }
}
