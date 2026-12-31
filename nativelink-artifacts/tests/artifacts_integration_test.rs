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

//! End-to-end integration tests for `nativelink-artifacts` running against a
//! real in-process mixed-mode `NativeLink` server (`CAS`, `ByteStream`, `Fetch`,
//! `Push`) and a mock HTTP Artifactory origin.

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use bytes::Bytes;
use nativelink_artifacts::{
    AdminAssetSweepOptions, AdminClient, AdminClientConfig, AdminDedupGcOptions, ArtifactClient,
    ArtifactRef, CasClientConfig, DiskCacheConfig, FetchOptions, FetchSource, HashAlgorithm,
    MaterializeMode, MigrateOptions, PinManifest, PushOptions, RetentionPolicy, hash_file,
};
use nativelink_config::cas_server::{
    ByteStreamConfig, CasStoreConfig, FetchConfig, FetchDownloaderConfig, PushConfig,
    WithInstanceName,
};
use nativelink_config::stores::{
    CompressionAlgorithm, CompressionSpec, DedupSpec, EvictionPolicy, FastSlowSpec, Lz4Config,
    MemorySpec, NoopSpec, RefSpec, StoreDirection, StoreSpec, VerifySpec,
};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_service::bytestream_server::ByteStreamServer;
use nativelink_service::cas_server::CasServer;
use nativelink_service::fetch_server::FetchServer;
use nativelink_service::push_server::PushServer;
use nativelink_service::wire_compression::RemoteCacheCompressionInstances;
use nativelink_store::compression_store::CompressionStore;
use nativelink_store::dedup_store::DedupStore;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::noop_store::NoopStore;
use nativelink_store::ref_store::RefStore;
use nativelink_store::store_manager::StoreManager;
use nativelink_store::verify_store::VerifyStore;
use nativelink_util::store_trait::Store;
use pretty_assertions::assert_eq;
use tokio::net::TcpListener;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;

struct TestServer {
    endpoint: String,
    _handle: nativelink_util::task::JoinHandleDropGuard<()>,
}

struct DualListenerTestServer {
    public_endpoint: String,
    ci_admin_endpoint: String,
    _public_handle: nativelink_util::task::JoinHandleDropGuard<()>,
    _admin_handle: nativelink_util::task::JoinHandleDropGuard<()>,
}

/// Starts a real mixed-mode `NativeLink` gRPC server with:
/// - `"main"`: tiny 1 KiB LRU ephemeral CAS (models aggressive build cache churn)
/// - `"artifacts"`: un-evicted CAS + Remote Asset `Fetch`/`Push` + zstd wire compression
async fn start_mixed_mode_nativelink_server() -> Result<TestServer, Error> {
    start_mixed_mode_server_with_downloader(None).await
}

async fn start_mixed_mode_server_with_downloader(
    downloader: Option<FetchDownloaderConfig>,
) -> Result<TestServer, Error> {
    let store_manager = StoreManager::new();

    // Ephemeral build cache: 1 KiB LRU cap.
    let ephemeral_cas = Store::new(MemoryStore::new(&MemorySpec {
        eviction_policy: Some(EvictionPolicy {
            max_bytes: 1024,
            evict_bytes: 0,
            max_seconds: 0,
            max_count: 0,
        }),
    }));
    // Retained artifacts CAS: no LRU eviction.
    let artifacts_cas = Store::new(MemoryStore::new(&MemorySpec::default()));
    // Remote Asset metadata store for `"artifacts"`.
    let artifacts_assets = Store::new(MemoryStore::new(&MemorySpec::default()));

    store_manager.add_store("CAS_MAIN", ephemeral_cas)?;
    store_manager.add_store("CAS_ARTIFACTS", artifacts_cas)?;
    store_manager.add_store("ASSET_ARTIFACTS", artifacts_assets)?;

    let compression =
        RemoteCacheCompressionInstances::from_enabled_instance_names(["artifacts".to_owned()]);

    let cas_server = CasServer::new(
        &[
            WithInstanceName::new(
                "main".to_owned(),
                CasStoreConfig {
                    cas_store: "CAS_MAIN".to_owned(),
                    experimental_chunking: None,
                },
            ),
            WithInstanceName::new(
                "artifacts".to_owned(),
                CasStoreConfig {
                    cas_store: "CAS_ARTIFACTS".to_owned(),
                    experimental_chunking: None,
                },
            ),
        ],
        &store_manager,
        &compression,
    )?;

    let bytestream_server = ByteStreamServer::new(
        &[
            WithInstanceName::new(
                "main".to_owned(),
                ByteStreamConfig {
                    cas_store: "CAS_MAIN".to_owned(),
                    max_bytes_per_stream: 64 * 1024,
                    persist_stream_on_disconnect_timeout_s: 0,
                    recover_unknown_uuid_resumes: false,
                },
            ),
            WithInstanceName::new(
                "artifacts".to_owned(),
                ByteStreamConfig {
                    cas_store: "CAS_ARTIFACTS".to_owned(),
                    max_bytes_per_stream: 64 * 1024,
                    persist_stream_on_disconnect_timeout_s: 0,
                    recover_unknown_uuid_resumes: false,
                },
            ),
        ],
        &store_manager,
        &compression,
    )?;

    let fetch_server = FetchServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            FetchConfig {
                fetch_store: "ASSET_ARTIFACTS".to_owned(),
                downloader,
            },
        )],
        &store_manager,
    )?;

    let push_server = PushServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            PushConfig {
                push_store: "ASSET_ARTIFACTS".to_owned(),
                read_only: false,
            },
        )],
        &store_manager,
    )?;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let incoming = TcpListenerStream::new(listener);

    let handle = nativelink_util::spawn!("test_nativelink_server", async move {
        drop(
            Server::builder()
                .add_service(cas_server.into_service())
                .add_service(bytestream_server.into_service())
                .add_service(fetch_server.into_service())
                .add_service(push_server.into_service())
                .serve_with_incoming(incoming)
                .await,
        );
    });

    Ok(TestServer {
        endpoint: format!("http://{addr}"),
        _handle: handle,
    })
}

/// Starts a two-listener mixed-mode server mirroring
/// `nativelink-config/examples/mixed_mode_artifacts_cas.json5`:
/// - `public_endpoint`: read-only `CAS_ARTIFACTS_READ_ONLY` + `push.read_only: true`
/// - `ci_admin_endpoint`: writable `CAS_ARTIFACTS` + `push.read_only: false`
async fn start_dual_listener_server() -> Result<DualListenerTestServer, Error> {
    let store_manager = Arc::new(StoreManager::new());

    let artifacts_cas = Store::new(MemoryStore::new(&MemorySpec::default()));
    let artifacts_assets = Store::new(MemoryStore::new(&MemorySpec::default()));
    store_manager.add_store("CAS_ARTIFACTS", artifacts_cas)?;
    store_manager.add_store("ASSET_ARTIFACTS", artifacts_assets)?;

    let ref_store = RefStore::new(
        &RefSpec {
            name: "CAS_ARTIFACTS".to_owned(),
        },
        Arc::downgrade(&store_manager),
    );
    let ro_spec = FastSlowSpec {
        fast: StoreSpec::Noop(NoopSpec {}),
        fast_direction: StoreDirection::Both,
        slow: StoreSpec::RefStore(RefSpec {
            name: "CAS_ARTIFACTS".to_owned(),
        }),
        slow_direction: StoreDirection::ReadOnly,
        bypass_dedup_threshold_bytes: 0,
        has_slow_write_wait_timeout_s: 30,
        leader_inactivity_timeout_s: 0,
    };
    let artifacts_ro = Store::new(FastSlowStore::new(
        &ro_spec,
        Store::new(NoopStore::new()),
        Store::new(ref_store),
    ));
    store_manager.add_store("CAS_ARTIFACTS_READ_ONLY", artifacts_ro)?;
    store_manager.run_post_init().await?;

    let compression =
        RemoteCacheCompressionInstances::from_enabled_instance_names(["artifacts".to_owned()]);

    // Public (read-only) listener.
    let public_cas = CasServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            CasStoreConfig {
                cas_store: "CAS_ARTIFACTS_READ_ONLY".to_owned(),
                experimental_chunking: None,
            },
        )],
        &store_manager,
        &compression,
    )?;
    let public_bs = ByteStreamServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            ByteStreamConfig {
                cas_store: "CAS_ARTIFACTS_READ_ONLY".to_owned(),
                max_bytes_per_stream: 64 * 1024,
                persist_stream_on_disconnect_timeout_s: 0,
                recover_unknown_uuid_resumes: false,
            },
        )],
        &store_manager,
        &compression,
    )?;
    let public_fetch = FetchServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            FetchConfig {
                fetch_store: "ASSET_ARTIFACTS".to_owned(),
                downloader: None,
            },
        )],
        &store_manager,
    )?;
    let public_push = PushServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            PushConfig {
                push_store: "ASSET_ARTIFACTS".to_owned(),
                read_only: true,
            },
        )],
        &store_manager,
    )?;

    // Admin (writable) listener.
    let admin_cas = CasServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            CasStoreConfig {
                cas_store: "CAS_ARTIFACTS".to_owned(),
                experimental_chunking: None,
            },
        )],
        &store_manager,
        &compression,
    )?;
    let admin_bs = ByteStreamServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            ByteStreamConfig {
                cas_store: "CAS_ARTIFACTS".to_owned(),
                max_bytes_per_stream: 64 * 1024,
                persist_stream_on_disconnect_timeout_s: 0,
                recover_unknown_uuid_resumes: false,
            },
        )],
        &store_manager,
        &compression,
    )?;
    let admin_fetch = FetchServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            FetchConfig {
                fetch_store: "ASSET_ARTIFACTS".to_owned(),
                downloader: None,
            },
        )],
        &store_manager,
    )?;
    let admin_push = PushServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            PushConfig {
                push_store: "ASSET_ARTIFACTS".to_owned(),
                read_only: false,
            },
        )],
        &store_manager,
    )?;

    let pub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pub_addr = pub_listener.local_addr().unwrap();
    let pub_handle = nativelink_util::spawn!("public_nativelink_server", async move {
        drop(
            Server::builder()
                .add_service(public_cas.into_service())
                .add_service(public_bs.into_service())
                .add_service(public_fetch.into_service())
                .add_service(public_push.into_service())
                .serve_with_incoming(TcpListenerStream::new(pub_listener))
                .await,
        );
    });

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let admin_handle = nativelink_util::spawn!("admin_nativelink_server", async move {
        drop(
            Server::builder()
                .add_service(admin_cas.into_service())
                .add_service(admin_bs.into_service())
                .add_service(admin_fetch.into_service())
                .add_service(admin_push.into_service())
                .serve_with_incoming(TcpListenerStream::new(admin_listener))
                .await,
        );
    });

    Ok(DualListenerTestServer {
        public_endpoint: format!("http://{pub_addr}"),
        ci_admin_endpoint: format!("http://{admin_addr}"),
        _public_handle: pub_handle,
        _admin_handle: admin_handle,
    })
}

