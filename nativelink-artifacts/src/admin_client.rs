// Copyright 2026 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Business Source License, Version 1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may request a copy of the License by emailing contact@nativelink.com.
//
// Use of this module requires an enterprise license agreement, which can be
// attained by emailing contact@nativelink.com or signing up for Nativelink
// Cloud at app.nativelink.com.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! HTTP client for `NativeLink`'s internal Admin REST GC endpoints:
//!
//! - `POST /admin/store/{store_name}/remove` — remove expired/unpinned digests
//!   from a configured store (including `dedup` `index_store` entries and
//!   `filesystem`/`s3`/`memory` backends).
//! - `POST /admin/store/{store_name}/gc_dedup` — run chunk-aware
//!   mark-and-sweep garbage collection on a `DedupStore`'s `content_store`.
//! - `POST /admin/fetch/{instance_name}/sweep_expired` — delete expired and
//!   dangling Remote Asset metadata records.

use core::time::Duration;
use std::collections::BTreeMap;

use nativelink_error::{Code, Error, make_err, make_input_err};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};

use crate::digest::ArtifactRef;

/// Default minimum chunk age (1 hour) for `DedupStore` mark-and-sweep GC.
pub const DEFAULT_DEDUP_GC_MIN_AGE_SECS: u64 = 3_600;

/// Default HTTP request timeout for admin GC calls (10 minutes, since full
/// `dedup` or Remote Asset sweeps may scan large stores).
pub const DEFAULT_ADMIN_REQUEST_TIMEOUT: Duration = Duration::from_mins(10);

/// Connection settings for `NativeLink`'s internal admin REST endpoint.
#[derive(Clone, Debug)]
pub struct AdminClientConfig {
    /// Base URL for the admin API (for example `http://127.0.0.1:50052/admin`).
    pub endpoint: String,
    /// Optional HTTP headers (for example `x-nativelink-api-key` or
    /// `Authorization`).
    pub headers: BTreeMap<String, String>,
    /// TCP/TLS connection timeout.
    pub connect_timeout: Duration,
    /// Request timeout for admin GC operations.
    pub request_timeout: Option<Duration>,
}

impl AdminClientConfig {
    /// Creates an [`AdminClientConfig`] pointing at `endpoint` with sensible
    /// defaults for administrative GC operations.
    #[must_use]
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            headers: BTreeMap::new(),
            connect_timeout: Duration::from_secs(30),
            request_timeout: Some(DEFAULT_ADMIN_REQUEST_TIMEOUT),
        }
    }
}

/// Per-digest outcome returned by `POST /admin/store/{store_name}/remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminStoreRemoveEntry {
    /// Lowercase hex digest.
    pub hash: String,
    /// Blob byte length.
    pub size_bytes: u64,
    /// Whether the digest was removed (or existed in `dry_run` mode).
    pub removed: bool,
}

/// Summary returned by `POST /admin/store/{store_name}/remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminStoreRemoveReport {
    /// Target store name.
    pub store: String,
    /// Number of digests submitted.
    pub requested: usize,
    /// Number of digests removed (or present in `dry_run` mode).
    pub removed: usize,
    /// Number of digests that were not present.
    pub not_found: usize,
    /// Whether the server ran in dry-run mode.
    pub dry_run: bool,
    /// Individual digest results.
    pub results: Vec<AdminStoreRemoveEntry>,
}

/// Request options for `POST /admin/store/{store_name}/gc_dedup`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminDedupGcOptions {
    /// Minimum chunk age in seconds before an unreferenced chunk may be swept.
    pub min_age_secs: u64,
    /// When `true`, preview unreferenced chunks without deleting anything.
    pub dry_run: bool,
    /// Optional cap on chunk deletions per pass (`0` = unlimited).
    pub max_deletions: usize,
}

impl Default for AdminDedupGcOptions {
    fn default() -> Self {
        Self {
            min_age_secs: DEFAULT_DEDUP_GC_MIN_AGE_SECS,
            dry_run: false,
            max_deletions: 0,
        }
    }
}

