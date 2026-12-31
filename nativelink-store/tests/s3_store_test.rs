// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Arc;

use aws_sdk_s3::config::{BehaviorVersion, Builder, Region};
use aws_sdk_s3::primitives::ByteStream;
use aws_smithy_http_client::test_util::{ReplayEvent, StaticReplayClient};
use aws_smithy_runtime_api::client::http::{
    HttpClient, HttpConnector, HttpConnectorFuture, HttpConnectorSettings, SharedHttpConnector,
};
use aws_smithy_runtime_api::client::orchestrator::{HttpRequest, HttpResponse};
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::body::SdkBody;
use bytes::{BufMut, Bytes, BytesMut};
use futures::join;
use futures::task::Poll;
use http::header;
use http::status::StatusCode;
use http_body::Frame;
use mock_instant::thread_local::MockClock;
use nativelink_config::stores::{CommonObjectSpec, ExperimentalAwsSpec};
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_macro::nativelink_test;
use nativelink_store::s3_store::S3Store;
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::channel_body_for_tests::ChannelBody;
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::spawn;
use nativelink_util::store_trait::{StoreDriver, StoreKey, StoreLike, UploadSizeInfo};
use pretty_assertions::assert_eq;
use sha2::{Digest, Sha256};

// TODO(palfrey): Figure out how to test the connector retry mechanism.

const BUCKET_NAME: &str = "dummy-bucket-name";
const VALID_HASH1: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";
const REGION: &str = "testregion";