fn cli_binary_path() -> PathBuf {
    if let Ok(path) = std::env::var("NATIVELINK_ARTIFACTS_CLI") {
        return PathBuf::from(path);
    }
    if let Some(path) = option_env!("CARGO_BIN_EXE_nativelink-artifacts") {
        return PathBuf::from(path);
    }
    panic!("Neither NATIVELINK_ARTIFACTS_CLI nor CARGO_BIN_EXE_nativelink-artifacts is set");
}

async fn run_cli(cli: &Path, args: &[&str]) -> std::process::Output {
    let bin = cli.to_path_buf();
    let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    nativelink_util::spawn_blocking!("run_artifacts_cli", move || {
        std::process::Command::new(&bin)
            .args(&owned_args)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

#[nativelink_test]
async fn mixed_mode_isolation_protects_artifacts_from_ephemeral_lru_churn() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    // 1. Push a retained regression baseline to instance `"artifacts"`.
    let baseline_file = tmp.path().join("baseline_512k.bin");
    let baseline_bytes: Vec<u8> = (0..200_000_u32).map(|i| (i % 251) as u8).collect();
    tokio::fs::write(&baseline_file, &baseline_bytes)
        .await
        .unwrap();

    let artifacts_client = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("worker-cache"), 0),
    )
    .await?;

    let push_res = artifacts_client
        .push_file(
            &baseline_file,
            &PushOptions {
                algorithm: HashAlgorithm::Sha256,
                retention: RetentionPolicy::Permanent,
                register_asset: true,
                alias_uris: Vec::new(),
                qualifiers: BTreeMap::new(),
                allow_shorten_retention: false,
            },
        )
        .await?;
    assert!(!push_res.already_existed);
    assert!(push_res.asset_registered);

    // 2. Flood the ephemeral `"main"` instance so its 1 KiB LRU evicts early blobs.
    let main_client = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "main"),
        DiskCacheConfig::new(tmp.path().join("main-cache"), 0),
    )
    .await?;

    let first_ephemeral = tmp.path().join("eph1.bin");
    tokio::fs::write(&first_ephemeral, vec![1_u8; 600])
        .await
        .unwrap();
    let eph1_push = main_client
        .push_file(
            &first_ephemeral,
            &PushOptions {
                register_asset: false,
                ..PushOptions::default()
            },
        )
        .await?;

    let second_ephemeral = tmp.path().join("eph2.bin");
    tokio::fs::write(&second_ephemeral, vec![2_u8; 800])
        .await
        .unwrap();
    main_client
        .push_file(
            &second_ephemeral,
            &PushOptions {
                register_asset: false,
                ..PushOptions::default()
            },
        )
        .await?;

    // Confirm `"main"` evicted the first ephemeral blob.
    assert!(!main_client.cas().blob_exists(&eph1_push.artifact).await?);

    // 3. Confirm `"artifacts"` baseline is untouched and fetchable by pure
    //    checksum (without `size_bytes`!).
    let pure_checksum: ArtifactRef = format!("sha256:{}", push_res.artifact.hash).parse()?;
    assert_eq!(pure_checksum.size_bytes, None);

    let fetched = artifacts_client
        .fetch(&pure_checksum, &FetchOptions::default())
        .await?;
    assert_eq!(fetched.source, FetchSource::NativelinkCas);
    assert_eq!(fetched.artifact, push_res.artifact);
    assert_eq!(
        tokio::fs::read(&fetched.materialized_path).await.unwrap(),
        baseline_bytes
    );

    Ok(())
}

#[nativelink_test]
async fn push_zstd_dedup_fetch_and_warm_worker_disk_cache() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    // Compressible multi-chunk payload (~300 KiB).
    let payload: Vec<u8> = b"proximity-regression-baseline-block-"
        .iter()
        .copied()
        .cycle()
        .take(300 * 1024)
        .collect();
    let src_file = tmp.path().join("model_baseline.bin");
    tokio::fs::write(&src_file, &payload).await.unwrap();

    let mut cas_cfg = CasClientConfig::new(&server.endpoint, "artifacts");
    cas_cfg.wire_compression_zstd = true;
    cas_cfg.chunk_size_bytes = 32 * 1024;

    let worker_client = ArtifactClient::connect(
        cas_cfg,
        DiskCacheConfig::new(tmp.path().join("worker-disk-cache"), 0),
    )
    .await?;

    // First push uploads over zstd ByteStream.
    let first_push = worker_client
        .push_file(
            &src_file,
            &PushOptions {
                algorithm: HashAlgorithm::Sha256,
                retention: RetentionPolicy::from_ttl(Duration::from_hours(1)),
                register_asset: true,
                alias_uris: Vec::new(),
                qualifiers: BTreeMap::new(),
                allow_shorten_retention: false,
            },
        )
        .await?;
    assert!(!first_push.already_existed);

    // Second push hits FindMissingBlobs and skips ByteStream transfer.
    let second_push = worker_client
        .push_file(
            &src_file,
            &PushOptions {
                algorithm: HashAlgorithm::Sha256,
                retention: RetentionPolicy::from_ttl(Duration::from_hours(1)),
                register_asset: true,
                alias_uris: Vec::new(),
                qualifiers: BTreeMap::new(),
                allow_shorten_retention: false,
            },
        )
        .await?;
    assert!(second_push.already_existed);

    // Cold worker fetch over zstd ByteStream using pure checksum.
    let checksum_only: ArtifactRef = first_push.artifact.hash.parse()?;
    let cold = worker_client
        .fetch(&checksum_only, &FetchOptions::default())
        .await?;
    assert_eq!(cold.source, FetchSource::NativelinkCas);
    assert_eq!(
        tokio::fs::read(&cold.materialized_path).await.unwrap(),
        payload
    );
    assert!(
        tokio::fs::metadata(&cold.cache_path)
            .await
            .unwrap()
            .permissions()
            .readonly()
    );

    // Warm worker fetch with hardlink materialization hits local disk cache.
    let linked_dst = tmp.path().join("sandbox/baseline.bin");
    let warm = worker_client
        .fetch(
            &checksum_only,
            &FetchOptions {
                destination: Some(linked_dst.clone()),
                materialize: MaterializeMode::Hardlink,
                ..FetchOptions::default()
            },
        )
        .await?;
    assert_eq!(warm.source, FetchSource::LocalDiskCache);
    assert_eq!(warm.materialized_path, linked_dst);
    assert_eq!(tokio::fs::read(&linked_dst).await.unwrap(), payload);

    Ok(())
}

