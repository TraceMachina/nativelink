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
//! writers. Everywhere else, [`DurabilityBarrier`] is zero-sized and delegates
//! directly to `sync_all`.

mod sys;

use nativelink_error::Error;
use nativelink_util::fs::FileSlot;

use crate::filesystem_profile::ResolvedSyncMode;

/// Amortizes device-wide durability barriers on platforms that need it
/// (macOS) and compiles to a zero-sized `sync_all` wrapper elsewhere.
///
/// Honors [`ResolvedSyncMode`]:
/// - [`ResolvedSyncMode::Full`]: full durability (`sync_all`, or coalesced
///   `F_FULLFSYNC` on macOS).
/// - [`ResolvedSyncMode::Data`]: `sync_data` (`fdatasync`), without creating
///   a macOS flush sentinel.
/// - [`ResolvedSyncMode::None`]: no-op, without creating a flush sentinel.
#[derive(Debug)]
pub struct DurabilityBarrier {
    sync_mode: ResolvedSyncMode,
    inner: Option<sys::DurabilityBarrierImpl>,
}

impl DurabilityBarrier {
    /// Initializes a durability barrier with full (`sync_all`) durability for
    /// a store rooted at `content_path`.
    pub async fn for_content_path(content_path: &str) -> Self {
        Self::for_content_path_with_mode(content_path, ResolvedSyncMode::Full).await
    }

    /// Initializes a durability barrier for a store rooted at `content_path`
    /// using the given [`ResolvedSyncMode`].
    ///
    /// Never fails store construction: if a platform optimization (such as a
    /// flush sentinel on a read-only volume) cannot be initialized, it logs a
    /// warning and degrades to per-file `sync_all`.
    pub async fn for_content_path_with_mode(
        content_path: &str,
        sync_mode: ResolvedSyncMode,
    ) -> Self {
        let inner = match sync_mode {
            ResolvedSyncMode::Full => {
                Some(sys::DurabilityBarrierImpl::for_content_path(content_path).await)
            }
            ResolvedSyncMode::Data | ResolvedSyncMode::None => None,
        };
        Self { sync_mode, inner }
    }

    /// Returns the active [`ResolvedSyncMode`].
    #[must_use]
    pub const fn sync_mode(&self) -> ResolvedSyncMode {
        self.sync_mode
    }

    /// Makes `file`'s contents durable according to this barrier's
    /// [`ResolvedSyncMode`].
    pub async fn flush_file(&self, file: &FileSlot) -> Result<(), Error> {
        match self.sync_mode {
            ResolvedSyncMode::Full => {
                if let Some(inner) = &self.inner {
                    inner.flush_file(file).await
                } else {
                    file.as_ref().sync_all().await.map_err(Into::into)
                }
            }
            ResolvedSyncMode::Data => file.as_ref().sync_data().await.map_err(Into::into),
            ResolvedSyncMode::None => Ok(()),
        }
    }

    /// Flushes a regenerable published file (such as an executable variant) to
    /// the device using full publish semantics.
    pub fn sync_for_publish(file: &std::fs::File) -> std::io::Result<()> {
        sys::sync_for_publish(file)
    }

    /// Flushes a regenerable published file according to `sync_mode`.
    pub fn sync_for_publish_with_mode(
        file: &std::fs::File,
        sync_mode: ResolvedSyncMode,
    ) -> std::io::Result<()> {
        match sync_mode {
            ResolvedSyncMode::Full => sys::sync_for_publish(file),
            ResolvedSyncMode::Data => file.sync_data(),
            ResolvedSyncMode::None => Ok(()),
        }
    }

    /// Returns the number of device-wide durability barriers issued by a flush
    /// coalescer, or `None` on platforms / configurations without one.
    #[allow(clippy::missing_const_for_fn)]
    pub fn full_flush_count_for_test(&self) -> Option<u64> {
        self.inner
            .as_ref()
            .and_then(sys::DurabilityBarrierImpl::full_flush_count_for_test)
    }
}

#[cfg(test)]
mod tests {
    use nativelink_error::Error;
    use nativelink_macro::nativelink_test;
    use nativelink_util::fs;
    use tokio::io::AsyncWriteExt;

    use super::DurabilityBarrier;
    use crate::filesystem_profile::ResolvedSyncMode;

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
    async fn data_and_none_sync_modes_skip_flush_coalescer_and_succeed() -> Result<(), Error> {
        let temp_dir = tempfile::tempdir()?;
        let content_path = temp_dir.path().join("content");
        fs::create_dir_all(&content_path).await?;
        let content_str = content_path
            .to_str()
            .expect("tempdir path should be valid UTF-8");

        for mode in [ResolvedSyncMode::Data, ResolvedSyncMode::None] {
            let barrier = DurabilityBarrier::for_content_path_with_mode(content_str, mode).await;
            assert_eq!(barrier.sync_mode(), mode);
            assert_eq!(barrier.full_flush_count_for_test(), None);

            let blob_path = content_path.join(format!("blob-{mode}.bin"));
            let mut file = fs::create_file(&blob_path).await?;
            file.as_mut().write_all(b"payload").await?;
            barrier.flush_file(&file).await?;
            drop(file);

            let std_file = std::fs::OpenOptions::new().write(true).open(&blob_path)?;
            DurabilityBarrier::sync_for_publish_with_mode(&std_file, mode)?;
        }

        // Neither Data nor None should create a macOS `.flush_sentinel` file.
        assert!(!temp_dir.path().join("content.flush_sentinel").exists());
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
