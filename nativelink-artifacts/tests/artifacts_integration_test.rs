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
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use nativelink_artifacts::{
    ArtifactClient, ArtifactRef, CasClientConfig, DiskCacheConfig, FetchOptions, FetchSource,
    HashAlgorithm, MaterializeMode, MigrateOptions, PinManifest, PushOptions, RetentionPolicy,
    hash_file,
};
use nativelink_config::cas_server::{
    ByteStreamConfig, CasStoreConfig, FetchConfig, PushConfig, WithInstanceName,
};
use nativelink_config::stores::{EvictionPolicy, MemorySpec};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_service::bytestream_server::ByteStreamServer;
use nativelink_service::cas_server::CasServer;
use nativelink_service::fetch_server::FetchServer;
use nativelink_service::push_server::PushServer;
use nativelink_service::wire_compression::RemoteCacheCompressionInstances;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::store_trait::Store;
use pretty_assertions::assert_eq;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;

struct TestServer {
    endpoint: String,
    _handle: nativelink_util::task::JoinHandleDropGuard<()>,
}

/// Starts a real mixed-mode `NativeLink` gRPC server with:
/// - `"main"`: tiny 1 KiB LRU ephemeral CAS (models aggressive build cache churn)
/// - `"artifacts"`: un-evicted CAS + Remote Asset `Fetch`/`Push` + zstd wire compression
async fn start_mixed_mode_nativelink_server() -> Result<TestServer, Error> {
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
                downloader: None,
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
async fn explicit_retention_expiry_blocks_unpinned_resolution() -> Result<(), Error> {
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

    // Explicitly expire/unpin the Remote Asset entry.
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

    // Confirm PinManifest GC emits exact object-store key for backend cleanup.
    let mut manifest = PinManifest::new();
    manifest.record_pin(
        pushed.artifact.clone(),
        RetentionPolicy::ExpiresAt { unix_seconds: 1 },
        std::time::SystemTime::now(),
        BTreeMap::new(),
    );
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
                    let token = headers.get("x-jfrog-art-api").and_then(|v| v.to_str().ok());
                    if token != Some(st.expected_token.as_str()) {
                        return (StatusCode::UNAUTHORIZED, Vec::new());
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
    let migrate_opts = MigrateOptions {
        source_url: format!("{artifactory_base}/artifactory/baselines/b.bin"),
        expected_ref: ref_b.clone(),
        http_headers: headers,
        retention: RetentionPolicy::from_ttl(Duration::from_hours(90 * 24)),
        register_asset: true,
        alias_source_url: true,
        qualifiers: BTreeMap::new(),
    };
    let migrated = worker1.migrate_from_http(&migrate_opts).await?;
    assert!(!migrated.already_in_cas);
    assert!(migrated.asset_registered);
    assert_eq!(migrated.artifact, ref_b);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Re-running migration skips Artifactory download completely.
    let migrated_again = worker1.migrate_from_http(&migrate_opts).await?;
    assert!(migrated_again.already_in_cas);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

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
