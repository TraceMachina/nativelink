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
use tracing::debug;
use uuid::Uuid;

use crate::digest::{ArtifactRef, HashAlgorithm, hash_file};
use crate::disk_cache::StagingWriter;
use crate::retention::{RetentionPolicy, is_proto_timestamp_expired};

/// Default chunk size for `ByteStream` uploads (256 KiB).
pub const DEFAULT_CHUNK_SIZE_BYTES: usize = 256 * 1024;

/// Default gRPC wire compression level for `zstd` streams.
const WIRE_ZSTD_LEVEL: i32 = 3;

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
    /// Streaming chunk size in bytes for `ByteStream.Write`.
    pub chunk_size_bytes: usize,
    /// Optional per-RPC connect/request timeout.
    pub connect_timeout: Option<Duration>,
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
        let response = client
            .find_missing_blobs(request)
            .await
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

        let proto_qualifiers: Vec<Qualifier> = qualifiers
            .iter()
            .map(|(name, value)| Qualifier {
                name: name.clone(),
                value: value.clone(),
            })
            .collect();

        let mut client = FetchClient::new(self.channel.clone());
        let request = self.enrich(Request::new(FetchBlobRequest {
            instance_name: self.config.instance_name.clone(),
            timeout: None,
            oldest_content_accepted: None,
            uris,
            qualifiers: proto_qualifiers,
            digest_function: artifact
                .algorithm
                .to_hasher_func()
                .proto_digest_func()
                .into(),
        }));

        let response = client
            .fetch_blob(request)
            .await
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
            return Err(make_err!(
                Code::NotFound,
                "Artifact {} not found in Remote Asset index: {}",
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

        let proto_qualifiers: Vec<Qualifier> = qualifiers
            .iter()
            .map(|(name, value)| Qualifier {
                name: name.clone(),
                value: value.clone(),
            })
            .collect();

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
        client.push_blob(request).await.map_err(|status| {
            make_err!(
                status.code(),
                "Remote Asset PushBlob failed for {}: {}",
                artifact,
                status.message()
            )
        })?;
        Ok(expires_at_unix_secs)
    }

    /// Explicitly expires a Remote Asset record by overwriting its `expire_at`
    /// with a past timestamp (`UNIX_EPOCH + 1s`).
    ///
    /// Pass the same `alias_uris` and `qualifiers` that were used when the
    /// asset was registered so the matching `(uri, qualifiers)` store keys are
    /// expired. When `artifact.size_bytes` is omitted, resolves the existing
    /// asset first so its true byte length is preserved for `allow_expired`
    /// lookups.
    pub async fn expire_asset(
        &self,
        artifact: &ArtifactRef,
        alias_uris: &[String],
        qualifiers: &BTreeMap<String, String>,
    ) -> Result<(), Error> {
        let digest_ref = if artifact.size_bytes.is_some() {
            artifact.clone()
        } else if let Ok(existing) = self
            .resolve_asset(artifact, alias_uris, qualifiers, true)
            .await
        {
            existing.artifact
        } else {
            artifact.with_size(0)
        };
        let mut uris = Vec::with_capacity(1 + alias_uris.len());
        uris.push(digest_ref.asset_uri());
        uris.extend(alias_uris.iter().cloned());

        let mut client = PushClient::new(self.channel.clone());
        let proto_qualifiers: Vec<Qualifier> = qualifiers
            .iter()
            .map(|(name, value)| Qualifier {
                name: name.clone(),
                value: value.clone(),
            })
            .collect();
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
        client.push_blob(request).await.map_err(|status| {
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
            self.register_asset(
                artifact,
                options.retention,
                &options.alias_uris,
                &options.qualifiers,
                SystemTime::now(),
            )
            .await?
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

        let (tx, rx) = mpsc::channel::<WriteRequest>(4);
        let resource_owned = resource_name.clone();

        let producer = nativelink_util::spawn!("bytestream_upload_reader", async move {
            if use_zstd {
                stream_file_zstd(&mut file, resource_owned, chunk_size, &tx).await
            } else {
                stream_file_identity(&mut file, resource_owned, chunk_size, &tx).await
            }
        });

        let mut client = ByteStreamClient::new(self.channel.clone());
        let request = self.enrich(Request::new(ReceiverStream::new(rx)));
        let write_result = client.write(request).await;
        let producer_result = producer
            .await
            .map_err(|err| make_err!(Code::Internal, "Upload reader task failed: {err}"))?;

        let response = write_result.map_err(|status| {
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
    /// `staging`, decompressing `zstd` on the fly when enabled.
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

        let mut stream = client
            .read(request)
            .await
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
            let mut decoder = zstd::stream::write::Decoder::new(Vec::new()).map_err(|err| {
                make_err!(Code::Internal, "Failed to initialize zstd decoder: {err}")
            })?;
            while let Some(resp) = stream.message().await.map_err(|status| {
                make_err!(
                    status.code(),
                    "ByteStream.Read stream error for {}: {}",
                    artifact,
                    status.message()
                )
            })? {
                if !resp.data.is_empty() {
                    decoder.write_all(&resp.data).map_err(|err| {
                        make_err!(Code::DataLoss, "Failed to decode zstd stream: {err}")
                    })?;
                    let plain_chunk = core::mem::take(decoder.get_mut());
                    if !plain_chunk.is_empty() {
                        staging.write_chunk(&plain_chunk).await?;
                    }
                }
            }
            decoder
                .flush()
                .map_err(|err| make_err!(Code::DataLoss, "Failed to flush zstd stream: {err}"))?;
            let remaining = decoder.into_inner();
            if !remaining.is_empty() {
                staging.write_chunk(&remaining).await?;
            }
        } else {
            while let Some(resp) = stream.message().await.map_err(|status| {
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

async fn stream_file_identity(
    file: &mut tokio::fs::File,
    resource_name: String,
    chunk_size: usize,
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
            tx.send(WriteRequest {
                resource_name: if first { resource_name } else { String::new() },
                write_offset: offset,
                finish_write: true,
                data: Bytes::new(),
            })
            .await
            .map_err(|_| make_err!(Code::Cancelled, "Upload channel closed"))?;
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
        tx.send(req)
            .await
            .map_err(|_| make_err!(Code::Cancelled, "Upload channel closed"))?;
    }
    Ok(())
}

async fn stream_file_zstd(
    file: &mut tokio::fs::File,
    resource_name: String,
    chunk_size: usize,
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
            tx.send(WriteRequest {
                resource_name: if first { resource_name } else { String::new() },
                write_offset: offset,
                finish_write: true,
                data: Bytes::from(final_bytes),
            })
            .await
            .map_err(|_| make_err!(Code::Cancelled, "Upload channel closed"))?;
            break;
        }
        encoder
            .write_all(&buf[..read])
            .map_err(|err| make_err!(Code::Internal, "Failed to zstd-compress chunk: {err}"))?;
        let compressed = core::mem::take(encoder.get_mut());
        if !compressed.is_empty() {
            let len = i64::try_from(compressed.len()).unwrap_or(i64::MAX);
            tx.send(WriteRequest {
                resource_name: if first {
                    first = false;
                    resource_name.clone()
                } else {
                    String::new()
                },
                write_offset: offset,
                finish_write: false,
                data: Bytes::from(compressed),
            })
            .await
            .map_err(|_| make_err!(Code::Cancelled, "Upload channel closed"))?;
            offset = offset
                .checked_add(len)
                .ok_or_else(|| make_err!(Code::OutOfRange, "Compressed upload offset overflow"))?;
        }
    }
    Ok(())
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
