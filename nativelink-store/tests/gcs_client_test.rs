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

use core::sync::atomic::Ordering;
use std::sync::Arc;

use bytes::{BufMut, Bytes, BytesMut};
use futures::{StreamExt, join};
use nativelink_error::{Code, Error, ResultExt};
use nativelink_macro::nativelink_test;
use nativelink_store::gcs_client::client::GcsOperations;
use nativelink_store::gcs_client::mocks::MockGcsOperations;
use nativelink_store::gcs_client::types::{DEFAULT_CONTENT_TYPE, ObjectPath};
use nativelink_util::buf_channel::make_buf_channel_pair;

const BUCKET_NAME: &str = "test-bucket";
const OBJECT_PATH: &str = "test-folder/test-object";

#[nativelink_test]
async fn test_read_object_metadata_found() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);
    let test_content = vec![1, 2, 3, 4, 5];
    mock_ops.add_object(&object_path, test_content).await;

    // Test the read_object_metadata method
    let result = mock_ops.read_object_metadata(&object_path).await?;

    // Verify the result
    assert!(result.is_some(), "Expected to find metadata");
    let metadata = result.unwrap();
    assert_eq!(metadata.name, OBJECT_PATH);
    assert_eq!(metadata.bucket, BUCKET_NAME);
    assert_eq!(metadata.size, 5);
    assert_eq!(metadata.content_type, DEFAULT_CONTENT_TYPE);
    assert!(metadata.update_time.is_some());

    // Verify call counts
    let call_counts = mock_ops.get_call_counts();
    assert_eq!(call_counts.metadata_calls.load(Ordering::Relaxed), 1);

    Ok(())
}

#[nativelink_test]
async fn test_read_object_metadata_not_found() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());

    // Create an object path for an object that doesn't exist
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), "nonexistent-object");
    let result = mock_ops.read_object_metadata(&object_path).await?;

    // Verify the result
    assert!(result.is_none(), "Expected not to find metadata");

    // Verify call counts
    let call_counts = mock_ops.get_call_counts();
    assert_eq!(call_counts.metadata_calls.load(Ordering::Relaxed), 1);

    Ok(())
}

#[nativelink_test]
async fn test_read_object_content() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);

    // Add a mock object with content "hello world"
    let test_content = b"hello world".to_vec();
    mock_ops
        .add_object(&object_path, test_content.clone())
        .await;

    // Test reading the full content
    let result = mock_ops
        .read_object_content(&object_path, 0, None)
        .await?
        .next()
        .await
        .unwrap_or_else(|| {
            Err(Error::new(
                Code::OutOfRange,
                "EOF reading result".to_string(),
            ))
        })?;
    assert_eq!(result, test_content);

    // Test reading a range of content
    let result = mock_ops
        .read_object_content(&object_path, 6, Some(11))
        .await?
        .next()
        .await
        .unwrap_or_else(|| {
            Err(Error::new(
                Code::OutOfRange,
                "EOF reading result".to_string(),
            ))
        })?;
    assert_eq!(result, Bytes::from_static(b"world"));

    // Verify call counts
    let call_counts = mock_ops.get_call_counts();
    assert_eq!(call_counts.read_calls.load(Ordering::Relaxed), 2);

    Ok(())
}

#[nativelink_test]
async fn test_write_object() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);

    // Test writing an object
    let test_content = b"test content".to_vec();
    mock_ops
        .write_object(&object_path, test_content.clone())
        .await?;

    // Verify the object was stored
    let result = mock_ops
        .read_object_content(&object_path, 0, None)
        .await?
        .next()
        .await
        .unwrap_or_else(|| {
            Err(Error::new(
                Code::OutOfRange,
                "EOF reading result".to_string(),
            ))
        })?;
    assert_eq!(result, test_content);

    // Verify call counts
    let call_counts = mock_ops.get_call_counts();
    assert_eq!(call_counts.write_calls.load(Ordering::Relaxed), 1);
    assert_eq!(call_counts.read_calls.load(Ordering::Relaxed), 1);

    Ok(())
}

