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

//! Streaming REAPI v2 (`CAS`, `ByteStream`) and Remote Asset (`Fetch`, `Push`)
//! client for `NativeLink`.
//!
//! All transfers stream in bounded chunks so multi-gigabyte artifacts use
//! constant memory (`O(chunk_size)`). Optional `zstd` wire compression reduces
//! network transfer volume for compressible artifacts.

use core::time::Duration;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_proto::build::bazel::remote::asset::v1::fetch_client::FetchClient;
use nativelink_proto::build::bazel::remote::asset::v1::push_client::PushClient;
use nativelink_proto::build::bazel::remote::asset::v1::{
    FetchBlobRequest, PushBlobRequest, Qualifier,
};
use nativelink_proto::build::bazel::remote::execution::v2::FindMissingBlobsRequest;
use nativelink_proto::build::bazel::remote::execution::v2::content_addressable_storage_client::ContentAddressableStorageClient;
use nativelink_proto::google::bytestream::byte_stream_client::ByteStreamClient;
use nativelink_proto::google::bytestream::{ReadRequest, WriteRequest};
use nativelink_util::tls_utils::endpoint_from;
use prost_types::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Request;
use tonic::metadata::{Ascii, MetadataKey, MetadataValue};
use tonic::transport::{Channel, ClientTlsConfig};
use tracing::{debug, warn};
use uuid::Uuid;
use zstd::stream::raw::{Decoder as RawZstdDecoder, Operation as _};

use crate::digest::{ArtifactRef, HashAlgorithm, hash_file};
use crate::disk_cache::StagingWriter;
use crate::retention::{RetentionPolicy, is_proto_timestamp_expired};

/// Default chunk size for `ByteStream` uploads and streaming `zstd` decode
/// buffers (256 KiB).
pub const DEFAULT_CHUNK_SIZE_BYTES: usize = 256 * 1024;

/// Default gRPC wire compression level for `zstd` streams.
const WIRE_ZSTD_LEVEL: i32 = 3;

/// Default timeout for unary RPCs (`FindMissingBlobs`, `FetchBlob`, `PushBlob`,
/// and initial `ByteStream.Read` response).
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_mins(1);

/// Default timeout for server-side Remote Asset `FetchBlob` origin downloads
/// (when HTTP(S) `extra_uris` are supplied).
pub const DEFAULT_FETCH_DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(15);

/// Default per-message idle timeout for streaming `ByteStream` transfers.
pub const DEFAULT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_mins(1);

/// Default HTTP/2 keepalive probe interval.
pub const DEFAULT_HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// Default HTTP/2 keepalive probe response timeout.
pub const DEFAULT_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(15);

/// Default TCP keepalive probe interval.
pub const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// Remote Asset qualifier key carrying the canonical Subresource Integrity
/// checksum (`sha256-<base64>` or `blake3-<base64>`).
pub const CHECKSUM_SRI_QUALIFIER: &str = "checksum.sri";

/// Connection settings for talking to a `NativeLink` CAS + Remote Asset instance.
#[derive(Clone, Debug)]
pub struct CasClientConfig {
    /// gRPC endpoint URI, e.g. `grpc://127.0.0.1:50051` or
    /// `grpcs://cas.example.com:443`.
    pub endpoint: String,
    /// Dedicated REAPI `instance_name` (e.g. `"artifacts"` in a mixed-mode
    /// deployment so pinned baselines never compete with the 2-week build LRU).
    pub instance_name: String,
    /// Optional `x-nativelink-api-key` or custom gRPC metadata headers.
    pub headers: BTreeMap<String, String>,
    /// Enable `zstd` wire compression on `ByteStream` reads and writes.
    pub wire_compression_zstd: bool,
    /// Streaming chunk size in bytes for `ByteStream.Write` and `zstd` decode.
    pub chunk_size_bytes: usize,
    /// Optional TCP/TLS connect timeout.
    pub connect_timeout: Option<Duration>,
    /// Optional timeout for unary RPCs (`FindMissingBlobs`, `FetchBlob`
    /// lookups, `PushBlob`, and initial `ByteStream` setup/commit).
    pub rpc_timeout: Option<Duration>,
    /// Optional timeout for Remote Asset `FetchBlob` requests that include
    /// HTTP(S) origin URIs for server-side read-through downloads.
    pub fetch_download_timeout: Option<Duration>,
    /// Optional per-message idle timeout for streaming `ByteStream` reads and
    /// writes so stalled connections fail promptly and release worker locks.
    pub stream_idle_timeout: Option<Duration>,
    /// Optional HTTP/2 keepalive interval.
    pub http2_keep_alive_interval: Option<Duration>,
    /// Optional HTTP/2 keepalive timeout.
    pub keep_alive_timeout: Option<Duration>,
    /// Optional TCP keepalive interval.
    pub tcp_keepalive: Option<Duration>,
}