#[nativelink_test]
async fn zstd_streams_highly_compressible_payload_in_bounded_chunks() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    // 4 MiB of zeros compresses into a few hundred bytes (one gRPC frame) and
    // exercises bounded-buffer raw zstd streaming decompression.
    let payload = vec![0_u8; 4 * 1024 * 1024];
    let src_file = tmp.path().join("zeros_4m.bin");
    tokio::fs::write(&src_file, &payload).await.unwrap();

    let mut cas_cfg = CasClientConfig::new(&server.endpoint, "artifacts");
    cas_cfg.wire_compression_zstd = true;
    cas_cfg.chunk_size_bytes = 32 * 1024;

    let pusher = ArtifactClient::connect(
        cas_cfg.clone(),
        DiskCacheConfig::new(tmp.path().join("push-cache"), 0),
    )
    .await?;
    let pushed = pusher
        .push_file(
            &src_file,
            &PushOptions {
                register_asset: true,
                ..PushOptions::default()
            },
        )
        .await?;

    let fetcher = ArtifactClient::connect(
        cas_cfg,
        DiskCacheConfig::new(tmp.path().join("fetch-cache"), 0),
    )
    .await?;
    let fetched = fetcher
        .fetch(&pushed.artifact, &FetchOptions::default())
        .await?;
    assert_eq!(fetched.source, FetchSource::NativelinkCas);
    assert_eq!(fetched.artifact.size_bytes, Some(4 * 1024 * 1024));
    assert_eq!(
        tokio::fs::read(&fetched.materialized_path).await.unwrap(),
        payload
    );
    Ok(())
}

#[nativelink_test]
async fn explicit_retention_expiry_blocks_unpinned_resolution_and_errors_on_missing()
-> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    let file = tmp.path().join("retire_me.bin");
    tokio::fs::write(&file, b"baseline-v1-data").await.unwrap();

    let client = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("cache-1"), 0),
    )
    .await?;

    let pushed = client
        .push_file(
            &file,
            &PushOptions {
                retention: RetentionPolicy::from_ttl(Duration::from_hours(24)),
                register_asset: true,
                ..PushOptions::default()
            },
        )
        .await?;

    let checksum_only: ArtifactRef = format!("sha256:{}", pushed.artifact.hash).parse()?;

    // Expiring a non-existent checksum-only asset must fail with NotFound
    // instead of writing a synthetic 0-byte tombstone.
    let missing_ref: ArtifactRef =
        "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".parse()?;
    let missing_err = client
        .cas()
        .expire_asset(&missing_ref, &[], &BTreeMap::new())
        .await
        .expect_err("expiring missing checksum-only asset must fail");
    assert_eq!(missing_err.code, Code::NotFound);
    assert!(
        client
            .cas()
            .resolve_asset(&missing_ref, &[], &BTreeMap::new(), true)
            .await
            .is_err()
    );

    // Explicitly expire/unpin the real Remote Asset entry.
    client
        .cas()
        .expire_asset(&pushed.artifact, &[], &BTreeMap::new())
        .await?;

    // Fresh worker (empty disk cache) must treat the expired baseline as NotFound.
    let fresh_worker = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("cache-2"), 0),
    )
    .await?;

    let err = fresh_worker
        .fetch(&checksum_only, &FetchOptions::default())
        .await
        .expect_err("expired asset should be rejected by default");
    assert_eq!(err.code, Code::NotFound);

    // Confirm PinManifest mark_expired + GC emits exact object-store key.
    let mut manifest = PinManifest::new();
    manifest.record_pin(
        pushed.artifact.clone(),
        RetentionPolicy::Permanent,
        std::time::SystemTime::now(),
        BTreeMap::new(),
    );
    manifest.mark_expired(&checksum_only).unwrap();
    let plan = manifest.plan_eviction(std::time::SystemTime::now(), None);
    assert_eq!(plan.evictable.len(), 1);
    assert_eq!(
        plan.evictable[0].object_store_key("artifacts/"),
        format!(
            "artifacts/{}-{}",
            pushed.artifact.hash,
            pushed.artifact.size_bytes.unwrap()
        )
    );

    Ok(())
}

#[nativelink_test]
async fn repushing_unchanged_baseline_never_shortens_existing_retention() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    let file = tmp.path().join("permanent_baseline.bin");
    tokio::fs::write(&file, b"release-v1-permanent-baseline")
        .await
        .unwrap();

    let client = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("cache"), 0),
    )
    .await?;

    // Initial permanent push.
    let first = client
        .push_file(
            &file,
            &PushOptions {
                retention: RetentionPolicy::Permanent,
                register_asset: true,
                ..PushOptions::default()
            },
        )
        .await?;
    assert_eq!(first.expires_at_unix_secs, None);

    // Re-pushing the unchanged artifact with a 90d default policy must preserve
    // the permanent pin on the server.
    let second = client
        .push_file(
            &file,
            &PushOptions {
                retention: RetentionPolicy::from_ttl(Duration::from_hours(90 * 24)),
                register_asset: true,
                ..PushOptions::default()
            },
        )
        .await?;
    assert!(second.already_existed);
    assert_eq!(second.expires_at_unix_secs, None);

    let checksum_only: ArtifactRef = format!("sha256:{}", first.artifact.hash).parse()?;
    let resolved = client
        .cas()
        .resolve_asset(&checksum_only, &[], &BTreeMap::new(), false)
        .await?;
    assert_eq!(resolved.expires_at_unix_secs, None);

    // Finite retention: 365d must not be shortened to 90d.
    let file2 = tmp.path().join("finite_baseline.bin");
    tokio::fs::write(&file2, b"finite-long-retention-baseline")
        .await
        .unwrap();
    let long_push = client
        .push_file(
            &file2,
            &PushOptions {
                retention: RetentionPolicy::from_ttl(Duration::from_hours(365 * 24)),
                register_asset: true,
                ..PushOptions::default()
            },
        )
        .await?;
    let short_repush = client
        .push_file(
            &file2,
            &PushOptions {
                retention: RetentionPolicy::from_ttl(Duration::from_hours(90 * 24)),
                register_asset: true,
                ..PushOptions::default()
            },
        )
        .await?;
    assert_eq!(
        short_repush.expires_at_unix_secs,
        long_push.expires_at_unix_secs
    );

    Ok(())
}

#[derive(Clone)]
struct MockArtifactoryState {
    expected_token: String,
    blobs: Arc<BTreeMap<String, Vec<u8>>>,
    hits: Arc<AtomicUsize>,
}

async fn start_mock_artifactory(
    expected_token: &str,
    blobs: BTreeMap<String, Vec<u8>>,
) -> (
    String,
    Arc<AtomicUsize>,
    nativelink_util::task::JoinHandleDropGuard<()>,
) {
    let hits = Arc::new(AtomicUsize::new(0));
    let state = MockArtifactoryState {
        expected_token: expected_token.to_owned(),
        blobs: Arc::new(blobs),
        hits: hits.clone(),
    };

    let app = Router::new()
        .route(
            "/artifactory/baselines/{name}",
            get(
                |State(st): State<MockArtifactoryState>,
                 headers: HeaderMap,
                 axum::extract::Path(name): axum::extract::Path<String>| async move {
                    if !st.expected_token.is_empty() {
                        let token = headers.get("x-jfrog-art-api").and_then(|v| v.to_str().ok());
                        if token != Some(st.expected_token.as_str()) {
                            return (StatusCode::UNAUTHORIZED, Vec::new());
                        }
                    }
                    st.hits.fetch_add(1, Ordering::SeqCst);
                    match st.blobs.get(&name) {
                        Some(data) => (StatusCode::OK, data.clone()),
                        None => (StatusCode::NOT_FOUND, Vec::new()),
                    }
                },
            ),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = nativelink_util::spawn!("mock_artifactory", async move {
        drop(axum::serve(listener, app).await);
    });
    (format!("http://{addr}"), hits, handle)
}

#[nativelink_test]
async fn artifactory_fallback_backfill_and_bulk_migration() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    let payload_a = vec![0xAB_u8; 128 * 1024];
    let payload_b = vec![0xCD_u8; 96 * 1024];
    let tmp_a = tmp.path().join("a.bin");
    let tmp_b = tmp.path().join("b.bin");
    tokio::fs::write(&tmp_a, &payload_a).await.unwrap();
    tokio::fs::write(&tmp_b, &payload_b).await.unwrap();
    let ref_a = hash_file(&tmp_a, HashAlgorithm::Sha256).await?;
    let ref_b = hash_file(&tmp_b, HashAlgorithm::Sha256).await?;

    let mut mock_blobs = BTreeMap::new();
    mock_blobs.insert("a.bin".to_owned(), payload_a.clone());
    mock_blobs.insert("b.bin".to_owned(), payload_b.clone());
    let (artifactory_base, hits, _mock_handle) =
        start_mock_artifactory("secret-token", mock_blobs).await;

    let mut headers = BTreeMap::new();
    headers.insert("X-JFrog-Art-Api".to_owned(), "secret-token".to_owned());

    // Phase 2 test: Worker 1 misses NativeLink CAS, falls back to Artifactory,
    // verifies checksum, and backfills NativeLink CAS.
    let worker1 = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("worker1-cache"), 0),
    )
    .await?;

    let checksum_a_only: ArtifactRef = format!("sha256:{}", ref_a.hash).parse()?;
    let w1_res = worker1
        .fetch(
            &checksum_a_only,
            &FetchOptions {
                fallback_url: Some(format!("{artifactory_base}/artifactory/baselines/a.bin")),
                fallback_headers: headers.clone(),
                backfill_cas: true,
                backfill_retention: RetentionPolicy::Permanent,
                ..FetchOptions::default()
            },
        )
        .await?;
    assert_eq!(w1_res.source, FetchSource::HttpFallback);
    assert!(w1_res.backfilled_to_cas);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        tokio::fs::read(&w1_res.materialized_path).await.unwrap(),
        payload_a
    );

    // Worker 2 (brand new empty disk cache, NO fallback URL) fetches the exact
    // same pure checksum directly from NativeLink CAS — 0 Artifactory hits!
    let worker2 = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("worker2-cache"), 0),
    )
    .await?;
    let w2_res = worker2
        .fetch(&checksum_a_only, &FetchOptions::default())
        .await?;
    assert_eq!(w2_res.source, FetchSource::NativelinkCas);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        tokio::fs::read(&w2_res.materialized_path).await.unwrap(),
        payload_a
    );

    // Phase 3 test: Explicit bulk migration of `b.bin` from Artifactory -> CAS.
    // By default (`keep_in_local_cache: false`), `b.bin` must NOT remain in the
    // local disk cache or leave files in `tmp/`.
    let migrate_opts = MigrateOptions {
        source_url: format!("{artifactory_base}/artifactory/baselines/b.bin"),
        expected_ref: ref_b.clone(),
        http_headers: headers,
        http_read_timeout: None,
        retention: RetentionPolicy::from_ttl(Duration::from_hours(90 * 24)),
        register_asset: true,
        alias_source_url: true,
        qualifiers: BTreeMap::new(),
        keep_in_local_cache: false,
    };
    let migrated = worker1.migrate_from_http(&migrate_opts).await?;
    assert!(!migrated.already_in_cas);
    assert!(migrated.asset_registered);
    assert_eq!(migrated.artifact, ref_b);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(worker1.cache().get_if_present(&ref_b).await?.is_none());
    let tmp_entries: Vec<_> = std::fs::read_dir(worker1.cache().config().root_dir.join("tmp"))
        .unwrap()
        .collect();
    assert!(
        tmp_entries.is_empty(),
        "migrate must clean up temporary staging files"
    );

    // Re-running migration skips Artifactory download completely.
    let migrated_again = worker1.migrate_from_http(&migrate_opts).await?;
    assert!(migrated_again.already_in_cas);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    Ok(())
}