#[nativelink_test]
async fn simple_has_object_found() -> Result<(), Error> {
    let mock_client = StaticReplayClient::new(vec![ReplayEvent::new(
        http::Request::builder().body(SdkBody::empty()).unwrap(),
        http::Response::builder()
            .header(header::CONTENT_LENGTH, "512")
            .body(SdkBody::empty())
            .unwrap(),
    )]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    let digest = DigestInfo::try_new(VALID_HASH1, 100).unwrap();
    let result = store.has(digest).await;
    assert_eq!(
        result,
        Ok(Some(512)),
        "Expected to find item, got: {result:?}"
    );
    Ok(())
}

#[nativelink_test]
async fn simple_has_object_not_found() -> Result<(), Error> {
    let mock_client = StaticReplayClient::new(vec![ReplayEvent::new(
        http::Request::builder().body(SdkBody::empty()).unwrap(),
        http::Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(SdkBody::empty())
            .unwrap(),
    )]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;
    let digest = DigestInfo::try_new(VALID_HASH1, 100).unwrap();
    let result = store.has(digest).await;
    assert_eq!(
        result,
        Ok(None),
        "Expected to not find item, got: {result:?}"
    );
    Ok(())
}

#[nativelink_test]
async fn simple_has_retries() -> Result<(), Error> {
    let mock_client = StaticReplayClient::new(vec![
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(SdkBody::empty())
                .unwrap(),
        ),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(SdkBody::empty())
                .unwrap(),
        ),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::CONFLICT)
                .body(SdkBody::empty())
                .unwrap(),
        ),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, "111")
                .body(SdkBody::empty())
                .unwrap(),
        ),
    ]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);

    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            common: CommonObjectSpec {
                retry: nativelink_config::stores::Retry {
                    max_retries: 1024,
                    delay: 0.,
                    jitter: 0.,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    let digest = DigestInfo::try_new(VALID_HASH1, 100).unwrap();
    let result = store.has(digest).await;
    assert_eq!(
        result,
        Ok(Some(111)),
        "Expected to find item, got: {:?}",
        result
    );
    Ok(())
}

// As of `BehaviorVersion::latest` responses contain checksums. This helper
// function removes them for easier comparison.
fn extract_payload_from_chunked_data(chunked_data: &[u8]) -> Result<Bytes, Error> {
    let data_str = core::str::from_utf8(chunked_data)
        .map_err(|e| make_input_err!("Invalid UTF-8 in chunked data: {e:?}"))?;
    let parts: Vec<&str> = data_str.split("\r\n").collect();
    if parts.len() > 1 {
        return Ok(Bytes::from(parts[1].to_string()));
    }
    Ok(Bytes::from(chunked_data.to_vec()))
}

/// This function mutates the request to insert a Content-MD5 header and remove
/// any existing flexible checksum headers
#[nativelink_test]
async fn simple_update_ac() -> Result<(), Error> {
    const AC_ENTRY_SIZE: u64 = 199;
    const CONTENT_LENGTH: usize = 50;
    let mut send_data = BytesMut::new();
    for i in 0..CONTENT_LENGTH {
        send_data.put_u8(u8::try_from((i % 93) + 33).expect("printable ASCII range"));
    }
    let send_data = send_data.freeze();

    let (mock_client, request_receiver) = aws_smithy_http_client::test_util::capture_request(Some(
        aws_smithy_runtime_api::http::Response::new(
            StatusCode::OK.into(),
            SdkBody::empty(), // This is an upload, so server does not send a body.
        )
        .try_into_http1x()
        .unwrap(),
    ));
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;
    let (mut tx, rx) = make_buf_channel_pair();
    // Make future responsible for processing the datastream
    // and forwarding it to the s3 backend/server.
    let mut update_fut = Box::pin(async move {
        store
            .update(
                DigestInfo::try_new(VALID_HASH1, AC_ENTRY_SIZE)?,
                rx,
                UploadSizeInfo::ExactSize(CONTENT_LENGTH as u64),
            )
            .await
    });

    // A small PUT is issued only after the complete payload has been validated.
    assert_eq!(Poll::Pending, futures::poll!(&mut update_fut));
    let send_data_copy = send_data.clone();
    tokio::try_join!(update_fut, async move {
        for i in 0..CONTENT_LENGTH {
            tx.send(send_data_copy.slice(i..=i)).await?;
        }
        tx.send_eof()
    })?;
    let sent_request = request_receiver.expect_request();
    assert_eq!(sent_request.method(), "PUT");
    assert_eq!(
        sent_request.uri(),
        format!(
            "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=PutObject"
        )
    );
    let body_stream = ByteStream::from_body_0_4(sent_request.into_body());

    // Wait for all the data to be received by the s3 backend server.
    let data_sent_to_s3 = body_stream
        .collect()
        .await
        .map_err(|e| make_input_err!("{e:?}"))?;

    let chunked_bytes = data_sent_to_s3.into_bytes();
    let actual_payload = extract_payload_from_chunked_data(&chunked_bytes)?;

    assert_eq!(send_data, actual_payload, "Expected data to match");

    Ok(())
}

#[nativelink_test]
async fn simple_get_ac() -> Result<(), Error> {
    const VALUE: &str = "23";
    const AC_ENTRY_SIZE: u64 = 1000; // Any size that is not VALUE.len().

    let mock_client = StaticReplayClient::new(vec![ReplayEvent::new(
        http::Request::builder().body(SdkBody::empty()).unwrap(),
        http::Response::builder()
            .status(StatusCode::OK)
            .body(SdkBody::from(VALUE))
            .unwrap(),
    )]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    let store_data = store
        .get_part_unchunked(DigestInfo::try_new(VALID_HASH1, AC_ENTRY_SIZE)?, 0, None)
        .await?;
    assert_eq!(
        store_data,
        VALUE.as_bytes(),
        "Hash for key: {VALID_HASH1} did not insert. Expected: {VALUE:#x?}, but got: {store_data:#x?}",
    );
    Ok(())
}

#[nativelink_test]
async fn smoke_test_get_part() -> Result<(), Error> {
    const AC_ENTRY_SIZE: u64 = 1000; // Any size that is not raw_send_data.len().
    const OFFSET: usize = 105;
    const LENGTH: usize = 50_000; // Just a size that is not the same as the real data size.
    let mock_client = StaticReplayClient::new(vec![ReplayEvent::new(
            http::Request::builder()
                .uri(format!(
                    "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=GetObject",
                ))
                .header("range", format!("bytes={}-{}", OFFSET, OFFSET + LENGTH - 1))
                .body(SdkBody::empty())
                .unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .body(SdkBody::empty())
                .unwrap(),
        )]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client.clone())
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    store
        .get_part_unchunked(
            DigestInfo::try_new(VALID_HASH1, AC_ENTRY_SIZE)?,
            OFFSET as u64,
            Some(LENGTH as u64),
        )
        .await?;

    mock_client.assert_requests_match(&[]);
    Ok(())
}

#[nativelink_test]
async fn get_part_simple_retries() -> Result<(), Error> {
    let mock_client = StaticReplayClient::new(vec![
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(SdkBody::empty())
                .unwrap(),
        ),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(SdkBody::empty())
                .unwrap(),
        ),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::CONFLICT)
                .body(SdkBody::empty())
                .unwrap(),
        ),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .body(SdkBody::empty())
                .unwrap(),
        ),
    ]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);

    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            common: CommonObjectSpec {
                retry: nativelink_config::stores::Retry {
                    max_retries: 1024,
                    delay: 0.,
                    jitter: 0.,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    let digest = DigestInfo::try_new(VALID_HASH1, 100).unwrap();
    let result = store.get_part_unchunked(digest, 0, None).await;
    assert!(result.is_ok(), "Expected to find item, got: {result:?}");
    Ok(())
}

#[nativelink_test]
async fn multipart_update_large_cas() -> Result<(), Error> {
    // Same as in s3_store.
    const MIN_MULTIPART_SIZE: usize = 5 * 1024 * 1024; // 5mb.
    const AC_ENTRY_SIZE: usize = MIN_MULTIPART_SIZE * 2 + 50;

    let mut send_data: Vec<u8> = Vec::with_capacity(AC_ENTRY_SIZE);
    for i in 0..send_data.capacity() {
        send_data.push(u8::try_from((i * 3) % 256).expect("modulo 256 always fits in u8"));
    }
    let digest = DigestInfo::try_new(VALID_HASH1, send_data.len())?;

    let mock_client = StaticReplayClient::new(vec![
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?uploads",
                    ))
                    .method("POST")
                    .body(SdkBody::empty())
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::from(
                        r#"
                        <InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
                          <UploadId>Dummy-uploadid</UploadId>
                        </InitiateMultipartUploadResult>"#
                            .as_bytes(),
                    ))
                    .unwrap(),
            ),
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=1&uploadId=Dummy-uploadid",
                    ))
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "5242880")
                    .body(SdkBody::from(&send_data[0..MIN_MULTIPART_SIZE]))
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::empty())
                    .unwrap(),
            ),
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=2&uploadId=Dummy-uploadid",
                    ))
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "5242880")
                    .body(SdkBody::from(&send_data[MIN_MULTIPART_SIZE..MIN_MULTIPART_SIZE * 2]))
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::empty())
                    .unwrap(),
            ),
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=3&uploadId=Dummy-uploadid",
                    ))
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "50")
                    .body(SdkBody::from(
                        &send_data[MIN_MULTIPART_SIZE * 2..MIN_MULTIPART_SIZE * 2 + 50],
                    ))
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::empty())
                    .unwrap(),
            ),
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?uploadId=Dummy-uploadid",
                    ))
                    .method("POST")
                    .header("content-length", "216")
                    .body(SdkBody::from(concat!(
                        r#"<CompleteMultipartUpload xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#,
                        "<Part><PartNumber>1</PartNumber></Part>",
                        "<Part><PartNumber>2</PartNumber></Part>",
                        "<Part><PartNumber>3</PartNumber></Part>",
                        "</CompleteMultipartUpload>",
                    )))
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::from(concat!(
                        "<CompleteMultipartUploadResult>",
                        "</CompleteMultipartUploadResult>",
                    )))
                    .unwrap(),
            ),
        ]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client.clone())
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;
    store
        .update_oneshot(digest, send_data.clone().into())
        .await
        .unwrap();
    mock_client.assert_requests_match(&[]);
    Ok(())
}

#[nativelink_test]
async fn ensure_empty_string_in_stream_works_test() -> Result<(), Error> {
    const CAS_ENTRY_SIZE: usize = 10; // Length of "helloworld".

    let (tx, channel_body) = ChannelBody::new();
    let sdk_body = SdkBody::from_body_1_x(channel_body);

    let mock_client = StaticReplayClient::new(vec![ReplayEvent::new(
            http::Request::builder()
                .uri(format!(
                    "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{CAS_ENTRY_SIZE}?x-id=GetObject",
                ))
                .header("range", format!("bytes={}-{}", 0, CAS_ENTRY_SIZE - 1))
                .body(SdkBody::empty())
                .unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .body(sdk_body)
                .unwrap(),
        )]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client.clone())
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    let (send_result, get_part_result) = join!(
        async move {
            tx.send(Frame::data(Bytes::from_static(b"hello")))
                .await
                .map_err(|_| "send error")?;
            tx.send(Frame::data(Bytes::from_static(b"")))
                .await
                .map_err(|_| "send error")?;
            tx.send(Frame::data(Bytes::from_static(b"world")))
                .await
                .map_err(|_| "send error")?;
            Result::<(), &'static str>::Ok(())
        },
        store.get_part_unchunked(
            DigestInfo::try_new(VALID_HASH1, CAS_ENTRY_SIZE)?,
            0,
            Some(CAS_ENTRY_SIZE as u64),
        )
    );

    if let Err(e) = send_result {
        return Err(make_err!(Code::Internal, "Failed to send data: {}", e));
    }

    assert_eq!(
        *get_part_result.err_tip(|| "Expected get_part_result to pass")?,
        *b"helloworld"
    );

    mock_client.assert_requests_match(&[]);
    Ok(())
}

