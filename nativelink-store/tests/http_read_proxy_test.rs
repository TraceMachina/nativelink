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

use core::time::Duration;
use std::sync::{Arc, Mutex};

use aws_sdk_s3::config::{BehaviorVersion, Builder, Credentials, Region};
use aws_smithy_http_client::test_util::{ReplayEvent, StaticReplayClient};
use aws_smithy_types::body::SdkBody;
use nativelink_config::stores::{
    CommonObjectSpec, ExperimentalAwsSpec, ReadProxyFallback, ReadProxySpec, Retry,
};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_store::s3_store::S3Store;
use nativelink_util::background_spawn;
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::store_trait::StoreLike;
use pretty_assertions::assert_eq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const VALID_HASH: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";
const DATA: &[u8] = b"hello world!";

/// Each request the proxy saw: its target and its `Range` header.
type SeenRequests = Arc<Mutex<Vec<(String, String)>>>;
type ProxiedS3Store = Arc<S3Store<fn() -> MockInstantWrapped>>;

/// A proxy on loopback that answers each connection with the next scripted
/// response and records each request's target and `Range` header.
async fn spawn_proxy(responses: Vec<Vec<u8>>) -> (String, SeenRequests) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let prefix = format!("http://{}/proxy/", listener.local_addr().unwrap());
    let requests = SeenRequests::default();
    let seen = requests.clone();
    background_spawn!("read proxy test server", async move {
        for response in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut buf = [0; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&head).to_string();
            let target = head.split(' ').nth(1).unwrap_or_default().to_string();
            let range = head
                .lines()
                .find_map(|l| {
                    l.strip_prefix("range: ")
                        .or_else(|| l.strip_prefix("Range: "))
                })
                .unwrap_or_default()
                .to_string();
            seen.lock().unwrap().push((target, range));
            drop(socket.write_all(&response).await);
        }
    });
    (prefix, requests)
}

fn partial(first: usize, last: usize, body: &[u8]) -> Vec<u8> {
    partial_of(first, last, DATA.len(), body)
}

fn partial_of(first: usize, last: usize, total: usize, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {first}-{last}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        last - first + 1
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

/// An S3 store reading through `url_prefix`; `bucket_events` are what the
/// bucket itself answers, so an unexpected direct read fails the test.
fn store(
    url_prefix: String,
    min_size_bytes: u64,
    fallback: ReadProxyFallback,
    bucket_events: Vec<ReplayEvent>,
) -> Result<ProxiedS3Store, Error> {
    store_with_bucket(
        url_prefix,
        min_size_bytes,
        fallback,
        StaticReplayClient::new(bucket_events),
    )
}

/// As [`store`], with a bucket client the test keeps to inspect requests.
fn store_with_bucket(
    url_prefix: String,
    min_size_bytes: u64,
    fallback: ReadProxyFallback,
    bucket: StaticReplayClient,
) -> Result<ProxiedS3Store, Error> {
    let config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static("testregion"))
        .credentials_provider(Credentials::new("AKID", "SECRET", None, None, "test"))
        .http_client(bucket)
        .build();
    S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: "dummy-bucket-name".to_string(),
            common: CommonObjectSpec {
                retry: Retry {
                    max_retries: 2,
                    ..Default::default()
                },
                read_proxy: Some(ReadProxySpec {
                    url_prefix,
                    presign_expiry_s: 300,
                    connect_timeout_s: 5,
                    read_timeout_s: 5,
                    min_size_bytes,
                    fallback,
                }),
                ..Default::default()
            },
            ..Default::default()
        },
        aws_sdk_s3::Client::from_conf(config),
        Arc::new(|_| Duration::ZERO),
        MockInstantWrapped::default,
    )
}

fn bucket_serves(body: &'static [u8]) -> ReplayEvent {
    ReplayEvent::new(
        http::Request::builder().body(SdkBody::empty()).unwrap(),
        http::Response::builder().body(SdkBody::from(body)).unwrap(),
    )
}

fn digest() -> DigestInfo {
    DigestInfo::try_new(VALID_HASH, DATA.len() as u64).unwrap()
}

#[nativelink_test]
async fn reads_a_range_through_the_proxy() -> Result<(), Error> {
    let (prefix, requests) = spawn_proxy(vec![partial(6, 10, b"world")]).await;
    let store = store(prefix, 0, ReadProxyFallback::None, vec![])?;

    let bytes = store.get_part_unchunked(digest(), 6, Some(5)).await?;

    assert_eq!(&bytes[..], b"world");
    let requests = requests.lock().unwrap();
    let (target, range) = &requests[0];
    assert!(target.starts_with("/proxy/https://"), "{target}");
    assert!(target.contains("dummy-bucket-name"), "{target}");
    assert!(target.contains("X-Amz-Signature="), "{target}");
    assert_eq!(range, "bytes=6-10");
    Ok(())
}

#[nativelink_test]
async fn resumes_after_the_body_breaks_off() -> Result<(), Error> {
    // The first response promises 12 bytes, delivers 6, then closes.
    let (prefix, requests) =
        spawn_proxy(vec![partial(0, 11, b"hello "), partial(6, 11, b"world!")]).await;
    let store = store(prefix, 0, ReadProxyFallback::None, vec![])?;

    let bytes = store.get_part_unchunked(digest(), 0, None).await?;

    assert_eq!(&bytes[..], DATA);
    let ranges: Vec<_> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.1.clone())
        .collect();
    assert_eq!(ranges, vec!["bytes=0-", "bytes=6-"]);
    Ok(())
}

