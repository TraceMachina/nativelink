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

//! CLI for pushing, fetching, pinning, migrating, and garbage-collecting large
//! checksum-addressed artifacts on `NativeLink` CAS.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::SystemTime;

use clap::{Args, Parser, Subcommand};
use nativelink_artifacts::{
    ArtifactClient, ArtifactRef, CasClient, CasClientConfig, DiskCache, DiskCacheConfig,
    FetchOptions, HashAlgorithm, MaterializeMode, MigrateOptions, PinManifest, PushOptions,
    RetentionPolicy, hash_file,
};
use nativelink_error::{Error, make_input_err};
use serde::Serialize;

const DEFAULT_ENDPOINT: &str = "grpc://127.0.0.1:50051";
const DEFAULT_INSTANCE_NAME: &str = "artifacts";

#[derive(Parser, Debug)]
#[command(
    name = "nativelink-artifacts",
    version,
    about = "Checksum-addressed large artifact client with worker disk caching and explicit retention for NativeLink CAS"
)]
struct Cli {
    /// Emit machine-readable JSON output to stdout.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Debug, Clone)]
struct ConnectionArgs {
    /// `NativeLink` gRPC endpoint (env: `NATIVELINK_ARTIFACTS_ENDPOINT`).
    #[arg(long)]
    endpoint: Option<String>,

    /// REAPI `instance_name` dedicated to retained artifacts (env:
    /// `NATIVELINK_ARTIFACTS_INSTANCE`, default: `artifacts`).
    #[arg(long)]
    instance_name: Option<String>,

    /// Optional API key sent in `x-nativelink-api-key` (env:
    /// `NATIVELINK_API_KEY`).
    #[arg(long)]
    api_key: Option<String>,

    /// Extra gRPC metadata headers (`key=value`), repeatable.
    #[arg(long = "header")]
    headers: Vec<String>,

    /// Enable `zstd` wire compression on `ByteStream` transfers.
    #[arg(long)]
    zstd: bool,
}

#[derive(Args, Debug, Clone)]
struct CacheArgs {
    /// Worker-local disk cache directory (env:
    /// `NATIVELINK_ARTIFACTS_CACHE_DIR`).
    #[arg(long)]
    cache_dir: Option<PathBuf>,

    /// Maximum local disk cache size in bytes (0 = no automatic size limit).
    #[arg(long, default_value_t = 0)]
    max_cache_bytes: u64,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Compute the checksum and byte size of a local file using constant memory.
    Hash {
        /// Path to the file to hash.
        file: PathBuf,
        /// Hash algorithm (sha256 or blake3).
        #[arg(long, default_value = "sha256")]
        algorithm: HashAlgorithm,
    },