#[nativelink_test]
async fn get_part_is_zero_digest() -> Result<(), Error> {
    let digest = DigestInfo::new(Sha256::new().finalize().into(), 0);

    let mock_client = StaticReplayClient::new(vec![]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = Arc::new(S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?);
    let store_clone = store.clone();
    let (mut writer, mut reader) = make_buf_channel_pair();

    let _drop_guard = spawn!("get_part_is_zero_digest", async move {
        store_clone
            .get_part(digest, &mut writer, 0, None)
            .await
            .unwrap();
    });

    let file_data = reader
        .consume(Some(1024))
        .await
        .err_tip(|| "Error reading bytes")?;

    let empty_bytes = Bytes::new();
    assert_eq!(&file_data, &empty_bytes, "Expected file content to match");
    Ok(())
}

type MockS3Store = S3Store<fn() -> MockInstantWrapped>;

fn get_part_store(mock_client: &StaticReplayClient) -> Result<Arc<MockS3Store>, Error> {
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client.clone())
        .build();
    S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            common: CommonObjectSpec {
                retry: nativelink_config::stores::Retry {
                    max_retries: 6,
                    delay: 0.,
                    jitter: 0.,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        },
        aws_sdk_s3::Client::from_conf(test_config),
        Arc::new(move |_delay| Duration::from_secs(0)),
        NOW_FN,
    )
}

/// A store above that already sent the first bytes (a cache tier that ended
/// short) resumes at `offset`; the range starts there, not past it.
#[nativelink_test]
async fn get_part_range_starts_at_offset_with_bytes_already_sent() -> Result<(), Error> {
    const BLOB: &[u8] = b"0123456789abcdef0123456789abcdef";
    const SENT: usize = 16;
    let mock_client = StaticReplayClient::new(vec![ReplayEvent::new(
        http::Request::builder()
            .uri(format!(
                "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{}?x-id=GetObject",
                BLOB.len()
            ))
            .header("range", format!("bytes={SENT}-"))
            .body(SdkBody::empty())
            .unwrap(),
        http::Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .body(SdkBody::from(&BLOB[SENT..]))
            .unwrap(),
    )]);
    let store = get_part_store(&mock_client)?;
    let digest = DigestInfo::try_new(VALID_HASH1, BLOB.len() as u64)?;
    let (mut writer, mut reader) = make_buf_channel_pair();
    writer.send(Bytes::from_static(&BLOB[..SENT])).await?;
    let (read, data) = join!(
        store
            .as_store_driver_pin()
            .get_part(digest.into(), &mut writer, SENT as u64, None),
        reader.consume(None)
    );
    read?;
    assert_eq!(data?, BLOB);
    mock_client.assert_requests_match(&[]);
    Ok(())
}

/// S3 refusing the range means its copy is shorter than the read: a missing
/// copy, answered once and not retried.
#[nativelink_test]
async fn get_part_invalid_range_is_not_found_and_not_retried() -> Result<(), Error> {
    let mock_client = StaticReplayClient::new((0..7).map(|_| invalid_range()).collect());
    let store = get_part_store(&mock_client)?;
    let digest = DigestInfo::try_new(VALID_HASH1, 32)?;
    let err = store
        .get_part_unchunked(digest, 16, None)
        .await
        .expect_err("S3 refused the range");
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    assert_eq!(mock_client.actual_requests().count(), 1);
    Ok(())
}

fn invalid_range() -> ReplayEvent {
    ReplayEvent::new(
        http::Request::builder().body(SdkBody::empty()).unwrap(),
        http::Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .body(SdkBody::from(
                "<Error><Code>InvalidRange</Code><Message>The requested range is not satisfiable</Message></Error>",
            ))
            .unwrap(),
    )
}

/// A read that starts where the blob ends is empty, as in the memory and
/// filesystem stores: a cache tier above sent every byte, or a client asked
/// from the end. The digest names the size, so S3 is asked once. A read
/// past the end is still missing.
#[nativelink_test]
async fn get_part_at_the_end_is_empty_and_past_it_is_not_found() -> Result<(), Error> {
    let mock_client = StaticReplayClient::new(vec![invalid_range(), invalid_range()]);
    let store = get_part_store(&mock_client)?;
    let digest = DigestInfo::try_new(VALID_HASH1, 32)?;
    assert_eq!(store.get_part_unchunked(digest, 32, None).await?, "");
    assert_eq!(mock_client.actual_requests().count(), 1);
    let err = store
        .get_part_unchunked(digest, 33, None)
        .await
        .expect_err("read past the end");
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    Ok(())
}

/// A key that is not a digest does not name its size, so a refused range
/// asks S3 for it.
#[nativelink_test]
async fn get_part_at_the_end_of_a_named_object_asks_its_size() -> Result<(), Error> {
    let mock_client = StaticReplayClient::new(vec![
        invalid_range(),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header("content-length", "32")
                .body(SdkBody::empty())
                .unwrap(),
        ),
    ]);
    let store = get_part_store(&mock_client)?;
    assert_eq!(store.get_part_unchunked("named", 32, None).await?, "");
    let methods: Vec<_> = mock_client
        .actual_requests()
        .map(|request| request.method().to_string())
        .collect();
    assert_eq!(methods, vec!["GET", "HEAD"]);
    Ok(())
}

