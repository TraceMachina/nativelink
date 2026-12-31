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

use core::time::Duration;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::SystemTime;

use clap::{Args, Parser, Subcommand};
use nativelink_artifacts::{
    AdminAssetSweepOptions, AdminAssetSweepReport, AdminClient, AdminClientConfig,
    AdminDedupGcOptions, AdminDedupGcReport, AdminStoreRemoveReport, ArtifactClient, ArtifactRef,
    CasClient, CasClientConfig, DiskCache, DiskCacheConfig, FetchOptions, HashAlgorithm,
    MaterializeMode, MigrateOptions, PinManifest, PushOptions, RetentionPolicy, default_cache_dir,
    hash_file, parse_duration_spec,
};
use nativelink_error::{Error, make_input_err};
use serde::Serialize;

const DEFAULT_ENDPOINT: &str = "grpc://127.0.0.1:50051";
const DEFAULT_INSTANCE_NAME: &str = "artifacts";
const DEFAULT_ARTIFACTS_STORE_NAME: &str = "CAS_ARTIFACTS_STORE";

/// Default local TTL lease applied by `fetch` when returning a `path` or
/// `symlink` pointing into the worker disk cache so concurrent GC does not
/// unlink the file while the calling test binary runs.
const DEFAULT_PATH_LEASE: Duration = Duration::from_mins(30);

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
    /// `NATIVELINK_ARTIFACTS_CACHE_DIR`; defaults to a per-user mode-0700
    /// directory).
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
        /// Existing active longer or permanent retention is preserved unless
        /// overridden with `pin`.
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
        /// Manifest metadata labels (key=value), repeatable. Stored only in
        /// `--manifest` so checksum-only `fetch` does not need to repeat them.
        #[arg(long = "meta")]
        metadata: Vec<String>,
        /// Remote Asset lookup qualifiers (key=value), repeatable. Must be
        /// matched by `fetch`/`status`/`unpin` when used.
        #[arg(long = "qualifier")]
        qualifiers: Vec<String>,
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
        /// Defaults `--materialize` to `hardlink` when provided.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Materialization strategy (path, hardlink, symlink, copy). Defaults
        /// to `hardlink` when `--output` is set, or `path` otherwise.
        #[arg(long)]
        materialize: Option<MaterializeMode>,
        /// Allow resolving expired Remote Asset records.
        #[arg(long)]
        allow_expired: bool,
        /// Remote Asset lookup qualifiers (key=value), repeatable.
        #[arg(long = "qualifier")]
        qualifiers: Vec<String>,
        /// Optional HTTP(S) origin URL(s) forwarded to `NativeLink`'s server-side
        /// Remote Asset `Fetch` downloader (Option B), repeatable.
        #[arg(long = "origin-url")]
        origin_urls: Vec<String>,
        /// Optional HTTP(S) fallback URL (e.g. Artifactory) on a CAS miss.
        #[arg(long)]
        fallback_url: Option<String>,
        /// HTTP headers for fallback URL (Name: Value), repeatable.
        #[arg(long = "fallback-header")]
        fallback_headers: Vec<String>,
        /// Backfill into CAS after a client-side fallback download.
        #[arg(long)]
        backfill_cas: bool,
        /// Writable `NativeLink` gRPC endpoint used for `--backfill-cas` when
        /// `--endpoint` is read-only (env: `NATIVELINK_ARTIFACTS_BACKFILL_ENDPOINT`).
        #[arg(long)]
        backfill_endpoint: Option<String>,
        /// Optional API key for `--backfill-endpoint` (env:
        /// `NATIVELINK_BACKFILL_API_KEY`).
        #[arg(long)]
        backfill_api_key: Option<String>,
        /// Extra gRPC metadata headers for `--backfill-endpoint` (`key=value`),
        /// repeatable.
        #[arg(long = "backfill-header")]
        backfill_headers: Vec<String>,
        /// Retention policy used when backfilling into CAS.
        #[arg(long, default_value = "90d")]
        backfill_retention: RetentionPolicy,
        /// Pin the fetched artifact in the worker's local disk cache.
        #[arg(long)]
        pin_local: Option<RetentionPolicy>,
        /// Local disk-cache lease duration protecting `path`/`symlink`
        /// artifacts from concurrent GC after `fetch` exits (e.g. `30m`, `2h`,
        /// or `0s` to disable; defaults to `30m` in `path`/`symlink` modes).
        #[arg(long)]
        lease: Option<String>,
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
        /// Remote Asset lookup qualifiers (key=value), repeatable.
        #[arg(long = "qualifier")]
        qualifiers: Vec<String>,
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
        /// Manifest / local pin metadata labels (key=value), repeatable.
        #[arg(long = "meta")]
        metadata: Vec<String>,
        /// Remote Asset lookup qualifiers (key=value), repeatable.
        #[arg(long = "qualifier")]
        qualifiers: Vec<String>,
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

    /// Unpin an artifact from local cache, mark it expired in the manifest for
    /// `gc`, and/or expire its Remote Asset entry.
    Unpin {
        /// Checksum or full digest.
        artifact: ArtifactRef,
        /// Optional local worker disk cache directory to unpin from.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(
            long,
            help = "Optional PinManifest JSON file to mark this artifact expired in (removed on gc --apply)"
        )]
        manifest: Option<PathBuf>,
        #[arg(long, help = "Also expire the Remote Asset entry on NativeLink")]
        remote: bool,
        #[arg(
            long = "alias-uri",
            help = "Additional alias URIs to expire in Remote Asset PushBlob, repeatable"
        )]
        alias_uris: Vec<String>,
        /// Remote Asset lookup qualifiers (key=value) matching the registered
        /// asset, repeatable.
        #[arg(long = "qualifier")]
        qualifiers: Vec<String>,
        #[command(flatten)]
        conn: ConnectionArgs,
    },

    #[command(
        about = "Run pin-aware GC on the worker local disk cache, plan/execute backend eviction from a PinManifest, and sweep server-side dedup chunks and expired Remote Assets"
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
        /// Optional `NativeLink` admin REST endpoint (env:
        /// `NATIVELINK_ARTIFACTS_ADMIN_ENDPOINT`, e.g.
        /// `http://127.0.0.1:50052/admin`) used to execute server-side store
        /// deletion, `dedup` chunk GC, and Remote Asset expiration sweeps.
        #[arg(long)]
        admin_endpoint: Option<String>,
        /// Optional API key sent in `x-nativelink-api-key` for admin requests
        /// (env: `NATIVELINK_API_KEY`).
        #[arg(long)]
        admin_api_key: Option<String>,
        /// Extra HTTP headers for `--admin-endpoint` (`Name: Value`),
        /// repeatable.
        #[arg(long = "admin-header")]
        admin_headers: Vec<String>,
        /// Named store on the `NativeLink` server to delete evictable manifest
        /// digests from and run `--gc-dedup` against.
        #[arg(long, default_value = DEFAULT_ARTIFACTS_STORE_NAME)]
        store: String,
        /// REAPI `instance_name` used for `--sweep-expired-assets` (env:
        /// `NATIVELINK_ARTIFACTS_INSTANCE`, default: `artifacts`).
        #[arg(long)]
        instance_name: Option<String>,
        /// Run chunk-aware mark-and-sweep GC on `--store`'s `DedupStore` via
        /// `--admin-endpoint`.
        #[arg(long)]
        gc_dedup: bool,
        /// Minimum chunk age grace period for `--gc-dedup` (e.g. `1h`, `15m`,
        /// or `0s` for single-replica sweeps).
        #[arg(long, default_value = "1h")]
        dedup_min_age: String,
        /// Sweep expired (and by default dangling) Remote Asset records for
        /// `--instance-name` via `--admin-endpoint`.
        #[arg(long)]
        sweep_expired_assets: bool,
        /// Skip checking for dangling Remote Asset blobs during
        /// `--sweep-expired-assets` (only sweep records past `expire_at`).
        #[arg(long)]
        no_remove_dangling_assets: bool,
        /// Optional cap on deletions per server-side `--gc-dedup` or
        /// `--sweep-expired-assets` pass (`0` = unlimited).
        #[arg(long, default_value_t = 0)]
        max_deletions: usize,
        /// Execute deletions against `--admin-endpoint` and persist the pruned
        /// manifest back to disk (otherwise dry-run for both server GC and the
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
        #[arg(
            long,
            default_value = "180d",
            help = "Retention policy in NativeLink (never shortens existing longer retention)"
        )]
        retention: RetentionPolicy,
        #[arg(long, help = "Bind url as an alias URI in Remote Asset PushBlob")]
        alias_source_url: bool,
        /// Manifest metadata labels (key=value), repeatable.
        #[arg(long = "meta")]
        metadata: Vec<String>,
        /// Remote Asset lookup qualifiers (key=value), repeatable.
        #[arg(long = "qualifier")]
        qualifiers: Vec<String>,
        /// Keep the migrated blob in the local disk cache instead of discarding
        /// the temporary spool after uploading.
        #[arg(long)]
        keep_local_cache: bool,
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

