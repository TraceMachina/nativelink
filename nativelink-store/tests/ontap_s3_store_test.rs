// Copyright 2025 Trace Machina, Inc. All rights reserved.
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
use aws_smithy_http_client::test_util::{ReplayEvent, StaticReplayClient};
use aws_smithy_types::body::SdkBody;
use bytes::{BufMut, Bytes, BytesMut};
use futures::join;
use http::header;
use http::status::StatusCode;
use http_body::Frame;
use mock_instant::thread_local::MockClock;
use nativelink_config::stores::{CommonObjectSpec, ExperimentalOntapS3Spec};
use nativelink_error::{Code, Error, ResultExt, make_input_err};
use nativelink_macro::nativelink_test;
use nativelink_store::ontap_s3_store::OntapS3Store;
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::channel_body_for_tests::ChannelBody;
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::spawn;
use nativelink_util::store_trait::{Store, StoreDriver, StoreLike, UploadSizeInfo};
use pretty_assertions::assert_eq;
use sha2::{Digest, Sha256};

const BUCKET_NAME: &str = "dummy-bucket-name";
const VALID_HASH1: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";
const VSERVER_NAME: &str = "testvserver";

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
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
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
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            common: CommonObjectSpec {
                retry: nativelink_config::stores::Retry {
                    max_retries: 1024,
                    delay: 0.0,
                    jitter: 0.0,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        }),
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;
    let digest = DigestInfo::try_new(VALID_HASH1, 100).unwrap();
    let result = store.has(digest).await;
    assert_eq!(
        result,
        Ok(Some(111)),
        "Expected to find item, got: {result:?}"
    );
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
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            common: CommonObjectSpec {
                consider_expired_after_s: 2 * 24 * 60 * 60, // 2 days.
                ..Default::default()
            },
            ..Default::default()
        }),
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

#[nativelink_test]
async fn simple_update_ac() -> Result<(), Error> {
    const AC_ENTRY_SIZE: u64 = 199;
    const CONTENT_LENGTH: usize = 50;

    let mut send_data = BytesMut::with_capacity(CONTENT_LENGTH);
    for i in 0..CONTENT_LENGTH {
        let value = (i % 93) + 33;
        send_data.put_u8(u8::try_from(value).expect("value always in u8 range"));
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
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client)
        .build();

    let s3_client = aws_sdk_s3::Client::from_conf(test_config);

    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    let (mut tx, rx) = make_buf_channel_pair();

    // Make future responsible for processing the datastream
    // and forwarding it to the s3 backend/server.
    let update_fut = Box::pin(async move {
        store
            .update(
                DigestInfo::try_new(VALID_HASH1, AC_ENTRY_SIZE)?,
                rx,
                UploadSizeInfo::ExactSize(CONTENT_LENGTH as u64),
            )
            .await
    });

    let send_data_copy = send_data.clone();
    // Create spawn that is responsible for sending the stream of data
    // to the S3Store and processing/forwarding to the S3 backend.
    let sender_fut = spawn!("sender", async move {
        for i in 0..CONTENT_LENGTH {
            tx.send(send_data_copy.slice(i..=i)).await?;
        }
        tx.send_eof()
    });

    // Extract out the body stream sent by the s3 store.
    let body_stream = {
        // We need to poll here to get the request sent, but future
        // wont be done until we send all the data (which we do later).

        update_fut.await.err_tip(|| "Error in update function")?;
        // Collect our spawn future to ensure it completes without error.
        sender_fut
            .await
            .err_tip(|| "Failed to launch spawn")?
            .err_tip(|| "In spawn")?;

        let sent_request = request_receiver.expect_request();
        assert_eq!(sent_request.method(), "PUT");
        assert_eq!(
            sent_request.uri(),
            format!(
                "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=PutObject"
            )
        );
        let headers = sent_request.headers();
        assert_eq!(
            headers.get("x-amz-content-sha256"),
            Some("UNSIGNED-PAYLOAD")
        );
        assert_eq!(
            headers.get("x-amz-checksum-sha256"),
            Some("ZAbm15cMyBMkq2sUXRgXHNb3az8dLCm3tnyixpdxF+o")
        );
        aws_sdk_s3::primitives::ByteStream::from_body_0_4(sent_request.into_body())
    };

    // Wait for all the data to be received by the s3 backend server.
    let data_sent_to_s3 = body_stream
        .collect()
        .await
        .map_err(|e| make_input_err!("{e:?}"))?;

    let received_data = data_sent_to_s3.into_bytes();
    // Strip HTTP chunking headers if they exist
    let data_content = if received_data.starts_with(b"32\r\n") {
        // Extract just the content part without the chunking headers
        let content_start = received_data
            .windows(2)
            .position(|w| w == b"\r\n")
            .map_or(0, |p| p + 2);
        let content_end = content_start + send_data.len();
        received_data.slice(content_start..content_end)
    } else {
        received_data
    };
    assert_eq!(send_data, data_content, "Expected content data to match");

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
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client)
        .build();

    let s3_client = aws_sdk_s3::Client::from_conf(test_config);

    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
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
        "Hash for key: {VALID_HASH1} did not insert. Expected: {VALUE:#x?}, but got: {store_data:#x?}"
    );

    Ok(())
}