    #[command(
        about = "Upload an artifact into NativeLink CAS and register its checksum & explicit retention policy"
    )]
    Push {
        /// Path to the artifact file to upload.
        file: PathBuf,
        #[command(flatten)]
        conn: ConnectionArgs,
        /// Hash algorithm (sha256 or blake3).
        #[arg(long, default_value = "sha256")]
        algorithm: HashAlgorithm,
        /// Explicit retention policy (permanent, 90d, 180d, 1y, unix:<secs>).
        #[arg(long, default_value = "90d")]
        retention: RetentionPolicy,
        #[arg(
            long,
            help = "Skip Remote Asset PushBlob registration (only upload blob to CAS)"
        )]
        no_register_asset: bool,
        #[arg(
            long = "alias-uri",
            help = "Additional alias URIs to bind in Remote Asset PushBlob, repeatable"
        )]
        alias_uris: Vec<String>,
        /// Metadata qualifiers (key=value), repeatable.
        #[arg(long = "meta")]
        metadata: Vec<String>,
        #[arg(
            long,
            help = "Optional path to a PinManifest JSON ledger to record this pin in"
        )]
        manifest: Option<PathBuf>,
    },

    #[command(
        about = "Fetch an artifact by checksum (or algo:hash/size) using the worker local disk cache and NativeLink CAS"
    )]
    Fetch {
        /// Checksum or full digest (sha256:<hex> or sha256:<hex>/<size>).
        artifact: ArtifactRef,
        #[command(flatten)]
        conn: ConnectionArgs,
        #[command(flatten)]
        cache: CacheArgs,
        /// Optional output path where the artifact should be materialized.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Materialization strategy (path, hardlink, symlink, copy).
        #[arg(long, default_value = "path")]
        materialize: MaterializeMode,
        /// Allow resolving expired Remote Asset records.
        #[arg(long)]
        allow_expired: bool,
        /// Optional HTTP(S) fallback URL (e.g. Artifactory) on a CAS miss.
        #[arg(long)]
        fallback_url: Option<String>,
        /// HTTP headers for fallback URL (Name: Value), repeatable.
        #[arg(long = "fallback-header")]
        fallback_headers: Vec<String>,
        /// Backfill into CAS after a fallback download.
        #[arg(long)]
        backfill_cas: bool,
        /// Retention policy used when backfilling into CAS.
        #[arg(long, default_value = "90d")]
        backfill_retention: RetentionPolicy,
        /// Pin the fetched artifact in the worker's local disk cache.
        #[arg(long)]
        pin_local: Option<RetentionPolicy>,
    },

    #[command(
        about = "Check whether an artifact exists in the local worker cache and/or remote NativeLink CAS"
    )]
    Status {
        /// Checksum or full digest.
        artifact: ArtifactRef,
        #[command(flatten)]
        conn: ConnectionArgs,
        #[command(flatten)]
        cache: CacheArgs,
        /// Include expired Remote Asset entries.
        #[arg(long)]
        allow_expired: bool,
    },

    /// Pin an artifact explicitly in the local worker cache, pin manifest,
    /// and/or Remote Asset index.
    Pin {
        /// Full digest (sha256:<hex>/<size>) or checksum.
        artifact: ArtifactRef,
        /// Retention policy (permanent, 180d, unix:<secs>).
        #[arg(long, default_value = "permanent")]
        retention: RetentionPolicy,
        /// Metadata (key=value), repeatable.
        #[arg(long = "meta")]
        metadata: Vec<String>,
        /// Optional local worker disk cache directory to pin in.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long, help = "Optional PinManifest JSON file to update")]
        manifest: Option<PathBuf>,
        #[arg(
            long,
            help = "Also update the Remote Asset PushBlob retention on NativeLink"
        )]
        remote: bool,
        #[command(flatten)]
        conn: ConnectionArgs,
    },

    /// Unpin an artifact from local cache, manifest, and/or expire its Remote
    /// Asset entry.
    Unpin {
        /// Checksum or full digest.
        artifact: ArtifactRef,
        /// Optional local worker disk cache directory to unpin from.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long, help = "Optional PinManifest JSON file to update")]
        manifest: Option<PathBuf>,
        #[arg(long, help = "Also expire the Remote Asset entry on NativeLink")]
        remote: bool,
        #[arg(
            long = "alias-uri",
            help = "Additional alias URIs to expire in Remote Asset PushBlob, repeatable"
        )]
        alias_uris: Vec<String>,
        /// Metadata qualifiers (key=value) matching the registered asset, repeatable.
        #[arg(long = "meta")]
        metadata: Vec<String>,
        #[command(flatten)]
        conn: ConnectionArgs,
    },

    #[command(
        about = "Run pin-aware GC on the worker local disk cache and/or plan backend eviction from a PinManifest"
    )]
    Gc {
        /// Optional worker-local disk cache directory to garbage-collect.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Target maximum byte budget for local disk cache GC.
        #[arg(long, default_value_t = 0)]
        max_cache_bytes: u64,
        #[arg(
            long,
            help = "Optional PinManifest JSON ledger to evaluate for backend GC"
        )]
        manifest: Option<PathBuf>,
        /// Keep at most the newest N non-expired entries in the manifest /
        /// local pins.
        #[arg(long)]
        keep_last: Option<usize>,
        /// Cloud object-store key prefix (e.g. artifacts/) used when printing
        /// evictable object keys.
        #[arg(long, default_value = "artifacts/")]
        key_prefix: String,
        /// Persist the pruned manifest back to disk (otherwise dry-run for the
        /// manifest).
        #[arg(long)]
        apply: bool,
    },

    #[command(
        about = "Stream an artifact from an HTTP(S) origin (such as Artifactory) directly into NativeLink CAS"
    )]
    Migrate {
        /// Source HTTP(S) artifact URL (e.g. Artifactory download link).
        #[arg(long)]
        url: String,
        /// Expected artifact checksum (or algo:hash/size).
        #[arg(long)]
        checksum: ArtifactRef,
        #[command(flatten)]
        conn: ConnectionArgs,
        #[command(flatten)]
        cache: CacheArgs,
        /// HTTP headers for the source URL (Name: Value), repeatable.
        #[arg(long = "http-header")]
        http_headers: Vec<String>,
        #[arg(long, default_value = "180d", help = "Retention policy in NativeLink")]
        retention: RetentionPolicy,
        #[arg(long, help = "Bind url as an alias URI in Remote Asset PushBlob")]
        alias_source_url: bool,
        #[arg(
            long,
            help = "Optional PinManifest JSON ledger to record the migrated artifact"
        )]
        manifest: Option<PathBuf>,
    },
}