impl CasClientConfig {
    /// Creates a config for `endpoint` and `instance_name` with sensible
    /// defaults for multi-gigabyte streaming.
    #[must_use]
    pub fn new(endpoint: impl Into<String>, instance_name: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            instance_name: instance_name.into(),
            headers: BTreeMap::new(),
            wire_compression_zstd: false,
            chunk_size_bytes: DEFAULT_CHUNK_SIZE_BYTES,
            connect_timeout: Some(Duration::from_secs(30)),
            rpc_timeout: Some(DEFAULT_RPC_TIMEOUT),
            fetch_download_timeout: Some(DEFAULT_FETCH_DOWNLOAD_TIMEOUT),
            stream_idle_timeout: Some(DEFAULT_STREAM_IDLE_TIMEOUT),
            http2_keep_alive_interval: Some(DEFAULT_HTTP2_KEEPALIVE_INTERVAL),
            keep_alive_timeout: Some(DEFAULT_KEEPALIVE_TIMEOUT),
            tcp_keepalive: Some(DEFAULT_TCP_KEEPALIVE),
        }
    }
}

/// Options controlling how an artifact is uploaded and registered.
#[derive(Clone, Debug, Default)]
pub struct PushOptions {
    /// Hash algorithm to compute the content digest with.
    pub algorithm: HashAlgorithm,
    /// Retention policy attached to the Remote Asset registration.
    pub retention: RetentionPolicy,
    /// Whether to register a Remote Asset `PushBlob` record so consumers can
    /// fetch by pure checksum (without knowing `size_bytes` ahead of time).
    pub register_asset: bool,
    /// Additional URIs to bind to the uploaded blob in the Remote Asset index
    /// (for example an Artifactory URL during dual-mode migration).
    pub alias_uris: Vec<String>,
    /// Optional qualifiers stored on the Remote Asset record.
    pub qualifiers: BTreeMap<String, String>,
    /// When `false` (default), re-pushing an unchanged artifact never shortens
    /// an existing active retention timestamp or downgrades a `Permanent` pin.
    pub allow_shorten_retention: bool,
}

/// Result returned by [`CasClient::push_file`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PushResult {
    /// Full content-addressed digest (`algorithm`, `hash`, `size_bytes`).
    pub artifact: ArtifactRef,
    /// `true` if `FindMissingBlobs` reported the blob was already present and
    /// the upload transfer was skipped.
    pub already_existed: bool,
    /// `true` if a Remote Asset `PushBlob` registration was written.
    pub asset_registered: bool,
    /// Optional expiration UNIX timestamp (seconds) registered on the asset.
    pub expires_at_unix_secs: Option<u64>,
}

/// Metadata resolved from the Remote Asset `Fetch` service.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResolvedAsset {
    /// Resolved artifact digest including exact `size_bytes`.
    pub artifact: ArtifactRef,
    /// Matched URI.
    pub uri: String,
    /// Optional expiration timestamp (UNIX seconds).
    pub expires_at_unix_secs: Option<u64>,
    /// Qualifiers attached to the asset record.
    pub qualifiers: BTreeMap<String, String>,
}

/// Compiled gRPC ASCII metadata header list.
type CompiledHeaders = Vec<(MetadataKey<Ascii>, MetadataValue<Ascii>)>;

/// Streaming client for `NativeLink` REAPI CAS, `ByteStream`, and Remote Asset
/// `Fetch`/`Push`.
#[derive(Clone, Debug)]
pub struct CasClient {
    channel: Channel,
    config: CasClientConfig,
    compiled_headers: CompiledHeaders,
}

impl CasClient {
    /// Connects to the configured `NativeLink` endpoint.
    pub async fn connect(config: CasClientConfig) -> Result<Self, Error> {
        let compiled_headers = compile_headers(&config.headers)?;
        let tls_config =
            if config.endpoint.starts_with("https://") || config.endpoint.starts_with("grpcs://") {
                Some(ClientTlsConfig::new().with_enabled_roots())
            } else {
                None
            };
        let mut endpoint = endpoint_from(&config.endpoint, tls_config)
            .err_tip(|| format!("Invalid NativeLink endpoint '{}'", config.endpoint))?;
        if let Some(timeout) = config.connect_timeout {
            endpoint = endpoint.connect_timeout(timeout);
        }
        if let Some(interval) = config.http2_keep_alive_interval {
            endpoint = endpoint
                .http2_keep_alive_interval(interval)
                .keep_alive_while_idle(true);
        }
        if let Some(ka_timeout) = config.keep_alive_timeout {
            endpoint = endpoint.keep_alive_timeout(ka_timeout);
        }
        if let Some(tcp_ka) = config.tcp_keepalive {
            endpoint = endpoint.tcp_keepalive(Some(tcp_ka));
        }
        let channel = endpoint.connect().await.map_err(|err| {
            make_err!(
                Code::Unavailable,
                "Failed to connect to NativeLink endpoint '{}': {err}",
                config.endpoint
            )
        })?;

        Ok(Self {
            channel,
            config,
            compiled_headers,
        })
    }