#[nativelink_test]
async fn test_resumable_upload() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);

    // Start a resumable upload
    let upload_id = mock_ops.start_resumable_write(&object_path).await?;
    assert!(!upload_id.is_empty(), "Expected non-empty upload ID");

    // Upload chunks
    let chunk1 = Bytes::from_static(b"first chunk ");
    let chunk2 = Bytes::from_static(b"second chunk");

    // Upload first chunk
    mock_ops
        .upload_chunk(
            &upload_id,
            &object_path,
            chunk1.clone(),
            0,
            chunk1.len() as u64,
            None,
        )
        .await?;

    // Upload second chunk and mark as final
    mock_ops
        .upload_chunk(
            &upload_id,
            &object_path,
            chunk2.clone(),
            chunk1.len() as u64,
            (chunk1.len() + chunk2.len()) as u64,
            Some((chunk1.len() + chunk2.len()) as u64),
        )
        .await?;

    // Verify the content
    let result = mock_ops
        .read_object_content(&object_path, 0, None)
        .await?
        .next()
        .await
        .unwrap_or_else(|| {
            Err(Error::new(
                Code::OutOfRange,
                "EOF reading result".to_string(),
            ))
        })?;
    assert_eq!(result, [&chunk1[..], &chunk2[..]].concat());

    // Verify call counts
    let call_counts = mock_ops.get_call_counts();
    assert_eq!(call_counts.start_resumable_calls.load(Ordering::Relaxed), 1);
    assert_eq!(call_counts.upload_chunk_calls.load(Ordering::Relaxed), 2);
    assert_eq!(call_counts.read_calls.load(Ordering::Relaxed), 1);

    Ok(())
}

#[nativelink_test]
async fn test_upload_from_reader() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);

    // Create data to upload
    let data_size = 100;
    let mut send_data = BytesMut::new();
    for i in 0..data_size {
        send_data.put_u8(u8::try_from((i % 93) + 33).expect("printable ASCII range"));
    }
    let send_data = send_data.freeze();
    let (mut tx, rx) = make_buf_channel_pair();

    // Start upload from reader
    let upload_id = "test-upload-id";
    let mut reader = rx;

    let mock_ops_clone = mock_ops.clone();
    let object_path_clone = object_path.clone();
    let upload_task = nativelink_util::spawn!("upload_test", async move {
        mock_ops_clone
            .upload_from_reader(&object_path_clone, &mut reader, upload_id, data_size as u64)
            .await
    });

    // Send the data
    for i in 0..data_size {
        tx.send(send_data.slice(i..=i)).await?;
    }
    tx.send_eof()?;
    upload_task.await.unwrap()?;

    // Verify the content
    let result = mock_ops
        .read_object_content(&object_path, 0, None)
        .await?
        .next()
        .await;
    assert_eq!(send_data.len(), data_size);
    assert_eq!(result, Some(Ok(send_data)));

    // Verify call counts
    let call_counts = mock_ops.get_call_counts();
    assert_eq!(
        call_counts.upload_from_reader_calls.load(Ordering::Relaxed),
        1
    );
    assert_eq!(call_counts.read_calls.load(Ordering::Relaxed), 1);

    Ok(())
}

#[nativelink_test]
async fn test_object_exists() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let existing_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);
    let nonexistent_path = ObjectPath::new(BUCKET_NAME.to_string(), "nonexistent-object");
    mock_ops
        .add_object(&existing_path, b"test content".to_vec())
        .await;

    // Test existing object
    let result = mock_ops.object_exists(&existing_path).await?;
    assert!(result, "Expected object to exist");

    // Test nonexistent object
    let result = mock_ops.object_exists(&nonexistent_path).await?;
    assert!(!result, "Expected object not to exist");

    // Verify call counts
    let call_counts = mock_ops.get_call_counts();
    assert_eq!(call_counts.object_exists_calls.load(Ordering::Relaxed), 2);

    Ok(())
}

