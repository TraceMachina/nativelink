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

use core::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use nativelink_config::stores::{FastSlowSpec, MemorySpec, StoreDirection, StoreSpec, VerifySpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::build::bazel::remote::execution::v2::{
    ActionResult as ProtoActionResult, Directory, DirectoryNode, FileNode, OutputDirectory,
    OutputFile, Tree,
};
use nativelink_store::ac_utils::serialize_and_upload_message;
use nativelink_store::completeness_checking_store::CompletenessCheckingStore;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::verify_store::VerifyStore;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::store_trait::{
    RemoveItemCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};

const ROOT_FILE: DigestInfo = DigestInfo::new([0u8; 32], 0);
const ROOT_DIRECTORY: DigestInfo = DigestInfo::new([1u8; 32], 0);
const CHILD_FILE: DigestInfo = DigestInfo::new([2u8; 32], 0);
const OUTPUT_FILE: DigestInfo = DigestInfo::new([4u8; 32], 0);
const STDOUT: DigestInfo = DigestInfo::new([5u8; 32], 0);
const STDERR: DigestInfo = DigestInfo::new([6u8; 32], 0);

async fn setup_with_backend(
    backend_store: Store,
) -> Result<(Arc<CompletenessCheckingStore>, Arc<MemoryStore>, DigestInfo), Error> {
    let cas_store = MemoryStore::new(&MemorySpec::default());
    let ac_store = CompletenessCheckingStore::new(backend_store, Store::new(cas_store.clone()));

    cas_store.update_oneshot(ROOT_FILE, "".into()).await?;
    // Note: Explicitly not uploading `ROOT_DIRECTORY`. See: TraceMachina/nativelink#747.
    cas_store.update_oneshot(CHILD_FILE, "".into()).await?;
    cas_store.update_oneshot(OUTPUT_FILE, "".into()).await?;
    cas_store.update_oneshot(STDOUT, "".into()).await?;
    cas_store.update_oneshot(STDERR, "".into()).await?;

    let tree = Tree {
        root: Some(Directory {
            files: vec![FileNode {
                digest: Some(ROOT_FILE.into()),
                ..Default::default()
            }],
            directories: vec![DirectoryNode {
                digest: Some(ROOT_DIRECTORY.into()),
                ..Default::default()
            }],
            ..Default::default()
        }),
        children: vec![Directory {
            files: vec![FileNode {
                digest: Some(CHILD_FILE.into()),
                ..Default::default()
            }],
            ..Default::default()
        }],
    };

    let tree_digest = serialize_and_upload_message(
        &tree,
        cas_store.as_pin(),
        &mut DigestHasherFunc::Blake3.hasher(),
    )
    .await?;

    let output_directory = OutputDirectory {
        tree_digest: Some(tree_digest.into()),
        ..Default::default()
    };

    serialize_and_upload_message(
        &output_directory,
        cas_store.as_pin(),
        &mut DigestHasherFunc::Blake3.hasher(),
    )
    .await?;

    let action_result = ProtoActionResult {
        output_files: vec![OutputFile {
            digest: Some(OUTPUT_FILE.into()),
            ..Default::default()
        }],
        output_directories: vec![output_directory],
        stdout_digest: Some(STDOUT.into()),
        stderr_digest: Some(STDERR.into()),
        ..Default::default()
    };

    // The structure of the action result is not following the spec, but is simplified for testing purposes.
    let action_result_digest = serialize_and_upload_message(
        &action_result,
        ac_store.as_pin(),
        &mut DigestHasherFunc::Blake3.hasher(),
    )
    .await?;

    Ok((ac_store, cas_store, action_result_digest))
}

async fn setup() -> Result<(Arc<CompletenessCheckingStore>, Arc<MemoryStore>, DigestInfo), Error> {
    setup_with_backend(Store::new(MemoryStore::new(&MemorySpec::default()))).await
}

fn fast_slow(fast: Store, slow: Store) -> Arc<FastSlowStore> {
    FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        fast,
        slow,
    )
}

/// Same fixture as `setup`, but the AC backend is a fast-slow pair so that
/// `remove_cached` has a cache tier to drop and a durable tier to keep.
async fn setup_fast_slow_ac() -> Result<
    (
        Arc<CompletenessCheckingStore>,
        Arc<MemoryStore>,
        Arc<MemoryStore>,
        DigestInfo,
    ),
    Error,
> {
    let fast = MemoryStore::new(&MemorySpec::default());
    let slow = MemoryStore::new(&MemorySpec::default());
    let backend = Store::new(fast_slow(
        Store::new(fast.clone()),
        Store::new(slow.clone()),
    ));
    let (ac_store, _cas_store, action_result_digest) = setup_with_backend(backend).await?;
    Ok((ac_store, fast, slow, action_result_digest))
}

