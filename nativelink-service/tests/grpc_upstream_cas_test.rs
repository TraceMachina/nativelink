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

//! A CAS whose slow tier is a `grpc` store pointed at another CAS, served
//! over gRPC, as its clients see it: uploads are acknowledged only once the
//! upstream has them, an upstream that is gone reads as `Unavailable` and
//! never as a missing blob, and large and empty blobs pass through.

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::Arc;

use bytes::Bytes;
use futures::{Future, FutureExt};
use hyper_util::rt::TokioIo;
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use nativelink_config::cas_server::{ByteStreamConfig, CasStoreConfig, WithInstanceName};
use nativelink_config::stores::{MemorySpec, StoreSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_service::bytestream_server::ByteStreamServer;
use nativelink_service::cas_server::CasServer;
use nativelink_service::wire_compression::RemoteCacheCompressionInstances;
use nativelink_store::default_store_factory::store_factory;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::health_utils::HealthStatusIndicator;
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};
use nativelink_util::task::JoinHandleDropGuard;
use nativelink_util::{background_spawn, default_health_status_indicator, spawn};
use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::Notify;
use tonic::async_trait;
use tonic::service::Routes;

const INSTANCE_NAME: &str = "main";

fn digest_of(data: &[u8]) -> DigestInfo {
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(data);
    hasher.finalize_digest()
}

/// The upstream's store: memory, except that with `hold` set it takes a
/// whole upload and waits for `release` before committing it, and with
/// `refuse` set it fails every upload once it has read it.
#[derive(Debug, MetricsComponent)]
struct UpstreamStore {
    inner: Store,
    hold: AtomicBool,
    refuse: AtomicBool,
    received: Notify,
    release: Notify,
}

impl UpstreamStore {
    async fn new() -> Result<Arc<Self>, Error> {
        Ok(Arc::new(Self {
            inner: store_factory(
                &StoreSpec::Memory(MemorySpec::default()),
                &Arc::new(StoreManager::new()),
                None,
            )
            .await?,
            hold: AtomicBool::new(false),
            refuse: AtomicBool::new(false),
            received: Notify::new(),
            release: Notify::new(),
        }))
    }
}

#[async_trait]
impl StoreDriver for UpstreamStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.inner.has_with_results(keys, results).await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        let data = reader.consume(None).await?;
        if self.refuse.load(Ordering::Acquire) {
            return Err(make_err!(Code::InvalidArgument, "upload refused"));
        }
        if self.hold.load(Ordering::Acquire) {
            self.received.notify_one();
            self.release.notified().await;
        }
        let len = u64::try_from(data.len()).unwrap();
        self.inner.update_oneshot(key.into_owned(), data).await?;
        Ok(len)
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        self.inner.get_part(key, writer, offset, length).await
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(UpstreamStore);

#[derive(Clone)]
struct Executor;

impl<F> hyper::rt::Executor<F> for Executor
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn execute(&self, fut: F) {
        background_spawn!("test_executor", fut);
    }
}

/// A store served as instance `main` over the CAS and `ByteStream`
/// services, as a `NativeLink` CAS serves it. Dropping it closes the
/// listener and every open connection, like a peer that went away.
struct Served {
    port: u16,
    connections: Arc<Mutex<Vec<JoinHandleDropGuard<()>>>>,
    _accept: JoinHandleDropGuard<()>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.connections.lock().clear();
    }
}