#[nativelink_test]
async fn test_simulated_failures() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);

    // Set the mock to fail
    mock_ops.set_should_fail(true);

    // Test different operations and expect them to fail
    let metadata_result = mock_ops.read_object_metadata(&object_path).await;
    assert!(
        metadata_result.is_err(),
        "Expected read_object_metadata to fail"
    );

    let content_result = mock_ops.read_object_content(&object_path, 0, None).await;
    assert!(
        content_result.is_err(),
        "Expected read_object_content to fail"
    );

    let write_result = mock_ops.write_object(&object_path, vec![1, 2, 3]).await;
    assert!(write_result.is_err(), "Expected write_object to fail");

    // Reset the mock to not fail
    mock_ops.set_should_fail(false);

    // Operations should succeed now
    let result = mock_ops.write_object(&object_path, vec![1, 2, 3]).await;
    assert!(
        result.is_ok(),
        "Expected write_object to succeed after resetting failure mode"
    );

    Ok(())
}

#[nativelink_test]
async fn test_failure_modes() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);

    // Test different failure modes
    let failure_modes = [
        (
            nativelink_store::gcs_client::mocks::FailureMode::NotFound,
            Code::NotFound,
        ),
        (
            nativelink_store::gcs_client::mocks::FailureMode::NetworkError,
            Code::Unavailable,
        ),
        (
            nativelink_store::gcs_client::mocks::FailureMode::Unauthorized,
            Code::Unauthenticated,
        ),
        (
            nativelink_store::gcs_client::mocks::FailureMode::ServerError,
            Code::Internal,
        ),
    ];

    for (failure_mode, expected_code) in failure_modes {
        mock_ops.set_should_fail(true);
        mock_ops.set_failure_mode(failure_mode).await;

        let result = mock_ops.read_object_metadata(&object_path).await;
        assert!(result.is_err(), "Expected operation to fail");
        let err = result.unwrap_err();
        assert_eq!(
            err.code, expected_code,
            "Expected error code {:?}, got {:?}",
            expected_code, err.code
        );
    }

    Ok(())
}

#[nativelink_test]
async fn test_empty_data_handling() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);
    let expected_content = b"helloworld".to_vec();
    let (mut tx, mut rx) = make_buf_channel_pair();

    let mock_ops_for_verification = mock_ops.clone();
    let object_path_for_verification = object_path.clone();

    // Send content in parts without empty chunks
    let send_data_task = async move {
        tx.send(Bytes::from_static(b"hello")).await?;
        tx.send(Bytes::from_static(b"world")).await?;
        tx.send_eof()?;
        Result::<(), Error>::Ok(())
    };

    // Start upload from reader
    let mock_ops_for_upload = mock_ops.clone();
    let upload_task = async move {
        mock_ops_for_upload
            .upload_from_reader(&object_path, &mut rx, "test-upload-id", 1024)
            .await
    };

    // Run both tasks concurrently
    let (send_result, upload_result) = join!(send_data_task, upload_task);
    send_result.err_tip(|| "Failed to send data")?;
    upload_result.err_tip(|| "Failed to upload data")?;

    // Verify the content was correctly stored
    let stored_content = mock_ops_for_verification
        .read_object_content(&object_path_for_verification, 0, None)
        .await?
        .next()
        .await
        .unwrap_or_else(|| {
            Err(Error::new(
                Code::OutOfRange,
                "EOF reading result".to_string(),
            ))
        })?;
    assert_eq!(
        stored_content, expected_content,
        "Content wasn't stored correctly"
    );

    Ok(())
}

#[nativelink_test]
async fn test_add_object_with_timestamp() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);
    let test_content = vec![1, 2, 3, 4, 5];
    let custom_timestamp = 1_234_567_890; // Unix timestamp for testing

    // Add object with custom timestamp
    mock_ops
        .add_object_with_timestamp(&object_path, test_content, custom_timestamp)
        .await;

    // Test the read_object_metadata method
    let result = mock_ops.read_object_metadata(&object_path).await?;

    // Verify the result
    assert!(result.is_some(), "Expected to find metadata");
    let metadata = result.unwrap();
    assert_eq!(metadata.name, OBJECT_PATH);
    assert_eq!(metadata.bucket, BUCKET_NAME);
    assert_eq!(metadata.size, 5);
    assert_eq!(metadata.content_type, DEFAULT_CONTENT_TYPE);

    // Verify the timestamp was set correctly
    assert!(metadata.update_time.is_some());
    let timestamp = metadata.update_time.unwrap();
    assert_eq!(timestamp.seconds, custom_timestamp);
    assert_eq!(timestamp.nanos, 0);

    Ok(())
}