/// Summary returned by `POST /admin/store/{store_name}/gc_dedup`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminDedupGcReport {
    /// Total `DedupIndex` entries scanned in `index_store`.
    pub scanned_indexes: usize,
    /// Distinct live chunk digests referenced by scanned index entries.
    pub live_chunks: usize,
    /// Total candidate chunk keys listed in `content_store`.
    pub candidate_chunks: usize,
    /// Candidate chunks not referenced by any live index entry.
    pub unreferenced_chunks: usize,
    /// Unreferenced chunks skipped because an in-flight upload touched them.
    pub skipped_in_flight: usize,
    /// Unreferenced chunks skipped because they were younger than `min_age_secs`.
    pub skipped_min_age: usize,
    /// Chunks actually deleted from `content_store`.
    pub deleted_chunks: usize,
    /// Sum of uncompressed chunk digest sizes deleted.
    pub deleted_bytes: u64,
    /// Whether this pass ran in dry-run mode.
    pub dry_run: bool,
}

/// Request options for `POST /admin/fetch/{instance_name}/sweep_expired`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminAssetSweepOptions {
    /// When `true`, report expired/dangling records without deleting them.
    pub dry_run: bool,
    /// When `true`, also remove Remote Asset records whose target CAS blob no
    /// longer exists.
    pub remove_dangling_blobs: bool,
    /// Optional CAS store name used when `remove_dangling_blobs` is `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cas_store: Option<String>,
    /// Optional cap on record deletions per pass (`0` = unlimited).
    pub max_deletions: usize,
}

/// Summary returned by `POST /admin/fetch/{instance_name}/sweep_expired`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminAssetSweepReport {
    /// Valid `RemoteAssetArtifact` records scanned.
    pub scanned_records: usize,
    /// Records whose `expire_at` was at or before sweep time.
    pub expired_records: usize,
    /// Non-expired records whose CAS blob no longer existed.
    pub dangling_records: usize,
    /// Records deleted from the Remote Asset store.
    pub deleted_records: usize,
    /// Entries skipped because they could not be decoded as Remote Assets.
    pub decode_errors: usize,
    /// Whether this pass ran in dry-run mode.
    pub dry_run: bool,
}

#[derive(Serialize)]
struct StoreRemoveDigestPayload<'a> {
    hash: &'a str,
    size_bytes: u64,
}

#[derive(Serialize)]
struct StoreRemoveRequestPayload<'a> {
    digests: Vec<StoreRemoveDigestPayload<'a>>,
    dry_run: bool,
}

/// Client for invoking `NativeLink`'s internal Admin REST GC endpoints.
#[derive(Clone, Debug)]
pub struct AdminClient {
    client: Client,
    base_url: String,
    headers: HeaderMap,
}

impl AdminClient {
    /// Creates an [`AdminClient`] from `config`.
    pub fn new(config: &AdminClientConfig) -> Result<Self, Error> {
        drop(rustls::crypto::ring::default_provider().install_default());
        let trimmed = config.endpoint.trim().trim_end_matches('/');
        let parsed = Url::parse(trimmed).map_err(|err| {
            make_input_err!("Invalid admin endpoint URL '{}': {err}", config.endpoint)
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(make_input_err!(
                "Admin endpoint '{}' must use http:// or https://",
                config.endpoint
            ));
        }

        let mut headers = HeaderMap::new();
        for (k, v) in &config.headers {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|err| make_input_err!("Invalid admin HTTP header name '{k}': {err}"))?;
            let value = HeaderValue::from_str(v).map_err(|err| {
                make_input_err!("Invalid admin HTTP header value for '{k}': {err}")
            })?;
            headers.insert(name, value);
        }

        let mut builder = Client::builder()
            .referer(false)
            .connect_timeout(config.connect_timeout)
            // Never redirect mutating admin requests or credentials.
            .redirect(reqwest::redirect::Policy::none());
        if let Some(timeout) = config.request_timeout {
            builder = builder.timeout(timeout);
        }
        let client = builder
            .build()
            .map_err(|err| make_err!(Code::Internal, "Failed to build admin HTTP client: {err}"))?;

        Ok(Self {
            client,
            base_url: trimmed.to_owned(),
            headers,
        })
    }

