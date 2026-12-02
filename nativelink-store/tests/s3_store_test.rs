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

use core::time::Duration;
use std::sync::Arc;

use aws_sdk_s3::config::{BehaviorVersion, Builder, Region};
use aws_sdk_s3::primitives::ByteStream;
use aws_smithy_http_client::test_util::{ReplayEvent, StaticReplayClient};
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
use nativelink_store::s3_store::{S3Store, multipart_part_size};
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::channel_body_for_tests::ChannelBody;
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::spawn;
use nativelink_util::store_trait::{StoreDriver, StoreLike, UploadSizeInfo};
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
        .get_part_unchunked_unverified(DigestInfo::try_new(VALID_HASH1, AC_ENTRY_SIZE)?, 0, None)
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
        .get_part_unchunked_unverified(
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

    let digest = DigestInfo::try_new(VALID_HASH1, 0).unwrap();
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
    let invalid_range = || {
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .body(SdkBody::from(
                    "<Error><Code>InvalidRange</Code><Message>The requested range is not satisfiable</Message></Error>",
                ))
                .unwrap(),
        )
    };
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
// Verifies that an upload small enough for parts of the minimum size is sent
// in parts of exactly that size.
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
    // 10,000 parts of 5 GiB: the most a multipart upload can hold.
    const LARGEST_MULTIPART_UPLOAD: u64 = 10_000 * 5 * 1024 * 1024 * 1024;
    let digest = DigestInfo::try_new(VALID_HASH1, DATA.len() as u64)?;

    let refused = StaticReplayClient::new(vec![]);
    let refusing = store_with(&compatible_endpoint_spec(true), refused.clone()).await?;
    for size in [
        refusing.max_upload_size() + 1,
        LARGEST_MULTIPART_UPLOAD + 1,
        u64::MAX,
    ] {
        for upload_size in [
            UploadSizeInfo::ExactSize(size),
            UploadSizeInfo::MaxSize(size),
        ] {
            let (mut tx, rx) = make_buf_channel_pair();
            tx.send(DATA.into()).await?;
            tx.send_eof()?;
            let result = refusing.update(digest, rx, upload_size).await;
            assert_eq!(
                result.unwrap_err().code,
                Code::FailedPrecondition,
                "{upload_size:?}"
            );
        }
    }
    assert_eq!(refused.actual_requests().count(), 0);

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

// ---------------------------------------------------------------------------
// The multipart plan past 10,000 parts of the minimum size, and the largest
// upload. Sizes this large are only declared: each stream is a few parts long.
// ---------------------------------------------------------------------------

const MIB: u64 = 1024 * 1024;
// Same as in s3_store.
const MAX_PARTS: u64 = 10_000;
// One byte past 10,000 parts of the minimum size: the part size has to grow,
// or the upload needs more parts than the part limit.
const PAST_MIN_PART_UPLOADS: u64 = MAX_PARTS * 5 * MIB + 1;

