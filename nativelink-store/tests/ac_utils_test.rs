// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

use std::env;
use std::ffi::OsString;

use nativelink_config::stores::{FastSlowSpec, MemorySpec, StoreDirection, StoreSpec};
use nativelink_error::{Code, Error, ErrorContext, ResultExt};
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::Action;
use nativelink_store::ac_utils::get_and_decode_digest;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_util::common::{DigestInfo, fs};
use nativelink_util::store_trait::{Store, StoreLike, UploadSizeInfo};
use pretty_assertions::assert_eq;
use rand::Rng;
use tokio::io::AsyncWriteExt;

/// Get temporary path from either `TEST_TMPDIR` or best effort temp directory if
/// not set.
async fn make_temp_path(data: &str) -> OsString {
    let dir = format!(
        "{}/{}",
        env::var("TEST_TMPDIR").unwrap_or_else(|_| env::temp_dir().to_str().unwrap().to_string()),
        rand::rng().random::<u64>(),
    );
    fs::create_dir_all(&dir).await.unwrap();
    OsString::from(format!("{dir}/{data}"))
}

const HASH1: &str = "0123456789abcdef000000000000000000000000000000000123456789abcdef";
const HASH1_SIZE: i64 = 147;

// Regression test for bug created when implementing FileSlot
// where the timeout() success condition was breaking out of the outer
// loop resulting in the file always being created with <= 4096 bytes.
#[nativelink_test]
async fn upload_file_to_store_with_large_file() -> Result<(), Error> {
    let filepath = make_temp_path("test.txt").await;
    let expected_data = vec![0x88; 1024 * 1024]; // 1MB.
    let store = MemoryStore::new(&MemorySpec::default());
    let digest = DigestInfo::try_new(HASH1, expected_data.len())?; // Dummy hash data.
    {
        // Write 1MB of 0x88s to the file.
        let mut file = tokio::fs::File::create(&filepath)
            .await
            .err_tip(|| "Could not open file")?;
        file.write_all(&expected_data)
            .await
            .err_tip(|| "Could not write to file")?;
        file.flush().await.err_tip(|| "Could not flush file")?;
        file.sync_all().await.err_tip(|| "Could not sync file")?;
    }
    {
        // Upload our file.
        let file = fs::open_file(&filepath, 0, u64::MAX)
            .await
            .unwrap()
            .into_inner();
        store
            .update_with_whole_file(
                digest,
                filepath,
                file,
                UploadSizeInfo::ExactSize(expected_data.len() as u64),
            )
            .await?;
    }
    {
        // Check to make sure the file was saved correctly to the store.
        let store_data = store.get_part_unchunked(digest, 0, None).await?;
        assert_eq!(store_data.len(), expected_data.len());
        assert_eq!(store_data, expected_data);
    }
    Ok(())
}

#[nativelink_test]
async fn unexpected_not_found_keeps_error_stack() -> Result<(), Error> {
    let store = MemoryStore::new(&MemorySpec::default());
    let digest = DigestInfo::try_new(HASH1, HASH1_SIZE)?;
    let original = store
        .get_part_unchunked(digest, 0, Some(10 << 20))
        .await
        .unwrap_err();
    assert_eq!(original.context, ErrorContext::None);
    assert!(original.messages.len() > 1);
    let err = get_and_decode_digest::<Action>(store.as_ref(), digest.into())
        .await
        .unwrap_err();
    assert_eq!(err, original);
    Ok(())
}

#[nativelink_test]
async fn genuine_missing_digest_keeps_context() -> Result<(), Error> {
    let store = FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(MemoryStore::new(&MemorySpec::default())),
        Store::new(MemoryStore::new(&MemorySpec::default())),
    );
    let digest = DigestInfo::try_new(HASH1, HASH1_SIZE)?;
    let err = get_and_decode_digest::<Action>(store.as_ref(), digest.into())
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::NotFound);
    assert_eq!(err.messages.len(), 1);
    assert_eq!(
        err.context,
        ErrorContext::MissingDigest {
            hash: digest.packed_hash().to_string(),
            size: HASH1_SIZE,
            digest_function: None,
        }
    );
    Ok(())
}