#[nativelink_test]
async fn smoke_test_get_part() -> Result<(), Error> {
    const AC_ENTRY_SIZE: u64 = 1000; // Any size that is not raw_send_data.len().
    const OFFSET: usize = 105;
    const LENGTH: usize = 50_000; // Just a size that is not the same as the real data size.

    let mock_client = StaticReplayClient::new(
        vec![
            ReplayEvent::new(
                http::Request
                    ::builder()
                    .uri(
                        format!(
                            "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=GetObject"
                        )
                    )
                    .header("range", format!("bytes={}-{}", OFFSET, OFFSET + LENGTH - 1))
                    .body(SdkBody::empty())
                    .unwrap(),
                http::Response::builder().status(StatusCode::OK).body(SdkBody::empty()).unwrap()
            )
        ]
    );

    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client.clone())
        .build();

    let s3_client = aws_sdk_s3::Client::from_conf(test_config);

    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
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
async fn a_zero_length_read_sends_no_request() -> Result<(), Error> {
    let mock_client = StaticReplayClient::new(vec![]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client.clone())
        .build();
    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
        aws_sdk_s3::Client::from_conf(test_config),
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    let data = store
        .get_part_unchunked(DigestInfo::try_new(VALID_HASH1, 1000)?, 10, Some(0))
        .await?;

    assert!(data.is_empty());
    assert!(mock_client.actual_requests().next().is_none());
    Ok(())
}

type MockOntapStore = OntapS3Store<fn() -> MockInstantWrapped>;

fn get_part_store(mock_client: &StaticReplayClient) -> Result<Arc<MockOntapStore>, Error> {
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client.clone())
        .build();
    OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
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
        }),
        aws_sdk_s3::Client::from_conf(test_config),
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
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
                "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-{}?x-id=GetObject",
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

/// The S3 API refusing the range means its copy is shorter than the read: a
/// missing copy, answered once and not retried.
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
        .expect_err("ONTAP refused the range");
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    assert_eq!(mock_client.actual_requests().count(), 1);
    Ok(())
}