#[nativelink_test]
async fn has_with_results_on_zero_digests() -> Result<(), Error> {
    let digest = DigestInfo::new(Sha256::new().finalize().into(), 0);
    let keys = vec![digest.into()];
    let mut results = vec![None];

    let mock_client = StaticReplayClient::new(vec![]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    store.has_with_results(&keys, &mut results).await.unwrap();
    assert_eq!(results, vec![Some(0)]);

    Ok(())
}

#[nativelink_test]
async fn has_with_expired_result() -> Result<(), Error> {
    const CAS_ENTRY_SIZE: usize = 10;
    let mock_client = StaticReplayClient::new(vec![
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .header(header::CONTENT_LENGTH, "512")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:00 GMT")
                .body(SdkBody::empty())
                .unwrap(),
        ),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .header(header::CONTENT_LENGTH, "512")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:00 GMT")
                .body(SdkBody::empty())
                .unwrap(),
        ),
    ]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            common: CommonObjectSpec {
                consider_expired_after_s: 2 * 24 * 60 * 60, // 2 days.
                ..Default::default()
            },
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    // Time starts at 1970-01-01 00:00:00.
    let digest = DigestInfo::try_new(VALID_HASH1, CAS_ENTRY_SIZE).unwrap();
    {
        MockClock::advance(Duration::from_hours(24)); // 1 day.
        // Date is now 1970-01-02 00:00:00.
        let mut results = vec![None];
        store
            .has_with_results(&[digest.into()], &mut results)
            .await
            .unwrap();
        assert_eq!(results, vec![Some(512)]);
    }
    {
        MockClock::advance(Duration::from_hours(24)); // 1 day.
        // Date is now 1970-01-03 00:00:00.
        let mut results = vec![None];
        store
            .has_with_results(&[digest.into()], &mut results)
            .await
            .unwrap();
        // The result should be expired even though s3 says it's there.
        assert_eq!(results, vec![None]);
    }

    Ok(())
}

// Regression test for multipart upload chunk size calculation.
// Verifies that chunk_count calculation: (max_size / MIN_MULTIPART_SIZE).clamp(0, MAX_UPLOAD_PARTS - 1) + 1
// correctly handles files that result in the minimum chunk size being used.
#[nativelink_test]
async fn multipart_chunk_size_clamp_min() -> Result<(), Error> {
    // Same as in s3_store.
    const MIN_MULTIPART_SIZE: usize = 5 * 1024 * 1024; // 5mb.
    // Use 4 chunks to test chunk calculation without excessive memory allocation.
    const AC_ENTRY_SIZE: usize = MIN_MULTIPART_SIZE * 3 + 50;

    let mut send_data: Vec<u8> = Vec::with_capacity(AC_ENTRY_SIZE);
    for i in 0..send_data.capacity() {
        send_data.push(u8::try_from((i * 3) % 256).expect("modulo 256 always fits in u8"));
    }
    let digest = DigestInfo::try_new(VALID_HASH1, send_data.len())?;

    let mock_client = StaticReplayClient::new(vec![
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?uploads",
                    ))
                    .method("POST")
                    .body(SdkBody::empty())
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::from(
                        r#"
                        <InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
                          <UploadId>Dummy-uploadid</UploadId>
                        </InitiateMultipartUploadResult>"#
                            .as_bytes(),
                    ))
                    .unwrap(),
            ),
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=1&uploadId=Dummy-uploadid",
                    ))
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "5242880")
                    .body(SdkBody::from(&send_data[0..MIN_MULTIPART_SIZE]))
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::empty())
                    .unwrap(),
            ),
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=2&uploadId=Dummy-uploadid",
                    ))
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "5242880")
                    .body(SdkBody::from(&send_data[MIN_MULTIPART_SIZE..MIN_MULTIPART_SIZE * 2]))
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::empty())
                    .unwrap(),
            ),
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=3&uploadId=Dummy-uploadid",
                    ))
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "5242880")
                    .body(SdkBody::from(&send_data[MIN_MULTIPART_SIZE * 2..MIN_MULTIPART_SIZE * 3]))
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::empty())
                    .unwrap(),
            ),
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=4&uploadId=Dummy-uploadid",
                    ))
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "50")
                    .body(SdkBody::from(
                        &send_data[MIN_MULTIPART_SIZE * 3..MIN_MULTIPART_SIZE * 3 + 50],
                    ))
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::empty())
                    .unwrap(),
            ),
            ReplayEvent::new(
                http::Request::builder()
                    .uri(format!(
                        "https://{BUCKET_NAME}.s3.{REGION}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?uploadId=Dummy-uploadid",
                    ))
                    .method("POST")
                    .header("content-length", "255")
                    .body(SdkBody::from(concat!(
                        r#"<CompleteMultipartUpload xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#,
                        "<Part><PartNumber>1</PartNumber></Part>",
                        "<Part><PartNumber>2</PartNumber></Part>",
                        "<Part><PartNumber>3</PartNumber></Part>",
                        "<Part><PartNumber>4</PartNumber></Part>",
                        "</CompleteMultipartUpload>",
                    )))
                    .unwrap(),
                http::Response::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::from(concat!(
                        "<CompleteMultipartUploadResult>",
                        "</CompleteMultipartUploadResult>",
                    )))
                    .unwrap(),
            ),
        ]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(REGION))
        .http_client(mock_client.clone())
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = S3Store::new_with_client_and_jitter(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            ..Default::default()
        },
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;
    store
        .update_oneshot(digest, send_data.clone().into())
        .await
        .unwrap();
    mock_client.assert_requests_match(&[]);
    Ok(())
}

// ---------------------------------------------------------------------------
// Endpoint, addressing style and checksum behavior. These drive the store
// through `new_with_http_clients` so the SDK client is built from the spec,
// rather than handed in ready-made as the tests above do.
// ---------------------------------------------------------------------------

const CUSTOM_ENDPOINT: &str = "https://s3.example.com";

// Coerces the function item to a plain fn pointer matching the store type.
const NOW_FN: fn() -> MockInstantWrapped = MockInstantWrapped::default;

fn compatible_endpoint_spec(force_path_style: bool) -> ExperimentalAwsSpec {
    ExperimentalAwsSpec {
        region: REGION.to_string(),
        bucket: BUCKET_NAME.to_string(),
        endpoint: Some(CUSTOM_ENDPOINT.to_string()),
        force_path_style,
        access_key_id: Some("AKIDTEST".to_string()),
        secret_access_key: Some("SECRETTEST".to_string()),
        ..Default::default()
    }
}

async fn store_with(
    spec: &ExperimentalAwsSpec,
    mock: StaticReplayClient,
) -> Result<Arc<S3Store<fn() -> MockInstantWrapped>>, Error> {
    S3Store::new_with_http_clients(spec, mock.clone(), mock, NOW_FN).await
}

fn ok_replay_client() -> StaticReplayClient {
    StaticReplayClient::new(vec![ReplayEvent::new(
        http::Request::builder().body(SdkBody::empty()).unwrap(),
        http::Response::builder()
            .status(StatusCode::OK)
            .body(SdkBody::empty())
            .unwrap(),
    )])
}

