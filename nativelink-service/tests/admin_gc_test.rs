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

use core::time::Duration;
use std::time::UNIX_EPOCH;

use bytes::Bytes;
use nativelink_config::stores::{DedupSpec, MemorySpec, StoreSpec, VerifySpec};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::digest_function;
use nativelink_service::admin::{
    AssetSweepOptions, StoreDedupGcRequest, StoreRemoveDigest, StoreRemoveRequest, gc_store_dedup,
    remove_store_digests, sweep_expired_remote_assets,
};
use nativelink_service::remote_asset_proto::RemoteAssetArtifact;
use nativelink_store::dedup_store::DedupStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::verify_store::VerifyStore;
use nativelink_util::common::DigestInfo;
use nativelink_util::store_trait::{Store, StoreKey, StoreLike};
use pretty_assertions::assert_eq;
use prost_types::Timestamp;

const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HASH_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const HASH_D: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

#[nativelink_test]
async fn remove_store_digests_validates_upfront_and_supports_dry_run() -> Result<(), Error> {
    let store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let digest_a = DigestInfo::try_new(HASH_A, 5)?;
    let digest_b = DigestInfo::try_new(HASH_B, 5)?;
    store
        .update_oneshot(digest_a, Bytes::from_static(b"hello"))
        .await?;

    // An invalid digest later in the request must reject the entire request
    // before mutating earlier valid digests.
    let err = remove_store_digests(
        "CAS_ARTIFACTS_STORE",
        &store,
        &StoreRemoveRequest {
            digests: vec![
                StoreRemoveDigest {
                    hash: HASH_A.to_owned(),
                    size_bytes: 5,
                },
                StoreRemoveDigest {
                    hash: "not-hex".to_owned(),
                    size_bytes: 10,
                },
            ],
            dry_run: false,
        },
    )
    .await
    .expect_err("invalid digest must reject request before removing any keys");
    assert_eq!(err.code, Code::InvalidArgument);
    assert_eq!(store.has(digest_a).await?, Some(5));

    // Dry-run reports present vs missing without deleting anything.
    let dry = remove_store_digests(
        "CAS_ARTIFACTS_STORE",
        &store,
        &StoreRemoveRequest {
            digests: vec![
                StoreRemoveDigest {
                    hash: HASH_A.to_owned(),
                    size_bytes: 5,
                },
                StoreRemoveDigest {
                    hash: HASH_B.to_owned(),
                    size_bytes: 5,
                },
            ],
            dry_run: true,
        },
    )
    .await?;
    assert_eq!(dry.requested, 2);
    assert_eq!(dry.removed, 1);
    assert_eq!(dry.not_found, 1);
    assert!(dry.dry_run);
    assert_eq!(store.has(digest_a).await?, Some(5));

    // Real remove deletes `digest_a` and reports `digest_b` as not found.
    let applied = remove_store_digests(
        "CAS_ARTIFACTS_STORE",
        &store,
        &StoreRemoveRequest {
            digests: vec![
                StoreRemoveDigest {
                    hash: HASH_A.to_owned(),
                    size_bytes: 5,
                },
                StoreRemoveDigest {
                    hash: HASH_B.to_owned(),
                    size_bytes: 5,
                },
            ],
            dry_run: false,
        },
    )
    .await?;
    assert_eq!(applied.removed, 1);
    assert_eq!(applied.not_found, 1);
    assert!(!applied.dry_run);
    assert_eq!(store.has(digest_a).await?, None);
    assert_eq!(store.has(digest_b).await?, None);

    Ok(())
}

#[nativelink_test]
async fn gc_store_dedup_rejects_non_dedup_and_sweeps_wrapped_dedup() -> Result<(), Error> {
    let plain = Store::new(MemoryStore::new(&MemorySpec::default()));
    let err = gc_store_dedup("PLAIN_STORE", &plain, &StoreDedupGcRequest::default())
        .await
        .expect_err("non-dedup store must return InvalidArgument");
    assert_eq!(err.code, Code::InvalidArgument);

    let index = Store::new(MemoryStore::new(&MemorySpec::default()));
    let content = MemoryStore::new(&MemorySpec::default());
    let dedup = Store::new(DedupStore::new(
        &DedupSpec {
            index_store: StoreSpec::Memory(MemorySpec::default()),
            content_store: StoreSpec::Memory(MemorySpec::default()),
            min_size: 4 * 1024,
            normal_size: 8 * 1024,
            max_size: 16 * 1024,
            max_concurrent_fetch_per_get: 4,
        },
        index,
        Store::new(content.clone()),
    )?);
    let wrapped = Store::new(VerifyStore::new(
        &VerifySpec {
            verify_size: true,
            verify_hash: false,
            backend: StoreSpec::Memory(MemorySpec::default()),
        },
        dedup,
    ));

    let payload = vec![0x42_u8; 32 * 1024];
    let digest = DigestInfo::try_new(HASH_A, payload.len())?;
    wrapped.update_oneshot(digest, payload.into()).await?;
    assert!(content.len_for_test() > 0);

    let removed = remove_store_digests(
        "CAS_ARTIFACTS_STORE",
        &wrapped,
        &StoreRemoveRequest {
            digests: vec![StoreRemoveDigest {
                hash: HASH_A.to_owned(),
                size_bytes: 32 * 1024,
            }],
            dry_run: false,
        },
    )
    .await?;
    assert_eq!(removed.removed, 1);

    let report = gc_store_dedup(
        "CAS_ARTIFACTS_STORE",
        &wrapped,
        &StoreDedupGcRequest {
            min_age_secs: 0,
            dry_run: false,
            max_deletions: 0,
        },
    )
    .await?;
    assert_eq!(report.scanned_indexes, 0);
    assert!(report.deleted_chunks > 0);
    assert_eq!(content.len_for_test(), 0);

    Ok(())
}