#[nativelink_test]
async fn verify_has_function_call_checks_cas() -> Result<(), Error> {
    {
        // Completeness check should succeed when all digests exist in CAS.

        let (ac_store, _cas_store, action_result_digest) = setup().await?;

        let res = ac_store
            .has_many(&[action_result_digest.into()])
            .await
            .unwrap();
        assert!(
            res[0].is_some(),
            "Results should be some with all items in CAS."
        );
    }

    {
        // Completeness check should fail when root file digest is missing.

        let (ac_store, cas_store, action_result_digest) = setup().await?;

        cas_store.remove_entry(ROOT_FILE.into()).await;

        let res = ac_store
            .has_many(&[action_result_digest.into()])
            .await
            .unwrap();
        assert!(
            res[0].is_none(),
            "Results should be none with missing root file."
        );
    }

    {
        // Completeness check should fail when child file digest is missing.

        let (ac_store, cas_store, action_result_digest) = setup().await?;

        cas_store.remove_entry(CHILD_FILE.into()).await;
        let res = ac_store
            .has_many(&[action_result_digest.into()])
            .await
            .unwrap();
        assert!(
            res[0].is_none(),
            "Results should be none with missing root file."
        );
    }

    {
        // Completeness check should fail when output file digest is missing.

        let (ac_store, cas_store, action_result_digest) = setup().await?;

        cas_store.remove_entry(OUTPUT_FILE.into()).await;
        let res = ac_store
            .has_many(&[action_result_digest.into()])
            .await
            .unwrap();
        assert!(
            res[0].is_none(),
            "Results should be none with missing root file."
        );
    }

    {
        // Completeness check should fail when stdout digest is missing.

        let (ac_store, cas_store, action_result_digest) = setup().await?;

        cas_store.remove_entry(STDOUT.into()).await;
        let res = ac_store
            .has_many(&[action_result_digest.into()])
            .await
            .unwrap();
        assert!(
            res[0].is_none(),
            "Results should be none with missing root file."
        );
    }

    {
        // Completeness check should fail when stderr digest is missing.

        let (ac_store, cas_store, action_result_digest) = setup().await?;

        cas_store.remove_entry(STDERR.into()).await;
        let res = ac_store
            .has_many(&[action_result_digest.into()])
            .await
            .unwrap();
        assert!(
            res[0].is_none(),
            "Results should be none with missing root file."
        );
    }

    Ok(())
}

/// An output whose copy in the CAS has another length than its digest
/// names is missing, so the result is not served and the action runs again,
/// which uploads the output over the bad copy.
#[nativelink_test]
async fn an_output_of_another_length_is_not_complete() -> Result<(), Error> {
    let (ac_store, cas_store, action_result_digest) = setup().await?;
    cas_store.update_oneshot(OUTPUT_FILE, "abc".into()).await?;
    let res = ac_store.has_many(&[action_result_digest.into()]).await?;
    assert_eq!(res[0], None);
    Ok(())
}

#[nativelink_test]
async fn verify_completeness_get() -> Result<(), Error> {
    {
        // Completeness check in get call should succeed when all digests exist in CAS.

        let (ac_store, _cas_store, action_result_digest) = setup().await?;

        assert!(
            ac_store
                .get_part_unchunked(action_result_digest, 0, None)
                .await
                .is_ok(),
            ".get() should succeed with all items in CAS",
        );
    }

    {
        // Completeness check in get call should fail when digest is missing in CAS.

        let (ac_store, cas_store, action_result_digest) = setup().await?;

        cas_store.remove_entry(OUTPUT_FILE.into()).await;

        assert!(
            ac_store
                .get_part_unchunked(action_result_digest, 0, None)
                .await
                .is_err(),
            ".get() should fail with item missing in CAS",
        );
    }

    Ok(())
}

/// A store driver whose reads always fail with a configurable, non-`NotFound`
/// backend error. Used to prove that a genuine backend read failure on the
/// action-result record is surfaced with its real code rather than laundered
/// into a `NotFound` "miss".
#[derive(Debug, MetricsComponent)]
struct AlwaysErrStore {
    code: Code,
}