#[nativelink_test]
async fn test_request_tracking() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);

    // Perform operations
    mock_ops.read_object_metadata(&object_path).await?;
    mock_ops.object_exists(&object_path).await?;

    // Get recorded requests
    let requests = mock_ops.get_requests().await;

    // Verify requests were tracked
    assert_eq!(requests.len(), 2, "Expected 2 recorded requests");

    // Check first request type
    match &requests[0] {
        nativelink_store::gcs_client::mocks::MockRequest::ReadMetadata { object_path: path } => {
            assert_eq!(path.bucket, BUCKET_NAME);
            assert_eq!(path.path, OBJECT_PATH);
        }
        _ => panic!("Expected ReadMetadata request"),
    }

    // Check second request type
    match &requests[1] {
        nativelink_store::gcs_client::mocks::MockRequest::ObjectExists { object_path: path } => {
            assert_eq!(path.bucket, BUCKET_NAME);
            assert_eq!(path.path, OBJECT_PATH);
        }
        _ => panic!("Expected ObjectExists request"),
    }

    // Reset counters and ensure requests are cleared
    mock_ops.reset_counters().await;
    let requests_after_reset = mock_ops.get_requests().await;
    assert_eq!(
        requests_after_reset.len(),
        0,
        "Expected requests to be cleared after reset"
    );

    Ok(())
}

#[nativelink_test]
async fn test_clear_objects() -> Result<(), Error> {
    // Create a mock implementation
    let mock_ops = Arc::new(MockGcsOperations::new());
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);

    // Add an object
    mock_ops.add_object(&object_path, vec![1, 2, 3]).await;

    // Verify it exists
    let exists_before = mock_ops.object_exists(&object_path).await?;
    assert!(exists_before, "Expected object to exist before clearing");

    // Clear all objects
    mock_ops.clear_objects().await;

    // Verify it no longer exists
    let exists_after = mock_ops.object_exists(&object_path).await?;
    assert!(!exists_after, "Expected object not to exist after clearing");

    Ok(())
}

#[nativelink_test]
async fn test_gcs_client_error_mapping() -> Result<(), Error> {
    use nativelink_config::stores::ExperimentalGcsSpec;
    use nativelink_store::gcs_client::GcsClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let test_cases = vec![
        // (status_code, status_line, is_json, expected_code)
        // Non-JSON bodies will trigger `GcsError::HttpClient(reqwest_err)` paths
        (404, "404 Not Found", false, Code::NotFound),
        (401, "401 Unauthorized", false, Code::PermissionDenied),
        (403, "403 Forbidden", false, Code::PermissionDenied),
        (408, "408 Request Timeout", false, Code::ResourceExhausted),
        (429, "429 Too Many Requests", false, Code::ResourceExhausted),
        (500, "500 Internal Server Error", false, Code::Unavailable),
        (502, "502 Bad Gateway", false, Code::Unavailable),
        (503, "503 Service Unavailable", false, Code::Unavailable),
        (
            599,
            "599 Network Connect Timeout Error",
            false,
            Code::Unavailable,
        ),
        (400, "400 Bad Request", false, Code::Unknown),
        // JSON bodies to trigger `GcsError::Response` parsing path
        (404, "404 Not Found", true, Code::NotFound),
        (401, "401 Unauthorized", true, Code::PermissionDenied),
        (403, "403 Forbidden", true, Code::PermissionDenied),
        (408, "408 Request Timeout", true, Code::ResourceExhausted),
        (429, "429 Too Many Requests", true, Code::ResourceExhausted),
        (500, "500 Internal Server Error", true, Code::Unavailable),
        (502, "502 Bad Gateway", true, Code::Unavailable),
        (503, "503 Service Unavailable", true, Code::Unavailable),
        (
            599,
            "599 Network Connect Timeout Error",
            true,
            Code::Unavailable,
        ),
        (400, "400 Bad Request", true, Code::Unknown),
    ];

    for (status_code, status_line, is_json, expected_code) in test_cases {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");

        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0; 1024];
                drop(socket.read(&mut buf).await);
                let response = if is_json {
                    let body = format!(
                        r#"{{"error": {{"code": {status_code}, "message": "Error"}}, "code": {status_code}, "message": "Error", "errors": []}}"#
                    );
                    format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        status_line,
                        body.len(),
                        body
                    )
                } else {
                    format!("HTTP/1.1 {status_line}\r\nContent-Length: 7\r\n\r\nGARBAGE")
                };
                drop(socket.write_all(response.as_bytes()).await);
            }
        });

        let spec = ExperimentalGcsSpec::default();
        let client = GcsClient::new_mock(&spec, url).unwrap();
        let object_path = ObjectPath::new("test-bucket".to_string(), "test-path");

        let result = client.read_object_metadata(&object_path).await;

        let err = result.unwrap_err();
        assert_eq!(
            err.code, expected_code,
            "Expected code {:?} for {} (JSON: {}), got {:?}",
            expected_code, status_line, is_json, err.code
        );
    }

    // Connection error case where no HTTP status code is available at all
    let unused_port = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let spec = ExperimentalGcsSpec::default();
    let client = GcsClient::new_mock(&spec, format!("http://127.0.0.1:{unused_port}")).unwrap();
    let object_path = ObjectPath::new("test-bucket".to_string(), "test-path");

    let err = client.read_object_metadata(&object_path).await.unwrap_err();
    assert_eq!(err.code, Code::Unknown);

    Ok(())
}