    /// Creates a [`CasClient`] from an already-established `tonic::transport::Channel`
    /// (useful for custom transports or in-process tests).
    pub fn from_channel(channel: Channel, config: CasClientConfig) -> Result<Self, Error> {
        let compiled_headers = compile_headers(&config.headers)?;
        Ok(Self {
            channel,
            config,
            compiled_headers,
        })
    }

    /// Returns the client configuration.
    #[must_use]
    pub const fn config(&self) -> &CasClientConfig {
        &self.config
    }

    fn enrich<T>(&self, mut req: Request<T>) -> Request<T> {
        for (key, val) in &self.compiled_headers {
            req.metadata_mut().insert(key.clone(), val.clone());
        }
        req
    }

    /// Checks whether a full digest (`hash` + `size_bytes`) exists in the
    /// remote CAS via `FindMissingBlobs`.
    pub async fn blob_exists(&self, artifact: &ArtifactRef) -> Result<bool, Error> {
        let digest = artifact.to_proto_digest()?;
        let mut client = ContentAddressableStorageClient::new(self.channel.clone());
        let request = self.enrich(Request::new(FindMissingBlobsRequest {
            instance_name: self.config.instance_name.clone(),
            blob_digests: vec![digest],
            digest_function: artifact
                .algorithm
                .to_hasher_func()
                .proto_digest_func()
                .into(),
        }));
        let response = await_with_optional_timeout(
            client.find_missing_blobs(request),
            self.config.rpc_timeout,
            || format!("FindMissingBlobs timed out for {artifact}"),
        )
        .await?
        .map_err(|status| {
            make_err!(
                status.code(),
                "FindMissingBlobs failed for {}: {}",
                artifact,
                status.message()
            )
        })?
        .into_inner();
        Ok(response.missing_blob_digests.is_empty())
    }

    /// Resolves a checksum-only (or URI-based) artifact through `NativeLink`'s
    /// Remote Asset `Fetch` service.
    ///
    /// Always attaches the canonical `checksum.sri` qualifier derived from
    /// `artifact` so servers with `fetch.downloader.require_checksum: true`
    /// accept both checksum-only lookups and origin read-through requests.
    ///
    /// If `allow_expired` is `false` and the returned asset carries an
    /// `expires_at` timestamp at or before `now`, returns `Code::NotFound`.
    pub async fn resolve_asset(
        &self,
        artifact: &ArtifactRef,
        extra_uris: &[String],
        qualifiers: &BTreeMap<String, String>,
        allow_expired: bool,
    ) -> Result<ResolvedAsset, Error> {
        let mut uris = Vec::with_capacity(1 + extra_uris.len());
        uris.push(artifact.asset_uri());
        uris.extend(extra_uris.iter().cloned());

        let proto_qualifiers = build_asset_qualifiers(artifact, qualifiers)?;

        let has_http_origin = extra_uris
            .iter()
            .any(|u| u.starts_with("http://") || u.starts_with("https://"));
        let timeout = if has_http_origin {
            self.config.fetch_download_timeout
        } else {
            self.config.rpc_timeout
        };
        let proto_timeout = timeout.and_then(|d| prost_types::Duration::try_from(d).ok());

        let mut client = FetchClient::new(self.channel.clone());
        let request = self.enrich(Request::new(FetchBlobRequest {
            instance_name: self.config.instance_name.clone(),
            timeout: proto_timeout,
            oldest_content_accepted: None,
            uris,
            qualifiers: proto_qualifiers,
            digest_function: artifact
                .algorithm
                .to_hasher_func()
                .proto_digest_func()
                .into(),
        }));

        let response = await_with_optional_timeout(client.fetch_blob(request), timeout, || {
            format!("Remote Asset FetchBlob RPC timed out for {artifact}")
        })
        .await?
        .map_err(|status| {
            make_err!(
                status.code(),
                "Remote Asset FetchBlob RPC failed for {}: {}",
                artifact,
                status.message()
            )
        })?
        .into_inner();

        if let Some(status) = response.status
            && status.code != 0
        {
            let mut code = Code::from_i32(status.code);
            // When `fetch.downloader` is enabled on the server, a cache miss on
            // a URN-only lookup falls through to the HTTP downloader, which
            // rejects non-HTTP(S) URIs with `InvalidArgument("Only HTTP(S)
            // fetch URIs are supported")`. Map that back to `NotFound` when no
            // extra origin URIs were supplied.
            if extra_uris.is_empty()
                && code == Code::InvalidArgument
                && status
                    .message
                    .contains("Only HTTP(S) fetch URIs are supported")
            {
                code = Code::NotFound;
            }
            return Err(make_err!(
                code,
                "Remote Asset lookup failed for {}: {}",
                artifact,
                status.message
            ));
        }

        let expires_at_unix_secs = match &response.expires_at {
            Some(ts) => {
                if !allow_expired && is_proto_timestamp_expired(ts, SystemTime::now()) {
                    return Err(make_err!(
                        Code::NotFound,
                        "Artifact {} has expired (expires_at={}s)",
                        artifact,
                        ts.seconds
                    ));
                }
                u64::try_from(ts.seconds).ok()
            }
            None => None,
        };

        let digest = response.blob_digest.ok_or_else(|| {
            make_err!(
                Code::NotFound,
                "Remote Asset FetchBlob response for {} omitted blob_digest",
                artifact
            )
        })?;
        let size_bytes = u64::try_from(digest.size_bytes).map_err(|_| {
            make_err!(
                Code::DataLoss,
                "Remote Asset returned negative blob size {} for {}",
                digest.size_bytes,
                artifact
            )
        })?;
        let resolved_ref = ArtifactRef::new(artifact.algorithm, digest.hash, Some(size_bytes))?;
        if resolved_ref.hash != artifact.hash {
            return Err(make_err!(
                Code::DataLoss,
                "Remote Asset hash mismatch: requested {}, resolved {}",
                artifact.hash,
                resolved_ref.hash
            ));
        }

        let resolved_qualifiers = response
            .qualifiers
            .into_iter()
            .map(|q| (q.name, q.value))
            .collect();

        Ok(ResolvedAsset {
            artifact: resolved_ref,
            uri: response.uri,
            expires_at_unix_secs,
            qualifiers: resolved_qualifiers,
        })
    }