#[nativelink_test]
async fn force_path_style_puts_the_bucket_in_the_path() -> Result<(), Error> {
    const DATA: &[u8] = b"hello-path-style";
    let mock = ok_replay_client();
    let store = store_with(&compatible_endpoint_spec(true), mock.clone()).await?;

    store
        .update_oneshot(
            DigestInfo::try_new(VALID_HASH1, DATA.len() as u64)?,
            DATA.into(),
        )
        .await?;

    let reqs: Vec<_> = mock.actual_requests().collect();
    assert_eq!(reqs.len(), 1, "expected exactly one PutObject request");
    let want_prefix = format!(
        "{CUSTOM_ENDPOINT}/{BUCKET_NAME}/{VALID_HASH1}-{}",
        DATA.len()
    );
    assert!(
        reqs[0].uri().starts_with(&want_prefix),
        "expected path-style URL starting with {want_prefix}, got {}",
        reqs[0].uri()
    );
    Ok(())
}

#[nativelink_test]
async fn endpoint_defaults_to_virtual_hosted_addressing() -> Result<(), Error> {
    const DATA: &[u8] = b"hello-virtual-hosted";
    let mock = ok_replay_client();
    let store = store_with(&compatible_endpoint_spec(false), mock.clone()).await?;

    store
        .update_oneshot(
            DigestInfo::try_new(VALID_HASH1, DATA.len() as u64)?,
            DATA.into(),
        )
        .await?;

    let reqs: Vec<_> = mock.actual_requests().collect();
    assert_eq!(reqs.len(), 1, "expected exactly one PutObject request");
    let want_prefix = format!(
        "https://{BUCKET_NAME}.s3.example.com/{VALID_HASH1}-{}",
        DATA.len()
    );
    assert!(
        reqs[0].uri().starts_with(&want_prefix),
        "expected virtual-hosted URL starting with {want_prefix}, got {}",
        reqs[0].uri()
    );
    Ok(())
}

#[nativelink_test]
async fn single_put_lets_the_sdk_own_the_checksum() -> Result<(), Error> {
    const DATA: &[u8] = b"hello-checksum";
    let mock = ok_replay_client();
    let store = store_with(&compatible_endpoint_spec(true), mock.clone()).await?;

    store
        .update_oneshot(
            DigestInfo::try_new(VALID_HASH1, DATA.len() as u64)?,
            DATA.into(),
        )
        .await?;

    let reqs: Vec<_> = mock.actual_requests().collect();
    assert_eq!(reqs.len(), 1, "expected exactly one PutObject request");
    let headers = reqs[0].headers();

    assert!(
        headers.get("x-amz-sdk-checksum-algorithm").is_some(),
        "expected the SDK to select a checksum algorithm"
    );
    let trailer = headers.get("x-amz-trailer").unwrap_or_default();
    assert!(
        trailer.starts_with("x-amz-checksum-"),
        "expected the SDK to append a checksum trailer, got {trailer:?}"
    );
    assert!(
        headers
            .iter()
            .all(|(name, _)| !name.starts_with("x-amz-checksum-")),
        "the store must not write a checksum header itself"
    );
    Ok(())
}

#[nativelink_test]
async fn incomplete_small_upload_never_sends_s3_put() -> Result<(), Error> {
    for payload in [
        Bytes::new(),
        Bytes::from_static(b"short"),
        Bytes::from(vec![9; 79]),
    ] {
        let mock = StaticReplayClient::new(vec![]);
        let store = store_with(&compatible_endpoint_spec(true), mock).await?;
        let (mut tx, rx) = make_buf_channel_pair();
        let send = async move {
            if !payload.is_empty() {
                tx.send(payload).await?;
            }
            tx.send_eof()
        };
        let key = DigestInfo::try_new(VALID_HASH1, 78)?;
        let (result, _) = tokio::join!(store.update(key, rx, UploadSizeInfo::ExactSize(78)), send);
        assert_eq!(result.unwrap_err().code, Code::InvalidArgument);
    }
    Ok(())
}

#[nativelink_test]
async fn empty_cas_upload_never_sends_s3_put() -> Result<(), Error> {
    for key in nativelink_store::cas_utils::ZERO_BYTE_DIGESTS {
        let store = store_with(
            &compatible_endpoint_spec(true),
            StaticReplayClient::new(vec![]),
        )
        .await?;
        store.update_oneshot(key, Bytes::new()).await?;
    }
    Ok(())
}

#[nativelink_test]
async fn incomplete_multipart_upload_aborts_before_s3_commit() -> Result<(), Error> {
    let mock = StaticReplayClient::new(vec![
        ReplayEvent::new(http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder().status(StatusCode::OK).body(SdkBody::from(
                "<InitiateMultipartUploadResult><UploadId>incomplete-upload</UploadId></InitiateMultipartUploadResult>"
            )).unwrap()),
        ReplayEvent::new(http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder().status(StatusCode::NO_CONTENT).body(SdkBody::empty()).unwrap()),
    ]);
    let store = store_with(&compatible_endpoint_spec(true), mock.clone()).await?;
    let (mut tx, rx) = make_buf_channel_pair();
    tx.send_eof()?;
    let result = store
        .update(
            DigestInfo::try_new(VALID_HASH1, 8 * 1024 * 1024)?,
            rx,
            UploadSizeInfo::ExactSize(8 * 1024 * 1024),
        )
        .await;
    assert_eq!(result.unwrap_err().code, Code::InvalidArgument);
    assert_eq!(answered(&mock, 2).await, vec!["POST", "DELETE"]);
    Ok(())
}