// The health probe has an HTTP client of its own, so it never travels on a
// connection that transfers use. On a shared HTTP/2 connection, downloads
// whose bodies go unread can use up the flow-control window and hold back the
// probe's response body. Seen here over HTTP/1.1 through connection reuse: a
// client sends its next request on its idle connection, and the probe is not
// sent on one the transfers have used.
#[nativelink_test]
async fn probe_does_not_share_a_connection_with_other_requests() -> Result<(), Error> {
    use nativelink_config::stores::ExperimentalGcsSpec;
    use nativelink_store::gcs_client::GcsClient;
    use nativelink_util::background_spawn;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    // Every request is answered "not found" on a connection that stays open,
    // and reported as (connection number, whether it asked for the probe).
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (requests_tx, mut requests_rx) = mpsc::unbounded_channel();
    background_spawn!("gcs_endpoint", async move {
        let mut connection = 0;
        while let Ok((mut socket, _)) = listener.accept().await {
            connection += 1;
            let requests_tx = requests_tx.clone();
            background_spawn!("gcs_endpoint_connection", async move {
                let body = r#"{"error": {"code": 404, "message": "Error", "errors": [{"message": "Error", "domain": "global", "reason": "notFound"}]}}"#;
                let response = format!(
                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                loop {
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(read) if read > 0 => request.extend_from_slice(&buf[..read]),
                            _ => return,
                        }
                    }
                    let for_probe = String::from_utf8_lossy(&request).contains("probe-object");
                    request.clear();
                    if requests_tx.send((connection, for_probe)).is_err()
                        || socket.write_all(response.as_bytes()).await.is_err()
                    {
                        return;
                    }
                }
            });
        }
    });

    let client = GcsClient::new_mock(&ExperimentalGcsSpec::default(), endpoint)?;
    let transfer_object = ObjectPath::new("test-bucket".to_string(), "transfer-object");
    let probe_object = ObjectPath::new("test-bucket".to_string(), "probe-object");
    for _ in 0..2 {
        assert!(
            client
                .read_object_metadata(&transfer_object)
                .await?
                .is_none()
        );
        // Let the connection go back to its client's pool before the next
        // request picks one.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        client.probe(&probe_object).await?;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    let mut transfer_connections = Vec::new();
    let mut probe_connections = Vec::new();
    while let Ok((connection, for_probe)) = requests_rx.try_recv() {
        if for_probe {
            probe_connections.push(connection);
        } else {
            transfer_connections.push(connection);
        }
    }
    assert_eq!(transfer_connections.len(), 2);
    assert_eq!(probe_connections.len(), 2);
    assert!(
        probe_connections
            .iter()
            .all(|connection| !transfer_connections.contains(connection)),
        "probes went on connections {probe_connections:?}, transfers on {transfer_connections:?}"
    );
    Ok(())
}