    /// Registers (or updates) a Remote Asset `PushBlob` record binding
    /// `artifact.asset_uri()` (and any `alias_uris`) to `artifact` with an
    /// explicit [`RetentionPolicy`].
    ///
    /// Always attaches the canonical `checksum.sri` qualifier so lookups from
    /// [`Self::resolve_asset`] match identically whether or not a server-side
    /// `fetch.downloader` is enabled.
    pub async fn register_asset(
        &self,
        artifact: &ArtifactRef,
        retention: RetentionPolicy,
        alias_uris: &[String],
        qualifiers: &BTreeMap<String, String>,
        now: SystemTime,
    ) -> Result<Option<u64>, Error> {
        let digest = artifact.to_proto_digest()?;
        let expire_at = retention.to_proto_timestamp(now)?;
        let expires_at_unix_secs = retention.expire_at_unix_secs(now);

        let mut uris = Vec::with_capacity(1 + alias_uris.len());
        uris.push(artifact.asset_uri());
        uris.extend(alias_uris.iter().cloned());

        let proto_qualifiers = build_asset_qualifiers(artifact, qualifiers)?;

        let mut client = PushClient::new(self.channel.clone());
        let request = self.enrich(Request::new(PushBlobRequest {
            instance_name: self.config.instance_name.clone(),
            uris,
            qualifiers: proto_qualifiers,
            expire_at,
            blob_digest: Some(digest),
            references_blobs: Vec::new(),
            references_directories: Vec::new(),
            digest_function: artifact
                .algorithm
                .to_hasher_func()
                .proto_digest_func()
                .into(),
        }));
        await_with_optional_timeout(client.push_blob(request), self.config.rpc_timeout, || {
            format!("Remote Asset PushBlob timed out for {artifact}")
        })
        .await?
        .map_err(|status| {
            make_err!(
                status.code(),
                "Remote Asset PushBlob failed for {}: {}",
                artifact,
                status.message()
            )
        })?;
        Ok(expires_at_unix_secs)
    }

    /// Registers a Remote Asset record while preserving any existing active
    /// longer or `Permanent` retention already recorded for `artifact`.
    ///
    /// If the existing record is absent or already expired, `retention` is
    /// applied directly. Transient lookup errors are propagated rather than
    /// risking a silent downgrade of a permanent pin.
    pub async fn register_asset_preserving_retention(
        &self,
        artifact: &ArtifactRef,
        retention: RetentionPolicy,
        alias_uris: &[String],
        qualifiers: &BTreeMap<String, String>,
        now: SystemTime,
    ) -> Result<Option<u64>, Error> {
        let effective_retention = match self.resolve_asset(artifact, &[], qualifiers, false).await {
            Ok(existing) => RetentionPolicy::merge_preserving_longer(
                existing.expires_at_unix_secs,
                retention,
                now,
            ),
            Err(err) if err.code == Code::NotFound => retention,
            Err(err) if err.code == Code::Unimplemented => {
                warn!(
                    %artifact,
                    "Remote Asset Fetch is unimplemented on this endpoint; cannot inspect existing retention before PushBlob"
                );
                retention
            }
            Err(err) => return Err(err),
        };
        self.register_asset(artifact, effective_retention, alias_uris, qualifiers, now)
            .await
    }