// A caller that does not know an upload's length announces the most it could
// be. The store's own advertised limit must be accepted, where `u64::MAX` is
// refused before any request is sent.
#[nativelink_test]
async fn update_accepts_its_advertised_max_upload_size() -> Result<(), Error> {
    const DATA: &[u8] = b"unknown-length";
    let digest = DigestInfo::try_new(VALID_HASH1, DATA.len() as u64)?;

    let refusing = store_with(
        &compatible_endpoint_spec(true),
        StaticReplayClient::new(vec![]),
    )
    .await?;
    let (mut tx, rx) = make_buf_channel_pair();
    tx.send(DATA.into()).await?;
    tx.send_eof()?;
    let result = refusing
        .update(digest, rx, UploadSizeInfo::MaxSize(u64::MAX))
        .await;
    assert_eq!(result.unwrap_err().code, Code::FailedPrecondition);

    let mock = StaticReplayClient::new(vec![
        ReplayEvent::new(http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder().status(StatusCode::OK).body(SdkBody::from(
                "<InitiateMultipartUploadResult><UploadId>advertised-max</UploadId></InitiateMultipartUploadResult>"
            )).unwrap()),
        ReplayEvent::new(http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder().status(StatusCode::OK).body(SdkBody::empty()).unwrap()),
        ReplayEvent::new(http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder().status(StatusCode::OK).body(SdkBody::from(
                "<CompleteMultipartUploadResult></CompleteMultipartUploadResult>"
            )).unwrap()),
    ]);
    let store = store_with(&compatible_endpoint_spec(true), mock.clone()).await?;
    let (mut tx, rx) = make_buf_channel_pair();
    tx.send(DATA.into()).await?;
    tx.send_eof()?;
    let uploaded = store
        .update(digest, rx, UploadSizeInfo::MaxSize(store.max_upload_size()))
        .await?;
    assert_eq!(uploaded, DATA.len() as u64);
    let methods: Vec<_> = mock
        .actual_requests()
        .map(|request| request.method().to_string())
        .collect();
    assert_eq!(methods, vec!["POST", "PUT", "POST"]);
    Ok(())
}

/// Holds every request until released, then answers it with a 404, and
/// records the most requests it ever held at once.
#[derive(Clone, Debug)]
struct InFlightCounter {
    in_flight: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    released: tokio::sync::watch::Receiver<bool>,
}

impl HttpConnector for InFlightCounter {
    fn call(&self, _request: HttpRequest) -> HttpConnectorFuture {
        let this = self.clone();
        HttpConnectorFuture::new(async move {
            let now = this.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            this.peak.fetch_max(now, Ordering::SeqCst);
            let mut released = this.released.clone();
            released.wait_for(|released| *released).await.unwrap();
            this.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(HttpResponse::new(
                aws_smithy_runtime_api::http::StatusCode::try_from(404).unwrap(),
                SdkBody::empty(),
            ))
        })
    }
}

impl HttpClient for InFlightCounter {
    fn http_connector(
        &self,
        _settings: &HttpConnectorSettings,
        _components: &RuntimeComponents,
    ) -> SharedHttpConnector {
        SharedHttpConnector::new(self.clone())
    }
}

/// Runs `calls` existence checks of `keys` keys each against one store at
/// once, lets their requests arrive until no more do, then answers them all.
/// Returns how many were held then, and the most ever held at once.
async fn existence_checks_in_flight(
    common: CommonObjectSpec,
    calls: usize,
    keys: usize,
) -> Result<(usize, usize), Error> {
    let (release, released) = tokio::sync::watch::channel(false);
    let client = InFlightCounter {
        in_flight: Arc::default(),
        peak: Arc::default(),
        released,
    };
    let store = S3Store::new_with_http_clients(
        &ExperimentalAwsSpec {
            region: REGION.to_string(),
            bucket: BUCKET_NAME.to_string(),
            access_key_id: Some("AKIDTEST".to_string()),
            secret_access_key: Some("SECRETTEST".to_string()),
            common,
            ..Default::default()
        },
        client.clone(),
        client.clone(),
        NOW_FN,
    )
    .await?;
    let checks: Vec<_> = (0..calls)
        .map(|call| {
            let store = Arc::clone(&store);
            spawn!("existence_checks_in_flight", async move {
                let keys: Vec<StoreKey<'static>> = (0..keys)
                    .map(|i| {
                        DigestInfo::try_new(&format!("{call:032x}{i:032x}"), 1).map(Into::into)
                    })
                    .collect::<Result<_, _>>()?;
                let mut results = vec![Some(1); keys.len()];
                store.has_with_results(&keys, &mut results).await?;
                assert!(results.iter().all(Option::is_none));
                Ok::<_, Error>(())
            })
        })
        .collect();

    let mut held = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = client.in_flight.load(Ordering::SeqCst);
        if now > 0 && now == held {
            break;
        }
        held = now;
    }
    release.send(true).unwrap();
    for check in checks {
        check.await.unwrap()?;
    }
    Ok((held, client.peak.load(Ordering::SeqCst)))
}

// Every key of a FindMissingBlobs reaches the bucket as a HEAD, and each one
// in flight holds a request (and over HTTP/1.1 a connection). A request
// naming 100,000 inputs must not send them all at once.
#[nativelink_test]
async fn has_with_results_bounds_requests_in_flight() -> Result<(), Error> {
    let (held, peak) = existence_checks_in_flight(CommonObjectSpec::default(), 1, 2_000).await?;
    assert!(
        held > 1 && peak <= 256,
        "{peak} existence checks were in flight at once"
    );
    Ok(())
}

// The bound above is per call. `max_concurrent_requests` holds for the
// store, however many FindMissingBlobs arrive together.
#[nativelink_test]
async fn max_concurrent_requests_bounds_existence_checks_across_calls() -> Result<(), Error> {
    const LIMIT: usize = 8;
    let (held, peak) = existence_checks_in_flight(
        CommonObjectSpec {
            max_concurrent_requests: LIMIT,
            max_concurrent_reads: 1,
            ..Default::default()
        },
        4,
        100,
    )
    .await?;
    assert_eq!(
        (held, peak),
        (LIMIT, LIMIT),
        "existence checks in flight with max_concurrent_requests {LIMIT}"
    );
    Ok(())
}

// A download holds its request permit while its body streams, so without a
// smaller read limit downloads could take every permit.
#[nativelink_test]
async fn max_concurrent_requests_needs_a_smaller_read_limit() -> Result<(), Error> {
    let spec = |max_concurrent_reads| ExperimentalAwsSpec {
        common: CommonObjectSpec {
            max_concurrent_reads,
            max_concurrent_requests: 4,
            ..Default::default()
        },
        ..compatible_endpoint_spec(false)
    };
    for reads in [0, 4, 5] {
        let err = store_with(&spec(reads), ok_replay_client())
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::InvalidArgument, "reads {reads}: {err:?}");
        assert!(
            format!("{err:?}").contains("needs max_concurrent_reads between 1 and 3"),
            "reads {reads}: {err:?}"
        );
    }
    store_with(&spec(3), ok_replay_client()).await?;
    Ok(())
}

/// The methods `mock` answered, once `n` are in or the other tasks have
/// had their turns: a failed upload's abort runs on a task of its own.
async fn answered(mock: &StaticReplayClient, n: usize) -> Vec<String> {
    for _ in 0..1_000 {
        if mock.actual_requests().count() >= n {
            break;
        }
        tokio::task::yield_now().await;
    }
    mock.actual_requests()
        .map(|request| request.method().to_string())
        .collect()
}

