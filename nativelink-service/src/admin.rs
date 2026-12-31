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

//! Store and Remote Asset maintenance operations exposed over the admin REST
//! API: targeted digest removal, chunk-aware `DedupStore` mark-and-sweep GC,
//! and expired / dangling Remote Asset record sweeping.

use std::time::SystemTime;

use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_store::dedup_store::{DedupGcOptions, DedupGcReport, find_dedup_store};
use nativelink_store::store_manager::StoreManager;
use nativelink_util::common::DigestInfo;
use nativelink_util::store_trait::{Store, StoreKey, StoreLike, blob_presence};
use prost::Message;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::remote_asset_proto::RemoteAssetArtifact;

/// Default minimum chunk age (1 hour) for `DedupStore` GC when callers omit
/// `min_age_secs`, protecting concurrent multi-replica uploads.
pub const DEFAULT_DEDUP_GC_MIN_AGE_SECS: u64 = 3_600;

const fn default_dedup_min_age_secs() -> u64 {
    DEFAULT_DEDUP_GC_MIN_AGE_SECS
}

/// One digest entry accepted by `POST /admin/store/{store_name}/remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRemoveDigest {
    pub hash: String,
    pub size_bytes: u64,
}

/// Request body for `POST /admin/store/{store_name}/remove`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRemoveRequest {
    pub digests: Vec<StoreRemoveDigest>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Per-digest outcome in [`StoreRemoveReport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRemoveEntryResult {
    pub hash: String,
    pub size_bytes: u64,
    pub removed: bool,
}

/// Response body for `POST /admin/store/{store_name}/remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRemoveReport {
    pub store: String,
    pub requested: usize,
    pub removed: usize,
    pub not_found: usize,
    pub dry_run: bool,
    pub results: Vec<StoreRemoveEntryResult>,
}

/// Request body for `POST /admin/store/{store_name}/gc_dedup`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreDedupGcRequest {
    #[serde(default = "default_dedup_min_age_secs")]
    pub min_age_secs: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub max_deletions: usize,
}

impl Default for StoreDedupGcRequest {
    fn default() -> Self {
        Self {
            min_age_secs: DEFAULT_DEDUP_GC_MIN_AGE_SECS,
            dry_run: false,
            max_deletions: 0,
        }
    }
}

/// Request body for `POST /admin/fetch/{instance_name}/sweep_expired`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetSweepRequest {
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub remove_dangling_blobs: bool,
    #[serde(default)]
    pub cas_store: Option<String>,
    #[serde(default)]
    pub max_deletions: usize,
}

/// Parameters for [`sweep_expired_remote_assets`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssetSweepOptions {
    pub now: SystemTime,
    pub remove_dangling_blobs: bool,
    pub dry_run: bool,
    pub max_deletions: usize,
}

impl Default for AssetSweepOptions {
    fn default() -> Self {
        Self {
            now: SystemTime::now(),
            remove_dangling_blobs: false,
            dry_run: false,
            max_deletions: 0,
        }
    }
}

/// Response body for `POST /admin/fetch/{instance_name}/sweep_expired`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetSweepReport {
    pub scanned_records: usize,
    pub expired_records: usize,
    pub dangling_records: usize,
    pub deleted_records: usize,
    pub decode_errors: usize,
    pub dry_run: bool,
}

/// Removes the requested digest keys from `store` (or previews presence when
/// `request.dry_run` is `true`). All digests are validated before any deletion
/// runs.
pub async fn remove_store_digests(
    store_name: &str,
    store: &Store,
    request: &StoreRemoveRequest,
) -> Result<StoreRemoveReport, Error> {
    let mut validated = Vec::with_capacity(request.digests.len());
    for entry in &request.digests {
        let digest = DigestInfo::try_new(&entry.hash, entry.size_bytes).err_tip(|| {
            format!(
                "Invalid digest '{}-{}' in store remove request",
                entry.hash, entry.size_bytes
            )
        })?;
        validated.push((entry, digest));
    }

    let mut removed = 0_usize;
    let mut not_found = 0_usize;
    let mut results = Vec::with_capacity(validated.len());

    for (entry, digest) in validated {
        let did_remove = if request.dry_run {
            store.has(digest).await?.is_some()
        } else {
            store
                .as_store_driver_pin()
                .remove(StoreKey::Digest(digest))
                .await
                .err_tip(|| format!("Failed to remove {digest} from store '{store_name}'"))?
        };
        if did_remove {
            removed += 1;
        } else {
            not_found += 1;
        }
        results.push(StoreRemoveEntryResult {
            hash: entry.hash.clone(),
            size_bytes: entry.size_bytes,
            removed: did_remove,
        });
    }

    debug!(
        store = store_name,
        requested = request.digests.len(),
        removed,
        not_found,
        dry_run = request.dry_run,
        "Admin store remove completed"
    );

    Ok(StoreRemoveReport {
        store: store_name.to_owned(),
        requested: request.digests.len(),
        removed,
        not_found,
        dry_run: request.dry_run,
        results,
    })
}

/// Runs chunk-aware mark-and-sweep GC against the [`DedupStore`] wrapped by
/// `store`.
pub async fn gc_store_dedup(
    store_name: &str,
    store: &Store,
    request: &StoreDedupGcRequest,
) -> Result<DedupGcReport, Error> {
    let Some(dedup) = find_dedup_store(store)? else {
        return Err(make_input_err!(
            "Store '{store_name}' does not wrap a dedup store"
        ));
    };
    dedup
        .gc_unreferenced_chunks(DedupGcOptions {
            min_age_secs: request.min_age_secs,
            dry_run: request.dry_run,
            max_deletions: request.max_deletions,
        })
        .await
}