    /// Explicitly expires a Remote Asset record by overwriting its `expire_at`
    /// with a past timestamp (`UNIX_EPOCH + 1s`).
    ///
    /// Pass the same `alias_uris` and `qualifiers` that were used when the
    /// asset was registered so the matching `(uri, qualifiers)` store keys are
    /// expired. When `artifact.size_bytes` is omitted, resolves the existing
    /// asset first and propagates any error (`NotFound` or transient RPC
    /// failure) instead of writing a synthetic 0-byte tombstone.
    pub async fn expire_asset(
        &self,
        artifact: &ArtifactRef,
        alias_uris: &[String],
        qualifiers: &BTreeMap<String, String>,
    ) -> Result<(), Error> {
        let digest_ref = if artifact.size_bytes.is_some() {
            artifact.clone()
        } else {
            self.resolve_asset(artifact, alias_uris, qualifiers, true)
                .await?
                .artifact
        };
        let mut uris = Vec::with_capacity(1 + alias_uris.len());
        uris.push(digest_ref.asset_uri());
        uris.extend(alias_uris.iter().cloned());

        let proto_qualifiers = build_asset_qualifiers(&digest_ref, qualifiers)?;

        let mut client = PushClient::new(self.channel.clone());
        let request = self.enrich(Request::new(PushBlobRequest {
            instance_name: self.config.instance_name.clone(),
            uris,
            qualifiers: proto_qualifiers,
            expire_at: Some(Timestamp {
                seconds: 1,
                nanos: 0,
            }),
            blob_digest: Some(digest_ref.to_proto_digest()?),
            references_blobs: Vec::new(),
            references_directories: Vec::new(),
            digest_function: digest_ref
                .algorithm
                .to_hasher_func()
                .proto_digest_func()
                .into(),
        }));
        await_with_optional_timeout(client.push_blob(request), self.config.rpc_timeout, || {
            format!("Remote Asset expire PushBlob timed out for {artifact}")
        })
        .await?
        .map_err(|status| {
            make_err!(
                status.code(),
                "Failed to expire Remote Asset {}: {}",
                artifact,
                status.message()
            )
        })?;
        Ok(())
    }

    /// Streams a file from disk into `NativeLink` CAS using `FindMissingBlobs` +
    /// `ByteStream.Write` (with constant memory usage) and optionally registers
    /// a Remote Asset record with explicit retention.
    pub async fn push_file(
        &self,
        file_path: &Path,
        options: &PushOptions,
    ) -> Result<PushResult, Error> {
        let artifact = hash_file(file_path, options.algorithm).await?;
        let file = tokio::fs::File::open(file_path).await.map_err(|err| {
            make_err!(
                Code::NotFound,
                "Failed to open '{}' for upload: {err}",
                file_path.display()
            )
        })?;
        self.push_opened_artifact(file, &artifact, options).await
    }

    /// Streams an already-opened and already-hashed file handle into
    /// `NativeLink` CAS using `FindMissingBlobs` + `ByteStream.Write` and
    /// optionally registers a Remote Asset record.
    ///
    /// Using an open file handle avoids re-hashing the file and prevents
    /// concurrent worker disk-cache eviction from unlinking the source before
    /// the upload begins.
    pub async fn push_opened_artifact(
        &self,
        file: tokio::fs::File,
        artifact: &ArtifactRef,
        options: &PushOptions,
    ) -> Result<PushResult, Error> {
        let already_existed = self.blob_exists(artifact).await?;
        if already_existed {
            debug!(%artifact, "Blob already present in CAS; skipping ByteStream upload");
        } else {
            self.upload_opened_file_stream(file, artifact).await?;
        }

        let expires_at_unix_secs = if options.register_asset {
            if options.allow_shorten_retention {
                self.register_asset(
                    artifact,
                    options.retention,
                    &options.alias_uris,
                    &options.qualifiers,
                    SystemTime::now(),
                )
                .await?
            } else {
                self.register_asset_preserving_retention(
                    artifact,
                    options.retention,
                    &options.alias_uris,
                    &options.qualifiers,
                    SystemTime::now(),
                )
                .await?
            }
        } else {
            None
        };

        Ok(PushResult {
            artifact: artifact.clone(),
            already_existed,
            asset_registered: options.register_asset,
            expires_at_unix_secs,
        })
    }