/// A failed multipart upload whose abort fails once, the store retrying
/// after 10 s, and a second abort that succeeds or finds the upload gone.
async fn upload_failing_with_abort_answers(
    first_abort: http::Response<SdkBody>,
    second_abort: http::Response<SdkBody>,
) -> Result<(StaticReplayClient, Result<u64, Error>), Error> {
    use nativelink_config::stores::Retry;
    let mock = StaticReplayClient::new(vec![
        ReplayEvent::new(http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder().status(StatusCode::OK).body(SdkBody::from(
                "<InitiateMultipartUploadResult><UploadId>abort-retried</UploadId></InitiateMultipartUploadResult>"
            )).unwrap()),
        ReplayEvent::new(http::Request::builder().body(SdkBody::empty()).unwrap(), first_abort),
        ReplayEvent::new(http::Request::builder().body(SdkBody::empty()).unwrap(), second_abort),
    ]);
    let mut spec = compatible_endpoint_spec(true);
    spec.common.retry = Retry {
        max_retries: 2,
        delay: 10.0,
        jitter: 0.0,
        ..Default::default()
    };
    let store = store_with(&spec, mock.clone()).await?;
    let (mut tx, rx) = make_buf_channel_pair();
    tx.send_eof()?;
    let result = store
        .update(
            DigestInfo::try_new(VALID_HASH1, 8 * 1024 * 1024)?,
            rx,
            UploadSizeInfo::ExactSize(8 * 1024 * 1024),
        )
        .await;
    Ok((mock, result))
}

fn no_content() -> http::Response<SdkBody> {
    http::Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(SdkBody::empty())
        .unwrap()
}

/// A failed multipart upload returns its error at once; aborting it is
/// retried on a task of its own.
#[nativelink_test(start_paused = true)]
async fn a_failed_upload_returns_before_its_abort_is_retried() -> Result<(), Error> {
    let start = tokio::time::Instant::now();
    let (mock, result) = upload_failing_with_abort_answers(
        http::Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(SdkBody::empty())
            .unwrap(),
        no_content(),
    )
    .await?;
    assert_eq!(result.unwrap_err().code, Code::InvalidArgument);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "the upload waited {:?} for its abort",
        start.elapsed()
    );
    tokio::time::sleep(Duration::from_mins(1)).await;
    assert_eq!(answered(&mock, 3).await, vec!["POST", "DELETE", "DELETE"]);
    Ok(())
}

/// An abort that finds the upload gone does not ask again.
#[nativelink_test(start_paused = true)]
async fn an_abort_that_finds_the_upload_gone_is_not_retried() -> Result<(), Error> {
    let (mock, result) = upload_failing_with_abort_answers(
        http::Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(SdkBody::from(
                "<Error><Code>NoSuchUpload</Code><Message>The specified upload does not exist.</Message></Error>",
            ))
            .unwrap(),
        no_content(),
    )
    .await?;
    assert!(result.is_err());
    tokio::time::sleep(Duration::from_mins(1)).await;
    assert_eq!(answered(&mock, 3).await, vec!["POST", "DELETE"]);
    Ok(())
}

fn slow_down() -> ReplayEvent {
    ReplayEvent::new(
        http::Request::builder().body(SdkBody::empty()).unwrap(),
        http::Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .body(SdkBody::from(
                "<Error><Code>SlowDown</Code><Message>Please reduce your request rate.</Message></Error>",
            ))
            .unwrap(),
    )
}

fn head_ok() -> ReplayEvent {
    ReplayEvent::new(
        http::Request::builder().body(SdkBody::empty()).unwrap(),
        http::Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, "512")
            .body(SdkBody::empty())
            .unwrap(),
    )
}

// With `retry` configured the store owns retries: one request per store
// attempt, so two throttled responses exhaust `max_retries: 1`.
#[nativelink_test]
async fn sdk_does_not_retry_under_the_store_retrier() -> Result<(), Error> {
    let mock = StaticReplayClient::new(vec![slow_down(), slow_down(), head_ok()]);
    let spec = ExperimentalAwsSpec {
        common: CommonObjectSpec {
            retry: nativelink_config::stores::Retry {
                max_retries: 1,
                delay: 0.,
                jitter: 0.,
                ..Default::default()
            },
            ..Default::default()
        },
        ..compatible_endpoint_spec(true)
    };
    let store = store_with(&spec, mock.clone()).await?;

    let result = store.has(DigestInfo::try_new(VALID_HASH1, 512)?).await;

    assert_eq!(mock.actual_requests().count(), 2, "result: {result:?}");
    assert!(
        result.is_err(),
        "expected the throttled HEAD to fail, got {result:?}"
    );
    Ok(())
}

// Without `retry` the SDK's own retries stay in place.
#[nativelink_test]
async fn sdk_retries_when_store_retry_is_unset() -> Result<(), Error> {
    let mock = StaticReplayClient::new(vec![slow_down(), head_ok()]);
    let store = store_with(&compatible_endpoint_spec(true), mock.clone()).await?;

    let result = store.has(DigestInfo::try_new(VALID_HASH1, 512)?).await;

    assert_eq!(mock.actual_requests().count(), 2, "result: {result:?}");
    assert_eq!(result, Ok(Some(512)));
    Ok(())
}

async fn wait_for_requests(mock: &StaticReplayClient, count: usize) {
    for _ in 0..1_000 {
        if mock.actual_requests().count() >= count {
            return;
        }
        tokio::task::yield_now().await;
    }
}

fn copy_ok(last_modified_iso: &'static str) -> ReplayEvent {
    ReplayEvent::new(
        http::Request::builder().body(SdkBody::empty()).unwrap(),
        http::Response::builder()
            .status(StatusCode::OK)
            .body(SdkBody::from(format!(
                "<CopyObjectResult><LastModified>{last_modified_iso}</LastModified><ETag>\"new-etag\"</ETag></CopyObjectResult>"
            )))
            .unwrap(),
    )
}

