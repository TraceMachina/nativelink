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

//! Checksum-addressed, explicitly retained large artifact library for
//! `NativeLink`.
//!
//! `nativelink-artifacts` layers a worker-local disk cache, streaming REAPI
//! `ByteStream` transfers, explicit retention/eviction controls via Remote
//! Asset `Push`/`Fetch`, and an optional Artifactory migration path on top of
//! an unmodified `NativeLink` server.
//!
//! ## Mixed-mode CAS isolation
//!
//! Run a single `NativeLink` cluster with two REAPI `instance_name`s:
//! - `"main"` — ephemeral build cache with aggressive LRU eviction (e.g. 14d).
//! - `"artifacts"` — dedicated long-lived artifact store with independent
//!   retention and optional `dedup` + `compression`.
//!
//! Regular build churn on `"main"` can never evict pinned test baselines on
//! `"artifacts"`.

pub mod cas_client;
pub mod digest;
pub mod disk_cache;
pub mod http_origin;
pub mod retention;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use nativelink_error::{Code, Error, make_err};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

pub use crate::cas_client::{CasClient, CasClientConfig, PushOptions, PushResult, ResolvedAsset};
pub use crate::digest::{ArtifactRef, HashAlgorithm, hash_file};
pub use crate::disk_cache::{
    CacheGcReport, CachedArtifact, DiskCache, DiskCacheConfig, MaterializeMode, StagingWriter,
};
pub use crate::http_origin::{HttpOriginClient, HttpOriginConfig};
pub use crate::retention::{
    EvictionPlan, PinManifest, PinnedArtifactRecord, RetentionPolicy, parse_duration_spec,
};

/// Where a fetched artifact was obtained from.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchSource {
    /// Served directly from the worker-local [`DiskCache`].
    LocalDiskCache,
    /// Streamed from `NativeLink` CAS via REAPI `ByteStream.Read`.
    NativelinkCas,
    /// Streamed from a configured HTTP/Artifactory fallback URL after a CAS
    /// miss.
    HttpFallback,
}

/// Options controlling [`ArtifactClient::fetch`].
#[derive(Clone, Debug, Default)]
pub struct FetchOptions {
    /// Optional destination path where the artifact should be materialized.
    /// When `None`, [`MaterializeMode::Path`] returns the read-only disk cache
    /// path directly.
    pub destination: Option<PathBuf>,
    /// How to expose the cached blob to the caller (`path`, `hardlink`,
    /// `symlink`, or `copy`).
    pub materialize: MaterializeMode,
    /// Allow resolving a Remote Asset record whose `expires_at` is in the past.
    pub allow_expired: bool,
    /// Optional HTTP(S) fallback URL (e.g. Artifactory) used on a CAS miss.
    pub fallback_url: Option<String>,
    /// Optional HTTP headers used when fetching from `fallback_url`.
    pub fallback_headers: BTreeMap<String, String>,
    /// When `true` and the artifact was fetched from `fallback_url`, backfill
    /// it into `NativeLink` CAS (and register its Remote Asset entry) so future
    /// workers hit CAS instead of Artifactory.
    pub backfill_cas: bool,
    /// Retention policy used if `backfill_cas` registers the artifact in CAS.
    pub backfill_retention: RetentionPolicy,
    /// Optional local pin policy applied in the worker's [`DiskCache`] so local
    /// LRU GC protects this baseline.
    pub pin_local: Option<RetentionPolicy>,
    /// Optional Remote Asset qualifiers to match when resolving checksum-only
    /// references.
    pub qualifiers: BTreeMap<String, String>,
}

/// Result returned by [`ArtifactClient::fetch`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FetchResult {
    /// Verified artifact reference with exact `size_bytes`.
    pub artifact: ArtifactRef,
    /// Read-only path inside the worker's local disk cache.
    pub cache_path: PathBuf,
    /// Path materialized for the test action (equals `cache_path` in `Path`
    /// mode).
    pub materialized_path: PathBuf,
    /// Origin from which the bytes were obtained.
    pub source: FetchSource,
    /// `true` if a fallback download was backfilled into `NativeLink` CAS.
    pub backfilled_to_cas: bool,
}