#[nativelink_test]
async fn dual_listener_enforces_read_only_public_and_backfills_via_admin_endpoint()
-> Result<(), Error> {
    let dual = start_dual_listener_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    // 1. Verify write separation on the public listener: uploading a blob to
    //    `public` must NOT persist it in `CAS_ARTIFACTS`, and PushBlob must
    //    fail with PermissionDenied.
    let rogue_file = tmp.path().join("rogue.bin");
    tokio::fs::write(&rogue_file, b"untrusted-worker-upload")
        .await
        .unwrap();
    let rogue_ref = hash_file(&rogue_file, HashAlgorithm::Sha256).await?;

    let public_client = ArtifactClient::connect(
        CasClientConfig::new(&dual.public_endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("public-cache"), 0),
    )
    .await?;
    let admin_client = ArtifactClient::connect(
        CasClientConfig::new(&dual.ci_admin_endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("admin-cache"), 0),
    )
    .await?;

    public_client
        .cas()
        .upload_file_stream(&rogue_file, &rogue_ref)
        .await?;
    assert!(
        !admin_client.cas().blob_exists(&rogue_ref).await?,
        "CAS_ARTIFACTS_READ_ONLY must discard writes sent to the public listener"
    );
    let push_err = public_client
        .cas()
        .register_asset(
            &rogue_ref,
            RetentionPolicy::Permanent,
            &[],
            &BTreeMap::new(),
            std::time::SystemTime::now(),
        )
        .await
        .expect_err("PushBlob on read-only public listener must be rejected");
    assert_eq!(push_err.code, Code::PermissionDenied);

    // 2. Verify Option A backfill from a worker reading on `public` while
    //    backfilling to `ci_admin`.
    let payload = b"option-a-dual-listener-backfill-payload".to_vec();
    let src_file = tmp.path().join("opt_a.bin");
    tokio::fs::write(&src_file, &payload).await.unwrap();
    let expected_ref = hash_file(&src_file, HashAlgorithm::Sha256).await?;

    let mut mock_blobs = BTreeMap::new();
    mock_blobs.insert("opt_a.bin".to_owned(), payload.clone());
    let (artifactory_base, hits, _mock_handle) = start_mock_artifactory("tok", mock_blobs).await;
    let mut headers = BTreeMap::new();
    headers.insert("X-JFrog-Art-Api".to_owned(), "tok".to_owned());

    let checksum_only: ArtifactRef = format!("sha256:{}", expected_ref.hash).parse()?;
    let w1 = public_client
        .fetch(
            &checksum_only,
            &FetchOptions {
                fallback_url: Some(format!(
                    "{artifactory_base}/artifactory/baselines/opt_a.bin"
                )),
                fallback_headers: headers,
                backfill_cas: true,
                backfill_cas_config: Some(CasClientConfig::new(
                    &dual.ci_admin_endpoint,
                    "artifacts",
                )),
                backfill_retention: RetentionPolicy::Permanent,
                ..FetchOptions::default()
            },
        )
        .await?;
    assert_eq!(w1.source, FetchSource::HttpFallback);
    assert!(w1.backfilled_to_cas);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Cold Worker 2 reads purely from the read-only public listener with zero
    // fallback URL and hits CAS directly.
    let worker2 = ArtifactClient::connect(
        CasClientConfig::new(&dual.public_endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("worker2-cache"), 0),
    )
    .await?;
    let w2 = worker2
        .fetch(&checksum_only, &FetchOptions::default())
        .await?;
    assert_eq!(w2.source, FetchSource::NativelinkCas);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        tokio::fs::read(&w2.materialized_path).await.unwrap(),
        payload
    );

    Ok(())
}

#[nativelink_test]
async fn option_b_server_fetch_downloader_with_require_checksum_works_for_both_pushed_and_origin()
-> Result<(), Error> {
    let downloader = FetchDownloaderConfig {
        cas_store: "CAS_ARTIFACTS".to_owned(),
        http_proxy: None,
        http_proxy_secret_file: None,
        no_proxy: Vec::new(),
        require_checksum: true,
        allow_unknown_qualifiers: true,
        max_size_bytes: 0,
        max_concurrent_downloads: 4,
        timeout_s: 60,
    };
    let server = start_mixed_mode_server_with_downloader(Some(downloader)).await?;
    let tmp = tempfile::tempdir().unwrap();

    // 1. Pushed artifact: checksum-only fetch must succeed even with
    //    `require_checksum: true` because `checksum.sri` is sent automatically.
    let pushed_bytes = b"already-in-cas-under-require-checksum".to_vec();
    let pushed_file = tmp.path().join("pushed.bin");
    tokio::fs::write(&pushed_file, &pushed_bytes).await.unwrap();

    let client1 = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("cache-1"), 0),
    )
    .await?;
    let push_res = client1
        .push_file(
            &pushed_file,
            &PushOptions {
                register_asset: true,
                ..PushOptions::default()
            },
        )
        .await?;
    let pushed_checksum: ArtifactRef = format!("sha256:{}", push_res.artifact.hash).parse()?;
    let fetched_pushed = client1
        .fetch(&pushed_checksum, &FetchOptions::default())
        .await?;
    assert_eq!(fetched_pushed.source, FetchSource::NativelinkCas);
    assert_eq!(
        tokio::fs::read(&fetched_pushed.materialized_path)
            .await
            .unwrap(),
        pushed_bytes
    );

    // 2. Unpushed artifact on HTTP origin: Option B server-side read-through
    //    downloads, verifies `checksum.sri`, populates CAS, and caches the
    //    asset for subsequent workers.
    let origin_bytes = b"server-side-read-through-origin-artifact".to_vec();
    let origin_file = tmp.path().join("origin.bin");
    tokio::fs::write(&origin_file, &origin_bytes).await.unwrap();
    let origin_ref = hash_file(&origin_file, HashAlgorithm::Sha256).await?;

    let mut mock_blobs = BTreeMap::new();
    mock_blobs.insert("origin.bin".to_owned(), origin_bytes.clone());
    let (origin_base, hits, _mock_handle) = start_mock_artifactory("", mock_blobs).await;
    let origin_url = format!("{origin_base}/artifactory/baselines/origin.bin");

    let origin_checksum: ArtifactRef = format!("sha256:{}", origin_ref.hash).parse()?;
    let worker1 = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("worker1-optb"), 0),
    )
    .await?;
    let r1 = worker1
        .fetch(
            &origin_checksum,
            &FetchOptions {
                server_fetch_uris: vec![origin_url.clone()],
                ..FetchOptions::default()
            },
        )
        .await?;
    assert_eq!(r1.source, FetchSource::NativelinkCas);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        tokio::fs::read(&r1.materialized_path).await.unwrap(),
        origin_bytes
    );

    // Second cold worker hits the server's cached Remote Asset record (0 extra origin hits).
    let worker2 = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("worker2-optb"), 0),
    )
    .await?;
    let r2 = worker2
        .fetch(
            &origin_checksum,
            &FetchOptions {
                server_fetch_uris: vec![origin_url],
                ..FetchOptions::default()
            },
        )
        .await?;
    assert_eq!(r2.source, FetchSource::NativelinkCas);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        tokio::fs::read(&r2.materialized_path).await.unwrap(),
        origin_bytes
    );

    Ok(())
}