    /// Streams an already-hashed file into `NativeLink` CAS via `ByteStream.Write`.
    pub async fn upload_file_stream(
        &self,
        file_path: &Path,
        artifact: &ArtifactRef,
    ) -> Result<(), Error> {
        let file = tokio::fs::File::open(file_path).await.map_err(|err| {
            make_err!(
                Code::NotFound,
                "Failed to open '{}' for upload: {err}",
                file_path.display()
            )
        })?;
        self.upload_opened_file_stream(file, artifact).await
    }

    /// Streams an already-opened, already-hashed file handle into `NativeLink`
    /// CAS via `ByteStream.Write`.
    pub async fn upload_opened_file_stream(
        &self,
        mut file: tokio::fs::File,
        artifact: &ArtifactRef,
    ) -> Result<(), Error> {
        let upload_uuid = Uuid::new_v4().to_string();
        let use_zstd = self.config.wire_compression_zstd;
        let resource_name = artifact.bytestream_write_resource(
            &self.config.instance_name,
            &upload_uuid,
            use_zstd,
        )?;
        let chunk_size = self.config.chunk_size_bytes.max(16 * 1024);
        let send_idle_timeout = self.config.stream_idle_timeout;

        let (tx, rx) = mpsc::channel::<WriteRequest>(4);
        let resource_owned = resource_name.clone();

        let producer = nativelink_util::spawn!("bytestream_upload_reader", async move {
            if use_zstd {
                stream_file_zstd(
                    &mut file,
                    resource_owned,
                    chunk_size,
                    send_idle_timeout,
                    &tx,
                )
                .await
            } else {
                stream_file_identity(
                    &mut file,
                    resource_owned,
                    chunk_size,
                    send_idle_timeout,
                    &tx,
                )
                .await
            }
        });

        let mut client = ByteStreamClient::new(self.channel.clone());
        let request = self.enrich(Request::new(ReceiverStream::new(rx)));

        // Wait concurrently for both the producer (bounded by `send_idle_timeout`
        // per chunk) and the gRPC write response. Once the producer finishes
        // sending EOF, bound the final server commit response by `rpc_timeout`.
        let mut write_fut = Box::pin(client.write(request));
        let mut producer_fut = producer;
        let (write_result, producer_result) = tokio::select! {
            res = &mut write_fut => {
                // Server responded (or errored) early; wait briefly for producer cleanup.
                let prod = producer_fut
                    .await
                    .map_err(|err| make_err!(Code::Internal, "Upload reader task failed: {err}"))?;
                (Ok(res), prod)
            }
            prod_join = &mut producer_fut => {
                let prod = prod_join
                    .map_err(|err| make_err!(Code::Internal, "Upload reader task failed: {err}"))?;
                prod?;
                let res = await_with_optional_timeout(
                    write_fut,
                    self.config.rpc_timeout,
                    || format!("ByteStream.Write final commit timed out for {artifact}"),
                )
                .await;
                (res, Ok(()))
            }
        };

        let response = write_result?.map_err(|status| {
            make_err!(
                status.code(),
                "ByteStream.Write failed for {}: {}",
                artifact,
                status.message()
            )
        })?;
        producer_result?;

        let committed = response.into_inner().committed_size;
        let expected_size = i64::try_from(artifact.size_bytes.unwrap_or(0)).unwrap_or(i64::MAX);
        if !use_zstd && committed != expected_size {
            return Err(make_err!(
                Code::DataLoss,
                "ByteStream.Write committed {committed} bytes, expected {expected_size} for {}",
                artifact
            ));
        }

        Ok(())
    }