/// Status of an artifact across local disk cache and remote `NativeLink` CAS.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArtifactStatus {
    /// Queried (and if resolved, sized) artifact reference.
    pub artifact: ArtifactRef,
    /// Whether the blob is currently present in the worker-local disk cache.
    pub in_local_cache: bool,
    /// Local disk cache path if present.
    pub local_cache_path: Option<PathBuf>,
    /// Whether the blob exists in the remote `NativeLink` CAS.
    pub in_remote_cas: bool,
    /// Remote Asset metadata, if registered in `NativeLink`'s `Fetch` store.
    pub remote_asset: Option<ResolvedAsset>,
}

/// Options for migrating a single artifact from an HTTP origin (e.g.
/// Artifactory) into `NativeLink` CAS.
#[derive(Clone, Debug)]
pub struct MigrateOptions {
    /// Source HTTP(S) URL (e.g. Artifactory artifact download URL).
    pub source_url: String,
    /// Expected checksum (and optional size) used to verify integrity while
    /// streaming.
    pub expected_ref: ArtifactRef,
    /// Optional HTTP headers (e.g. `X-JFrog-Art-Api`, `Authorization`).
    pub http_headers: BTreeMap<String, String>,
    /// Retention policy for the migrated artifact in `NativeLink`.
    pub retention: RetentionPolicy,
    /// Whether to register a Remote Asset `PushBlob` record (including the
    /// checksum URN and optionally `source_url` as an alias URI).
    pub register_asset: bool,
    /// Also bind `source_url` as an alias URI in the Remote Asset index so
    /// existing URL-based `Fetch` clients hit `NativeLink` CAS immediately.
    pub alias_source_url: bool,
    /// Extra qualifiers to attach to the Remote Asset registration.
    pub qualifiers: BTreeMap<String, String>,
}

/// Result returned by [`ArtifactClient::migrate_from_http`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MigrateResult {
    /// Verified artifact reference with exact `size_bytes`.
    pub artifact: ArtifactRef,
    /// `true` if the blob already existed in `NativeLink` CAS and the HTTP
    /// download was skipped entirely.
    pub already_in_cas: bool,
    /// `true` if the Remote Asset index entry was registered.
    pub asset_registered: bool,
    /// Expiration UNIX timestamp (seconds) if TTL-bound.
    pub expires_at_unix_secs: Option<u64>,
}

/// High-level client combining a `NativeLink` [`CasClient`] and a worker-local
/// [`DiskCache`].
#[derive(Clone, Debug)]
pub struct ArtifactClient {
    cas: CasClient,
    cache: DiskCache,
}

impl ArtifactClient {
    /// Creates a new [`ArtifactClient`] from an existing [`CasClient`] and
    /// [`DiskCache`].
    #[must_use]
    pub const fn new(cas: CasClient, cache: DiskCache) -> Self {
        Self { cas, cache }
    }

    /// Connects to `NativeLink` and opens/initializes the worker-local disk cache.
    pub async fn connect(
        cas_config: CasClientConfig,
        cache_config: DiskCacheConfig,
    ) -> Result<Self, Error> {
        let cas = CasClient::connect(cas_config).await?;
        let cache = DiskCache::new(cache_config)?;
        Ok(Self { cas, cache })
    }

    /// Returns a reference to the underlying [`CasClient`].
    #[must_use]
    pub const fn cas(&self) -> &CasClient {
        &self.cas
    }

    /// Returns a reference to the underlying worker-local [`DiskCache`].
    #[must_use]
    pub const fn cache(&self) -> &DiskCache {
        &self.cache
    }

    /// Uploads a generated artifact file into `NativeLink` CAS with explicit
    /// retention, and optionally seeds the local disk cache or pin manifest.
    pub async fn push_file(
        &self,
        file_path: &Path,
        options: &PushOptions,
    ) -> Result<PushResult, Error> {
        self.cas.push_file(file_path, options).await
    }