// The part size is rounded up to a whole MiB, so the parts of any upload the
// store accepts number at most 10,000. Rounded down, almost every size over
// 10,000 parts of the minimum size was planned as 10,001 parts.
#[nativelink_test]
async fn multipart_part_size_keeps_every_upload_within_the_part_limit() -> Result<(), Error> {
    // Same as in s3_store.
    const MIN_PART_SIZE: u64 = 5 * MIB;
    const MAX_PART_SIZE: u64 = 5 * GIB;
    // The largest upload that fits in parts of the minimum size.
    const LAST_MIN_PART_UPLOAD: u64 = MAX_PARTS * MIN_PART_SIZE;
    const GIB: u64 = 1024 * MIB;

    let max_upload_size = store_with(
        &compatible_endpoint_spec(true),
        StaticReplayClient::new(vec![]),
    )
    .await?
    .max_upload_size();

    for size in [
        0,
        1,
        MIN_PART_SIZE - 1,
        MIN_PART_SIZE,
        MIN_PART_SIZE + 1,
        LAST_MIN_PART_UPLOAD - 1,
        LAST_MIN_PART_UPLOAD,
    ] {
        assert_eq!(multipart_part_size(size), MIN_PART_SIZE, "size {size}");
    }
    assert_eq!(
        multipart_part_size(LAST_MIN_PART_UPLOAD + 1),
        MIN_PART_SIZE + MIB
    );

    for size in [
        LAST_MIN_PART_UPLOAD + 1,
        LAST_MIN_PART_UPLOAD + MAX_PARTS,
        LAST_MIN_PART_UPLOAD + MAX_PARTS + 1,
        60 * GIB,
        1024 * GIB,
        5 * 1024 * GIB,
        max_upload_size - 1,
        max_upload_size,
    ] {
        let part_size = multipart_part_size(size);
        assert!(
            (MIN_PART_SIZE..=MAX_PART_SIZE).contains(&part_size) && part_size.is_multiple_of(MIB),
            "size {size}: part size {part_size} is not a whole MiB that S3 accepts"
        );
        assert!(
            size.div_ceil(part_size) <= MAX_PARTS,
            "size {size}: {} parts of {part_size} bytes",
            size.div_ceil(part_size)
        );
        assert!(
            size.div_ceil(part_size - MIB) > MAX_PARTS,
            "size {size}: parts one MiB smaller than {part_size} would fit the part limit"
        );
    }

    // 10,000 parts of the largest size are the most the plan can hold, and
    // the store's own maximum is within that. One byte more does not fit:
    // the part size stops at the largest part.
    let largest_plan = MAX_PARTS * MAX_PART_SIZE;
    assert_eq!(multipart_part_size(largest_plan), MAX_PART_SIZE);
    assert!(max_upload_size <= largest_plan);
    for size in [largest_plan + 1, u64::MAX] {
        assert_eq!(multipart_part_size(size), MAX_PART_SIZE, "size {size}");
        assert!(size.div_ceil(MAX_PART_SIZE) > MAX_PARTS, "size {size}");
    }
    Ok(())
}

// Answers the start of one multipart upload, `parts` parts and its end.
fn multipart_replay_client(parts: usize) -> StaticReplayClient {
    let event = |body: &'static str| {
        ReplayEvent::new(
            http::Request::builder().body(SdkBody::empty()).unwrap(),
            http::Response::builder()
                .status(StatusCode::OK)
                .body(SdkBody::from(body))
                .unwrap(),
        )
    };
    let mut events = vec![event(
        "<InitiateMultipartUploadResult><UploadId>large-plan</UploadId></InitiateMultipartUploadResult>",
    )];
    events.extend((0..parts).map(|_| event("")));
    events.push(event(
        "<CompleteMultipartUploadResult></CompleteMultipartUploadResult>",
    ));
    StaticReplayClient::new(events)
}

// The sizes of the parts the store sent, largest first: parts go out
// concurrently, so their order on the wire is not fixed.
fn uploaded_part_sizes(mock: &StaticReplayClient) -> Vec<u64> {
    let mut sizes: Vec<u64> = mock
        .actual_requests()
        .filter(|request| request.method() == "PUT")
        .map(|request| {
            request
                .headers()
                .get("content-length")
                .expect("an uploaded part states its length")
                .parse()
                .expect("a numeric content-length")
        })
        .collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    sizes
}

// End to end at the smallest size the rounded-down plan could not finish,
// declared as a ceiling.
#[nativelink_test]
async fn multipart_upload_past_the_minimum_part_size_stays_within_the_part_limit()
-> Result<(), Error> {
    const SENT: u64 = 6 * MIB + 50;

    let mock = multipart_replay_client(2);
    let store = store_with(&compatible_endpoint_spec(true), mock.clone()).await?;
    let (mut tx, rx) = make_buf_channel_pair();
    tx.send(Bytes::from(vec![7; usize::try_from(SENT).unwrap()]))
        .await?;
    tx.send_eof()?;
    let uploaded = store
        .update(
            DigestInfo::try_new(VALID_HASH1, PAST_MIN_PART_UPLOADS)?,
            rx,
            UploadSizeInfo::MaxSize(PAST_MIN_PART_UPLOADS),
        )
        .await?;
    assert_eq!(uploaded, SENT);
    // 10,000 parts of 5 MiB cannot hold the declared size; of 6 MiB they can.
    assert_eq!(uploaded_part_sizes(&mock), [6 * MIB, 50]);
    Ok(())
}

