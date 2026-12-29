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

use std::io::SeekFrom;

use nativelink_macro::nativelink_test;
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::fs::{self, DEFAULT_READ_BUFF_SIZE};
use pretty_assertions::assert_eq;
use sha2::{Digest, Sha256};
use tokio::io::AsyncSeekExt;

#[nativelink_test]
async fn sha256_digest_for_file() -> Result<(), Box<dyn core::error::Error>> {
    const LARGE: usize = 3 * 1024 * 1024 + 12345;
    let path = std::env::temp_dir().join("digest_hasher_test_sha256");
    for (size, start, has_size_hint) in [
        (0, 0, true),
        (1, 0, true),
        (DEFAULT_READ_BUFF_SIZE, 0, true),
        (DEFAULT_READ_BUFF_SIZE + 1, 0, true),
        (LARGE, 0, true),
        (LARGE, 0, false),
        (LARGE, 100, true),
    ] {
        let data: Vec<u8> = (0..=250).cycle().take(size).collect();
        tokio::fs::write(&path, &data).await?;
        let mut file = fs::open_file(&path, 0, u64::MAX).await?.into_inner();
        file.seek(SeekFrom::Start(start as u64)).await?;

        let (digest, mut file) = DigestHasherFunc::Sha256
            .hasher()
            .digest_for_file(&path, file, has_size_hint.then_some(size as u64))
            .await?;

        let expected = Sha256::digest(&data[start..]).into();
        assert_eq!(digest, DigestInfo::new(expected, (size - start) as u64));
        assert_eq!(file.stream_position().await?, size as u64);
    }
    tokio::fs::remove_file(&path).await?;
    Ok(())
}