#[nativelink_test]
async fn get_part_is_zero_digest() -> Result<(), Error> {
    let digest = DigestInfo::new(Sha256::new().finalize().into(), 0);
    let mock_client = StaticReplayClient::new(vec![]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = Arc::new(OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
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

#[nativelink_test]
async fn ensure_empty_string_in_stream_works_test() -> Result<(), Error> {
    const CAS_ENTRY_SIZE: usize = 10; // Length of "helloworld".
    let (tx, channel_body) = ChannelBody::new();
    let mock_client = StaticReplayClient::new(
        vec![
            ReplayEvent::new(
                http::Request
                    ::builder()
                    .uri(
                        format!(
                            "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-{CAS_ENTRY_SIZE}?x-id=GetObject"
                        )
                    )
                    .header("range", format!("bytes={}-{}", 0, CAS_ENTRY_SIZE - 1))
                    .body(SdkBody::empty())
                    .unwrap(),
                http::Response
                    ::builder()
                    .status(StatusCode::OK)
                    .body(SdkBody::from_body_1_x(channel_body))
                    .unwrap()
            )
        ]
    );
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client.clone())
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;
    let (_, get_part_result) = join!(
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
            Some(CAS_ENTRY_SIZE as u64)
        )
    );
    assert_eq!(
        &*get_part_result.err_tip(|| "Expected get_part_result to pass")?,
        b"helloworld"
    );
    mock_client.assert_requests_match(&[]);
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
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;

    store.has_with_results(&keys, &mut results).await.unwrap();
    assert_eq!(results, vec![Some(0)]);

    Ok(())
}

#[nativelink_test]
async fn multipart_update_large_cas() -> Result<(), Error> {
    const MIN_MULTIPART_SIZE: usize = 5 * 1024 * 1024; // 5mb.
    const AC_ENTRY_SIZE: usize = MIN_MULTIPART_SIZE * 2 + 50;

    let mut send_data = Vec::with_capacity(AC_ENTRY_SIZE);
    for i in 0..send_data.capacity() {
        let value = (i * 3) % 256;
        send_data.push(u8::try_from(value).expect("value always in u8 range"));
    }
    let digest = DigestInfo::try_new(VALID_HASH1, send_data.len())?;

    let mock_client = StaticReplayClient::new(
        vec![
            // Multipart upload initiation
            ReplayEvent::new(
                http::Request
                    ::builder()
                    .uri(
                        format!(
                            "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?uploads"
                        )
                    )
                    .method("POST")
                    .body(SdkBody::empty())
                    .unwrap(),
                http::Response
                    ::builder()
                    .status(StatusCode::OK)
                    .body(
                        SdkBody::from(
                            r#"
                    <InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
                      <UploadId>Dummy-uploadid</UploadId>
                    </InitiateMultipartUploadResult>"#.as_bytes()
                        )
                    )
                    .unwrap()
            ),
            // Part 1 upload
            ReplayEvent::new(
                http::Request
                    ::builder()
                    .uri(
                        format!(
                            "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=1&uploadId=Dummy-uploadid"
                        )
                    )
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "5242880")
                    .body(SdkBody::from(&send_data[0..MIN_MULTIPART_SIZE]))
                    .unwrap(),
                http::Response::builder().status(StatusCode::OK).body(SdkBody::empty()).unwrap()
            ),
            // Part 2 upload
            ReplayEvent::new(
                http::Request
                    ::builder()
                    .uri(
                        format!(
                            "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=2&uploadId=Dummy-uploadid"
                        )
                    )
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "5242880")
                    .body(SdkBody::from(&send_data[MIN_MULTIPART_SIZE..MIN_MULTIPART_SIZE * 2]))
                    .unwrap(),
                http::Response::builder().status(StatusCode::OK).body(SdkBody::empty()).unwrap()
            ),
            // Part 3 upload
            ReplayEvent::new(
                http::Request
                    ::builder()
                    .uri(
                        format!(
                            "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?x-id=UploadPart&partNumber=3&uploadId=Dummy-uploadid"
                        )
                    )
                    .method("PUT")
                    .header("content-type", "application/octet-stream")
                    .header("content-length", "50")
                    .body(
                        SdkBody::from(
                            &send_data[MIN_MULTIPART_SIZE * 2..MIN_MULTIPART_SIZE * 2 + 50]
                        )
                    )
                    .unwrap(),
                http::Response::builder().status(StatusCode::OK).body(SdkBody::empty()).unwrap()
            ),
            // Multipart upload completion
            ReplayEvent::new(
                http::Request
                    ::builder()
                    .uri(
                        format!(
                            "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-{AC_ENTRY_SIZE}?uploadId=Dummy-uploadid"
                        )
                    )
                    .method("POST")
                    .header("content-length", "216")
                    .body(
                        SdkBody::from(
                            concat!(
                                r#"<CompleteMultipartUpload xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#,
                                "<Part><PartNumber>1</PartNumber></Part>",
                                "<Part><PartNumber>2</PartNumber></Part>",
                                "<Part><PartNumber>3</PartNumber></Part>",
                                "</CompleteMultipartUpload>"
                            )
                        )
                    )
                    .unwrap(),
                http::Response
                    ::builder()
                    .status(StatusCode::OK)
                    .body(
                        SdkBody::from(
                            concat!(
                                "<CompleteMultipartUploadResult>",
                                "</CompleteMultipartUploadResult>"
                            )
                        )
                    )
                    .unwrap()
            )
        ]
    );

    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client.clone())
        .build();

    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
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
async fn incomplete_small_upload_never_sends_ontap_put() -> Result<(), Error> {
    for payload in [Bytes::new(), Bytes::from_static(b"short")] {
        let mock = StaticReplayClient::new(vec![]);
        let config = Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::from_static(VSERVER_NAME))
            .http_client(mock)
            .build();
        let store = OntapS3Store::new_with_client_and_jitter(
            &ExperimentalOntapS3Spec {
                bucket: BUCKET_NAME.to_string(),
                vserver_name: VSERVER_NAME.to_string(),
                endpoint: "https://example.com".to_string(),
                ..Default::default()
            },
            aws_sdk_s3::Client::from_conf(config),
            Arc::new(|_| Duration::from_secs(0)),
            MockInstantWrapped::default,
        )?;
        let (mut tx, rx) = make_buf_channel_pair();
        let send = async move {
            if !payload.is_empty() {
                tx.send(payload).await?;
            }
            tx.send_eof()
        };
        let (result, _) = tokio::join!(
            store.update(
                DigestInfo::try_new(VALID_HASH1, 78)?,
                rx,
                UploadSizeInfo::ExactSize(78)
            ),
            send
        );
        assert_eq!(result.unwrap_err().code, Code::InvalidArgument);
    }
    Ok(())
}