fn build_cas_config(args: &ConnectionArgs) -> Result<CasClientConfig, Error> {
    let endpoint = args
        .endpoint
        .clone()
        .or_else(|| std::env::var("NATIVELINK_ARTIFACTS_ENDPOINT").ok())
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned());
    let instance_name = args
        .instance_name
        .clone()
        .or_else(|| std::env::var("NATIVELINK_ARTIFACTS_INSTANCE").ok())
        .unwrap_or_else(|| DEFAULT_INSTANCE_NAME.to_owned());

    let mut cfg = CasClientConfig::new(endpoint, instance_name);
    cfg.wire_compression_zstd = args.zstd;

    if let Some(api_key) = args
        .api_key
        .clone()
        .or_else(|| std::env::var("NATIVELINK_API_KEY").ok())
    {
        cfg.headers
            .insert("x-nativelink-api-key".to_owned(), api_key);
    }
    for raw in &args.headers {
        let (k, v) = parse_kv(raw, '=')?;
        cfg.headers.insert(k, v);
    }
    Ok(cfg)
}

fn build_cache_config(args: &CacheArgs) -> DiskCacheConfig {
    let root_dir = args
        .cache_dir
        .clone()
        .or_else(|| {
            std::env::var("NATIVELINK_ARTIFACTS_CACHE_DIR")
                .ok()
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| std::env::temp_dir().join("nativelink-artifacts-cache"));
    DiskCacheConfig::new(root_dir, args.max_cache_bytes)
}

fn parse_kv(raw: &str, sep: char) -> Result<(String, String), Error> {
    let (k, v) = raw
        .split_once(sep)
        .ok_or_else(|| make_input_err!("Expected 'key{sep}value' pair, got '{raw}'"))?;
    Ok((k.trim().to_owned(), v.trim().to_owned()))
}

fn parse_kv_list(items: &[String], sep: char) -> Result<BTreeMap<String, String>, Error> {
    let mut map = BTreeMap::new();
    for item in items {
        let (k, v) = parse_kv(item, sep)?;
        map.insert(k, v);
    }
    Ok(map)
}

fn write_stdout(line: &str) -> Result<(), Error> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{line}").map_err(|err| {
        nativelink_error::make_err!(
            nativelink_error::Code::Internal,
            "Failed to write to stdout: {err}"
        )
    })
}

fn write_json<T: Serialize>(val: &T) -> Result<(), Error> {
    let encoded = serde_json::to_string_pretty(val).map_err(|err| {
        nativelink_error::make_err!(
            nativelink_error::Code::Internal,
            "Failed to serialize JSON output: {err}"
        )
    })?;
    write_stdout(&encoded)
}