// The same size declared as exact, which takes its own way into `update`.
// Sending all of it would move 48.8 GiB, so the stream ends after two parts
// and a tail: the parts already sent show the plan, and the short upload is
// refused and aborted, not completed.
#[nativelink_test]
async fn exact_size_upload_past_the_minimum_part_size_plans_the_same_parts() -> Result<(), Error> {
    const SENT: u64 = 2 * 6 * MIB + 50;

    let mock = multipart_replay_client(3);
    let store = store_with(&compatible_endpoint_spec(true), mock.clone()).await?;
    let (mut tx, rx) = make_buf_channel_pair();
    tx.send(Bytes::from(vec![7; usize::try_from(SENT).unwrap()]))
        .await?;
    tx.send_eof()?;
    let result = store
        .update(
            DigestInfo::try_new(VALID_HASH1, PAST_MIN_PART_UPLOADS)?,
            rx,
            UploadSizeInfo::ExactSize(PAST_MIN_PART_UPLOADS),
        )
        .await;
    assert_eq!(result.unwrap_err().code, Code::InvalidArgument);
    assert_eq!(uploaded_part_sizes(&mock), [6 * MIB, 6 * MIB, 50]);
    assert_eq!(
        answered(&mock, 5).await,
        vec!["POST", "PUT", "PUT", "PUT", "DELETE"]
    );
    Ok(())
}

/// How the first scripted response body of an S3 read goes wrong.
#[derive(Clone, Copy, Debug)]
enum BodyFault {
    /// It fails after this many bytes.
    ErrorAfter(usize),
    /// It ends cleanly after this many bytes, short of its length.
    CloseAfter(usize),
}

/// A 200 response for `data` whose body sends `sent` bytes of it and then
/// fails or, with `fails` false, ends.
fn s3_body(data: &Bytes, sent: usize, fails: bool) -> http::Response<SdkBody> {
    let mut frames: Vec<Result<Frame<Bytes>, std::io::Error>> = Vec::new();
    if sent > 0 {
        frames.push(Ok(Frame::data(data.slice(..sent))));
    }
    if fails {
        frames.push(Err(std::io::Error::other("connection reset")));
    }
    http::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, data.len().to_string())
        .body(SdkBody::from_body_1_x(http_body_util::StreamBody::new(
            futures::stream::iter(frames),
        )))
        .unwrap()
}