#[nativelink_test]
async fn http_origin_strips_auth_headers_on_cross_origin_redirect_and_preserves_same_origin()
-> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    let payload = b"redirected-s3-presigned-payload".to_vec();
    let src = tmp.path().join("redir.bin");
    tokio::fs::write(&src, &payload).await.unwrap();
    let expected = hash_file(&src, HashAlgorithm::Sha256).await?;

    // Target storage server on a distinct origin (different port): MUST NOT
    // receive `X-JFrog-Art-Api`.
    let storage_payload = payload.clone();
    let storage_app = Router::new().route(
        "/s3/blob.bin",
        get(move |headers: HeaderMap| {
            let data = storage_payload.clone();
            async move {
                if headers.contains_key("x-jfrog-art-api") {
                    return (
                        StatusCode::BAD_REQUEST,
                        b"leaked X-JFrog-Art-Api header across origin".to_vec(),
                    );
                }
                (StatusCode::OK, data)
            }
        }),
    );
    let storage_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let storage_addr = storage_listener.local_addr().unwrap();
    let _storage_handle = nativelink_util::spawn!("mock_s3_storage", async move {
        drop(axum::serve(storage_listener, storage_app).await);
    });

    // Artifactory server on origin A:
    // - `/cross` requires `X-JFrog-Art-Api` and 302-redirects to storage server.
    // - `/same` requires `X-JFrog-Art-Api` and 302-redirects to `/same-final` (which also requires it).
    let cross_target = format!("http://{storage_addr}/s3/blob.bin");
    let same_payload = payload.clone();
    let artifactory_app = Router::new()
        .route(
            "/cross",
            get(move |headers: HeaderMap| {
                let loc = cross_target.clone();
                async move {
                    if headers.get("x-jfrog-art-api").and_then(|v| v.to_str().ok())
                        != Some("super-secret")
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response()
                }
            }),
        )
        .route(
            "/same",
            get(|headers: HeaderMap| async move {
                if headers.get("x-jfrog-art-api").and_then(|v| v.to_str().ok())
                    != Some("super-secret")
                {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                (StatusCode::FOUND, [(header::LOCATION, "/same-final")]).into_response()
            }),
        )
        .route(
            "/same-final",
            get(move |headers: HeaderMap| {
                let data = same_payload.clone();
                async move {
                    if headers.get("x-jfrog-art-api").and_then(|v| v.to_str().ok())
                        != Some("super-secret")
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    (StatusCode::OK, data).into_response()
                }
            }),
        );
    let art_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let art_addr = art_listener.local_addr().unwrap();
    let _art_handle = nativelink_util::spawn!("mock_redirect_artifactory", async move {
        drop(axum::serve(art_listener, artifactory_app).await);
    });

    let mut headers = BTreeMap::new();
    headers.insert("X-JFrog-Art-Api".to_owned(), "super-secret".to_owned());

    // Cross-origin redirect: succeeds only because `X-JFrog-Art-Api` was stripped.
    let client_cross = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("cache-cross"), 0),
    )
    .await?;
    let res_cross = client_cross
        .fetch(
            &expected,
            &FetchOptions {
                fallback_url: Some(format!("http://{art_addr}/cross")),
                fallback_headers: headers.clone(),
                ..FetchOptions::default()
            },
        )
        .await?;
    assert_eq!(
        tokio::fs::read(&res_cross.materialized_path).await.unwrap(),
        payload
    );

    // Same-origin redirect: succeeds because `X-JFrog-Art-Api` was preserved.
    let client_same = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("cache-same"), 0),
    )
    .await?;
    let res_same = client_same
        .fetch(
            &expected,
            &FetchOptions {
                fallback_url: Some(format!("http://{art_addr}/same")),
                fallback_headers: headers,
                ..FetchOptions::default()
            },
        )
        .await?;
    assert_eq!(
        tokio::fs::read(&res_same.materialized_path).await.unwrap(),
        payload
    );

    Ok(())
}

#[nativelink_test]
async fn stalled_http_origin_times_out_and_releases_per_digest_lock() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    let payload = b"healthy-recovery-payload".to_vec();
    let src = tmp.path().join("ok.bin");
    tokio::fs::write(&src, &payload).await.unwrap();
    let expected = hash_file(&src, HashAlgorithm::Sha256).await?;

    let ok_payload = payload.clone();
    let app = Router::new()
        .route(
            "/stalled",
            get(|| async move {
                // Sends initial bytes then stalls indefinitely.
                let stream =
                    tokio_stream::once(Ok::<Bytes, std::io::Error>(Bytes::from_static(b"partial")))
                        .chain(tokio_stream::pending());
                (StatusCode::OK, Body::from_stream(stream))
            }),
        )
        .route(
            "/healthy",
            get(move || {
                let data = ok_payload.clone();
                async move { (StatusCode::OK, data) }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _handle = nativelink_util::spawn!("stalled_http_server", async move {
        drop(axum::serve(listener, app).await);
    });

    let client = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("stall-cache"), 0),
    )
    .await?;

    let err = client
        .fetch(
            &expected,
            &FetchOptions {
                fallback_url: Some(format!("http://{addr}/stalled")),
                fallback_read_timeout: Some(Duration::from_millis(200)),
                ..FetchOptions::default()
            },
        )
        .await
        .expect_err("stalled HTTP origin must time out");
    assert_eq!(err.code, Code::DeadlineExceeded);

    // Per-digest lock must be released so a subsequent fetch succeeds immediately.
    let recovered = client
        .fetch(
            &expected,
            &FetchOptions {
                fallback_url: Some(format!("http://{addr}/healthy")),
                fallback_read_timeout: Some(Duration::from_secs(5)),
                ..FetchOptions::default()
            },
        )
        .await?;
    assert_eq!(
        tokio::fs::read(&recovered.materialized_path).await.unwrap(),
        payload
    );

    Ok(())
}