/// Serves `store` on `port`, or on any free port when it is 0.
async fn serve(store: Store, port: u16) -> Result<Served, Error> {
    let store_manager = StoreManager::new();
    store_manager.add_store("cas", store)?;
    let no_compression = RemoteCacheCompressionInstances::default();
    let cas = CasServer::new(
        &[WithInstanceName::new(
            INSTANCE_NAME.to_string(),
            CasStoreConfig {
                cas_store: "cas".to_string(),
                experimental_chunking: None,
            },
        )],
        &store_manager,
        &no_compression,
    )?;
    let bytestream = ByteStreamServer::new(
        &[WithInstanceName::new(
            INSTANCE_NAME.to_string(),
            ByteStreamConfig {
                cas_store: "cas".to_string(),
                ..Default::default()
            },
        )],
        &store_manager,
        &no_compression,
    )?;
    let service = TowerToHyperService::new(
        Routes::new(cas.into_service())
            .add_service(bytestream.into_service())
            .into_axum_router(),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let port = listener.local_addr()?.port();
    let connections = Arc::new(Mutex::new(Vec::new()));
    let accepted = connections.clone();
    let accept = spawn!("cas_accept", async move {
        while let Ok((stream, _)) = listener.accept().await {
            let service = service.clone();
            accepted.lock().push(spawn!("cas_connection", async move {
                drop(
                    auto::Builder::new(Executor)
                        .serve_connection(TokioIo::new(stream), service)
                        .await,
                );
            }));
        }
    });
    Ok(Served {
        port,
        connections,
        _accept: accept,
    })
}

fn grpc_spec(port: u16) -> serde_json::Value {
    json!({ "grpc": {
        "instance_name": INSTANCE_NAME,
        "endpoints": [{ "address": format!("grpc://127.0.0.1:{port}") }],
        "store_type": "cas",
    } })
}

async fn make_store(spec: serde_json::Value) -> Result<Store, Error> {
    let spec: StoreSpec =
        serde_json::from_value(spec).map_err(|e| make_err!(Code::InvalidArgument, "{e}"))?;
    store_factory(&spec, &Arc::new(StoreManager::new()), None).await
}

/// The CAS under test: a local tier in front of the upstream at `port`.
async fn cas_over_upstream(port: u16) -> Result<Store, Error> {
    make_store(json!({ "verify": {
        "backend": { "fast_slow": { "fast": { "memory": {} }, "slow": grpc_spec(port) } },
        "verify_size": true,
        "verify_hash": true,
    } }))
    .await
}

/// The upstream, the CAS in front of it, and a client of that CAS.
struct Chain {
    upstream: Arc<UpstreamStore>,
    upstream_served: Option<Served>,
    _cas_served: Served,
    cas_port: u16,
    client: Store,
}

impl Chain {
    async fn new() -> Result<Self, Error> {
        let upstream = UpstreamStore::new().await?;
        let upstream_served = serve(Store::new(upstream.clone()), 0).await?;
        let cas_served = serve(cas_over_upstream(upstream_served.port).await?, 0).await?;
        let cas_port = cas_served.port;
        Ok(Self {
            upstream,
            upstream_served: Some(upstream_served),
            _cas_served: cas_served,
            cas_port,
            client: make_store(grpc_spec(cas_port)).await?,
        })
    }

    /// Closes the upstream and returns the port it served on.
    fn cut_upstream(&mut self) -> u16 {
        self.upstream_served.take().unwrap().port
    }
}

/// While the upstream holds the commit, the upload through the CAS does not
/// finish; it finishes once the upstream has the blob.
#[nativelink_test]
async fn upload_is_acknowledged_only_after_the_upstream_has_it() -> Result<(), Error> {
    let chain = Chain::new().await?;
    chain.upstream.hold.store(true, Ordering::Release);
    let data = Bytes::from_static(b"an output the upstream holds");
    let digest = digest_of(&data);

    let client = chain.client.clone();
    let upload_data = data.clone();
    let mut upload = spawn!("upload", async move {
        client.update_oneshot(digest, upload_data).await
    });
    tokio::time::timeout(Duration::from_secs(10), chain.upstream.received.notified())
        .await
        .map_err(|_| {
            make_err!(
                Code::DeadlineExceeded,
                "the upload never reached the upstream"
            )
        })?;
    // Long enough for an early acknowledgement to reach the client.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut upload)
            .await
            .is_err(),
        "the upload was acknowledged before the upstream committed it"
    );
    assert_eq!(chain.upstream.inner.has(digest).await?, None);

    chain.upstream.release.notify_one();
    upload.await.unwrap()?;
    assert_eq!(
        chain
            .upstream
            .inner
            .get_part_unchunked(digest, 0, None)
            .await?,
        data
    );
    Ok(())
}

/// An upload the upstream refuses fails at the client, and the CAS does not
/// then report the blob present.
#[nativelink_test]
async fn upload_fails_when_the_upstream_refuses_it() -> Result<(), Error> {
    let chain = Chain::new().await?;
    chain.upstream.refuse.store(true, Ordering::Release);
    let data = Bytes::from_static(b"an output the upstream refuses");
    let digest = digest_of(&data);

    assert!(chain.client.update_oneshot(digest, data).await.is_err());
    assert_eq!(chain.upstream.inner.has(digest).await?, None);
    assert_eq!(chain.client.has(digest).await?, None);
    Ok(())
}

