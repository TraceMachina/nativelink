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

//! An S3 store against an endpoint that speaks HTTP/2 over TLS, or HTTP/1.1
//! through a hop that buffers, as AWS and a proxy do: a request whose reader
//! waits a minute on the endpoint with nothing moving fails, and the layers
//! above the HTTP client retry it; a reader or an endpoint that is slow but
//! moving is never cut.

use core::convert::Infallible;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::task::{Context, Poll};
use core::time::Duration;
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use http_body::Frame;
use http_body_util::{BodyExt, StreamBody};
use nativelink_config::stores::{CommonObjectSpec, ExperimentalAwsSpec, Retry};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_store::common_s3_utils::TlsClient;
use nativelink_store::s3_store::S3Store;
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::store_trait::StoreLike;
use nativelink_util::task::JoinHandleDropGuard;
use nativelink_util::{background_spawn, spawn};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

const CHUNK: usize = 16 * 1024;
const CHUNKS: usize = 8;
const BLOB: usize = CHUNK * CHUNKS;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Answer,
    /// Requests are taken and never answered.
    NoAnswer,
    /// Downloads send three chunks and then nothing.
    StallBody,
    /// Downloads send a chunk every so often.
    Trickle(Duration),
    /// The first upload's body is taken at once and never answered.
    NoAnswerFirstPut,
}

#[derive(Clone)]
struct Endpoint {
    mode: Arc<Mutex<Mode>>,
    heads: Arc<AtomicUsize>,
    puts: Arc<AtomicUsize>,
    all_http2: Arc<AtomicBool>,
}

impl tonic::server::NamedService for Endpoint {
    const NAME: &'static str = "bucket";
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl tonic::codegen::Service<http::Request<tonic::body::Body>> for Endpoint {
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let this = self.clone();
        Box::pin(async move {
            if request.version() != http::Version::HTTP_2 {
                this.all_http2.store(false, Ordering::SeqCst);
            }
            let mode = *this.mode.lock();
            let method = request.method().clone();
            if method == http::Method::HEAD {
                this.heads.fetch_add(1, Ordering::SeqCst);
            }
            if mode == Mode::NoAnswer {
                core::future::pending::<()>().await;
            }
            let response = http::Response::builder().header("content-length", BLOB.to_string());
            if method == http::Method::GET {
                let chunks = futures::stream::iter(
                    (0..CHUNKS)
                        .map(|_| Ok::<_, Infallible>(Frame::data(Bytes::from(vec![7u8; CHUNK])))),
                );
                let body = match mode {
                    Mode::StallBody => tonic::body::Body::new(StreamBody::new(
                        chunks.take(3).chain(futures::stream::pending()),
                    )),
                    Mode::Trickle(every) => tonic::body::Body::new(StreamBody::new(chunks.then(
                        move |chunk| async move {
                            tokio::time::sleep(every).await;
                            chunk
                        },
                    ))),
                    _ => tonic::body::Body::new(StreamBody::new(chunks)),
                };
                return Ok(response.body(body).unwrap());
            }
            if method == http::Method::PUT {
                let first = this.puts.fetch_add(1, Ordering::SeqCst) == 0;
                // Takes the body at 16 KiB/s, or at once in `NoAnswerFirstPut`.
                let mut body = request.into_body();
                while let Some(Ok(frame)) = body.frame().await {
                    let bytes = frame.data_ref().map_or(0, Bytes::len);
                    if mode != Mode::NoAnswerFirstPut {
                        tokio::time::sleep(
                            Duration::from_secs(1) * u32::try_from(bytes).unwrap() / 16_384,
                        )
                        .await;
                    }
                }
                if mode == Mode::NoAnswerFirstPut && first {
                    core::future::pending::<()>().await;
                }
                return Ok(http::Response::builder()
                    .header("content-length", "0")
                    .body(tonic::body::Body::empty())
                    .unwrap());
            }
            Ok(response.body(tonic::body::Body::empty()).unwrap())
        })
    }
}