fn build_backfill_cas_config(
    base_conn: &ConnectionArgs,
    backfill_endpoint: Option<String>,
    backfill_api_key: Option<String>,
    backfill_headers: &[String],
) -> Result<Option<CasClientConfig>, Error> {
    let endpoint = backfill_endpoint
        .or_else(|| std::env::var("NATIVELINK_ARTIFACTS_BACKFILL_ENDPOINT").ok())
        .filter(|s| !s.trim().is_empty());
    let Some(endpoint) = endpoint else {
        return Ok(None);
    };
    let mut cfg = build_cas_config(base_conn)?;
    cfg.endpoint = endpoint;
    if let Some(api_key) = backfill_api_key
        .or_else(|| std::env::var("NATIVELINK_BACKFILL_API_KEY").ok())
        .filter(|s| !s.trim().is_empty())
    {
        cfg.headers
            .insert("x-nativelink-api-key".to_owned(), api_key);
    }
    for raw in backfill_headers {
        let (k, v) = parse_kv(raw, '=')?;
        cfg.headers.insert(k, v);
    }
    Ok(Some(cfg))
}

fn build_cache_config(args: &CacheArgs) -> DiskCacheConfig {
    let root_dir = args
        .cache_dir
        .clone()
        .or_else(|| {
            std::env::var("NATIVELINK_ARTIFACTS_CACHE_DIR")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(default_cache_dir);
    DiskCacheConfig::new(root_dir, args.max_cache_bytes)
}

fn resolve_materialize_mode(
    output: Option<&PathBuf>,
    explicit_mode: Option<MaterializeMode>,
) -> Result<MaterializeMode, Error> {
    match (output, explicit_mode) {
        (Some(dst), Some(MaterializeMode::Path)) => Err(make_input_err!(
            "--materialize path cannot be combined with --output '{}'; use hardlink, symlink, or copy",
            dst.display()
        )),
        (Some(_), Some(mode)) => Ok(mode),
        (Some(_), None) => Ok(MaterializeMode::Hardlink),
        (None, Some(MaterializeMode::Path) | None) => Ok(MaterializeMode::Path),
        (None, Some(mode)) => Err(make_input_err!(
            "--materialize {mode} requires --output <path>"
        )),
    }
}

fn resolve_lease_ttl(
    mode: MaterializeMode,
    pin_local: Option<RetentionPolicy>,
    lease_flag: Option<&str>,
) -> Result<Option<Duration>, Error> {
    if let Some(raw) = lease_flag {
        let dur = parse_duration_spec(raw)?;
        return Ok((!dur.is_zero()).then_some(dur));
    }
    if matches!(mode, MaterializeMode::Path | MaterializeMode::Symlink) && pin_local.is_none() {
        Ok(Some(DEFAULT_PATH_LEASE))
    } else {
        Ok(None)
    }
}

const fn effective_manifest_policy(
    requested: RetentionPolicy,
    remote_registered: bool,
    remote_expires_at: Option<u64>,
) -> RetentionPolicy {
    if !remote_registered {
        return requested;
    }
    match remote_expires_at {
        None => RetentionPolicy::Permanent,
        Some(unix_seconds) => RetentionPolicy::ExpiresAt { unix_seconds },
    }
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

fn build_admin_config(
    admin_endpoint: Option<String>,
    admin_api_key: Option<String>,
    admin_headers: &[String],
) -> Result<Option<AdminClientConfig>, Error> {
    let endpoint = admin_endpoint
        .or_else(|| std::env::var("NATIVELINK_ARTIFACTS_ADMIN_ENDPOINT").ok())
        .filter(|s| !s.trim().is_empty());
    let Some(endpoint) = endpoint else {
        return Ok(None);
    };
    let mut cfg = AdminClientConfig::new(endpoint);
    if let Some(api_key) = admin_api_key
        .or_else(|| std::env::var("NATIVELINK_API_KEY").ok())
        .filter(|s| !s.trim().is_empty())
    {
        cfg.headers
            .insert("x-nativelink-api-key".to_owned(), api_key);
    }
    for raw in admin_headers {
        let (k, v) = parse_kv(raw, ':')?;
        cfg.headers.insert(k, v);
    }
    Ok(Some(cfg))
}

#[derive(Serialize)]
struct GcOutput {
    local_cache: Option<nativelink_artifacts::CacheGcReport>,
    manifest_retained_count: Option<usize>,
    manifest_evictable_keys: Vec<String>,
    manifest_applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_remove: Option<AdminStoreRemoveReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_dedup_gc: Option<AdminDedupGcReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_asset_sweep: Option<AdminAssetSweepReport>,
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
            qualifiers,
            manifest,
        } => {
            let cas = CasClient::connect(build_cas_config(&conn)?).await?;
            let meta = parse_kv_list(&metadata, '=')?;
            let quals = parse_kv_list(&qualifiers, '=')?;
            let result = cas
                .push_file(
                    &file,
                    &PushOptions {
                        algorithm,
                        retention,
                        register_asset: !no_register_asset,
                        alias_uris,
                        qualifiers: quals,
                        allow_shorten_retention: false,
                    },
                )
                .await?;
            if let Some(manifest_path) = manifest {
                let effective = effective_manifest_policy(
                    retention,
                    result.asset_registered,
                    result.expires_at_unix_secs,
                );
                PinManifest::update_locked(&manifest_path, |m| {
                    m.record_pin_monotonic(
                        result.artifact.clone(),
                        effective,
                        SystemTime::now(),
                        meta,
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
            qualifiers,
            origin_urls,
            fallback_url,
            fallback_headers,
            backfill_cas,
            backfill_endpoint,
            backfill_api_key,
            backfill_headers,
            backfill_retention,
            pin_local,
            lease,
        } => {
            let mode = resolve_materialize_mode(output.as_ref(), materialize)?;
            let lease_ttl = resolve_lease_ttl(mode, pin_local, lease.as_deref())?;
            let backfill_cas_config = build_backfill_cas_config(
                &conn,
                backfill_endpoint,
                backfill_api_key,
                &backfill_headers,
            )?;
            let client =
                ArtifactClient::connect(build_cas_config(&conn)?, build_cache_config(&cache))
                    .await?;
            let fallback_headers = parse_kv_list(&fallback_headers, ':')?;
            let quals = parse_kv_list(&qualifiers, '=')?;
            let result = client
                .fetch(
                    &artifact,
                    &FetchOptions {
                        destination: output,
                        materialize: mode,
                        allow_expired,
                        server_fetch_uris: origin_urls,
                        fallback_url,
                        fallback_headers,
                        fallback_read_timeout: None,
                        backfill_cas,
                        backfill_cas_config,
                        backfill_retention,
                        pin_local,
                        lease_ttl,
                        qualifiers: quals,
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
            qualifiers,
            allow_expired,
        } => {
            let client =
                ArtifactClient::connect(build_cas_config(&conn)?, build_cache_config(&cache))
                    .await?;
            let quals = parse_kv_list(&qualifiers, '=')?;
            let status = client.status(&artifact, &quals, allow_expired).await?;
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
            qualifiers,
            cache_dir,
            manifest,
            remote,
            conn,
        } => {
            let meta = parse_kv_list(&metadata, '=')?;
            let quals = parse_kv_list(&qualifiers, '=')?;
            let now = SystemTime::now();

            // Resolve `size_bytes` and validate upfront BEFORE mutating any
            // local cache, manifest, or remote state so a missing size or
            // remote failure never leaves half-applied pins.
            let cache = cache_dir
                .map(|dir| DiskCache::new(DiskCacheConfig::new(dir, 0)))
                .transpose()?;
            let cas = if remote {
                Some(CasClient::connect(build_cas_config(&conn)?).await?)
            } else {
                None
            };

            let mut resolved = artifact;
            if resolved.size_bytes.is_none()
                && let Some(local_cache) = &cache
                && let Some(found) = local_cache.get_if_present(&resolved).await?
            {
                resolved = found;
            }
            if resolved.size_bytes.is_none()
                && let Some(manifest_path) = &manifest
            {
                let existing = PinManifest::load_or_default(manifest_path)?;
                if let Some(rec) = existing.entries.get(&PinManifest::entry_key(&resolved))
                    && let Some(sz) = rec.artifact.size_bytes
                {
                    resolved = resolved.with_size(sz);
                }
            }
            if resolved.size_bytes.is_none()
                && let Some(cas_client) = &cas
            {
                let asset = cas_client
                    .resolve_asset(&resolved, &[], &quals, true)
                    .await?;
                resolved = asset.artifact;
            }

            if resolved.size_bytes.is_none() && (remote || manifest.is_some()) {
                return Err(make_input_err!(
                    "Cannot pin checksum-only reference '{resolved}' without knowing size_bytes; pass a full digest (sha256:<hash>/<size>) or ensure the artifact exists in --cache-dir, --manifest, or remote CAS"
                ));
            }

            // Apply remote update first so an RPC error does not leave local
            // pin or manifest diverged from the server.
            if let Some(cas_client) = &cas {
                cas_client
                    .register_asset(&resolved, retention, &[], &quals, now)
                    .await?;
            }
            if let Some(local_cache) = &cache {
                local_cache
                    .pin(&resolved, retention, now, meta.clone())
                    .await?;
            }
            if let Some(manifest_path) = manifest {
                PinManifest::update_locked(&manifest_path, |m| {
                    m.record_pin(resolved.clone(), retention, now, meta.clone());
                    Ok((true, ()))
                })?;
            }
            if cli.json {
                write_json(&resolved)?;
            } else {
                write_stdout(&format!("pinned {resolved} ({retention})"))?;
            }
        }
        Command::Unpin {
            artifact,
            cache_dir,
            manifest,
            remote,
            alias_uris,
            qualifiers,
            conn,
        } => {
            let quals = parse_kv_list(&qualifiers, '=')?;
            // Expire remote first so a transient RPC or NotFound error does not
            // half-unpin local state or manifest.
            if remote {
                let cas = CasClient::connect(build_cas_config(&conn)?).await?;
                cas.expire_asset(&artifact, &alias_uris, &quals).await?;
            }
            if let Some(dir) = cache_dir {
                let cache = DiskCache::new(DiskCacheConfig::new(dir, 0))?;
                cache.unpin(&artifact).await?;
            }
            if let Some(manifest_path) = manifest {
                PinManifest::update_locked(&manifest_path, |m| {
                    let marked = m.mark_expired(&artifact).is_some();
                    Ok((marked, ()))
                })?;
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
            admin_endpoint,
            admin_api_key,
            admin_headers,
            store,
            instance_name,
            gc_dedup,
            dedup_min_age,
            sweep_expired_assets,
            no_remove_dangling_assets,
            max_deletions,
            apply,
        } => {
            let admin_cfg = build_admin_config(admin_endpoint, admin_api_key, &admin_headers)?;
            if (gc_dedup || sweep_expired_assets) && admin_cfg.is_none() {
                return Err(make_input_err!(
                    "--gc-dedup and --sweep-expired-assets require --admin-endpoint (or NATIVELINK_ARTIFACTS_ADMIN_ENDPOINT)"
                ));
            }
            let dedup_min_age_secs = if gc_dedup {
                parse_duration_spec(&dedup_min_age)?.as_secs()
            } else {
                0
            };
            let admin_client = admin_cfg.as_ref().map(AdminClient::new).transpose()?;
            let resolved_instance = instance_name
                .or_else(|| std::env::var("NATIVELINK_ARTIFACTS_INSTANCE").ok())
                .unwrap_or_else(|| DEFAULT_INSTANCE_NAME.to_owned());

            let now = SystemTime::now();
            let local_cache = if let Some(dir) = cache_dir {
                let cache = DiskCache::new(DiskCacheConfig::new(dir, max_cache_bytes))?;
                Some(cache.gc(now, keep_last).await?)
            } else {
                None
            };

            let manifest_plan = if let Some(manifest_path) = &manifest {
                let loaded = PinManifest::load_or_default(manifest_path)?;
                let plan = loaded.plan_eviction(now, keep_last);
                if admin_client.is_some()
                    && let Some(missing) = plan
                        .evictable
                        .iter()
                        .find(|rec| rec.artifact.size_bytes.is_none())
                {
                    return Err(make_input_err!(
                        "Manifest entry '{}' is missing size_bytes and cannot be removed via --admin-endpoint",
                        missing.artifact
                    ));
                }
                Some(plan)
            } else {
                None
            };

            let manifest_retained_count = manifest_plan.as_ref().map(|plan| plan.retained.len());
            let manifest_evictable_keys: Vec<String> = manifest_plan
                .as_ref()
                .map(|plan| {
                    plan.evictable
                        .iter()
                        .map(|rec| rec.object_store_key(&key_prefix))
                        .collect()
                })
                .unwrap_or_default();

            let mut server_remove = None;
            let mut server_dedup_gc = None;
            let mut server_asset_sweep = None;

            if let Some(admin) = &admin_client {
                let dry_run = !apply;
                if let Some(plan) = &manifest_plan
                    && !plan.evictable.is_empty()
                {
                    let artifacts: Vec<ArtifactRef> = plan
                        .evictable
                        .iter()
                        .map(|rec| rec.artifact.clone())
                        .collect();
                    server_remove = Some(
                        admin
                            .remove_store_digests(&store, &artifacts, dry_run)
                            .await?,
                    );
                }
                if gc_dedup {
                    server_dedup_gc = Some(
                        admin
                            .gc_dedup(
                                &store,
                                AdminDedupGcOptions {
                                    min_age_secs: dedup_min_age_secs,
                                    dry_run,
                                    max_deletions,
                                },
                            )
                            .await?,
                    );
                }
                if sweep_expired_assets {
                    server_asset_sweep = Some(
                        admin
                            .sweep_expired_assets(
                                &resolved_instance,
                                &AdminAssetSweepOptions {
                                    dry_run,
                                    remove_dangling_blobs: !no_remove_dangling_assets,
                                    cas_store: Some(store.clone()),
                                    max_deletions,
                                },
                            )
                            .await?,
                    );
                }
            }

            // Only prune the manifest AFTER any server-side deletions succeed,
            // matching exact planned timestamps so concurrent re-pins are kept.
            let manifest_applied = if apply
                && let Some(manifest_path) = &manifest
                && let Some(plan) = &manifest_plan
                && !plan.evictable.is_empty()
            {
                PinManifest::update_locked(manifest_path, |m| {
                    let removed = m.apply_eviction_plan_matching(plan);
                    Ok((removed > 0, removed > 0))
                })?
            } else {
                false
            };

            let out = GcOutput {
                local_cache,
                manifest_retained_count,
                manifest_evictable_keys,
                manifest_applied,
                server_remove,
                server_dedup_gc,
                server_asset_sweep,
            };
            if cli.json {
                write_json(&out)?;
            } else {
                for key in &out.manifest_evictable_keys {
                    write_stdout(key)?;
                }
                if let Some(local) = &out.local_cache {
                    write_stdout(&format!(
                        "local_gc evicted_blobs={} evicted_bytes={} protected_pins={} protected_leases={} orphaned_tmp_files={} orphaned_tmp_bytes={}",
                        local.evicted_blobs,
                        local.evicted_bytes,
                        local.protected_pins,
                        local.protected_leases,
                        local.orphaned_tmp_files,
                        local.orphaned_tmp_bytes
                    ))?;
                }
                if let Some(rem) = &out.server_remove {
                    write_stdout(&format!(
                        "server_remove store={} requested={} removed={} not_found={} dry_run={}",
                        rem.store, rem.requested, rem.removed, rem.not_found, rem.dry_run
                    ))?;
                }
                if let Some(dedup) = &out.server_dedup_gc {
                    write_stdout(&format!(
                        "server_dedup_gc scanned_indexes={} live_chunks={} candidate_chunks={} unreferenced_chunks={} deleted_chunks={} deleted_bytes={} skipped_in_flight={} skipped_min_age={} dry_run={}",
                        dedup.scanned_indexes,
                        dedup.live_chunks,
                        dedup.candidate_chunks,
                        dedup.unreferenced_chunks,
                        dedup.deleted_chunks,
                        dedup.deleted_bytes,
                        dedup.skipped_in_flight,
                        dedup.skipped_min_age,
                        dedup.dry_run
                    ))?;
                }
                if let Some(sweep) = &out.server_asset_sweep {
                    write_stdout(&format!(
                        "server_asset_sweep scanned_records={} expired_records={} dangling_records={} deleted_records={} decode_errors={} dry_run={}",
                        sweep.scanned_records,
                        sweep.expired_records,
                        sweep.dangling_records,
                        sweep.deleted_records,
                        sweep.decode_errors,
                        sweep.dry_run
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
            metadata,
            qualifiers,
            keep_local_cache,
            manifest,
        } => {
            let client =
                ArtifactClient::connect(build_cas_config(&conn)?, build_cache_config(&cache))
                    .await?;
            let http_headers = parse_kv_list(&http_headers, ':')?;
            let meta = parse_kv_list(&metadata, '=')?;
            let quals = parse_kv_list(&qualifiers, '=')?;
            let result = client
                .migrate_from_http(&MigrateOptions {
                    source_url: url,
                    expected_ref: checksum,
                    http_headers,
                    http_read_timeout: None,
                    retention,
                    register_asset: true,
                    alias_source_url,
                    qualifiers: quals,
                    keep_in_local_cache: keep_local_cache,
                })
                .await?;
            if let Some(manifest_path) = manifest {
                let effective = effective_manifest_policy(
                    retention,
                    result.asset_registered,
                    result.expires_at_unix_secs,
                );
                PinManifest::update_locked(&manifest_path, |m| {
                    m.record_pin_monotonic(
                        result.artifact.clone(),
                        effective,
                        SystemTime::now(),
                        meta,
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