#[async_trait]
impl StoreDriver for AlwaysErrStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _keys: &[StoreKey<'_>],
        _results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Err(make_err!(
            self.code,
            "injected backend failure in has_with_results"
        ))
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        Err(make_err!(self.code, "injected backend failure in update"))
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        Err(make_err!(self.code, "injected backend failure in get_part"))
    }

    fn inner_store(&self, _key: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(
        self: Arc<Self>,
        _callback: Arc<dyn RemoveItemCallback>,
    ) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(AlwaysErrStore);

/// Regression: a real backend read/decode failure on the action-result record
/// must propagate with its underlying, non-`NotFound` code — it must NOT be
/// collapsed into `Code::NotFound`. A `NotFound` miss tells the client the
/// result does not exist and to re-execute; a backend fault (unavailable
/// Redis, decode failure) is transient and retryable, and serving it as a
/// clean miss silently discards a valid cached result. The genuine
/// eviction-miss path (referent absent) is covered by
/// `verify_has_function_call_checks_cas` and stays `NotFound`.
#[nativelink_test]
async fn backend_error_on_record_propagates_as_non_not_found() -> Result<(), Error> {
    let make_store = || {
        let ac_store = Store::new(Arc::new(AlwaysErrStore {
            code: Code::Unavailable,
        }));
        let cas_store = Store::new(MemoryStore::new(&MemorySpec::default()));
        CompletenessCheckingStore::new(ac_store, cas_store)
    };
    let some_digest = DigestInfo::new([9u8; 32], 123);

    // get_part path (nix narinfo GET / Bazel AC get).
    let get_err = make_store()
        .get_part_unchunked(some_digest, 0, None)
        .await
        .expect_err("a backend read failure must not be swallowed into a hit");
    assert_ne!(
        get_err.code,
        Code::NotFound,
        "backend fault must not masquerade as a NotFound miss (would 404)"
    );
    assert_eq!(
        get_err.code,
        Code::Unavailable,
        "backend fault must propagate with its real code"
    );

    // has path (nix narinfo HEAD / Bazel AC has).
    let has_err = make_store()
        .has(some_digest)
        .await
        .expect_err("a backend read failure on has must not be swallowed into a miss");
    assert_ne!(
        has_err.code,
        Code::NotFound,
        "backend fault on has must not masquerade as a NotFound miss (would 404)"
    );
    assert_eq!(
        has_err.code,
        Code::Unavailable,
        "backend fault on has must propagate with its real code"
    );

    Ok(())
}

#[nativelink_test]
async fn remove_drops_the_ac_entry_from_the_backend() -> Result<(), Error> {
    let (ac_store, _cas_store, action_result_digest) = setup().await?;
    let key = StoreKey::from(action_result_digest);
    assert!(
        ac_store.has(key.borrow()).await?.is_some(),
        "entry should be present before remove"
    );
    assert!(
        Pin::new(ac_store.as_ref()).remove(key.borrow()).await?,
        "remove should report the backend entry it dropped"
    );
    assert!(
        ac_store.has(key.borrow()).await?.is_none(),
        "entry should be gone after remove"
    );
    assert!(
        !Pin::new(ac_store.as_ref()).remove(key.borrow()).await?,
        "a second remove should report nothing left"
    );
    Ok(())
}

#[nativelink_test]
async fn remove_cached_drops_only_the_fast_tier_copy() -> Result<(), Error> {
    let (ac_store, fast, slow, action_result_digest) = setup_fast_slow_ac().await?;
    let key = StoreKey::from(action_result_digest);
    assert!(fast.has(key.borrow()).await?.is_some());
    assert!(slow.has(key.borrow()).await?.is_some());
    assert!(
        Pin::new(ac_store.as_ref())
            .remove_cached(key.borrow())
            .await?,
        "remove_cached should report the fast-tier copy it dropped"
    );
    assert_eq!(fast.has(key.borrow()).await?, None);
    assert!(
        slow.has(key.borrow()).await?.is_some(),
        "the durable copy must survive remove_cached"
    );
    // The entry still reads back, healed from the slow tier.
    ac_store
        .get_part_unchunked(action_result_digest, 0, None)
        .await?;
    Ok(())
}

#[nativelink_test]
async fn verify_store_repair_drops_a_corrupt_cached_ac_entry() -> Result<(), Error> {
    let (ac_store, fast, slow, action_result_digest) = setup_fast_slow_ac().await?;
    let key = StoreKey::from(action_result_digest);
    // Corrupt only the fast-tier copy: a truncated ActionResult (empty bytes
    // decode as a default ActionResult) under the real digest, so the entry
    // still decodes but fails the size check.
    fast.update_oneshot(action_result_digest, "".into()).await?;
    let checked = VerifyStore::new(
        &VerifySpec {
            backend: StoreSpec::Memory(MemorySpec::default()),
            verify_size: true,
            verify_hash: false,
        },
        Store::new(ac_store.clone()),
    );
    let err = checked
        .get_part_unchunked(action_result_digest, 0, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::DataLoss);
    // Repair must drop the corrupt fast-tier copy through the
    // completeness-checking layer; the repair read then re-heals the
    // cache from the durable copy, so the fast tier holds the
    // full-size entry again instead of the truncated one.
    let healed = fast
        .get_part_unchunked(action_result_digest, 0, None)
        .await?;
    assert_eq!(
        healed.len() as u64,
        action_result_digest.size_bytes(),
        "the fast tier should hold the healed full-size copy after repair"
    );
    assert!(
        slow.has(key.borrow()).await?.is_some(),
        "the durable copy must survive repair"
    );
    // A later read heals from the durable copy.
    checked
        .get_part_unchunked(action_result_digest, 0, None)
        .await?;
    Ok(())
}