#[nativelink_test]
async fn cli_quick_usage_meta_output_pin_unpin_gc_flow() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();
    let cli = cli_binary_path();

    let baseline = tmp.path().join("baseline.bin");
    let payload = b"readme-quick-usage-cli-baseline".to_vec();
    tokio::fs::write(&baseline, &payload).await.unwrap();
    let manifest = tmp.path().join("pins.json");
    let cache_dir = tmp.path().join("worker-cache");

    // 1. Push with `--meta git_commit=...` and `--manifest` (README quick usage).
    let push_out = run_cli(
        &cli,
        &[
            "push",
            baseline.to_str().unwrap(),
            "--endpoint",
            &server.endpoint,
            "--instance-name",
            "artifacts",
            "--retention",
            "180d",
            "--meta",
            "git_commit=deadbeef",
            "--manifest",
            manifest.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        push_out.status.success(),
        "push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );
    let full_ref: ArtifactRef = String::from_utf8(push_out.stdout).unwrap().trim().parse()?;
    let checksum_only = format!("sha256:{}", full_ref.hash);

    // 2. Fetch by pure checksum (NO `--meta` passed!) — must succeed.
    let fetch_out = run_cli(
        &cli,
        &[
            "fetch",
            &checksum_only,
            "--endpoint",
            &server.endpoint,
            "--instance-name",
            "artifacts",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        fetch_out.status.success(),
        "checksum-only fetch after push --meta failed: {}",
        String::from_utf8_lossy(&fetch_out.stderr)
    );
    let returned_path = PathBuf::from(String::from_utf8(fetch_out.stdout).unwrap().trim());
    assert_eq!(tokio::fs::read(&returned_path).await.unwrap(), payload);

    // 3. `fetch --output <dst>` without `--materialize` must write `<dst>`!
    let out_file = tmp.path().join("materialized/out.bin");
    let fetch_dst = run_cli(
        &cli,
        &[
            "fetch",
            &checksum_only,
            "--endpoint",
            &server.endpoint,
            "--instance-name",
            "artifacts",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--output",
            out_file.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        fetch_dst.status.success(),
        "fetch --output failed: {}",
        String::from_utf8_lossy(&fetch_dst.stderr)
    );
    assert_eq!(tokio::fs::read(&out_file).await.unwrap(), payload);

    // 4. `fetch --output <dst> --materialize path` must fail cleanly (not exit 0 silently).
    let bad_dst = tmp.path().join("materialized/should_not_exist.bin");
    let bad_fetch = run_cli(
        &cli,
        &[
            "fetch",
            &checksum_only,
            "--endpoint",
            &server.endpoint,
            "--instance-name",
            "artifacts",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--output",
            bad_dst.to_str().unwrap(),
            "--materialize",
            "path",
        ],
    )
    .await;
    assert!(!bad_fetch.status.success());
    assert!(!bad_dst.exists());

    // 5. `status` by pure checksum finds remote CAS and Remote Asset.
    let status_out = run_cli(
        &cli,
        &[
            "status",
            &checksum_only,
            "--endpoint",
            &server.endpoint,
            "--instance-name",
            "artifacts",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
        ],
    )
    .await;
    assert!(status_out.status.success());
    let status_str = String::from_utf8(status_out.stdout).unwrap();
    assert!(status_str.contains("local_cache=true"));
    assert!(status_str.contains("remote_cas=true"));

    // 6. `pin` with an unknown checksum-only ref and `--remote` must fail BEFORE
    //    mutating local cache or manifest (no half-applied size-less pins).
    let unknown_checksum = format!("sha256:{}", "ee".repeat(32));
    let bad_pin = run_cli(
        &cli,
        &[
            "pin",
            &unknown_checksum,
            "--retention",
            "permanent",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
            "--remote",
            "--endpoint",
            &server.endpoint,
            "--instance-name",
            "artifacts",
        ],
    )
    .await;
    assert!(!bad_pin.status.success());
    let loaded_after_bad_pin = PinManifest::load_or_default(&manifest)?;
    assert!(!loaded_after_bad_pin.entries.contains_key(&unknown_checksum));

    // 7. `pin` the real baseline permanently via checksum-only ref, then re-push
    //    with `--retention 90d` — permanent retention must NOT be shortened!
    let pin_out = run_cli(
        &cli,
        &[
            "pin",
            &checksum_only,
            "--retention",
            "permanent",
            "--manifest",
            manifest.to_str().unwrap(),
            "--remote",
            "--endpoint",
            &server.endpoint,
            "--instance-name",
            "artifacts",
        ],
    )
    .await;
    assert!(
        pin_out.status.success(),
        "pin failed: {}",
        String::from_utf8_lossy(&pin_out.stderr)
    );
    let repush_out = run_cli(
        &cli,
        &[
            "push",
            baseline.to_str().unwrap(),
            "--endpoint",
            &server.endpoint,
            "--instance-name",
            "artifacts",
            "--retention",
            "90d",
            "--manifest",
            manifest.to_str().unwrap(),
        ],
    )
    .await;
    assert!(repush_out.status.success());
    let loaded_after_repush = PinManifest::load_or_default(&manifest)?;
    assert_eq!(
        loaded_after_repush
            .entries
            .get(&checksum_only)
            .unwrap()
            .expires_at_unix_secs,
        None
    );

    // 8. `unpin --manifest --remote` marks the manifest entry expired (not
    //    deleted!), so `gc` emits `artifacts/<hash>-<size>` and `gc --apply`
    //    removes it from the manifest.
    let unpin_out = run_cli(
        &cli,
        &[
            "unpin",
            &checksum_only,
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
            "--remote",
            "--endpoint",
            &server.endpoint,
            "--instance-name",
            "artifacts",
        ],
    )
    .await;
    assert!(
        unpin_out.status.success(),
        "unpin failed: {}",
        String::from_utf8_lossy(&unpin_out.stderr)
    );

    let expected_key = format!("artifacts/{}-{}", full_ref.hash, payload.len());
    let gc_dry = run_cli(&cli, &["gc", "--manifest", manifest.to_str().unwrap()]).await;
    assert!(gc_dry.status.success());
    assert_eq!(
        String::from_utf8(gc_dry.stdout).unwrap().trim(),
        expected_key
    );
    // Dry run must keep the entry in the manifest.
    assert!(
        PinManifest::load_or_default(&manifest)?
            .entries
            .contains_key(&checksum_only)
    );

    // `gc --apply` emits the key and removes it from the manifest.
    let gc_apply = run_cli(
        &cli,
        &["gc", "--manifest", manifest.to_str().unwrap(), "--apply"],
    )
    .await;
    assert!(gc_apply.status.success());
    assert_eq!(
        String::from_utf8(gc_apply.stdout).unwrap().trim(),
        expected_key
    );
    assert!(
        !PinManifest::load_or_default(&manifest)?
            .entries
            .contains_key(&checksum_only)
    );

    Ok(())
}

#[nativelink_test]
async fn blake3_push_and_pure_checksum_fetch() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    let payload = b"blake3-fast-hashing-for-multi-gigabyte-baselines";
    let src = tmp.path().join("blake3.bin");
    tokio::fs::write(&src, payload).await.unwrap();

    let client = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("cache"), 0),
    )
    .await?;

    let pushed = client
        .push_file(
            &src,
            &PushOptions {
                algorithm: HashAlgorithm::Blake3,
                retention: RetentionPolicy::Permanent,
                register_asset: true,
                alias_uris: Vec::new(),
                qualifiers: BTreeMap::new(),
                allow_shorten_retention: false,
            },
        )
        .await?;
    assert_eq!(pushed.artifact.algorithm, HashAlgorithm::Blake3);

    let pure_ref: ArtifactRef = format!("blake3:{}", pushed.artifact.hash).parse()?;
    let fetched = client.fetch(&pure_ref, &FetchOptions::default()).await?;
    assert_eq!(fetched.source, FetchSource::NativelinkCas);
    assert_eq!(
        tokio::fs::read(&fetched.materialized_path).await.unwrap(),
        payload
    );

    Ok(())
}

#[nativelink_test]
async fn corrupted_artifactory_response_is_rejected_and_not_cached() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    let mut mock_blobs = BTreeMap::new();
    mock_blobs.insert("corrupt.bin".to_owned(), b"tampered-bytes".to_vec());
    let (artifactory_base, _hits, _mock_handle) = start_mock_artifactory("tok", mock_blobs).await;

    let mut headers = BTreeMap::new();
    headers.insert("X-JFrog-Art-Api".to_owned(), "tok".to_owned());

    let client = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("cache"), 0),
    )
    .await?;

    let expected: ArtifactRef =
        "sha256:0000000000000000000000000000000000000000000000000000000000000000".parse()?;
    let err = client
        .fetch(
            &expected,
            &FetchOptions {
                fallback_url: Some(format!(
                    "{artifactory_base}/artifactory/baselines/corrupt.bin"
                )),
                fallback_headers: headers,
                backfill_cas: true,
                ..FetchOptions::default()
            },
        )
        .await
        .expect_err("corrupted Artifactory payload must fail verification");
    assert_eq!(err.code, Code::DataLoss);
    assert!(client.cache().get_if_present(&expected).await?.is_none());

    Ok(())
}

#[nativelink_test]
async fn expire_asset_with_qualifiers_preserves_size_for_allow_expired() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    let payload = b"qualified-baseline-artifact-bytes";
    let src = tmp.path().join("qualified.bin");
    tokio::fs::write(&src, payload).await.unwrap();

    let client = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("cache-1"), 0),
    )
    .await?;

    let mut qualifiers = BTreeMap::new();
    qualifiers.insert("branch".to_owned(), "main".to_owned());
    let alias_uri = "https://artifactory.internal/baselines/qualified.bin".to_owned();

    let pushed = client
        .push_file(
            &src,
            &PushOptions {
                retention: RetentionPolicy::Permanent,
                register_asset: true,
                alias_uris: vec![alias_uri.clone()],
                qualifiers: qualifiers.clone(),
                ..PushOptions::default()
            },
        )
        .await?;

    // Unpin by checksum only (no size_bytes) while passing the matching
    // qualifiers and alias URI.
    let checksum_only: ArtifactRef = format!("sha256:{}", pushed.artifact.hash).parse()?;
    client
        .cas()
        .expire_asset(
            &checksum_only,
            core::slice::from_ref(&alias_uri),
            &qualifiers,
        )
        .await?;

    // Normal resolution (allow_expired = false) must reject the expired entry.
    let err = client
        .cas()
        .resolve_asset(
            &checksum_only,
            core::slice::from_ref(&alias_uri),
            &qualifiers,
            false,
        )
        .await
        .expect_err("qualified asset must be expired after expire_asset");
    assert_eq!(err.code, Code::NotFound);

    // Resolution with allow_expired = true must preserve the real byte length
    // rather than returning a synthetic 0-byte tombstone.
    let resolved = client
        .cas()
        .resolve_asset(
            &checksum_only,
            core::slice::from_ref(&alias_uri),
            &qualifiers,
            true,
        )
        .await?;
    assert_eq!(resolved.artifact, pushed.artifact);
    assert_eq!(resolved.artifact.size_bytes, Some(payload.len() as u64));

    Ok(())
}

