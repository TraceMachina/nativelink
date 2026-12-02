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

use nativelink_config::stores::MemorySpec;
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_store::ac_utils::compute_buf_digest;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::store_trait::{READ_HASH_SAMPLE_EVERY, Store, StoreLike};
use pretty_assertions::assert_eq;

#[test]
fn add_store_rejects_duplicate_name() {
    let store_manager = StoreManager::new();
    store_manager
        .add_store("dup", Store::new(MemoryStore::new(&MemorySpec::default())))
        .expect("first add_store should succeed");
    let err = store_manager
        .add_store("dup", Store::new(MemoryStore::new(&MemorySpec::default())))
        .expect_err("duplicate store name must be rejected");
    assert_eq!(err.code, Code::AlreadyExists);
}

/// The handles services read through come from the manager, so that is where
/// reads start being sampled for hashing.
#[nativelink_test]
async fn handles_from_the_manager_sample_their_reads() -> Result<(), Error> {
    let memory = MemoryStore::new(&MemorySpec::default());
    let digest = compute_buf_digest(b"what was stored", &mut DigestHasherFunc::Sha256.hasher());
    // The right length, not the bytes the digest names.
    memory
        .update_oneshot(digest, "what is served!".into())
        .await?;

    let store_manager = StoreManager::new();
    store_manager.add_store("cas", Store::new(memory))?;
    let store = store_manager.get_store("cas").expect("the store was added");

    for _ in 1..READ_HASH_SAMPLE_EVERY {
        assert_eq!(
            store.get_part_unchunked(digest, 0, None).await?,
            "what is served!"
        );
    }
    // A second handle from the manager counts on the same store.
    let err = store_manager
        .get_store("cas")
        .expect("the store was added")
        .get_part_unchunked(digest, 0, None)
        .await
        .expect_err("the sampled read is hashed");
    assert_eq!(err.code, Code::DataLoss, "{err:?}");
    Ok(())
}