#[nativelink_test]
async fn remove_deletes_object() -> Result<(), Error> {
    let mock_client = StaticReplayClient::new(vec![ReplayEvent::new(
        http::Request::builder()
            .method("DELETE")
            .uri(format!(
                "https://{BUCKET_NAME}.s3.{VSERVER_NAME}.amazonaws.com/{VALID_HASH1}-100?x-id=DeleteObject"
            ))
            .body(SdkBody::empty())
            .unwrap(),
        http::Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(SdkBody::empty())
            .unwrap(),
    )]);
    let test_config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock_client.clone())
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(test_config);
    let store = OntapS3Store::new_with_client_and_jitter(
        &(ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        }),
        s3_client,
        Arc::new(move |_delay| Duration::from_secs(0)),
        MockInstantWrapped::default,
    )?;
    let digest = DigestInfo::try_new(VALID_HASH1, 100).unwrap();
    assert!(
        Store::new(store)
            .as_store_driver_pin()
            .remove(digest.into())
            .await?
    );
    mock_client.assert_requests_match(&[]);
    Ok(())
}

// ---------------------------------------------------------------------------
// The multipart plan past 10,000 parts of the minimum size, and the largest
// upload. Sizes this large are only declared: each stream is a few parts long.
// ---------------------------------------------------------------------------

const MIB: u64 = 1024 * 1024;
const MAX_PARTS: u64 = 10_000;
// One byte past 10,000 parts of the minimum size: the part size has to grow,
// or the upload needs more parts than the part limit.
const PAST_MIN_PART_UPLOADS: u64 = MAX_PARTS * 5 * MIB + 1;

// Coerces the function item to a plain fn pointer matching the store type.
const NOW_FN: fn() -> MockInstantWrapped = MockInstantWrapped::default;
type TestStore = Arc<OntapS3Store<fn() -> MockInstantWrapped>>;

fn ontap_store(mock: &StaticReplayClient) -> Result<TestStore, Error> {
    let config = Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::from_static(VSERVER_NAME))
        .http_client(mock.clone())
        .build();
    OntapS3Store::new_with_client_and_jitter(
        &ExperimentalOntapS3Spec {
            bucket: BUCKET_NAME.to_string(),
            vserver_name: VSERVER_NAME.to_string(),
            endpoint: "https://example.com".to_string(),
            ..Default::default()
        },
        aws_sdk_s3::Client::from_conf(config),
        Arc::new(|_| Duration::from_secs(0)),
        NOW_FN,
    )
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

#[nativelink_test]
async fn multipart_upload_past_the_minimum_part_size_stays_within_the_part_limit()
-> Result<(), Error> {
    const SENT: u64 = 6 * MIB + 50;

    let mock = multipart_replay_client(2);
    let store = ontap_store(&mock)?;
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

// The store advertises the largest upload it accepts, which the part plan can
// hold, and refuses anything larger before it sends a request.
#[nativelink_test]
async fn update_refuses_more_than_its_advertised_max_upload_size() -> Result<(), Error> {
    // 10,000 parts of 5 GiB: the most a multipart upload can hold.
    const LARGEST_MULTIPART_UPLOAD: u64 = MAX_PARTS * 5 * 1024 * MIB;
    const DATA: &[u8] = b"unknown-length";
    let digest = DigestInfo::try_new(VALID_HASH1, DATA.len() as u64)?;

    let mock = StaticReplayClient::new(vec![]);
    let store = ontap_store(&mock)?;
    let max_upload_size = store.max_upload_size();
    assert!(max_upload_size <= LARGEST_MULTIPART_UPLOAD);
    for size in [max_upload_size + 1, LARGEST_MULTIPART_UPLOAD + 1, u64::MAX] {
        for size_info in [
            UploadSizeInfo::ExactSize(size),
            UploadSizeInfo::MaxSize(size),
        ] {
            let (mut tx, rx) = make_buf_channel_pair();
            tx.send(DATA.into()).await?;
            tx.send_eof()?;
            let result = store.update(digest, rx, size_info).await;
            assert_eq!(
                result.unwrap_err().code,
                Code::FailedPrecondition,
                "{size_info:?}"
            );
        }
    }
    assert_eq!(mock.actual_requests().count(), 0);

    let mock = multipart_replay_client(1);
    let store = ontap_store(&mock)?;
    let (mut tx, rx) = make_buf_channel_pair();
    tx.send(DATA.into()).await?;
    tx.send_eof()?;
    let uploaded = store
        .update(digest, rx, UploadSizeInfo::MaxSize(max_upload_size))
        .await?;
    assert_eq!(uploaded, DATA.len() as u64);
    assert_eq!(uploaded_part_sizes(&mock), [DATA.len() as u64]);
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
    let store = ontap_store(&mock)?;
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
    // The abort runs on a task of its own.
    for _ in 0..1_000 {
        if mock.actual_requests().count() >= 5 {
            break;
        }
        tokio::task::yield_now().await;
    }
    let methods: Vec<_> = mock
        .actual_requests()
        .map(|request| request.method().to_string())
        .collect();
    assert_eq!(methods, vec!["POST", "PUT", "PUT", "PUT", "DELETE"]);
    Ok(())
}