    /// Removes the specified full-digest artifacts from `store_name` via
    /// `POST /admin/store/{store_name}/remove`.
    pub async fn remove_store_digests(
        &self,
        store_name: &str,
        artifacts: &[ArtifactRef],
        dry_run: bool,
    ) -> Result<AdminStoreRemoveReport, Error> {
        validate_path_segment(store_name, "store_name")?;
        let mut digests = Vec::with_capacity(artifacts.len());
        for artifact in artifacts {
            let size_bytes = artifact.size_bytes.ok_or_else(|| {
                make_input_err!(
                    "Cannot remove checksum-only artifact '{artifact}' from server store '{store_name}' without size_bytes"
                )
            })?;
            digests.push(StoreRemoveDigestPayload {
                hash: &artifact.hash,
                size_bytes,
            });
        }
        let url = format!("{}/store/{store_name}/remove", self.base_url);
        let payload = StoreRemoveRequestPayload { digests, dry_run };
        self.post_json(&url, &payload).await
    }

    /// Runs chunk-aware mark-and-sweep GC on `store_name` via
    /// `POST /admin/store/{store_name}/gc_dedup`.
    pub async fn gc_dedup(
        &self,
        store_name: &str,
        options: AdminDedupGcOptions,
    ) -> Result<AdminDedupGcReport, Error> {
        validate_path_segment(store_name, "store_name")?;
        let url = format!("{}/store/{store_name}/gc_dedup", self.base_url);
        self.post_json(&url, &options).await
    }

    /// Sweeps expired (and optionally dangling) Remote Asset records for
    /// `instance_name` via `POST /admin/fetch/{instance_name}/sweep_expired`.
    pub async fn sweep_expired_assets(
        &self,
        instance_name: &str,
        options: &AdminAssetSweepOptions,
    ) -> Result<AdminAssetSweepReport, Error> {
        validate_path_segment(instance_name, "instance_name")?;
        let url = format!("{}/fetch/{instance_name}/sweep_expired", self.base_url);
        self.post_json(&url, options).await
    }

    async fn post_json<Req: Serialize + Sync, Resp: for<'de> Deserialize<'de>>(
        &self,
        url: &str,
        payload: &Req,
    ) -> Result<Resp, Error> {
        let body = serde_json::to_vec(payload)
            .map_err(|err| make_err!(Code::Internal, "Failed to serialize admin request: {err}"))?;
        let mut req = self
            .client
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        if !self.headers.is_empty() {
            req = req.headers(self.headers.clone());
        }

        let resp = req.send().await.map_err(|err| {
            let code = if err.is_timeout() {
                Code::DeadlineExceeded
            } else {
                Code::Unavailable
            };
            make_err!(code, "Admin request to '{url}' failed: {err}")
        })?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|err| {
            make_err!(
                Code::Unavailable,
                "Failed to read admin response from '{url}': {err}"
            )
        })?;
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&bytes);
            let code = match status {
                StatusCode::BAD_REQUEST => Code::InvalidArgument,
                StatusCode::NOT_FOUND => Code::NotFound,
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Code::PermissionDenied,
                StatusCode::NOT_IMPLEMENTED => Code::Unimplemented,
                _ => Code::Internal,
            };
            return Err(make_err!(
                code,
                "Admin request to '{url}' returned HTTP {status}: {detail}"
            ));
        }

        serde_json::from_slice(&bytes).map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to decode admin JSON response from '{url}': {err}"
            )
        })
    }
}

fn validate_path_segment(segment: &str, label: &str) -> Result<(), Error> {
    if segment.is_empty()
        || segment.contains('/')
        || segment.contains('\\')
        || segment.contains('?')
        || segment.contains('#')
        || segment == "."
        || segment == ".."
    {
        return Err(make_input_err!(
            "Invalid {label} '{segment}' for admin URL path"
        ));
    }
    Ok(())
}