#[nativelink_test]
async fn read_object_content_sends_an_inclusive_range() -> Result<(), Error> {
    use nativelink_config::stores::ExperimentalGcsSpec;
    use nativelink_store::gcs_client::GcsClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // (start, end) as the store passes them, and the header GCS must see.
    let cases = [
        (6, Some(11), Some("bytes=6-10")),
        (0, Some(5), Some("bytes=0-4")),
        (6, None, Some("bytes=6-")),
        (0, None, None),
    ];
    for (start, end, expected) in cases {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.unwrap();
                assert_ne!(n, 0, "client closed before sending headers");
                request.extend_from_slice(&buf[..n]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                )
                .await
                .unwrap();
            String::from_utf8(request).unwrap()
        });

        let client = GcsClient::new_mock(
            &ExperimentalGcsSpec::default(),
            format!("http://127.0.0.1:{port}"),
        )?;
        let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);
        let mut stream = client.read_object_content(&object_path, start, end).await?;
        while stream.next().await.transpose()?.is_some() {}

        let request = server.await.unwrap();
        let range = request.lines().find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("range: ")
                .map(str::to_string)
        });
        assert_eq!(range.as_deref(), expected, "start {start}, end {end:?}");
    }

    // An empty range is answered without a request.
    let client = GcsClient::new_mock(&ExperimentalGcsSpec::default(), "http://127.0.0.1:1".into())?;
    let object_path = ObjectPath::new(BUCKET_NAME.to_string(), OBJECT_PATH);
    let mut stream = client.read_object_content(&object_path, 5, Some(5)).await?;
    assert!(stream.next().await.is_none());

    Ok(())
}

/// Requests wait for the process's GCS request pool, and a download holds
/// its download and request permits for as long as its stream lives.
#[nativelink_test]
async fn requests_and_downloads_take_the_process_pools() -> Result<(), Error> {
    use core::time::Duration;

    use nativelink_config::stores::ExperimentalGcsSpec;
    use nativelink_store::gcs_client::GcsClient;
    use nativelink_util::admission::ObjectStorePools;
    use nativelink_util::background_spawn;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // A download is answered with ten bytes, anything else "not found", on
    // a connection that stays open.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    background_spawn!("gcs_endpoint", async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            background_spawn!("gcs_endpoint_connection", async move {
                let not_found = r#"{"error": {"code": 404, "message": "Error", "errors": [{"message": "Error", "domain": "global", "reason": "notFound"}]}}"#;
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                loop {
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(read) if read > 0 => request.extend_from_slice(&buf[..read]),
                            _ => return,
                        }
                    }
                    let response = if String::from_utf8_lossy(&request).contains("alt=media") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789".to_string()
                    } else {
                        format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{not_found}",
                            not_found.len()
                        )
                    };
                    request.clear();
                    if socket.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });

    let pools = ObjectStorePools::new("gcs", 1, 1, false);
    let client =
        GcsClient::new_mock(&ExperimentalGcsSpec::default(), endpoint)?.with_pools(pools.clone());
    let object = ObjectPath::new("test-bucket".to_string(), "o");

    let held = pools.request().await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(200),
            client.read_object_metadata(&object)
        )
        .await
        .is_err(),
        "a request went out while the pool had no permit"
    );
    drop(held);
    assert!(client.read_object_metadata(&object).await?.is_none());

    let stream = client.read_object_content(&object, 0, None).await?;
    assert_eq!(pools.downloads_available(), 0);
    assert_eq!(pools.requests_available(), 0);
    drop(stream);
    assert_eq!(pools.downloads_available(), 1);
    assert_eq!(pools.requests_available(), 1);
    Ok(())
}