    /// Retrieves an artifact by checksum (or full digest), serving from the
    /// worker's local disk cache when warm, otherwise streaming from `NativeLink`
    /// CAS (with optional HTTP/Artifactory fallback and automatic CAS
    /// backfill).
    pub async fn fetch(
        &self,
        requested: &ArtifactRef,
        options: &FetchOptions,
    ) -> Result<FetchResult, Error> {
        // 1. Fast path: serve and materialize directly from the worker disk
        //    cache (zero network RPCs on warm workers). If the entry is absent
        //    or evicted concurrently, cleanly falls through to CAS.
        if let Some(materialized) = self
            .cache
            .try_materialize_cached(
                requested,
                options.destination.as_deref(),
                options.materialize,
                options.pin_local,
            )
            .await?
        {
            return Ok(FetchResult {
                artifact: materialized.artifact,
                cache_path: materialized.cache_path,
                materialized_path: materialized.materialized_path,
                source: FetchSource::LocalDiskCache,
                backfilled_to_cas: false,
            });
        }

        // 2. If `size_bytes` was not supplied, resolve via NativeLink's Remote
        //    Asset `Fetch` service. If that misses and a fallback URL is set,
        //    fall back to HTTP directly.
        let mut resolved_for_cas = requested.clone();
        let mut cas_available = true;
        if resolved_for_cas.size_bytes.is_none() {
            match self
                .cas
                .resolve_asset(requested, &[], &options.qualifiers, options.allow_expired)
                .await
            {
                Ok(asset) => resolved_for_cas = asset.artifact,
                Err(err) if options.fallback_url.is_some() => {
                    warn!(
                        %requested,
                        ?err,
                        "Remote Asset resolution missed; will fall back to HTTP origin"
                    );
                    cas_available = false;
                }
                Err(err) => return Err(err),
            }
        }

        // 3. Populate local disk cache under per-digest single-flight lock,
        //    applying `pin_local` atomically before auto-eviction and keeping
        //    an open read handle when `backfill_cas` may upload the file.
        let cas = self.cas.clone();
        let cas_ref = resolved_for_cas.clone();

        let (cached, source, backfill_reader) = if cas_available {
            match self
                .cache
                .get_or_populate_with_options(
                    &resolved_for_cas,
                    options.destination.as_deref(),
                    options.materialize,
                    options.pin_local,
                    false,
                    |staging| async move { cas.download_to_staging(&cas_ref, staging).await },
                )
                .await
            {
                Ok((c, _)) => {
                    let src = if c.cache_hit {
                        FetchSource::LocalDiskCache
                    } else {
                        FetchSource::NativelinkCas
                    };
                    (c, src, None)
                }
                Err(cas_err) => {
                    let Some(url) = options.fallback_url.as_ref() else {
                        return Err(cas_err);
                    };
                    warn!(
                        %resolved_for_cas,
                        ?cas_err,
                        %url,
                        "CAS transfer missed or failed; streaming from HTTP fallback into fresh staging file"
                    );
                    let origin = HttpOriginClient::new(&HttpOriginConfig {
                        headers: options.fallback_headers.clone(),
                        ..HttpOriginConfig::default()
                    })?;
                    let (c, reader) = self
                        .cache
                        .get_or_populate_with_options(
                            requested,
                            options.destination.as_deref(),
                            options.materialize,
                            options.pin_local,
                            options.backfill_cas,
                            |staging| async move { origin.download_to_staging(url, staging).await },
                        )
                        .await?;
                    let src = if c.cache_hit {
                        FetchSource::LocalDiskCache
                    } else {
                        FetchSource::HttpFallback
                    };
                    (c, src, reader)
                }
            }
        } else {
            let url = options.fallback_url.as_ref().ok_or_else(|| {
                make_err!(
                    Code::NotFound,
                    "Artifact {requested} not found in Remote Asset index and no fallback URL configured"
                )
            })?;
            let origin = HttpOriginClient::new(&HttpOriginConfig {
                headers: options.fallback_headers.clone(),
                ..HttpOriginConfig::default()
            })?;
            let (c, reader) = self
                .cache
                .get_or_populate_with_options(
                    requested,
                    options.destination.as_deref(),
                    options.materialize,
                    options.pin_local,
                    options.backfill_cas,
                    |staging| async move { origin.download_to_staging(url, staging).await },
                )
                .await?;
            let src = if c.cache_hit {
                FetchSource::LocalDiskCache
            } else {
                FetchSource::HttpFallback
            };
            (c, src, reader)
        };

        // 4. Optional automatic CAS backfill after an HTTP fallback hit,
        //    streaming from the already-opened fd so concurrent local GC cannot
        //    unlink the blob before upload starts.
        let mut backfilled_to_cas = false;
        if source == FetchSource::HttpFallback
            && options.backfill_cas
            && let Some(reader) = backfill_reader
        {
            let push_opts = PushOptions {
                algorithm: cached.artifact.algorithm,
                retention: options.backfill_retention,
                register_asset: true,
                alias_uris: options.fallback_url.iter().cloned().collect(),
                qualifiers: options.qualifiers.clone(),
            };
            match self
                .cas
                .push_opened_artifact(reader, &cached.artifact, &push_opts)
                .await
            {
                Ok(_) => {
                    backfilled_to_cas = true;
                    info!(
                        artifact = %cached.artifact,
                        "Backfilled artifact from HTTP fallback into NativeLink CAS"
                    );
                }
                Err(err) => {
                    warn!(
                        artifact = %cached.artifact,
                        ?err,
                        "Failed to backfill artifact into NativeLink CAS (returning local file anyway)"
                    );
                }
            }
        }

        Ok(FetchResult {
            artifact: cached.artifact,
            cache_path: cached.cache_path,
            materialized_path: cached.materialized_path,
            source,
            backfilled_to_cas,
        })
    }