    /// Streams a blob from `NativeLink` CAS via `ByteStream.Read` directly into
    /// `staging`, decompressing `zstd` on the fly in bounded fixed-size chunks
    /// when enabled.
    pub async fn download_to_staging(
        &self,
        artifact: &ArtifactRef,
        mut staging: StagingWriter,
    ) -> Result<StagingWriter, Error> {
        let use_zstd = self.config.wire_compression_zstd;
        let resource_name =
            artifact.bytestream_read_resource(&self.config.instance_name, use_zstd)?;

        let mut client = ByteStreamClient::new(self.channel.clone());
        let request = self.enrich(Request::new(ReadRequest {
            resource_name,
            read_offset: 0,
            read_limit: 0,
        }));

        let mut stream =
            await_with_optional_timeout(client.read(request), self.config.rpc_timeout, || {
                format!("ByteStream.Read initiation timed out for {artifact}")
            })
            .await?
            .map_err(|status| {
                make_err!(
                    status.code(),
                    "ByteStream.Read failed for {}: {}",
                    artifact,
                    status.message()
                )
            })?
            .into_inner();

        if use_zstd {
            let mut decoder = RawZstdDecoder::new().map_err(|err| {
                make_err!(Code::Internal, "Failed to initialize zstd decoder: {err}")
            })?;
            let decode_buf_size = self.config.chunk_size_bytes.max(16 * 1024);
            let mut out_buf = vec![0_u8; decode_buf_size];
            let mut saw_compressed_bytes = false;
            let mut last_remaining = 0_usize;

            while let Some(resp) = await_with_optional_timeout(
                stream.message(),
                self.config.stream_idle_timeout,
                || format!("ByteStream.Read stream stalled for {artifact}"),
            )
            .await?
            .map_err(|status| {
                make_err!(
                    status.code(),
                    "ByteStream.Read stream error for {}: {}",
                    artifact,
                    status.message()
                )
            })? {
                if resp.data.is_empty() {
                    continue;
                }
                saw_compressed_bytes = true;
                let mut in_slice: &[u8] = &resp.data;
                while !in_slice.is_empty() {
                    let status = decoder
                        .run_on_buffers(in_slice, &mut out_buf)
                        .map_err(|err| {
                            make_err!(Code::DataLoss, "Failed to decode zstd stream: {err}")
                        })?;
                    last_remaining = status.remaining;
                    in_slice = &in_slice[status.bytes_read..];
                    if status.bytes_written > 0 {
                        staging
                            .write_chunk(&out_buf[..status.bytes_written])
                            .await?;
                    }
                    if status.bytes_read == 0 && status.bytes_written == 0 {
                        return Err(make_err!(
                            Code::DataLoss,
                            "zstd decoder made no progress on compressed stream for {artifact}"
                        ));
                    }
                    // If `out_buf` filled completely on the last bytes of this
                    // message, drain buffered decompressed output in bounded
                    // chunks before awaiting the next gRPC message.
                    if in_slice.is_empty() && status.bytes_written == out_buf.len() {
                        drain_zstd_decoder(
                            &mut decoder,
                            &mut out_buf,
                            &mut staging,
                            &mut last_remaining,
                        )
                        .await?;
                    }
                }
            }

            if saw_compressed_bytes {
                drain_zstd_decoder(
                    &mut decoder,
                    &mut out_buf,
                    &mut staging,
                    &mut last_remaining,
                )
                .await?;
                if last_remaining != 0 {
                    return Err(make_err!(
                        Code::DataLoss,
                        "Truncated zstd stream for {artifact} (incomplete frame)"
                    ));
                }
            }
        } else {
            while let Some(resp) = await_with_optional_timeout(
                stream.message(),
                self.config.stream_idle_timeout,
                || format!("ByteStream.Read stream stalled for {artifact}"),
            )
            .await?
            .map_err(|status| {
                make_err!(
                    status.code(),
                    "ByteStream.Read stream error for {}: {}",
                    artifact,
                    status.message()
                )
            })? {
                if !resp.data.is_empty() {
                    staging.write_chunk(&resp.data).await?;
                }
            }
        }

        Ok(staging)
    }

    /// Returns a tombstone timestamp helper for tests and callers inspecting
    /// explicit expiration.
    #[must_use]
    pub const fn expired_sentinel_unix_secs() -> u64 {
        1
    }
}

async fn drain_zstd_decoder(
    decoder: &mut RawZstdDecoder<'static>,
    out_buf: &mut [u8],
    staging: &mut StagingWriter,
    last_remaining: &mut usize,
) -> Result<(), Error> {
    loop {
        let status = decoder
            .run_on_buffers(&[], out_buf)
            .map_err(|err| make_err!(Code::DataLoss, "Failed to drain zstd stream: {err}"))?;
        if status.bytes_written == 0 {
            break;
        }
        *last_remaining = status.remaining;
        staging
            .write_chunk(&out_buf[..status.bytes_written])
            .await?;
        if status.remaining == 0 || status.bytes_written < out_buf.len() {
            break;
        }
    }
    Ok(())
}

fn build_asset_qualifiers(
    artifact: &ArtifactRef,
    qualifiers: &BTreeMap<String, String>,
) -> Result<Vec<Qualifier>, Error> {
    let mut merged = qualifiers.clone();
    if !merged.contains_key(CHECKSUM_SRI_QUALIFIER) {
        merged.insert(CHECKSUM_SRI_QUALIFIER.to_owned(), artifact.sri_checksum()?);
    }
    Ok(merged
        .into_iter()
        .map(|(name, value)| Qualifier { name, value })
        .collect())
}

async fn send_with_timeout(
    tx: &mpsc::Sender<WriteRequest>,
    req: WriteRequest,
    timeout: Option<Duration>,
) -> Result<(), Error> {
    await_with_optional_timeout(tx.send(req), timeout, || {
        "ByteStream.Write stream stalled waiting for server backpressure".to_owned()
    })
    .await?
    .map_err(|_| make_err!(Code::Cancelled, "Upload channel closed"))
}