#[nativelink_test]
async fn fetch_pin_local_and_backfill_survive_tight_auto_evict_budget() -> Result<(), Error> {
    let server = start_mixed_mode_nativelink_server().await?;
    let tmp = tempfile::tempdir().unwrap();

    let payload = vec![0x5A_u8; 16 * 1024];
    let src = tmp.path().join("src.bin");
    tokio::fs::write(&src, &payload).await.unwrap();
    let expected = hash_file(&src, HashAlgorithm::Sha256).await?;

    let mut mock_blobs = BTreeMap::new();
    mock_blobs.insert("tight.bin".to_owned(), payload.clone());
    let (artifactory_base, _hits, _mock_handle) = start_mock_artifactory("tok", mock_blobs).await;

    let mut headers = BTreeMap::new();
    headers.insert("X-JFrog-Art-Api".to_owned(), "tok".to_owned());

    // Configure auto_evict with a budget far smaller than the 16 KiB artifact.
    let worker1 = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("tight-cache"), 64),
    )
    .await?;

    let checksum_only: ArtifactRef = format!("sha256:{}", expected.hash).parse()?;
    let dst = tmp.path().join("sandbox/tight.bin");
    let fetched = worker1
        .fetch(
            &checksum_only,
            &FetchOptions {
                destination: Some(dst.clone()),
                materialize: MaterializeMode::Copy,
                fallback_url: Some(format!(
                    "{artifactory_base}/artifactory/baselines/tight.bin"
                )),
                fallback_headers: headers,
                backfill_cas: true,
                backfill_retention: RetentionPolicy::Permanent,
                pin_local: Some(RetentionPolicy::Permanent),
                ..FetchOptions::default()
            },
        )
        .await?;

    assert_eq!(fetched.source, FetchSource::HttpFallback);
    assert!(fetched.backfilled_to_cas);
    assert_eq!(tokio::fs::read(&dst).await.unwrap(), payload);
    assert!(worker1.cache().get_if_present(&expected).await?.is_some());

    // Confirm another worker can fetch the backfilled blob directly from CAS.
    let worker2 = ArtifactClient::connect(
        CasClientConfig::new(&server.endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("worker2-cache"), 0),
    )
    .await?;
    let from_cas = worker2
        .fetch(&checksum_only, &FetchOptions::default())
        .await?;
    assert_eq!(from_cas.source, FetchSource::NativelinkCas);
    assert_eq!(
        tokio::fs::read(&from_cas.materialized_path).await.unwrap(),
        payload
    );

    Ok(())
}

struct DedupAdminTestServer {
    grpc_endpoint: String,
    admin_endpoint: String,
    content_slow: Arc<MemoryStore>,
    asset_store: Arc<MemoryStore>,
    _grpc_handle: nativelink_util::task::JoinHandleDropGuard<()>,
    _admin_handle: nativelink_util::task::JoinHandleDropGuard<()>,
}

async fn start_dedup_with_admin_server() -> Result<DedupAdminTestServer, Error> {
    let store_manager = Arc::new(StoreManager::new());

    let index_mem = MemoryStore::new(&MemorySpec::default());
    let fast_mem = MemoryStore::new(&MemorySpec::default());
    let slow_mem = MemoryStore::new(&MemorySpec::default());
    let fast_slow = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::Both,
            slow_direction: StoreDirection::Both,
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(fast_mem),
        Store::new(slow_mem.clone()),
    ));
    let compressed = Store::new(CompressionStore::new(
        &CompressionSpec {
            compression_algorithm: CompressionAlgorithm::Lz4(Lz4Config::default()),
            backend: StoreSpec::Memory(MemorySpec::default()),
        },
        fast_slow,
    )?);
    let dedup = Store::new(DedupStore::new(
        &DedupSpec {
            index_store: StoreSpec::Memory(MemorySpec::default()),
            content_store: StoreSpec::Memory(MemorySpec::default()),
            min_size: 4 * 1024,
            normal_size: 8 * 1024,
            max_size: 16 * 1024,
            max_concurrent_fetch_per_get: 4,
        },
        Store::new(index_mem),
        compressed,
    )?);
    let cas_artifacts = Store::new(VerifyStore::new(
        &VerifySpec {
            verify_size: true,
            verify_hash: true,
            backend: StoreSpec::Memory(MemorySpec::default()),
        },
        dedup,
    ));
    let asset_mem = MemoryStore::new(&MemorySpec::default());
    let asset_artifacts = Store::new(asset_mem.clone());

    store_manager.add_store("CAS_ARTIFACTS_STORE", cas_artifacts.clone())?;
    store_manager.add_store("ASSET_ARTIFACTS_STORE", asset_artifacts.clone())?;

    let compression =
        RemoteCacheCompressionInstances::from_enabled_instance_names(["artifacts".to_owned()]);
    let cas_server = CasServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            CasStoreConfig {
                cas_store: "CAS_ARTIFACTS_STORE".to_owned(),
                experimental_chunking: None,
            },
        )],
        &store_manager,
        &compression,
    )?;
    let bytestream_server = ByteStreamServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            ByteStreamConfig {
                cas_store: "CAS_ARTIFACTS_STORE".to_owned(),
                max_bytes_per_stream: 64 * 1024,
                persist_stream_on_disconnect_timeout_s: 0,
                recover_unknown_uuid_resumes: false,
            },
        )],
        &store_manager,
        &compression,
    )?;
    let fetch_server = FetchServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            FetchConfig {
                fetch_store: "ASSET_ARTIFACTS_STORE".to_owned(),
                downloader: None,
            },
        )],
        &store_manager,
    )?;
    let push_server = PushServer::new(
        &[WithInstanceName::new(
            "artifacts".to_owned(),
            PushConfig {
                push_store: "ASSET_ARTIFACTS_STORE".to_owned(),
                read_only: false,
            },
        )],
        &store_manager,
    )?;

    let grpc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_addr: SocketAddr = grpc_listener.local_addr().unwrap();
    let grpc_handle = nativelink_util::spawn!("dedup_grpc_server", async move {
        drop(
            Server::builder()
                .add_service(cas_server.into_service())
                .add_service(bytestream_server.into_service())
                .add_service(fetch_server.into_service())
                .add_service(push_server.into_service())
                .serve_with_incoming(TcpListenerStream::new(grpc_listener))
                .await,
        );
    });

    let map_err = |err: Error| {
        let status = match err.code {
            Code::InvalidArgument => StatusCode::BAD_REQUEST,
            Code::NotFound => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, format!("Error: {err:?}"))
    };

    let sm_remove = store_manager.clone();
    let sm_dedup = store_manager.clone();
    let sm_sweep = store_manager.clone();
    let app = Router::new()
        .route(
            "/admin/store/{store_name}/remove",
            post(
                move |axum::extract::Path(store_name): axum::extract::Path<String>,
                      body: String| {
                    let sm = sm_remove.clone();
                    async move {
                        let Some(store) = sm.get_store(&store_name) else {
                            return Err((
                                StatusCode::NOT_FOUND,
                                format!("No store named '{store_name}'"),
                            ));
                        };
                        nativelink_service::admin::remove_store_digests_json(
                            &store_name,
                            &store,
                            &body,
                        )
                        .await
                        .map(|json| ([(header::CONTENT_TYPE, "application/json")], json))
                        .map_err(map_err)
                    }
                },
            ),
        )
        .route(
            "/admin/store/{store_name}/gc_dedup",
            post(
                move |axum::extract::Path(store_name): axum::extract::Path<String>,
                      body: String| {
                    let sm = sm_dedup.clone();
                    async move {
                        let Some(store) = sm.get_store(&store_name) else {
                            return Err((
                                StatusCode::NOT_FOUND,
                                format!("No store named '{store_name}'"),
                            ));
                        };
                        nativelink_service::admin::gc_store_dedup_json(&store_name, &store, &body)
                            .await
                            .map(|json| ([(header::CONTENT_TYPE, "application/json")], json))
                            .map_err(map_err)
                    }
                },
            ),
        )
        .route(
            "/admin/fetch/{instance_name}/sweep_expired",
            post(
                move |axum::extract::Path(instance_name): axum::extract::Path<String>,
                      body: String| {
                    let sm = sm_sweep.clone();
                    let assets = asset_artifacts.clone();
                    let cas = cas_artifacts.clone();
                    async move {
                        if instance_name != "artifacts" {
                            return Err((
                                StatusCode::NOT_FOUND,
                                format!("No fetch instance named '{instance_name}'"),
                            ));
                        }
                        nativelink_service::admin::sweep_expired_remote_assets_json(
                            &sm,
                            &assets,
                            Some(&cas),
                            &body,
                        )
                        .await
                        .map(|json| ([(header::CONTENT_TYPE, "application/json")], json))
                        .map_err(map_err)
                    }
                },
            ),
        );

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr: SocketAddr = admin_listener.local_addr().unwrap();
    let admin_handle = nativelink_util::spawn!("dedup_admin_server", async move {
        drop(axum::serve(admin_listener, app).await);
    });

    Ok(DedupAdminTestServer {
        grpc_endpoint: format!("http://{grpc_addr}"),
        admin_endpoint: format!("http://{admin_addr}/admin"),
        content_slow: slow_mem,
        asset_store: asset_mem,
        _grpc_handle: grpc_handle,
        _admin_handle: admin_handle,
    })
}