    /// Inspects whether `requested` exists in the local worker disk cache, the
    /// remote `NativeLink` CAS, and/or the Remote Asset index.
    pub async fn status(
        &self,
        requested: &ArtifactRef,
        allow_expired: bool,
    ) -> Result<ArtifactStatus, Error> {
        let local = self.cache.get_if_present(requested).await?;
        let local_cache_path = local.as_ref().map(|a| self.cache.blob_path(a));

        let remote_asset = self
            .cas
            .resolve_asset(requested, &[], &BTreeMap::new(), allow_expired)
            .await
            .ok();

        let sized_ref = local
            .clone()
            .or_else(|| remote_asset.as_ref().map(|a| a.artifact.clone()))
            .unwrap_or_else(|| requested.clone());

        let in_remote_cas = if sized_ref.size_bytes.is_some() {
            self.cas.blob_exists(&sized_ref).await.unwrap_or(false)
        } else {
            false
        };

        Ok(ArtifactStatus {
            artifact: sized_ref,
            in_local_cache: local.is_some(),
            local_cache_path,
            in_remote_cas,
            remote_asset,
        })
    }

    /// Migrates an artifact from an HTTP origin (e.g. Artifactory) into
    /// `NativeLink` CAS with streaming checksum verification and deduplication.
    pub async fn migrate_from_http(
        &self,
        options: &MigrateOptions,
    ) -> Result<MigrateResult, Error> {
        // Fast path: if full digest is known and already exists in NativeLink
        // CAS, skip the Artifactory download completely.
        if options.expected_ref.size_bytes.is_some()
            && self.cas.blob_exists(&options.expected_ref).await?
        {
            let expires_at_unix_secs = if options.register_asset {
                let alias_uris = if options.alias_source_url {
                    vec![options.source_url.clone()]
                } else {
                    Vec::new()
                };
                self.cas
                    .register_asset(
                        &options.expected_ref,
                        options.retention,
                        &alias_uris,
                        &options.qualifiers,
                        SystemTime::now(),
                    )
                    .await?
            } else {
                None
            };
            return Ok(MigrateResult {
                artifact: options.expected_ref.clone(),
                already_in_cas: true,
                asset_registered: options.register_asset,
                expires_at_unix_secs,
            });
        }

        let origin = HttpOriginClient::new(&HttpOriginConfig {
            headers: options.http_headers.clone(),
            ..HttpOriginConfig::default()
        })?;
        let url = options.source_url.clone();
        let (cached, reader) = self
            .cache
            .get_or_populate_with_options(
                &options.expected_ref,
                None,
                MaterializeMode::Path,
                None,
                true,
                |staging| async move { origin.download_to_staging(&url, staging).await },
            )
            .await?;
        let reader = reader.ok_or_else(|| {
            make_err!(
                Code::Internal,
                "Disk cache did not return an open reader for migrated artifact {}",
                cached.artifact
            )
        })?;

        let alias_uris = if options.alias_source_url {
            vec![options.source_url.clone()]
        } else {
            Vec::new()
        };
        let push_result = self
            .cas
            .push_opened_artifact(
                reader,
                &cached.artifact,
                &PushOptions {
                    algorithm: cached.artifact.algorithm,
                    retention: options.retention,
                    register_asset: options.register_asset,
                    alias_uris,
                    qualifiers: options.qualifiers.clone(),
                },
            )
            .await?;

        Ok(MigrateResult {
            artifact: push_result.artifact,
            already_in_cas: push_result.already_existed,
            asset_registered: push_result.asset_registered,
            expires_at_unix_secs: push_result.expires_at_unix_secs,
        })
    }
}