/// Sweeps expired `RemoteAssetArtifact` entries (and optionally dangling
/// entries whose `blob_digest` no longer exists in `cas_store`) from
/// `asset_store`.
pub async fn sweep_expired_remote_assets(
    asset_store: &Store,
    cas_store: Option<&Store>,
    options: &AssetSweepOptions,
) -> Result<AssetSweepReport, Error> {
    if options.remove_dangling_blobs && cas_store.is_none() {
        return Err(make_input_err!(
            "remove_dangling_blobs requires a CAS store (pass `cas_store` or configure a CAS service for this instance)"
        ));
    }

    let mut keys: Vec<StoreKey<'static>> = Vec::new();
    asset_store
        .list(.., |key| {
            keys.push(key.borrow().into_owned());
            true
        })
        .await
        .err_tip(|| "Failed to list Remote Asset store during expiration sweep")?;

    let now_ts: prost_types::Timestamp = options.now.into();
    let mut scanned_records = 0_usize;
    let mut expired_records = 0_usize;
    let mut dangling_records = 0_usize;
    let mut deleted_records = 0_usize;
    let mut decode_errors = 0_usize;

    for key in keys {
        let raw = match asset_store.get_part_unchunked(key.borrow(), 0, None).await {
            Ok(bytes) => bytes,
            Err(err) if err.code == Code::NotFound => continue,
            Err(err) => {
                return Err(err.append(format!(
                    "Failed to read Remote Asset record '{}' during sweep",
                    key.as_str()
                )));
            }
        };

        let Ok(asset) = RemoteAssetArtifact::decode(raw) else {
            decode_errors += 1;
            warn!(
                key = %key.as_str(),
                "Skipping non-RemoteAssetArtifact entry during expiration sweep"
            );
            continue;
        };
        scanned_records += 1;

        let is_expired = asset
            .expire_at
            .as_ref()
            .is_some_and(|expiry| (expiry.seconds, expiry.nanos) <= (now_ts.seconds, now_ts.nanos));

        let is_dangling = if !is_expired
            && options.remove_dangling_blobs
            && let Some(cas) = cas_store
            && let Some(proto_digest) = asset.blob_digest.as_ref()
            && let Ok(digest) = DigestInfo::try_from(proto_digest)
        {
            blob_presence(&digest, cas.has(digest).await?).is_none()
        } else {
            false
        };

        if is_expired {
            expired_records += 1;
        } else if is_dangling {
            dangling_records += 1;
        } else {
            continue;
        }

        if options.dry_run {
            continue;
        }
        if options.max_deletions > 0 && deleted_records >= options.max_deletions {
            continue;
        }
        if asset_store
            .as_store_driver_pin()
            .remove(key.borrow())
            .await
            .err_tip(|| format!("Failed to remove Remote Asset record '{}'", key.as_str()))?
        {
            deleted_records += 1;
        }
    }

    debug!(
        scanned_records,
        expired_records,
        dangling_records,
        deleted_records,
        decode_errors,
        dry_run = options.dry_run,
        "Remote Asset expiration sweep completed"
    );

    Ok(AssetSweepReport {
        scanned_records,
        expired_records,
        dangling_records,
        deleted_records,
        decode_errors,
        dry_run: options.dry_run,
    })
}

/// JSON entrypoint for `POST /admin/store/{store_name}/remove`.
pub async fn remove_store_digests_json(
    store_name: &str,
    store: &Store,
    body: &str,
) -> Result<String, Error> {
    let request: StoreRemoveRequest = serde_json::from_str(body)
        .map_err(|err| make_input_err!("Invalid JSON body for store remove: {err}"))?;
    let report = remove_store_digests(store_name, store, &request).await?;
    serialize_json(&report)
}

/// JSON entrypoint for `POST /admin/store/{store_name}/gc_dedup`.
pub async fn gc_store_dedup_json(
    store_name: &str,
    store: &Store,
    body: &str,
) -> Result<String, Error> {
    let request: StoreDedupGcRequest = if body.trim().is_empty() {
        StoreDedupGcRequest::default()
    } else {
        serde_json::from_str(body)
            .map_err(|err| make_input_err!("Invalid JSON body for dedup GC: {err}"))?
    };
    let report = gc_store_dedup(store_name, store, &request).await?;
    serialize_json(&report)
}

/// JSON entrypoint for `POST /admin/fetch/{instance_name}/sweep_expired`.
pub async fn sweep_expired_remote_assets_json(
    store_manager: &StoreManager,
    asset_store: &Store,
    default_cas_store: Option<&Store>,
    body: &str,
) -> Result<String, Error> {
    let request: AssetSweepRequest = if body.trim().is_empty() {
        AssetSweepRequest::default()
    } else {
        serde_json::from_str(body)
            .map_err(|err| make_input_err!("Invalid JSON body for asset sweep: {err}"))?
    };
    let resolved_cas =
        match request.cas_store.as_deref() {
            Some(name) => Some(store_manager.get_store(name).ok_or_else(|| {
                make_err!(Code::NotFound, "No store named '{name}' for cas_store")
            })?),
            None => default_cas_store.cloned(),
        };
    let report = sweep_expired_remote_assets(
        asset_store,
        resolved_cas.as_ref(),
        &AssetSweepOptions {
            now: SystemTime::now(),
            remove_dangling_blobs: request.remove_dangling_blobs,
            dry_run: request.dry_run,
            max_deletions: request.max_deletions,
        },
    )
    .await?;
    serialize_json(&report)
}

fn serialize_json<T: Serialize>(value: &T) -> Result<String, Error> {
    serde_json::to_string(value)
        .map_err(|err| make_err!(Code::Internal, "Failed to serialize admin JSON: {err}"))
}