#[nativelink_test]
async fn cli_gc_executes_server_remove_dedup_gc_and_asset_sweep() -> Result<(), Error> {
    let server = start_dedup_with_admin_server().await?;
    let tmp = tempfile::tempdir().unwrap();
    let cli = cli_binary_path();
    let manifest_path = tmp.path().join("pins.json");

    // Generate two 64 KiB pseudo-random artifacts sharing a 32 KiB prefix so
    // FastCDC shares prefix chunks and creates distinct suffix chunks.
    let mut prefix = vec![0_u8; 32 * 1024];
    for (idx, byte) in prefix.iter_mut().enumerate() {
        *byte = u8::try_from((idx.wrapping_mul(31).wrapping_add(17)) & 0xFF).unwrap();
    }
    let mut payload_a = prefix.clone();
    payload_a.extend((0..32 * 1024).map(|i| u8::try_from((i * 7 + 3) & 0xFF).unwrap()));
    let mut payload_b = prefix;
    payload_b.extend((0..32 * 1024).map(|i| u8::try_from((i * 13 + 91) & 0xFF).unwrap()));

    let file_a = tmp.path().join("baseline_a.bin");
    let file_b = tmp.path().join("baseline_b.bin");
    tokio::fs::write(&file_a, &payload_a).await.unwrap();
    tokio::fs::write(&file_b, &payload_b).await.unwrap();

    // Push both baselines via CLI into the dedup-backed server + manifest.
    let push_a = run_cli(
        &cli,
        &[
            "push",
            file_a.to_str().unwrap(),
            "--endpoint",
            &server.grpc_endpoint,
            "--instance-name",
            "artifacts",
            "--retention",
            "permanent",
            "--manifest",
            manifest_path.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        push_a.status.success(),
        "push_a failed: {}",
        String::from_utf8_lossy(&push_a.stderr)
    );
    let ref_a: ArtifactRef = String::from_utf8(push_a.stdout).unwrap().trim().parse()?;

    let push_b = run_cli(
        &cli,
        &[
            "push",
            file_b.to_str().unwrap(),
            "--endpoint",
            &server.grpc_endpoint,
            "--instance-name",
            "artifacts",
            "--retention",
            "permanent",
            "--manifest",
            manifest_path.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        push_b.status.success(),
        "push_b failed: {}",
        String::from_utf8_lossy(&push_b.stderr)
    );
    let ref_b: ArtifactRef = String::from_utf8(push_b.stdout).unwrap().trim().parse()?;

    let chunks_before = server.content_slow.len_for_test();
    assert!(chunks_before > 2);
    assert_eq!(server.asset_store.len_for_test(), 2);

    // Unpin `A` (marks expired in manifest AND expires Remote Asset on server).
    let unpin_a = run_cli(
        &cli,
        &[
            "unpin",
            &format!("sha256:{}", ref_a.hash),
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--remote",
            "--endpoint",
            &server.grpc_endpoint,
            "--instance-name",
            "artifacts",
        ],
    )
    .await;
    assert!(
        unpin_a.status.success(),
        "unpin_a failed: {}",
        String::from_utf8_lossy(&unpin_a.stderr)
    );

    // 1. Dry-run GC previews server removal, dedup GC, and asset sweep without
    //    mutating CAS, chunks, Remote Asset store, or PinManifest.
    let dry_out = run_cli(
        &cli,
        &[
            "--json",
            "gc",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--admin-endpoint",
            &server.admin_endpoint,
            "--store",
            "CAS_ARTIFACTS_STORE",
            "--instance-name",
            "artifacts",
            "--gc-dedup",
            "--dedup-min-age",
            "0s",
            "--sweep-expired-assets",
        ],
    )
    .await;
    assert!(
        dry_out.status.success(),
        "dry gc failed: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_json: serde_json::Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry_json["manifest_applied"], false);
    assert_eq!(dry_json["server_remove"]["dry_run"], true);
    assert_eq!(dry_json["server_remove"]["removed"], 1);
    assert_eq!(dry_json["server_asset_sweep"]["dry_run"], true);
    assert_eq!(dry_json["server_asset_sweep"]["expired_records"], 1);
    assert_eq!(dry_json["server_asset_sweep"]["deleted_records"], 0);
    assert_eq!(server.content_slow.len_for_test(), chunks_before);
    assert_eq!(server.asset_store.len_for_test(), 2);

    // 2. Failure atomicity: pointing `--store` at a non-existent store fails
    //    WITHOUT pruning `PinManifest`.
    let bad_apply = run_cli(
        &cli,
        &[
            "gc",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--admin-endpoint",
            &server.admin_endpoint,
            "--store",
            "NO_SUCH_STORE",
            "--apply",
        ],
    )
    .await;
    assert!(!bad_apply.status.success());
    let manifest_after_err = PinManifest::load_or_default(&manifest_path)?;
    assert_eq!(manifest_after_err.entries.len(), 2);

    // 3. Real `--apply` removes `A` from CAS_ARTIFACTS_STORE, reclaims `A`'s
    //    unreferenced FastCDC chunks, sweeps `A`'s expired Remote Asset record,
    //    and prunes `A` from PinManifest while keeping `B` fully intact.
    let apply_out = run_cli(
        &cli,
        &[
            "--json",
            "gc",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--admin-endpoint",
            &server.admin_endpoint,
            "--store",
            "CAS_ARTIFACTS_STORE",
            "--instance-name",
            "artifacts",
            "--gc-dedup",
            "--dedup-min-age",
            "0s",
            "--sweep-expired-assets",
            "--apply",
        ],
    )
    .await;
    assert!(
        apply_out.status.success(),
        "apply gc failed: {}",
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let apply_json: serde_json::Value = serde_json::from_slice(&apply_out.stdout).unwrap();
    assert_eq!(apply_json["manifest_applied"], true);
    assert_eq!(apply_json["server_remove"]["removed"], 1);
    assert!(
        apply_json["server_dedup_gc"]["deleted_chunks"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(apply_json["server_asset_sweep"]["expired_records"], 1);
    assert_eq!(apply_json["server_asset_sweep"]["deleted_records"], 1);

    let live_chunks = usize::try_from(
        apply_json["server_dedup_gc"]["live_chunks"]
            .as_u64()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(server.content_slow.len_for_test(), live_chunks);
    assert!(live_chunks < chunks_before);
    assert_eq!(server.asset_store.len_for_test(), 1);

    let manifest_after = PinManifest::load_or_default(&manifest_path)?;
    assert_eq!(manifest_after.entries.len(), 1);
    assert!(
        manifest_after
            .entries
            .contains_key(&PinManifest::entry_key(&ref_b))
    );

    // Verify `A` is completely gone while `B` still downloads byte-for-byte.
    let client = ArtifactClient::connect(
        CasClientConfig::new(&server.grpc_endpoint, "artifacts"),
        DiskCacheConfig::new(tmp.path().join("verify-cache"), 0),
    )
    .await?;
    assert!(!client.cas().blob_exists(&ref_a).await?);
    assert!(client.cas().blob_exists(&ref_b).await?);
    let fetched_b = client.fetch(&ref_b, &FetchOptions::default()).await?;
    assert_eq!(
        tokio::fs::read(&fetched_b.materialized_path).await.unwrap(),
        payload_b
    );

    // Direct `AdminClient` call confirms a follow-up sweep is cleanly empty.
    let admin = AdminClient::new(&AdminClientConfig::new(&server.admin_endpoint))?;
    let dedup_second = admin
        .gc_dedup(
            "CAS_ARTIFACTS_STORE",
            AdminDedupGcOptions {
                min_age_secs: 0,
                dry_run: false,
                max_deletions: 0,
            },
        )
        .await?;
    assert_eq!(dedup_second.unreferenced_chunks, 0);
    assert_eq!(dedup_second.deleted_chunks, 0);

    let asset_second = admin
        .sweep_expired_assets(
            "artifacts",
            &AdminAssetSweepOptions {
                dry_run: false,
                remove_dangling_blobs: true,
                cas_store: Some("CAS_ARTIFACTS_STORE".to_owned()),
                max_deletions: 0,
            },
        )
        .await?;
    assert_eq!(asset_second.scanned_records, 1);
    assert_eq!(asset_second.expired_records, 0);
    assert_eq!(asset_second.dangling_records, 0);
    assert_eq!(asset_second.deleted_records, 0);

    Ok(())
}