/// With the upstream gone, nothing through the CAS reads as missing, for a
/// client of the CAS or for a worker's own local tier in front of it. A
/// call fails `Unavailable` (one on a connection that just broke) or waits
/// for the upstream (one made while no connection can be opened); it never
/// returns `NotFound` or "not present", which a worker would report as a
/// missing input. A call that waited completes once the upstream is back.
#[nativelink_test]
async fn upstream_gone_is_unavailable_never_not_found() -> Result<(), Error> {
    let mut chain = Chain::new().await?;
    let worker = make_store(json!({ "fast_slow": {
        "fast": { "memory": {} },
        "slow": grpc_spec(chain.cas_port),
    } }))
    .await?;
    let data = Bytes::from_static(b"an input only the upstream has");
    let digest = digest_of(&data);
    chain
        .upstream
        .inner
        .update_oneshot(digest, data.clone())
        .await?;

    // While the upstream is there, a blob it lacks is NotFound.
    let missing = digest_of(b"never uploaded");
    assert_eq!(chain.client.has(missing).await?, None);
    let err = chain
        .client
        .get_part_unchunked(missing, 0, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::NotFound, "{err:?}");

    let port = chain.cut_upstream();
    let mut waiting = Vec::new();
    // The first round meets the broken connections, the second finds none.
    for round in 0..2 {
        let mut calls = Vec::new();
        for (who, store) in [("client", &chain.client), ("worker", &worker)] {
            let (has_store, read_store, upload_store) =
                (store.clone(), store.clone(), store.clone());
            let expected = data.clone();
            let output = Bytes::from(format!("an output from the {who} in round {round}"));
            let output_digest = digest_of(&output);
            let len = u64::try_from(data.len()).unwrap();
            calls.push((
                format!("{who} has, round {round}"),
                spawn!("has", async move {
                    let found = has_store.has(digest).await?;
                    assert_eq!(found, Some(len), "{who} has");
                    Ok::<Option<DigestInfo>, Error>(None)
                }),
            ));
            calls.push((
                format!("{who} read, round {round}"),
                spawn!("read", async move {
                    let read = read_store.get_part_unchunked(digest, 0, None).await?;
                    assert_eq!(read, expected, "{who} read");
                    Ok::<Option<DigestInfo>, Error>(None)
                }),
            ));
            calls.push((
                format!("{who} upload, round {round}"),
                spawn!("upload", async move {
                    upload_store.update_oneshot(output_digest, output).await?;
                    Ok::<_, Error>(Some(output_digest))
                }),
            ));
        }
        // Long enough for a call that is going to fail to fail.
        tokio::time::sleep(Duration::from_secs(2)).await;
        for (name, mut call) in calls {
            match (&mut call).now_or_never() {
                Some(result) => {
                    let err = result.unwrap().unwrap_err();
                    assert_eq!(err.code, Code::Unavailable, "{name}: {err:?}");
                }
                None => waiting.push((name, call)),
            }
        }
    }

    let _upstream_back = serve(Store::new(chain.upstream.clone()), port).await?;
    for (name, call) in waiting {
        let uploaded = tokio::time::timeout(Duration::from_secs(30), call)
            .await
            .map_err(|_| make_err!(Code::DeadlineExceeded, "{name} still waiting"))?
            .unwrap()?;
        if let Some(uploaded) = uploaded {
            assert!(
                chain.upstream.inner.has(uploaded).await?.is_some(),
                "{name}"
            );
        }
    }
    Ok(())
}

/// A blob several gRPC messages long passes through the CAS byte for byte,
/// uploaded through it and read through it from the upstream.
#[nativelink_test]
async fn large_blob_streams_through_both_ways() -> Result<(), Error> {
    const SIZE: usize = 3 * 4 * 1024 * 1024 + 7;
    let blob = |seed: u8| -> Bytes { (0..=250u8).cycle().map(|b| b ^ seed).take(SIZE).collect() };
    let chain = Chain::new().await?;

    let uploaded = blob(1);
    let digest = digest_of(&uploaded);
    chain
        .client
        .update_oneshot(digest, uploaded.clone())
        .await?;
    let stored = chain
        .upstream
        .inner
        .get_part_unchunked(digest, 0, None)
        .await?;
    assert!(stored == uploaded, "upstream holds {} bytes", stored.len());

    let upstream_only = blob(2);
    let digest = digest_of(&upstream_only);
    chain
        .upstream
        .inner
        .update_oneshot(digest, upstream_only.clone())
        .await?;
    let read = chain.client.get_part_unchunked(digest, 0, None).await?;
    assert!(read == upstream_only, "client read {} bytes", read.len());
    Ok(())
}

/// The empty blob is served by the CAS itself, so it reads even while the
/// upstream is gone.
#[nativelink_test]
async fn empty_blob_is_served_without_the_upstream() -> Result<(), Error> {
    let mut chain = Chain::new().await?;
    chain.cut_upstream();
    let empty = digest_of(b"");
    assert_eq!(
        chain.client.get_part_unchunked(empty, 0, None).await?,
        Bytes::new()
    );
    Ok(())
}
