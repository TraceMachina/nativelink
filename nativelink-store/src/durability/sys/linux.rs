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

use nativelink_error::Error;
use nativelink_util::fs::FileSlot;

/// Zero-sized durability barrier delegating directly to `sync_all`. Linux
/// filesystem journals (ext4/XFS/btrfs) already group-commit `fsync(2)`, so
/// there is no device-wide barrier to coalesce.
#[derive(Debug, Default)]
pub(in crate::durability) struct DurabilityBarrierImpl;

impl DurabilityBarrierImpl {
    pub(in crate::durability) async fn for_content_path(_content_path: &str) -> Self {
        Self
    }

    pub(in crate::durability) async fn flush_file(&self, file: &FileSlot) -> Result<(), Error> {
        file.as_ref().sync_all().await.map_err(Into::into)
    }

    #[allow(clippy::unnecessary_wraps)]
    pub(in crate::durability) const fn full_flush_count_for_test(&self) -> Option<u64> {
        None
    }
}

pub(in crate::durability) async fn flush_file_data(file: &FileSlot) -> Result<(), Error> {
    file.as_ref().sync_data().await.map_err(Into::into)
}

pub(in crate::durability) fn sync_for_publish(file: &std::fs::File) -> std::io::Result<()> {
    file.sync_all()
}

pub(in crate::durability) fn sync_data_for_publish(file: &std::fs::File) -> std::io::Result<()> {
    file.sync_data()
}