/// A store against a local endpoint over TLS with only HTTP/2 offered, and
/// a first request made on the real clock so the connection is up before a
/// test pauses time.
async fn store_and_endpoint(
    max_retries: usize,
) -> Result<
    (
        Arc<S3Store<fn() -> MockInstantWrapped>>,
        Endpoint,
        JoinHandleDropGuard<()>,
    ),
    Error,
> {
    store_and_endpoint_with_streams(max_retries, None).await
}

/// As [`store_and_endpoint`], the endpoint allowing at most `streams`
/// streams on its connection.
async fn store_and_endpoint_with_streams(
    max_retries: usize,
    streams: Option<u32>,
) -> Result<
    (
        Arc<S3Store<fn() -> MockInstantWrapped>>,
        Endpoint,
        JoinHandleDropGuard<()>,
    ),
    Error,
> {
    drop(rustls::crypto::ring::default_provider().install_default());
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let endpoint = Endpoint {
        mode: Arc::new(Mutex::new(Mode::Answer)),
        heads: Arc::new(AtomicUsize::new(0)),
        puts: Arc::new(AtomicUsize::new(0)),
        all_http2: Arc::new(AtomicBool::new(true)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    // Windows of 64 KiB, so a slow reader here slows the sender, as a slow
    // link would, instead of the endpoint buffering the whole body.
    // TCP_NODELAY on both ends: a small write held for the peer's delayed
    // ACK waits tens of real milliseconds, and a paused clock runs past it.
    let server = tonic::transport::Server::builder()
        .initial_stream_window_size(65_535)
        .initial_connection_window_size(65_535)
        .max_concurrent_streams(streams)
        .tls_config(tonic::transport::ServerTlsConfig::new().identity(
            tonic::transport::Identity::from_pem(
                pem("CERTIFICATE", cert.der()),
                pem("PRIVATE KEY", &signing_key.serialize_der()),
            ),
        ))
        .unwrap()
        .add_service(endpoint.clone())
        .serve_with_incoming(
            tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true)),
        );
    let server = spawn!("s3_endpoint", async move {
        drop(server.await);
    });

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
    http.enforce_http(false);
    http.set_nodelay(true);
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_only()
        .enable_http2()
        .wrap_connector(http);
    let common = CommonObjectSpec {
        retry: Retry {
            max_retries,
            delay: 0.0,
            jitter: 0.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let client = TlsClient::with_https_connector(&common, connector);
    let now: fn() -> MockInstantWrapped = MockInstantWrapped::default;
    let store = S3Store::new_with_http_clients(
        &ExperimentalAwsSpec {
            bucket: "bucket".to_string(),
            region: "test".to_string(),
            endpoint: Some(format!("https://{address}")),
            force_path_style: true,
            access_key_id: Some("id".to_string()),
            secret_access_key: Some("secret".to_string()),
            common,
        },
        client.clone(),
        client,
        now,
    )
    .await?;
    assert_eq!(store.has(digest()).await?, Some(BLOB as u64));
    assert!(
        endpoint.all_http2.load(Ordering::SeqCst),
        "HTTP/2 was not negotiated"
    );
    Ok((store, endpoint, server))
}

fn pem(label: &str, der: &[u8]) -> String {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = encoded
        .as_bytes()
        .chunks(64)
        .map(|line| core::str::from_utf8(line).unwrap())
        .collect();
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

/// Runs `future` while moving the paused clock on a second at a time, so a
/// request that never returns fails the test at `limit` rather than hanging
/// it, even when nothing in the runtime ever goes idle.
async fn within<T>(limit: Duration, future: impl Future<Output = T>) -> T {
    let start = Instant::now();
    tokio::pin!(future);
    loop {
        tokio::select! {
            biased;
            output = &mut future => return output,
            () = tokio::time::advance(Duration::from_secs(1)) => {}
        }
        assert!(start.elapsed() < limit, "no answer within {limit:?}");
    }
}

fn digest() -> DigestInfo {
    DigestInfo::try_new(&format!("{:064x}", 7), BLOB).unwrap()
}

/// Each attempt gives up a minute after its last byte. The HTTP client does
/// not retry it itself, and with retries configured neither does the SDK:
/// the store's three attempts are all the requests sent.
#[nativelink_test]
async fn a_request_with_no_answer_fails_after_a_minute() -> Result<(), Error> {
    let (store, endpoint, _server) = store_and_endpoint(2).await?;
    *endpoint.mode.lock() = Mode::NoAnswer;
    endpoint.heads.store(0, Ordering::SeqCst);
    tokio::time::pause();
    let start = Instant::now();
    let result = within(Duration::from_secs(1_000), store.has(digest())).await;
    assert!(result.is_err());
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_mins(3) && waited < Duration::from_mins(4),
        "waited {waited:?}"
    );
    assert_eq!(endpoint.heads.load(Ordering::SeqCst), 3);
    Ok(())
}

/// The same endpoint over plain HTTP/1.1, as AWS speaks it, with a first
/// request made on the real clock.
async fn store_and_endpoint_over_http1(
    max_retries: usize,
) -> Result<
    (
        Arc<S3Store<fn() -> MockInstantWrapped>>,
        Endpoint,
        JoinHandleDropGuard<()>,
    ),
    Error,
> {
    let endpoint = Endpoint {
        mode: Arc::new(Mutex::new(Mode::Answer)),
        heads: Arc::new(AtomicUsize::new(0)),
        puts: Arc::new(AtomicUsize::new(0)),
        all_http2: Arc::new(AtomicBool::new(true)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tonic::transport::Server::builder()
        .accept_http1(true)
        .add_service(endpoint.clone())
        .serve_with_incoming(
            tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true)),
        );
    let server = spawn!("s3_endpoint_http1", async move {
        drop(server.await);
    });
    let common = CommonObjectSpec {
        insecure_allow_http: true,
        disable_http2: true,
        retry: Retry {
            max_retries,
            delay: 0.0,
            jitter: 0.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let client = TlsClient::new(&common)?;
    let now: fn() -> MockInstantWrapped = MockInstantWrapped::default;
    let store = S3Store::new_with_http_clients(
        &ExperimentalAwsSpec {
            bucket: "bucket".to_string(),
            region: "test".to_string(),
            endpoint: Some(format!("http://{address}")),
            force_path_style: true,
            access_key_id: Some("id".to_string()),
            secret_access_key: Some("secret".to_string()),
            common,
        },
        client.clone(),
        client,
        now,
    )
    .await?;
    assert_eq!(store.has(digest()).await?, Some(BLOB as u64));
    assert!(!endpoint.all_http2.load(Ordering::SeqCst));
    Ok((store, endpoint, server))
}

/// HTTP/1.1 never asks a request with no body for one, so the clock starts
/// with the connection: each of the SDK's three attempts at a `HEAD` with no
/// answer gives up after a minute, not at the three minute bound.
#[nativelink_test]
async fn a_request_with_no_answer_over_http1_fails_after_a_minute() -> Result<(), Error> {
    let (store, endpoint, _server) = store_and_endpoint_over_http1(0).await?;
    *endpoint.mode.lock() = Mode::NoAnswer;
    endpoint.heads.store(0, Ordering::SeqCst);
    tokio::time::pause();
    let start = Instant::now();
    let err = within(Duration::from_secs(1_000), store.has(digest()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("60 s"), "{err}");
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_mins(3) && waited < Duration::from_mins(4),
        "waited {waited:?}"
    );
    assert_eq!(endpoint.heads.load(Ordering::SeqCst), 3);
    Ok(())
}

#[nativelink_test]
async fn a_download_that_stops_fails_after_a_minute() -> Result<(), Error> {
    let (store, endpoint, _server) = store_and_endpoint(0).await?;
    *endpoint.mode.lock() = Mode::StallBody;
    tokio::time::pause();
    let start = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(1_000),
        store.get_part_unchunked(digest(), 0, None),
    )
    .await
    .expect("the download hung");
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Nothing moved for 60 s"), "{err}");
    // The paused clock can run ahead of the real sockets under load, so the
    // upper bound only rules out a hang.
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_mins(1) && waited < Duration::from_mins(2),
        "waited {waited:?}"
    );
    Ok(())
}

/// Two downloads share the HTTP/2 connection. The endpoint sends a chunk
/// every 50 s, and each reader takes two minutes over every other chunk:
/// every wait on the endpoint is under a minute, and the time a reader
/// spends elsewhere does not count, so neither download is cut.
#[nativelink_test]
async fn slow_readers_on_one_http2_connection_are_not_cut() -> Result<(), Error> {
    let (store, endpoint, _server) = store_and_endpoint(0).await?;
    *endpoint.mode.lock() = Mode::Trickle(Duration::from_secs(50));
    tokio::time::pause();
    let read_slowly = || async {
        let (tx, mut rx) = make_buf_channel_pair();
        let read = store.get_part(digest(), tx, 0, None);
        let reader = async {
            let mut total = 0;
            for index in 0.. {
                if index % 2 == 1 {
                    tokio::time::sleep(Duration::from_mins(2)).await;
                }
                let chunk = rx.recv().await?;
                if chunk.is_empty() {
                    return Ok::<_, Error>(total);
                }
                total += chunk.len();
            }
            unreachable!()
        };
        let (read, total) = tokio::join!(read, reader);
        read?;
        total
    };
    let (first, second) = tokio::join!(read_slowly(), read_slowly());
    assert_eq!(first?, BLOB);
    assert_eq!(second?, BLOB);
    assert!(endpoint.all_http2.load(Ordering::SeqCst));
    Ok(())
}

/// An endpoint that takes the upload at about 16 KiB/s, two minutes for
/// this one, never stops taking it, so the upload is not cut.
#[nativelink_test]
async fn a_slow_upload_is_not_cut() -> Result<(), Error> {
    let (store, endpoint, _server) = store_and_endpoint(0).await?;
    tokio::time::pause();
    let blob = Bytes::from(vec![7u8; 2 * 1024 * 1024]);
    let key = DigestInfo::try_new(&format!("{:064x}", 9), blob.len())?;
    let start = Instant::now();
    store.update_oneshot(key, blob).await?;
    assert!(
        start.elapsed() > Duration::from_secs(100),
        "{:?}",
        start.elapsed()
    );
    assert!(endpoint.all_http2.load(Ordering::SeqCst));
    Ok(())
}

/// The endpoint takes an upload's body and never answers, as a request lost
/// inside S3 would. The store gives up on that attempt and retries inside
/// 30 s, the CAS's per-blob deadline on `BatchUpdateBlobs` for a small blob.
/// On the real clock: a paused one runs ahead of the sockets here.
async fn upload_with_no_answer_is_retried_inside_the_batch_deadline(
    size: usize,
) -> Result<(), Error> {
    let (store, endpoint, _server) = store_and_endpoint(2).await?;
    *endpoint.mode.lock() = Mode::NoAnswerFirstPut;
    let blob = Bytes::from(vec![7u8; size]);
    let key = DigestInfo::try_new(&format!("{:064x}", 11), blob.len())?;
    let start = Instant::now();
    tokio::time::timeout(Duration::from_secs(30), store.update_oneshot(key, blob))
        .await
        .expect("the upload outlived the per-blob deadline")?;
    assert!(
        start.elapsed() >= Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(endpoint.puts.load(Ordering::SeqCst), 2);
    Ok(())
}

#[nativelink_test]
async fn a_small_upload_with_no_answer_is_retried_inside_the_batch_deadline() -> Result<(), Error> {
    upload_with_no_answer_is_retried_inside_the_batch_deadline(1351).await
}

#[nativelink_test]
async fn a_512_kib_upload_with_no_answer_is_retried_inside_the_batch_deadline() -> Result<(), Error>
{
    upload_with_no_answer_is_retried_inside_the_batch_deadline(512 * 1024).await
}

/// A store over plain HTTP/1.1 to a hop that takes each upload's body at once
/// and answers once it has sent it on at `bytes_per_s`, as a proxy in front
/// of a slower link does: the client's last byte leaves long before the
/// object store has it. Every request is a `PUT`.
async fn store_behind_buffering_hop(
    bytes_per_s: u32,
) -> Result<
    (
        Arc<S3Store<fn() -> MockInstantWrapped>>,
        Arc<AtomicUsize>,
        JoinHandleDropGuard<()>,
    ),
    Error,
> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let puts = Arc::new(AtomicUsize::new(0));
    let counted = puts.clone();
    let hop = spawn!("buffering_hop", async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let puts = counted.clone();
            drop(background_spawn!("buffering_hop_connection", async move {
                let mut buf = bytes::BytesMut::new();
                loop {
                    let end = loop {
                        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                        if !matches!(socket.read_buf(&mut buf).await, Ok(n) if n > 0) {
                            return;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse().ok())
                        .unwrap_or(0);
                    puts.fetch_add(1, Ordering::SeqCst);
                    while buf.len() < end + length {
                        if !matches!(socket.read_buf(&mut buf).await, Ok(n) if n > 0) {
                            return;
                        }
                    }
                    drop(buf.split_to(end + length));
                    tokio::time::sleep(Duration::from_secs(length as u64) / bytes_per_s).await;
                    if socket
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }));
        }
    });
    let common = CommonObjectSpec {
        insecure_allow_http: true,
        disable_http2: true,
        ..Default::default()
    };
    let client = TlsClient::new(&common)?;
    let now: fn() -> MockInstantWrapped = MockInstantWrapped::default;
    let store = S3Store::new_with_http_clients(
        &ExperimentalAwsSpec {
            bucket: "bucket".to_string(),
            region: "test".to_string(),
            endpoint: Some(format!("http://{address}")),
            force_path_style: true,
            access_key_id: Some("id".to_string()),
            secret_access_key: Some("secret".to_string()),
            common,
        },
        client.clone(),
        client,
        now,
    )
    .await?;
    Ok((store, puts, hop))
}

/// A 4 MiB upload through a hop forwarding at 256 KiB/s is answered 16 s
/// after its last byte left: healthy, above the floor, so it goes up on its
/// first attempt. On the real clock, as the sockets are real.
#[nativelink_test]
async fn a_4_mib_upload_through_a_slow_buffering_hop_is_not_cut() -> Result<(), Error> {
    let (store, puts, _hop) = store_behind_buffering_hop(256 * 1024).await?;
    let blob = Bytes::from(vec![7u8; 4 * 1024 * 1024]);
    let key = DigestInfo::try_new(&format!("{:064x}", 13), blob.len())?;
    let start = Instant::now();
    store.update_oneshot(key, blob).await?;
    assert!(
        start.elapsed() >= Duration::from_secs(16),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(puts.load(Ordering::SeqCst), 1);
    Ok(())
}

/// The endpoint allows one stream per connection, held for 160 s by a
/// download it sends slowly but steadily. A `HEAD` queued behind it for the
/// stream slot moves nothing, but the endpoint is not stalled, so it is not
/// cut.
#[nativelink_test]
async fn a_request_queued_for_a_stream_slot_is_not_cut() -> Result<(), Error> {
    let (store, endpoint, _server) = store_and_endpoint_with_streams(0, Some(1)).await?;
    *endpoint.mode.lock() = Mode::Trickle(Duration::from_secs(20));
    tokio::time::pause();
    let download = store.get_part_unchunked(digest(), 0, None);
    let head = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        store.has(digest()).await
    };
    let (download, head) = within(Duration::from_secs(1_000), async {
        tokio::join!(download, head)
    })
    .await;
    download?;
    assert_eq!(head?, Some(BLOB as u64), "the HEAD was cut while queued");
    Ok(())
}

/// The same with a small `PUT` queued for the slot: its body is not taken
/// until it has a stream, so its 10 s bound does not run while it waits.
#[nativelink_test]
async fn an_upload_queued_for_a_stream_slot_is_not_cut() -> Result<(), Error> {
    let (store, endpoint, _server) = store_and_endpoint_with_streams(0, Some(1)).await?;
    *endpoint.mode.lock() = Mode::Trickle(Duration::from_secs(20));
    tokio::time::pause();
    let download = store.get_part_unchunked(digest(), 0, None);
    let blob = Bytes::from(vec![7u8; 1351]);
    let key = DigestInfo::try_new(&format!("{:064x}", 15), blob.len())?;
    let upload = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        store.update_oneshot(key, blob).await
    };
    let (download, upload) = within(Duration::from_secs(1_000), async {
        tokio::join!(download, upload)
    })
    .await;
    download?;
    upload?;
    assert_eq!(endpoint.puts.load(Ordering::SeqCst), 1);
    Ok(())
}

/// A store against an endpoint that takes the connection and never finishes
/// TLS, so no request is ever made, with one retry.
async fn store_at_silent_endpoint() -> Result<
    (
        Arc<S3Store<fn() -> MockInstantWrapped>>,
        JoinHandleDropGuard<usize>,
    ),
    Error,
> {
    drop(rustls::crypto::ring::default_provider().install_default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let endpoint = spawn!("endpoint_that_never_speaks", async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
        held.len()
    });
    let common = CommonObjectSpec {
        retry: Retry {
            max_retries: 1,
            delay: 0.0,
            jitter: 0.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let client = TlsClient::new(&common)?;
    let now: fn() -> MockInstantWrapped = MockInstantWrapped::default;
    let store = S3Store::new_with_http_clients(
        &ExperimentalAwsSpec {
            bucket: "bucket".to_string(),
            region: "test".to_string(),
            endpoint: Some(format!("https://{address}")),
            force_path_style: true,
            access_key_id: Some("id".to_string()),
            secret_access_key: Some("secret".to_string()),
            common,
        },
        client.clone(),
        client,
        now,
    )
    .await?;
    Ok((store, endpoint))
}

/// A request whose connection never opens fails at the store's 15 s connect
/// timeout, and each of the store's two attempts fails the same way.
#[nativelink_test]
async fn a_request_whose_connection_never_opens_fails_at_the_connect_timeout() -> Result<(), Error>
{
    let (store, _endpoint) = store_at_silent_endpoint().await?;
    tokio::time::pause();
    let start = Instant::now();
    let err = within(Duration::from_secs(1_000), store.has(digest()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("No connection"), "{err}");
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_secs(30) && waited < Duration::from_secs(45),
        "waited {waited:?}"
    );
    Ok(())
}

/// An upload whose connection never opens gives up on each attempt at 10 s,
/// whatever its size, so the store's retry also fits inside the CAS's 30 s
/// per-blob deadline on `BatchUpdateBlobs`.
async fn upload_whose_connection_never_opens_is_retried_inside_the_batch_deadline(
    size: usize,
) -> Result<(), Error> {
    let (store, _endpoint) = store_at_silent_endpoint().await?;
    let blob = Bytes::from(vec![7u8; size]);
    let key = DigestInfo::try_new(&format!("{:064x}", 11), blob.len())?;
    tokio::time::pause();
    let start = Instant::now();
    let err = within(Duration::from_secs(1_000), store.update_oneshot(key, blob))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("No connection"), "{err}");
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_secs(20) && waited < Duration::from_secs(30),
        "waited {waited:?}"
    );
    Ok(())
}

#[nativelink_test]
async fn a_small_upload_whose_connection_never_opens_is_retried_inside_the_batch_deadline()
-> Result<(), Error> {
    upload_whose_connection_never_opens_is_retried_inside_the_batch_deadline(1351).await
}

#[nativelink_test]
async fn a_4_mib_upload_whose_connection_never_opens_is_retried_inside_the_batch_deadline()
-> Result<(), Error> {
    upload_whose_connection_never_opens_is_retried_inside_the_batch_deadline(4 * 1024 * 1024).await
}