#[nativelink_test]
async fn retries_a_response_for_the_wrong_range() -> Result<(), Error> {
    let (prefix, requests) =
        spawn_proxy(vec![partial(3, 11, b"lo world!"), partial(0, 11, DATA)]).await;
    let store = store(prefix, 0, ReadProxyFallback::None, vec![])?;

    let bytes = store.get_part_unchunked(digest(), 0, None).await?;

    assert_eq!(&bytes[..], DATA);
    assert_eq!(requests.lock().unwrap().len(), 2);
    Ok(())
}

#[nativelink_test]
async fn rejects_a_short_partial_that_claims_to_be_complete() -> Result<(), Error> {
    // `bytes 0-0/12` is self-consistent but ends 11 bytes short of the
    // object; it must be refused before any byte is passed on.
    let (prefix, requests) = spawn_proxy(vec![
        partial_of(0, 0, DATA.len(), b"h"),
        partial(0, 11, DATA),
    ])
    .await;
    let store = store(prefix, 0, ReadProxyFallback::None, vec![])?;

    let bytes = store.get_part_unchunked(digest(), 0, None).await?;

    assert_eq!(&bytes[..], DATA);
    let ranges: Vec<_> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.1.clone())
        .collect();
    assert_eq!(ranges, vec!["bytes=0-", "bytes=0-"]);
    Ok(())
}

#[nativelink_test]
async fn accepts_a_range_clipped_at_the_end_of_the_object() -> Result<(), Error> {
    // Asking past the end is answered up to the last byte of the object.
    let (prefix, requests) = spawn_proxy(vec![partial(5, 11, b" world!")]).await;
    let store = store(prefix, 0, ReadProxyFallback::None, vec![])?;

    let bytes = store.get_part_unchunked(digest(), 5, Some(100)).await?;

    assert_eq!(&bytes[..], b" world!");
    assert_eq!(requests.lock().unwrap().len(), 1);
    Ok(())
}

#[nativelink_test]
async fn not_found_is_not_retried() -> Result<(), Error> {
    let (prefix, requests) = spawn_proxy(vec![
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
    ])
    .await;
    let store = store(prefix, 0, ReadProxyFallback::Direct, vec![])?;

    let err = store
        .get_part_unchunked(digest(), 0, None)
        .await
        .unwrap_err();

    assert_eq!(err.code, Code::NotFound, "{err:?}");
    assert_eq!(requests.lock().unwrap().len(), 1);
    Ok(())
}

/// A port with nothing listening on it.
async fn dead_proxy() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let prefix = format!("http://{}/proxy/", listener.local_addr().unwrap());
    drop(listener);
    prefix
}

#[nativelink_test]
async fn no_fallback_surfaces_the_proxy_error_without_the_url() -> Result<(), Error> {
    let store = store(dead_proxy().await, 0, ReadProxyFallback::None, vec![])?;

    let err = store
        .get_part_unchunked(digest(), 0, None)
        .await
        .unwrap_err();

    assert_eq!(err.code, Code::Unavailable, "{err:?}");
    let text = format!("{err:?} {store:?}");
    assert!(!text.contains("X-Amz-Signature"), "{text}");
    assert!(!text.contains("SECRET"), "{text}");
    Ok(())
}

#[nativelink_test]
async fn direct_fallback_reads_from_the_bucket() -> Result<(), Error> {
    let store = store(
        dead_proxy().await,
        0,
        ReadProxyFallback::Direct,
        vec![bucket_serves(DATA)],
    )?;

    let bytes = store.get_part_unchunked(digest(), 0, None).await?;

    assert_eq!(&bytes[..], DATA);
    Ok(())
}

#[nativelink_test]
async fn direct_fallback_resumes_after_the_proxy_bytes() -> Result<(), Error> {
    // The proxy delivers "hello " and then goes away; the bucket must be
    // asked only for the rest, so no byte reaches the reader twice.
    let (prefix, _requests) = spawn_proxy(vec![partial(0, 11, b"hello ")]).await;
    let bucket = StaticReplayClient::new(vec![bucket_serves(b"world!")]);
    let store = store_with_bucket(prefix, 0, ReadProxyFallback::Direct, bucket.clone())?;

    let bytes = store.get_part_unchunked(digest(), 0, None).await?;

    assert_eq!(&bytes[..], DATA);
    let ranges: Vec<_> = bucket
        .actual_requests()
        .map(|r| r.headers().get("range").unwrap_or_default().to_string())
        .collect();
    assert_eq!(ranges, vec!["bytes=6-"]);
    Ok(())
}

#[nativelink_test]
async fn small_blobs_skip_the_proxy() -> Result<(), Error> {
    let (prefix, requests) = spawn_proxy(vec![]).await;
    let store = store(
        prefix,
        100,
        ReadProxyFallback::None,
        vec![bucket_serves(DATA)],
    )?;

    let bytes = store.get_part_unchunked(digest(), 0, None).await?;

    assert_eq!(&bytes[..], DATA);
    assert!(requests.lock().unwrap().is_empty());
    Ok(())
}