/// A read whose response body fails or ends early is retried from the byte
/// it stopped at, as many times as the store retries, and returns the
/// object's exact bytes; one fault more and it fails with a retryable code,
/// having passed on only a prefix.
#[nativelink_test]
async fn get_part_resumes_after_a_body_that_fails_or_ends_early() -> Result<(), Error> {
    const RETRIES: usize = 3;
    for size in [1, 5 * 1024 * 1024, 5 * 1024 * 1024 + 1] {
        let data: Bytes = (0..size).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let mut faults = vec![BodyFault::ErrorAfter(0)];
        for n in [1, size / 2, size - 1] {
            if n > 0 && n < size {
                faults.push(BodyFault::ErrorAfter(n));
                faults.push(BodyFault::CloseAfter(n));
            }
        }
        for fault in faults {
            for injected in [RETRIES - 1, RETRIES, RETRIES + 1] {
                let case = format!("size {size}, {fault:?} x{injected}");
                let (first_sent, first_fails) = match fault {
                    BodyFault::ErrorAfter(n) => (n, true),
                    BodyFault::CloseAfter(n) => (n, false),
                };
                // The first response stops after `first_sent` bytes; the
                // later faulty ones fail before their first byte.
                let rest = data.slice(first_sent..);
                let request = || http::Request::builder().body(SdkBody::empty()).unwrap();
                let mut events = vec![ReplayEvent::new(
                    request(),
                    s3_body(&data, first_sent, first_fails),
                )];
                for _ in 1..injected {
                    events.push(ReplayEvent::new(request(), s3_body(&rest, 0, true)));
                }
                events.push(ReplayEvent::new(
                    request(),
                    s3_body(&rest, rest.len(), false),
                ));
                let mock_client = StaticReplayClient::new(events);
                let test_config = Builder::new()
                    .behavior_version(BehaviorVersion::latest())
                    .region(Region::from_static(REGION))
                    .http_client(mock_client.clone())
                    .build();
                let store = S3Store::new_with_client_and_jitter(
                    &ExperimentalAwsSpec {
                        bucket: BUCKET_NAME.to_string(),
                        common: CommonObjectSpec {
                            retry: nativelink_config::stores::Retry {
                                max_retries: RETRIES,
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
                    MockInstantWrapped::default,
                )?;
                let digest = DigestInfo::try_new(VALID_HASH1, size as u64)?;
                let (tx, mut rx) = make_buf_channel_pair();
                let received = async {
                    let mut received = Vec::new();
                    while let Ok(chunk) = rx.recv().await {
                        if chunk.is_empty() {
                            break;
                        }
                        received.extend_from_slice(&chunk);
                    }
                    received
                };
                let (result, received) = join!(store.get_part(digest, tx, 0, None), received);
                let ranges: Vec<String> = mock_client
                    .actual_requests()
                    .map(|request| {
                        request
                            .headers()
                            .get("range")
                            .unwrap_or_default()
                            .to_string()
                    })
                    .collect();
                for (attempt, range) in ranges.iter().enumerate() {
                    let from = if attempt == 0 { 0 } else { first_sent };
                    assert_eq!(range, &format!("bytes={from}-"), "{case}: {ranges:?}");
                }
                if injected <= RETRIES {
                    result.map_err(|err| err.append(case.clone()))?;
                    assert!(received == data, "{case}: the bytes differ");
                } else {
                    let err = result.expect_err(&case);
                    assert!(
                        matches!(err.code, Code::Aborted | Code::Unavailable),
                        "{case}: {err:?}"
                    );
                    assert!(data.starts_with(&received), "{case}: not a prefix");
                }
            }
        }
    }
    Ok(())
}

/// Answers every request after `hold`, counting how many it answers at once.
#[derive(Debug, Clone, Default)]
struct CountingClient {
    in_flight: Arc<core::sync::atomic::AtomicUsize>,
    max_in_flight: Arc<core::sync::atomic::AtomicUsize>,
}

impl aws_smithy_runtime_api::client::http::HttpConnector for CountingClient {
    fn call(
        &self,
        request: aws_smithy_runtime_api::client::orchestrator::HttpRequest,
    ) -> aws_smithy_runtime_api::client::http::HttpConnectorFuture {
        use core::sync::atomic::Ordering;
        let this = self.clone();
        let is_get = request.method() == "GET";
        aws_smithy_runtime_api::client::http::HttpConnectorFuture::new(async move {
            let now = this.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            this.max_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(10)).await;
            this.in_flight.fetch_sub(1, Ordering::SeqCst);
            let body = if is_get {
                SdkBody::from(vec![1u8; 100])
            } else {
                SdkBody::empty()
            };
            let response = http::Response::builder()
                .header(header::CONTENT_LENGTH, "100")
                .body(body)
                .unwrap();
            Ok(aws_smithy_runtime_api::http::Response::try_from(response).unwrap())
        })
    }
}

impl aws_smithy_runtime_api::client::http::HttpClient for CountingClient {
    fn http_connector(
        &self,
        _settings: &aws_smithy_runtime_api::client::http::HttpConnectorSettings,
        _components: &aws_smithy_runtime_api::client::runtime_components::RuntimeComponents,
    ) -> aws_smithy_runtime_api::client::http::SharedHttpConnector {
        aws_smithy_runtime_api::client::http::SharedHttpConnector::new(self.clone())
    }
}

/// Existence checks and downloads draw on the process's pools: at most the
/// request pool in flight, and at most the download cap of them downloads.
#[nativelink_test(start_paused = true)]
async fn requests_and_downloads_take_the_process_pools() -> Result<(), Error> {
    use core::sync::atomic::Ordering;

    use nativelink_util::admission::ObjectStorePools;
    for (gets, expected) in [(false, 4), (true, 2)] {
        let client = CountingClient::default();
        let config = Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::from_static(REGION))
            .http_client(client.clone())
            .build();
        let store = S3Store::new_with_pools(
            &ExperimentalAwsSpec {
                bucket: BUCKET_NAME.to_string(),
                ..Default::default()
            },
            aws_sdk_s3::Client::from_conf(config),
            Arc::new(move |_delay| Duration::from_secs(0)),
            MockInstantWrapped::default,
            ObjectStorePools::new("s3", 4, 2, false),
        )?;
        let requests = futures::future::join_all((0..20).map(|i| {
            let store = Arc::clone(&store);
            async move {
                let digest = DigestInfo::try_new(&format!("{i:064x}"), 100)?;
                if gets {
                    store.get_part_unchunked(digest, 0, None).await.map(|_| ())
                } else {
                    store.has(digest).await.map(|_| ())
                }
            }
        }));
        for result in requests.await {
            result?;
        }
        assert_eq!(
            client.max_in_flight.load(Ordering::SeqCst),
            expected,
            "downloads: {gets}"
        );
    }
    Ok(())
}

/// A failed connection is retried by the store alone: one attempt per store
/// retry, not one per retry of each layer below it multiplied together.
#[nativelink_test]
async fn a_failed_connection_is_tried_once_per_store_attempt() -> Result<(), Error> {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use nativelink_config::stores::Retry;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    let _endpoint = spawn!("s3_endpoint_that_hangs_up", async move {
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    let store = S3Store::new(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            region: REGION.to_string(),
            endpoint: Some(endpoint),
            force_path_style: true,
            access_key_id: Some("id".to_string()),
            secret_access_key: Some("secret".to_string()),
            common: CommonObjectSpec {
                insecure_allow_http: true,
                retry: Retry {
                    max_retries: 2,
                    delay: 0.0,
                    jitter: 0.0,
                    ..Default::default()
                },
                ..Default::default()
            },
        },
        MockInstantWrapped::default,
    )
    .await?;
    let digest = DigestInfo::try_new(VALID_HASH1, 100)?;
    assert!(store.has(digest).await.is_err());
    assert_eq!(accepted.load(Ordering::SeqCst), 3);
    Ok(())
}

/// A store without a `retry` block keeps the SDK's three attempts: the SDK
/// gives its own up only when the store retries.
#[nativelink_test]
async fn a_store_without_a_retry_block_keeps_the_sdk_attempts() -> Result<(), Error> {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    let _endpoint = spawn!("s3_endpoint_that_hangs_up", async move {
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    let store = S3Store::new(
        &ExperimentalAwsSpec {
            bucket: BUCKET_NAME.to_string(),
            region: REGION.to_string(),
            endpoint: Some(endpoint),
            force_path_style: true,
            access_key_id: Some("id".to_string()),
            secret_access_key: Some("secret".to_string()),
            common: CommonObjectSpec {
                insecure_allow_http: true,
                ..Default::default()
            },
        },
        MockInstantWrapped::default,
    )
    .await?;
    assert!(
        store
            .has(DigestInfo::try_new(VALID_HASH1, 100)?)
            .await
            .is_err()
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 3);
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