#[nativelink_test]
async fn access_refresh_copies_old_object_on_has_and_suppresses_repeat() -> Result<(), Error> {
    MockClock::advance(Duration::from_secs(100));
    let mock = StaticReplayClient::new(vec![
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, "512")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:10 GMT")
                .header("x-amz-meta-custom", "keep")
                .body(SdkBody::empty())
                .unwrap(),
        ),
        copy_ok("1970-01-01T00:01:40.000Z"),
        // Second HEAD returns the old timestamp, but the local fresh_until
        // cache suppresses scheduling a duplicate copy.
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, "512")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:10 GMT")
                .body(SdkBody::empty())
                .unwrap(),
        ),
    ]);
    let spec = ExperimentalAwsSpec {
        bucket: BUCKET_NAME.to_string(),
        common: CommonObjectSpec {
            refresh_after_s: 30,
            refresh_requests_per_second: Some(100),
            ..Default::default()
        },
        ..Default::default()
    };
    let s3_client = aws_sdk_s3::Client::from_conf(
        Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::from_static(REGION))
            .http_client(mock.clone())
            .build(),
    );
    let store = S3Store::new_with_client_and_jitter(
        &spec,
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    let key = StoreKey::new_str("cas/blob");
    assert_eq!(store.has(key.borrow()).await?, Some(512));
    wait_for_requests(&mock, 2).await;

    let requests: Vec<_> = mock.actual_requests().collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method(), "HEAD");
    assert_eq!(requests[1].method(), "PUT");
    assert_eq!(
        requests[1].headers().get("x-amz-copy-source"),
        Some("/dummy-bucket-name/cas/blob")
    );
    assert_eq!(
        requests[1].headers().get("x-amz-metadata-directive"),
        Some("REPLACE")
    );
    assert_eq!(
        requests[1].headers().get("x-amz-meta-custom"),
        Some("keep")
    );

    assert_eq!(store.has(key).await?, Some(512));
    tokio::task::yield_now().await;
    assert_eq!(mock.actual_requests().count(), 3);
    Ok(())
}

#[nativelink_test]
async fn access_refresh_copies_old_object_on_get_and_skips_expired() -> Result<(), Error> {
    MockClock::advance(Duration::from_secs(100));
    let mock = StaticReplayClient::new(vec![
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_LENGTH, "4")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:50 GMT")
                .body(SdkBody::from("data"))
                .unwrap(),
        ),
        copy_ok("1970-01-01T00:01:40.000Z"),
        // Expired object (last_modified=10, consider_expired_after_s=80, now=100):
        // get_part still streams bytes, but no refresh copy is scheduled.
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_LENGTH, "4")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:10 GMT")
                .body(SdkBody::from("aged"))
                .unwrap(),
        ),
    ]);
    let spec = ExperimentalAwsSpec {
        bucket: BUCKET_NAME.to_string(),
        common: CommonObjectSpec {
            consider_expired_after_s: 80,
            refresh_after_s: 30,
            refresh_requests_per_second: Some(100),
            ..Default::default()
        },
        ..Default::default()
    };
    let s3_client = aws_sdk_s3::Client::from_conf(
        Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::from_static(REGION))
            .http_client(mock.clone())
            .build(),
    );
    let store = S3Store::new_with_client_and_jitter(
        &spec,
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    assert_eq!(
        store
            .get_part_unchunked(StoreKey::new_str("live"), 0, Some(4))
            .await?,
        "data"
    );
    wait_for_requests(&mock, 2).await;
    assert_eq!(mock.actual_requests().count(), 2);

    assert_eq!(
        store
            .get_part_unchunked(StoreKey::new_str("expired"), 0, Some(4))
            .await?,
        "aged"
    );
    tokio::task::yield_now().await;
    assert_eq!(mock.actual_requests().count(), 3);
    Ok(())
}

#[nativelink_test]
async fn access_refresh_412_conflict_verifies_concurrent_refresh_with_head() -> Result<(), Error> {
    MockClock::advance(Duration::from_secs(100));
    let mock = StaticReplayClient::new(vec![
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, "16")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:10 GMT")
                .body(SdkBody::empty())
                .unwrap(),
        ),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::PRECONDITION_FAILED)
                .body(SdkBody::from(
                    "<Error><Code>PreconditionFailed</Code></Error>",
                ))
                .unwrap(),
        ),
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, "16")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:01:35 GMT")
                .body(SdkBody::empty())
                .unwrap(),
        ),
    ]);
    let spec = ExperimentalAwsSpec {
        bucket: BUCKET_NAME.to_string(),
        common: CommonObjectSpec {
            refresh_after_s: 30,
            refresh_requests_per_second: Some(100),
            ..Default::default()
        },
        ..Default::default()
    };
    let s3_client = aws_sdk_s3::Client::from_conf(
        Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::from_static(REGION))
            .http_client(mock.clone())
            .build(),
    );
    let store = S3Store::new_with_client_and_jitter(
        &spec,
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    assert_eq!(store.has(StoreKey::new_str("raced")).await?, Some(16));
    wait_for_requests(&mock, 3).await;
    let requests: Vec<_> = mock.actual_requests().collect();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method(), "HEAD");
    assert_eq!(requests[1].method(), "PUT");
    assert_eq!(requests[2].method(), "HEAD");
    Ok(())
}

#[nativelink_test]
async fn access_refresh_skips_unsupported_object_preconditions() -> Result<(), Error> {
    MockClock::advance(Duration::from_secs(100));
    let mock = StaticReplayClient::new(vec![
        // Versioned object.
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, "16")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:10 GMT")
                .header("x-amz-version-id", "v1")
                .body(SdkBody::empty())
                .unwrap(),
        ),
        // Non-STANDARD storage class.
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, "16")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:10 GMT")
                .header("x-amz-storage-class", "GLACIER")
                .body(SdkBody::empty())
                .unwrap(),
        ),
        // KMS-encrypted object.
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, "16")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:10 GMT")
                .header("x-amz-server-side-encryption", "aws:kms")
                .body(SdkBody::empty())
                .unwrap(),
        ),
        // Object larger than 5 GiB single-request CopyObject limit.
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, "6000000000")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 1970 00:00:10 GMT")
                .body(SdkBody::empty())
                .unwrap(),
        ),
    ]);
    let spec = ExperimentalAwsSpec {
        bucket: BUCKET_NAME.to_string(),
        common: CommonObjectSpec {
            refresh_after_s: 30,
            refresh_requests_per_second: Some(100),
            ..Default::default()
        },
        ..Default::default()
    };
    let s3_client = aws_sdk_s3::Client::from_conf(
        Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::from_static(REGION))
            .http_client(mock.clone())
            .build(),
    );
    let store = S3Store::new_with_client_and_jitter(
        &spec,
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    for key in ["versioned", "glacier", "kms", "oversized"] {
        assert!(store.has(StoreKey::new_str(key)).await?.is_some());
    }
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(mock.actual_requests().count(), 4);
    Ok(())
}