#[nativelink_test]
async fn sweep_expired_remote_assets_handles_expired_dangling_and_corrupt_entries()
-> Result<(), Error> {
    let cas_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let asset_store = Store::new(MemoryStore::new(&MemorySpec::default()));

    let digest_perm = DigestInfo::try_new(HASH_A, 4)?;
    let digest_future = DigestInfo::try_new(HASH_B, 4)?;
    let digest_expired = DigestInfo::try_new(HASH_C, 4)?;
    let digest_dangling = DigestInfo::try_new(HASH_D, 4)?;

    // Only `perm`, `future`, and `expired` exist in CAS; `dangling` is absent.
    for d in [digest_perm, digest_future, digest_expired] {
        cas_store
            .update_oneshot(d, Bytes::from_static(b"data"))
            .await?;
    }

    let now = UNIX_EPOCH + Duration::from_secs(10_000);

    let perm_asset = RemoteAssetArtifact::new(
        format!("urn:nativelink:artifact:sha256:{HASH_A}"),
        vec![],
        digest_perm.into(),
        None,
        digest_function::Value::Sha256.into(),
    );
    let future_asset = RemoteAssetArtifact::new(
        format!("urn:nativelink:artifact:sha256:{HASH_B}"),
        vec![],
        digest_future.into(),
        Some(Timestamp {
            seconds: 20_000,
            nanos: 0,
        }),
        digest_function::Value::Sha256.into(),
    );
    let expired_asset = RemoteAssetArtifact::new(
        format!("urn:nativelink:artifact:sha256:{HASH_C}"),
        vec![],
        digest_expired.into(),
        Some(Timestamp {
            seconds: 1,
            nanos: 0,
        }),
        digest_function::Value::Sha256.into(),
    );
    let dangling_asset = RemoteAssetArtifact::new(
        format!("urn:nativelink:artifact:sha256:{HASH_D}"),
        vec![],
        digest_dangling.into(),
        None,
        digest_function::Value::Sha256.into(),
    );

    for asset in [&perm_asset, &future_asset, &expired_asset, &dangling_asset] {
        asset_store
            .update_oneshot(asset.digest(), asset.as_bytes())
            .await?;
    }
    // Plant one non-asset entry to confirm decode errors are skipped, not deleted.
    let junk_key = StoreKey::from("unrelated-key".to_owned());
    asset_store
        .update_oneshot(junk_key.borrow(), Bytes::from_static(b"\xff\xff\xff\xff"))
        .await?;

    // Dry-run sees expired + dangling + decode error without deleting anything.
    let dry = sweep_expired_remote_assets(
        &asset_store,
        Some(&cas_store),
        &AssetSweepOptions {
            now,
            remove_dangling_blobs: true,
            dry_run: true,
            max_deletions: 0,
        },
    )
    .await?;
    assert_eq!(dry.scanned_records, 4);
    assert_eq!(dry.expired_records, 1);
    assert_eq!(dry.dangling_records, 1);
    assert_eq!(dry.deleted_records, 0);
    assert_eq!(dry.decode_errors, 1);
    assert!(asset_store.has(expired_asset.digest()).await?.is_some());
    assert!(asset_store.has(dangling_asset.digest()).await?.is_some());

    // Sweep expired only (remove_dangling_blobs = false).
    let expired_only = sweep_expired_remote_assets(
        &asset_store,
        None,
        &AssetSweepOptions {
            now,
            remove_dangling_blobs: false,
            dry_run: false,
            max_deletions: 0,
        },
    )
    .await?;
    assert_eq!(expired_only.expired_records, 1);
    assert_eq!(expired_only.dangling_records, 0);
    assert_eq!(expired_only.deleted_records, 1);
    assert_eq!(asset_store.has(expired_asset.digest()).await?, None);
    assert!(asset_store.has(dangling_asset.digest()).await?.is_some());

    // Sweep with remove_dangling_blobs = true removes the dangling record while
    // keeping active permanent/future assets and the non-asset entry intact.
    let dangling_sweep = sweep_expired_remote_assets(
        &asset_store,
        Some(&cas_store),
        &AssetSweepOptions {
            now,
            remove_dangling_blobs: true,
            dry_run: false,
            max_deletions: 0,
        },
    )
    .await?;
    assert_eq!(dangling_sweep.scanned_records, 3);
    assert_eq!(dangling_sweep.expired_records, 0);
    assert_eq!(dangling_sweep.dangling_records, 1);
    assert_eq!(dangling_sweep.deleted_records, 1);
    assert_eq!(dangling_sweep.decode_errors, 1);
    assert_eq!(asset_store.has(dangling_asset.digest()).await?, None);
    assert!(asset_store.has(perm_asset.digest()).await?.is_some());
    assert!(asset_store.has(future_asset.digest()).await?.is_some());
    assert!(asset_store.has(junk_key).await?.is_some());

    Ok(())
}