#[derive(Serialize)]
struct GcOutput {
    local_cache: Option<nativelink_artifacts::CacheGcReport>,
    manifest_retained_count: Option<usize>,
    manifest_evictable_keys: Vec<String>,
    manifest_applied: bool,
}

async fn run(cli: Cli) -> Result<(), Error> {
    match cli.command {
        Command::Hash { file, algorithm } => {
            let digest = hash_file(&file, algorithm).await?;
            if cli.json {
                write_json(&digest)?;
            } else {
                write_stdout(&digest.to_string())?;
            }
        }
        Command::Push {
            file,
            conn,
            algorithm,
            retention,
            no_register_asset,
            alias_uris,
            metadata,
            manifest,
        } => {
            let cas = CasClient::connect(build_cas_config(&conn)?).await?;
            let qualifiers = parse_kv_list(&metadata, '=')?;
            let result = cas
                .push_file(
                    &file,
                    &PushOptions {
                        algorithm,
                        retention,
                        register_asset: !no_register_asset,
                        alias_uris,
                        qualifiers: qualifiers.clone(),
                    },
                )
                .await?;
            if let Some(manifest_path) = manifest {
                PinManifest::update_locked(&manifest_path, |m| {
                    m.record_pin(
                        result.artifact.clone(),
                        retention,
                        SystemTime::now(),
                        qualifiers,
                    );
                    Ok((true, ()))
                })?;
            }
            if cli.json {
                write_json(&result)?;
            } else {
                write_stdout(&result.artifact.to_string())?;
            }
        }
        Command::Fetch {
            artifact,
            conn,
            cache,
            output,
            materialize,
            allow_expired,
            fallback_url,
            fallback_headers,
            backfill_cas,
            backfill_retention,
            pin_local,
        } => {
            let client =
                ArtifactClient::connect(build_cas_config(&conn)?, build_cache_config(&cache))
                    .await?;
            let fallback_headers = parse_kv_list(&fallback_headers, ':')?;
            let result = client
                .fetch(
                    &artifact,
                    &FetchOptions {
                        destination: output,
                        materialize,
                        allow_expired,
                        fallback_url,
                        fallback_headers,
                        backfill_cas,
                        backfill_retention,
                        pin_local,
                        qualifiers: BTreeMap::new(),
                    },
                )
                .await?;
            if cli.json {
                write_json(&result)?;
            } else {
                write_stdout(&result.materialized_path.display().to_string())?;
            }
        }
        Command::Status {
            artifact,
            conn,
            cache,
            allow_expired,
        } => {
            let client =
                ArtifactClient::connect(build_cas_config(&conn)?, build_cache_config(&cache))
                    .await?;
            let status = client.status(&artifact, allow_expired).await?;
            if cli.json {
                write_json(&status)?;
            } else {
                write_stdout(&format!(
                    "artifact={} local_cache={} remote_cas={}",
                    status.artifact, status.in_local_cache, status.in_remote_cas
                ))?;
            }
        }
        Command::Pin {
            artifact,
            retention,
            metadata,
            cache_dir,
            manifest,
            remote,
            conn,
        } => {
            let meta = parse_kv_list(&metadata, '=')?;
            let now = SystemTime::now();
            if let Some(dir) = cache_dir {
                let cache = DiskCache::new(DiskCacheConfig::new(dir, 0))?;
                cache.pin(&artifact, retention, now, meta.clone()).await?;
            }
            if let Some(manifest_path) = manifest {
                PinManifest::update_locked(&manifest_path, |m| {
                    m.record_pin(artifact.clone(), retention, now, meta.clone());
                    Ok((true, ()))
                })?;
            }
            if remote {
                let cas = CasClient::connect(build_cas_config(&conn)?).await?;
                cas.register_asset(&artifact, retention, &[], &meta, now)
                    .await?;
            }
            if cli.json {
                write_json(&artifact)?;
            } else {
                write_stdout(&format!("pinned {artifact} ({retention})"))?;
            }
        }
        Command::Unpin {
            artifact,
            cache_dir,
            manifest,
            remote,
            alias_uris,
            metadata,
            conn,
        } => {
            let qualifiers = parse_kv_list(&metadata, '=')?;
            if let Some(dir) = cache_dir {
                let cache = DiskCache::new(DiskCacheConfig::new(dir, 0))?;
                cache.unpin(&artifact).await?;
            }
            if let Some(manifest_path) = manifest {
                PinManifest::update_locked(&manifest_path, |m| {
                    let removed = m.unpin(&artifact).is_some();
                    Ok((removed, ()))
                })?;
            }
            if remote {
                let cas = CasClient::connect(build_cas_config(&conn)?).await?;
                cas.expire_asset(&artifact, &alias_uris, &qualifiers)
                    .await?;
            }
            if cli.json {
                write_json(&artifact)?;
            } else {
                write_stdout(&format!("unpinned {artifact}"))?;
            }
        }
        Command::Gc {
            cache_dir,
            max_cache_bytes,
            manifest,
            keep_last,
            key_prefix,
            apply,
        } => {
            let now = SystemTime::now();
            let local_cache = if let Some(dir) = cache_dir {
                let cache = DiskCache::new(DiskCacheConfig::new(dir, max_cache_bytes))?;
                Some(cache.gc(now, keep_last).await?)
            } else {
                None
            };

            let (manifest_retained_count, manifest_evictable_keys, manifest_applied) =
                if let Some(manifest_path) = manifest {
                    let (retained_count, evictable_keys, applied) =
                        PinManifest::update_locked(&manifest_path, |m| {
                            let plan = m.plan_eviction(now, keep_last);
                            let retained_count = plan.retained.len();
                            let evictable_keys = plan
                                .evictable
                                .iter()
                                .map(|rec| rec.object_store_key(&key_prefix))
                                .collect();
                            let should_apply = apply && !plan.evictable.is_empty();
                            if should_apply {
                                m.apply_eviction_plan(&plan);
                            }
                            Ok((should_apply, (retained_count, evictable_keys, should_apply)))
                        })?;
                    (Some(retained_count), evictable_keys, applied)
                } else {
                    (None, Vec::new(), false)
                };

            let out = GcOutput {
                local_cache,
                manifest_retained_count,
                manifest_evictable_keys,
                manifest_applied,
            };
            if cli.json {
                write_json(&out)?;
            } else {
                for key in &out.manifest_evictable_keys {
                    write_stdout(key)?;
                }
                if let Some(local) = &out.local_cache {
                    write_stdout(&format!(
                        "local_gc evicted_blobs={} evicted_bytes={} protected_pins={}",
                        local.evicted_blobs, local.evicted_bytes, local.protected_pins
                    ))?;
                }
            }
        }
        Command::Migrate {
            url,
            checksum,
            conn,
            cache,
            http_headers,
            retention,
            alias_source_url,
            manifest,
        } => {
            let client =
                ArtifactClient::connect(build_cas_config(&conn)?, build_cache_config(&cache))
                    .await?;
            let http_headers = parse_kv_list(&http_headers, ':')?;
            let result = client
                .migrate_from_http(&MigrateOptions {
                    source_url: url,
                    expected_ref: checksum,
                    http_headers,
                    retention,
                    register_asset: true,
                    alias_source_url,
                    qualifiers: BTreeMap::new(),
                })
                .await?;
            if let Some(manifest_path) = manifest {
                PinManifest::update_locked(&manifest_path, |m| {
                    m.record_pin(
                        result.artifact.clone(),
                        retention,
                        SystemTime::now(),
                        BTreeMap::new(),
                    );
                    Ok((true, ()))
                })?;
            }
            if cli.json {
                write_json(&result)?;
            } else {
                write_stdout(&result.artifact.to_string())?;
            }
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn core::error::Error>> {
    let cli = Cli::parse();
    #[expect(
        clippy::disallowed_methods,
        reason = "Top-level binary entry point builds the Tokio runtime"
    )]
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(cli))?;
    Ok(())
}