async fn stream_file_identity(
    file: &mut tokio::fs::File,
    resource_name: String,
    chunk_size: usize,
    idle_timeout: Option<Duration>,
    tx: &mpsc::Sender<WriteRequest>,
) -> Result<(), Error> {
    let mut buf = vec![0_u8; chunk_size];
    let mut offset = 0_i64;
    let mut first = true;

    loop {
        let read = file
            .read(&mut buf)
            .await
            .map_err(|err| make_err!(Code::Internal, "Failed reading file during upload: {err}"))?;
        if read == 0 {
            send_with_timeout(
                tx,
                WriteRequest {
                    resource_name: if first { resource_name } else { String::new() },
                    write_offset: offset,
                    finish_write: true,
                    data: Bytes::new(),
                },
                idle_timeout,
            )
            .await?;
            break;
        }
        let data = Bytes::copy_from_slice(&buf[..read]);
        let req = WriteRequest {
            resource_name: if first {
                first = false;
                resource_name.clone()
            } else {
                String::new()
            },
            write_offset: offset,
            finish_write: false,
            data,
        };
        offset = offset
            .checked_add(i64::try_from(read).unwrap_or(i64::MAX))
            .ok_or_else(|| make_err!(Code::OutOfRange, "Upload offset overflow"))?;
        send_with_timeout(tx, req, idle_timeout).await?;
    }
    Ok(())
}

async fn stream_file_zstd(
    file: &mut tokio::fs::File,
    resource_name: String,
    chunk_size: usize,
    idle_timeout: Option<Duration>,
    tx: &mpsc::Sender<WriteRequest>,
) -> Result<(), Error> {
    let mut buf = vec![0_u8; chunk_size];
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), WIRE_ZSTD_LEVEL)
        .map_err(|err| make_err!(Code::Internal, "Failed to initialize zstd encoder: {err}"))?;
    let mut offset = 0_i64;
    let mut first = true;

    loop {
        let read = file
            .read(&mut buf)
            .await
            .map_err(|err| make_err!(Code::Internal, "Failed reading file during upload: {err}"))?;
        if read == 0 {
            let final_bytes = encoder.finish().map_err(|err| {
                make_err!(Code::Internal, "Failed to finalize zstd stream: {err}")
            })?;
            send_with_timeout(
                tx,
                WriteRequest {
                    resource_name: if first { resource_name } else { String::new() },
                    write_offset: offset,
                    finish_write: true,
                    data: Bytes::from(final_bytes),
                },
                idle_timeout,
            )
            .await?;
            break;
        }
        encoder
            .write_all(&buf[..read])
            .map_err(|err| make_err!(Code::Internal, "Failed to zstd-compress chunk: {err}"))?;
        let compressed = core::mem::take(encoder.get_mut());
        if !compressed.is_empty() {
            let len = i64::try_from(compressed.len()).unwrap_or(i64::MAX);
            send_with_timeout(
                tx,
                WriteRequest {
                    resource_name: if first {
                        first = false;
                        resource_name.clone()
                    } else {
                        String::new()
                    },
                    write_offset: offset,
                    finish_write: false,
                    data: Bytes::from(compressed),
                },
                idle_timeout,
            )
            .await?;
            offset = offset
                .checked_add(len)
                .ok_or_else(|| make_err!(Code::OutOfRange, "Compressed upload offset overflow"))?;
        }
    }
    Ok(())
}

async fn await_with_optional_timeout<F, T, M>(
    fut: F,
    timeout: Option<Duration>,
    message: M,
) -> Result<T, Error>
where
    F: Future<Output = T>,
    M: FnOnce() -> String,
{
    match timeout {
        Some(limit) => tokio::time::timeout(limit, fut)
            .await
            .map_err(|_| make_err!(Code::DeadlineExceeded, "{}", message())),
        None => Ok(fut.await),
    }
}

fn compile_headers(headers: &BTreeMap<String, String>) -> Result<CompiledHeaders, Error> {
    let mut compiled = Vec::with_capacity(headers.len());
    for (k, v) in headers {
        let key = MetadataKey::from_bytes(k.as_bytes())
            .map_err(|err| make_input_err!("Invalid gRPC metadata header name '{k}': {err}"))?;
        let val = MetadataValue::try_from(v.as_str()).map_err(|err| {
            make_input_err!("Invalid gRPC metadata header value for '{k}': {err}")
        })?;
        compiled.push((key, val));
    }
    Ok(compiled)
}

/// Helper to convert a UNIX timestamp in seconds into a `SystemTime`.
#[must_use]
pub fn unix_secs_to_system_time(unix_secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(unix_secs)
}
