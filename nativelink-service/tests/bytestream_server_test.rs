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

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::Arc;

use bytes::Bytes;
use futures::task::Poll;
use futures::{Future, poll};
use http_body_util::BodyExt;
use hyper::Uri;
use hyper::body::Frame;
use hyper_util::rt::TokioIo;
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use nativelink_config::cas_server::{
    ByteStreamConfig, CasStoreConfig, HttpListener, WithInstanceName,
};
use nativelink_config::stores::{FastSlowSpec, MemorySpec, StoreDirection, StoreSpec, VerifySpec};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::build::bazel::remote::execution::v2::FindMissingBlobsRequest;
use nativelink_proto::build::bazel::remote::execution::v2::content_addressable_storage_server::ContentAddressableStorage;
use nativelink_proto::google::bytestream::byte_stream_client::ByteStreamClient;
use nativelink_proto::google::bytestream::byte_stream_server::ByteStream;
use nativelink_proto::google::bytestream::{
    QueryWriteStatusRequest, QueryWriteStatusResponse, ReadRequest, WriteRequest, WriteResponse,
};
use nativelink_service::bytestream_server::ByteStreamServer;
use nativelink_service::cas_server::CasServer;
use nativelink_service::wire_compression::RemoteCacheCompressionInstances;
use nativelink_store::default_store_factory::store_factory;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::admission::TransferBudget;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::channel_body_for_tests::ChannelBody;
use nativelink_util::common::{DigestInfo, encode_stream_proto};
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::health_utils::HealthStatusIndicator;
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};
use nativelink_util::task::JoinHandleDropGuard;
use nativelink_util::{background_spawn, default_health_status_indicator, spawn};
use pretty_assertions::assert_eq;
use sha2::{Digest as ShaDigest, Sha256};
use tokio::io::DuplexStream;
use tokio::sync::mpsc;
use tokio::sync::mpsc::unbounded_channel;
use tokio::task::yield_now;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::codec::{Codec, CompressionEncoding};
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Response, Streaming, async_trait};
use tonic_prost::ProstCodec;
use tower::service_fn;

const INSTANCE_NAME: &str = "foo_instance_name";
const HASH1: &str = "0123456789abcdef000000000000000000000000000000000123456789abcdef";

async fn make_store_manager() -> Result<Arc<StoreManager>, Error> {
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "main_cas",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    Ok(store_manager)
}

#[nativelink_test]
async fn rejects_incomplete_bytestream_without_verification_wrapper()
-> Result<(), Box<dyn core::error::Error>> {
    for streaming in [false, true] {
        for payload in [Bytes::new(), Bytes::from_static(b"short")] {
            let manager = Arc::new(StoreManager::new());
            let memory_spec = StoreSpec::Memory(MemorySpec::default());
            let spec = if streaming {
                StoreSpec::FastSlow(Box::new(FastSlowSpec {
                    fast: memory_spec.clone(),
                    slow: memory_spec,
                    fast_direction: StoreDirection::default(),
                    slow_direction: StoreDirection::default(),
                    bypass_dedup_threshold_bytes: 0,
                    has_slow_write_wait_timeout_s: 0,
                    leader_inactivity_timeout_s: 0,
                }))
            } else {
                memory_spec
            };
            let store = store_factory(&spec, &manager, None).await?;
            manager.add_store("main_cas", store.clone())?;
            let server = Arc::new(make_bytestream_server(&manager, None)?);
            let (tx, handle) = make_stream_and_writer_spawn(server, None);
            tx.send(Frame::data(encode_stream_proto(&WriteRequest {
                resource_name: make_resource_name(78),
                write_offset: 0,
                finish_write: true,
                data: payload.clone(),
            })?))
            .await?;
            let error = handle.await?.expect_err("short uploads must fail");
            assert_eq!(error.code(), Code::InvalidArgument);
            assert_eq!(store.has(DigestInfo::try_new(HASH1, 78)?).await?, None);
        }
    }
    Ok(())
}

async fn make_verify_store_manager() -> Result<Arc<StoreManager>, Error> {
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "main_cas",
        store_factory(
            &StoreSpec::Verify(Box::new(VerifySpec {
                verify_size: true,
                verify_hash: true,
                backend: StoreSpec::Memory(MemorySpec::default()),
            })),
            &store_manager,
            None,
        )
        .await?,
    )?;
    Ok(store_manager)
}

fn make_bytestream_server(
    store_manager: &StoreManager,
    config: Option<Vec<WithInstanceName<ByteStreamConfig>>>,
) -> Result<ByteStreamServer, Error> {
    make_bytestream_server_with_remote_cache_compression(store_manager, config, false)
}

fn make_bytestream_server_with_remote_cache_compression(
    store_manager: &StoreManager,
    config: Option<Vec<WithInstanceName<ByteStreamConfig>>>,
    remote_cache_compression_enabled: bool,
) -> Result<ByteStreamServer, Error> {
    let config = config.unwrap_or_else(|| {
        vec![WithInstanceName {
            instance_name: "foo_instance_name".to_string(),
            config: ByteStreamConfig {
                cas_store: "main_cas".to_string(),
                persist_stream_on_disconnect_timeout_s: 0,
                max_bytes_per_stream: 1024,
                ..Default::default()
            },
        }]
    });
    let remote_cache_compression_instances = if remote_cache_compression_enabled {
        RemoteCacheCompressionInstances::from_enabled_instance_names([
            "foo_instance_name".to_string()
        ])
    } else {
        RemoteCacheCompressionInstances::default()
    };
    ByteStreamServer::new(&config, store_manager, &remote_cache_compression_instances)
}

fn make_stream(
    encoding: Option<CompressionEncoding>,
) -> (mpsc::Sender<Frame<Bytes>>, Streaming<WriteRequest>) {
    let (tx, body) = ChannelBody::new();
    let mut codec = ProstCodec::<WriteRequest, WriteRequest>::default();
    let stream = Streaming::new_request(codec.decoder(), body, encoding, None);
    (tx, stream)
}

type JoinHandle = JoinHandleDropGuard<Result<Response<WriteResponse>, tonic::Status>>;

fn make_stream_and_writer_spawn(
    bs_server: Arc<ByteStreamServer>,
    encoding: Option<CompressionEncoding>,
) -> (mpsc::Sender<Frame<Bytes>>, JoinHandle) {
    let (tx, stream) = make_stream(encoding);
    let join_handle = spawn!("bs_server_write", async move {
        bs_server.write(Request::new(stream)).await
    });
    (tx, join_handle)
}

fn make_resource_name(data_len: impl core::fmt::Display) -> String {
    format!(
        "{}/uploads/{}/blobs/{}/{}",
        INSTANCE_NAME,
        "4dcec57e-1389-4ab5-b188-4a59f22ceb4b", // Randomly generated.
        HASH1,
        data_len,
    )
}

fn make_compressed_resource_name(
    uuid: &str,
    hash: &str,
    data_len: impl core::fmt::Display,
) -> String {
    make_compressed_resource_name_with_compressor("zstd", uuid, hash, data_len)
}

fn make_compressed_resource_name_with_compressor(
    compressor: &str,
    uuid: &str,
    hash: &str,
    data_len: impl core::fmt::Display,
) -> String {
    format!("{INSTANCE_NAME}/uploads/{uuid}/compressed-blobs/{compressor}/sha256/{hash}/{data_len}")
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn blake3_hex(data: &[u8]) -> String {
    let mut hasher = DigestHasherFunc::Blake3.hasher();
    hasher.update(data);
    hasher.finalize_digest().packed_hash().to_string()
}

async fn read_all_bytes(
    bs_server: &ByteStreamServer,
    read_request: ReadRequest,
) -> Result<Vec<u8>, tonic::Status> {
    let mut read_stream = bs_server
        .read(Request::new(read_request))
        .await?
        .into_inner();
    let mut data = Vec::new();
    while let Some(result_read_response) = read_stream.next().await {
        data.extend_from_slice(&result_read_response?.data);
    }
    Ok(data)
}

async fn server_and_client_stub(
    bs_server: ByteStreamServer,
    http_listener: HttpListener,
) -> (JoinHandleDropGuard<()>, ByteStreamClient<Channel>) {
    #[derive(Clone)]
    struct Executor;
    impl<F> hyper::rt::Executor<F> for Executor
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        fn execute(&self, fut: F) {
            background_spawn!("executor_spawn", fut);
        }
    }

    let (tx, rx) = unbounded_channel::<Result<DuplexStream, Error>>();
    let mut rx = UnboundedReceiverStream::new(rx);

    let server_spawn = spawn!("grpc_server", async move {
        let http = auto::Builder::new(Executor);
        let mut service = bs_server.into_service();
        // Done in nativelink.rs in real versions
        if http_listener.max_decoding_message_size != 0 {
            service = service.max_decoding_message_size(http_listener.max_decoding_message_size);
        }
        let grpc_service = tonic::service::Routes::new(service);

        let adapted_service = tower::ServiceBuilder::new()
            .map_request(|req: hyper::Request<hyper::body::Incoming>| {
                let (parts, body) = req.into_parts();
                let body = body
                    .map_err(|e| tonic::Status::internal(e.to_string()))
                    .boxed_unsync();
                hyper::Request::from_parts(parts, body)
            })
            .service(grpc_service);

        let hyper_service = TowerToHyperService::new(adapted_service);

        while let Some(stream) = rx.next().await {
            http.serve_connection_with_upgrades(
                TokioIo::new(stream.expect("Failed to get stream")),
                hyper_service.clone(),
            )
            .await
            .expect("Connection failed");
        }
    });

    // Note: This is a dummy address, it will not actually connect to it,
    // instead it will be connecting via mpsc.
    let channel = Endpoint::try_from("http://[::]:50051")
        .unwrap()
        .executor(Executor)
        .connect_with_connector(service_fn(move |_: Uri| {
            let tx = tx.clone();
            async move {
                const MAX_BUFFER_SIZE: usize = 4096;
                let (client, server) = tokio::io::duplex(MAX_BUFFER_SIZE);
                tx.send(Ok(server)).unwrap();
                Result::<_, Error>::Ok(TokioIo::new(client))
            }
        }))
        .await
        .unwrap();

    let client = ByteStreamClient::new(channel);

    (server_spawn, client)
}

#[nativelink_test]
pub async fn chunked_stream_receives_all_data() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    // Setup stream.
    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server, Some(CompressionEncoding::Gzip));

    // Send data.
    let raw_data = {
        // Chunk our data into two chunks to simulate something a client
        // might do.
        const BYTE_SPLIT_OFFSET: usize = 8;

        let raw_data = b"12456789abcdefghijk";

        let resource_name = format!(
            "{}/uploads/{}/blobs/{}/{}",
            INSTANCE_NAME,
            "4dcec57e-1389-4ab5-b188-4a59f22ceb4b", // Randomly generated.
            HASH1,
            raw_data.len()
        );
        let mut write_request = WriteRequest {
            resource_name,
            write_offset: 0,
            finish_write: false,
            data: vec![].into(),
        };
        // Write first chunk of data.
        write_request.write_offset = 0;
        write_request.data = raw_data[..BYTE_SPLIT_OFFSET].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;

        // Write empty set of data (clients are allowed to do this.
        write_request.write_offset = BYTE_SPLIT_OFFSET.try_into().unwrap_or(i64::MAX);
        write_request.data = vec![].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;

        // Write final bit of data.
        write_request.write_offset = BYTE_SPLIT_OFFSET.try_into().unwrap_or(i64::MAX);
        write_request.data = raw_data[BYTE_SPLIT_OFFSET..].into();
        write_request.finish_write = true;
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;

        raw_data
    };
    // Check results of server.
    {
        // One for spawn() future and one for result.
        let server_result = join_handle
            .await
            .expect("Failed to join")
            .expect("Failed write");
        let committed_size = usize::try_from(server_result.into_inner().committed_size)
            .or(Err("Cant convert i64 to usize"))?;
        assert_eq!(committed_size, raw_data.len());

        // Now lets check our store to ensure it was written with proper data.
        assert!(
            store
                .has(DigestInfo::try_new(HASH1, raw_data.len())?)
                .await?
                .is_some(),
            "Not found in store",
        );
        let store_data = store
            .get_part_unchunked(DigestInfo::try_new(HASH1, raw_data.len())?, 0, None)
            .await?;
        assert_eq!(
            core::str::from_utf8(&store_data),
            core::str::from_utf8(raw_data),
            "Expected store to have been updated to new value"
        );
    }

    Ok(())
}

#[nativelink_test]
pub async fn sha256_write_without_digest_segment_populates_cache()
-> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &[u8] = b"sha256 cache entry without a digest segment";

    let hash = sha256_hex(WRITE_DATA);
    let store_manager = make_verify_store_manager().await?;
    let bs_server = Arc::new(make_bytestream_server(&store_manager, None)?);
    let write_resource_name = format!(
        "{INSTANCE_NAME}/uploads/2dccbdca-8d6f-490c-8748-b3c723cf67a8/blobs/{hash}/{}",
        WRITE_DATA.len()
    );

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: write_resource_name,
        write_offset: 0,
        finish_write: true,
        data: WRITE_DATA.to_vec().into(),
    })?))
    .await?;
    drop(tx);
    join_handle.await??;

    let cached_data = read_all_bytes(
        &bs_server,
        ReadRequest {
            resource_name: format!("{INSTANCE_NAME}/blobs/{hash}/{}", WRITE_DATA.len()),
            read_offset: 0,
            read_limit: 0,
        },
    )
    .await?;
    assert_eq!(cached_data, WRITE_DATA);
    Ok(())
}

#[nativelink_test]
pub async fn explicit_blake3_write_overrides_sha256_default_with_warning()
-> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &[u8] = b"content hashed with blake3";

    let hash = blake3_hex(WRITE_DATA);
    let digest = DigestInfo::try_new(&hash, WRITE_DATA.len())?;
    let store_manager = make_verify_store_manager().await?;
    let bs_server = Arc::new(make_bytestream_server(&store_manager, None)?);
    let store = store_manager.get_store("main_cas").unwrap();
    let resource_name = format!(
        "{INSTANCE_NAME}/uploads/9eb44e87-1320-40e7-9154-bf19f3fdf94a/blobs/blake3/{hash}/{}",
        WRITE_DATA.len()
    );

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server, None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: 0,
        finish_write: true,
        data: WRITE_DATA.to_vec().into(),
    })?))
    .await?;
    drop(tx);

    join_handle.await??;
    assert_eq!(store.get_part_unchunked(digest, 0, None).await?, WRITE_DATA);
    assert!(logs_contain(
        "clients using different digest functions generate different cache keys and will not share cache hits"
    ));
    Ok(())
}

#[nativelink_test]
pub async fn resumed_blake3_write_keeps_declared_digest_function()
-> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &[u8] = b"resumed content hashed with blake3";
    const BYTE_SPLIT_OFFSET: usize = 12;

    let hash = blake3_hex(WRITE_DATA);
    let digest = DigestInfo::try_new(&hash, WRITE_DATA.len())?;
    let store_manager = make_verify_store_manager().await?;
    let bs_server = Arc::new(make_bytestream_server(&store_manager, None)?);
    let store = store_manager.get_store("main_cas").unwrap();
    let resource_name = format!(
        "{INSTANCE_NAME}/uploads/4dcec57e-1389-4ab5-b188-4a59f22ceb4b/blobs/blake3/{hash}/{}",
        WRITE_DATA.len()
    );

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: false,
        data: WRITE_DATA[..BYTE_SPLIT_OFFSET].to_vec().into(),
    })?))
    .await?;
    drop(tx);
    assert!(
        join_handle.await?.is_err(),
        "the disconnected partial write should remain resumable"
    );

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server, None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: BYTE_SPLIT_OFFSET.try_into()?,
        finish_write: true,
        data: WRITE_DATA[BYTE_SPLIT_OFFSET..].to_vec().into(),
    })?))
    .await?;
    drop(tx);

    join_handle.await??;
    assert_eq!(store.get_part_unchunked(digest, 0, None).await?, WRITE_DATA);
    Ok(())
}

#[nativelink_test]
pub async fn resume_write_success() -> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &str = "12456789abcdefghijk";

    // Chunk our data into two chunks to simulate something a client
    // might do.
    const BYTE_SPLIT_OFFSET: usize = 8;

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server.clone(), Some(CompressionEncoding::Gzip));

    let resource_name = format!(
        "{}/uploads/{}/blobs/{}/{}",
        INSTANCE_NAME,
        "4dcec57e-1389-4ab5-b188-4a59f22ceb4b", // Randomly generated.
        HASH1,
        WRITE_DATA.len()
    );
    let mut write_request = WriteRequest {
        resource_name,
        write_offset: 0,
        finish_write: false,
        data: vec![].into(),
    };
    {
        // Write first chunk of data.
        write_request.write_offset = 0;
        write_request.data = WRITE_DATA[..BYTE_SPLIT_OFFSET].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    {
        // Now disconnect our stream.
        drop(tx);
        let result = join_handle.await.expect("Failed to join");
        assert_eq!(result.is_err(), true, "Expected error to be returned");
    }
    // Now reconnect.
    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server, Some(CompressionEncoding::Gzip));
    {
        // Write the remainder of our data.
        write_request.write_offset = BYTE_SPLIT_OFFSET.try_into().unwrap_or(i64::MAX);
        write_request.finish_write = true;
        write_request.data = WRITE_DATA[BYTE_SPLIT_OFFSET..].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    {
        // Now disconnect our stream.
        drop(tx);
        join_handle
            .await
            .expect("Failed to join")
            .expect("Failed write");
    }
    {
        // Check to make sure our store recorded the data properly.
        let digest = DigestInfo::try_new(HASH1, WRITE_DATA.len())?;
        assert_eq!(
            store.get_part_unchunked(digest, 0, None).await?,
            WRITE_DATA,
            "Data written to store did not match expected data",
        );
    }
    Ok(())
}

#[nativelink_test]
pub async fn restart_write_success() -> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &str = "12456789abcdefghijk";

    // Chunk our data into two chunks to simulate something a client
    // might do.
    const BYTE_SPLIT_OFFSET: usize = 8;

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server.clone(), Some(CompressionEncoding::Gzip));

    let resource_name = format!(
        "{}/uploads/{}/blobs/{}/{}",
        INSTANCE_NAME,
        "4dcec57e-1389-4ab5-b188-4a59f22ceb4b", // Randomly generated.
        HASH1,
        WRITE_DATA.len()
    );
    let mut write_request = WriteRequest {
        resource_name,
        write_offset: 0,
        finish_write: false,
        data: vec![].into(),
    };
    {
        // Write first chunk of data.
        write_request.write_offset = 0;
        write_request.data = WRITE_DATA[..BYTE_SPLIT_OFFSET].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    {
        // Now disconnect our stream.
        drop(tx);
        let result = join_handle.await.expect("Failed to join");
        assert_eq!(result.is_err(), true, "Expected error to be returned");
    }
    // Now reconnect.
    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server, Some(CompressionEncoding::Gzip));
    {
        // Write first chunk of data again.
        write_request.write_offset = 0;
        write_request.data = WRITE_DATA[..BYTE_SPLIT_OFFSET].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    {
        // Write the remainder of our data.
        write_request.write_offset = BYTE_SPLIT_OFFSET.try_into().unwrap_or(i64::MAX);
        write_request.finish_write = true;
        write_request.data = WRITE_DATA[BYTE_SPLIT_OFFSET..].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    {
        // Now disconnect our stream.
        drop(tx);
        let result = join_handle.await.expect("Failed to join");
        assert!(result.is_ok(), "Expected success to be returned");
    }
    {
        // Check to make sure our store recorded the data properly.
        let digest = DigestInfo::try_new(HASH1, WRITE_DATA.len())?;
        assert_eq!(
            store.get_part_unchunked(digest, 0, None).await?,
            WRITE_DATA,
            "Data written to store did not match expected data",
        );
    }
    Ok(())
}

#[nativelink_test]
pub async fn restart_mid_stream_write_success() -> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &str = "12456789abcdefghijk";

    // Chunk our data into two chunks to simulate something a client
    // might do.
    const BYTE_SPLIT_OFFSET: usize = 8;

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server.clone(), Some(CompressionEncoding::Gzip));

    let resource_name = format!(
        "{}/uploads/{}/blobs/{}/{}",
        INSTANCE_NAME,
        "4dcec57e-1389-4ab5-b188-4a59f22ceb4b", // Randomly generated.
        HASH1,
        WRITE_DATA.len()
    );
    let mut write_request = WriteRequest {
        resource_name,
        write_offset: 0,
        finish_write: false,
        data: vec![].into(),
    };
    {
        // Write first chunk of data.
        write_request.write_offset = 0;
        write_request.data = WRITE_DATA[..BYTE_SPLIT_OFFSET].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    {
        // Now disconnect our stream.
        drop(tx);
        let result = join_handle.await.expect("Failed to join");
        assert_eq!(result.is_err(), true, "Expected error to be returned");
    }
    // Now reconnect.
    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server, Some(CompressionEncoding::Gzip));
    {
        // Write some of the first chunk of data again.
        write_request.write_offset = 2;
        write_request.data = WRITE_DATA[2..BYTE_SPLIT_OFFSET].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    {
        // Write the remainder of our data.
        write_request.write_offset = BYTE_SPLIT_OFFSET.try_into().unwrap_or(i64::MAX);
        write_request.finish_write = true;
        write_request.data = WRITE_DATA[BYTE_SPLIT_OFFSET..].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    {
        // Now disconnect our stream.
        drop(tx);
        let result = join_handle.await.expect("Failed to join");
        assert!(result.is_ok(), "Expected success to be returned");
    }
    {
        // Check to make sure our store recorded the data properly.
        let digest = DigestInfo::try_new(HASH1, WRITE_DATA.len())?;
        assert_eq!(
            store.get_part_unchunked(digest, 0, None).await?,
            WRITE_DATA,
            "Data written to store did not match expected data",
        );
    }
    Ok(())
}

#[nativelink_test]
pub async fn ensure_write_is_not_done_until_write_request_is_set()
-> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &str = "12456789abcdefghijk";

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    // Setup stream.
    let (tx, stream) = make_stream(Some(CompressionEncoding::Gzip));
    let mut write_fut = bs_server.write(Request::new(stream));

    let resource_name = make_resource_name(WRITE_DATA.len());
    let mut write_request = WriteRequest {
        resource_name,
        write_offset: 0,
        finish_write: false,
        data: vec![].into(),
    };
    {
        // Write our data.
        write_request.write_offset = 0;
        write_request.data = WRITE_DATA[..].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    // Note: We have to pull multiple times because there are multiple futures
    // joined onto this one future and we need to ensure we run the state machine as
    // far as possible.
    for _ in 0..100 {
        assert!(
            poll!(&mut write_fut).is_pending(),
            "Expected the future to not be completed yet"
        );
    }
    {
        // Write our EOF.
        write_request.write_offset = WRITE_DATA.len().try_into().unwrap_or(i64::MAX);
        write_request.finish_write = true;
        write_request.data.clear();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    let mut result = None;
    for _ in 0..100 {
        if let Poll::Ready(r) = poll!(&mut write_fut) {
            result = Some(r);
            break;
        }
    }
    {
        // Check our results.
        assert_eq!(
            result
                .err_tip(|| "bs_server.write never returned a value")?
                .err_tip(|| "bs_server.write returned an error")?
                .into_inner(),
            WriteResponse {
                committed_size: WRITE_DATA.len().try_into().unwrap_or(i64::MAX)
            },
            "Expected Responses to match"
        );
    }
    {
        // Check to make sure our store recorded the data properly.
        let digest = DigestInfo::try_new(HASH1, WRITE_DATA.len())?;
        assert_eq!(
            store.get_part_unchunked(digest, 0, None).await?,
            WRITE_DATA,
            "Data written to store did not match expected data",
        );
    }
    Ok(())
}

#[nativelink_test]
pub async fn zstd_write_committed_size_matches_wire_bytes()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(store_manager.as_ref(), None, true)
            .expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let raw_data = "zstd ByteStream committed_size regression ".repeat(256);
    let compressed_data = zstd::bulk::compress(raw_data.as_bytes(), 3)?;
    assert!(
        compressed_data.len() < raw_data.len(),
        "test data must compress to reproduce the committed_size mismatch"
    );

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server, None);
    let hash = sha256_hex(raw_data.as_bytes());
    let resource_name = make_compressed_resource_name(
        "4dcec57e-1389-4ab5-b188-4a59f22ceb4b",
        &hash,
        raw_data.len(),
    );
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: 0,
        finish_write: true,
        data: compressed_data.clone().into(),
    })?))
    .await?;

    let server_result = join_handle
        .await
        .expect("Failed to join")
        .expect("Failed write");

    let digest = DigestInfo::try_new(&hash, raw_data.len())?;
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?.as_ref(),
        raw_data.as_bytes(),
        "server should store the decompressed bytes"
    );

    let committed_size = server_result.into_inner().committed_size;
    assert!(
        committed_size == -1
            || committed_size == compressed_data.len().try_into().unwrap_or(i64::MAX),
        "compressed write committed_size must be -1 or the compressed byte count {}; got {} for uncompressed size {}",
        compressed_data.len(),
        committed_size,
        raw_data.len()
    );

    Ok(())
}

#[nativelink_test]
pub async fn zstd_write_allows_wire_bytes_larger_than_digest_size()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = b"x";
    let compressed_data = zstd::bulk::compress(raw_data, 3)?;
    assert!(
        compressed_data.len() > raw_data.len(),
        "test data must expand when compressed to cover compressed wire sizes larger than the digest"
    );

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(store_manager.as_ref(), None, true)
            .expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server, None);
    let hash = sha256_hex(raw_data);
    let resource_name = make_compressed_resource_name(
        "4dcec57e-1389-4ab5-b188-4a59f22ceb4c",
        &hash,
        raw_data.len(),
    );
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: 0,
        finish_write: true,
        data: compressed_data.clone().into(),
    })?))
    .await?;

    let server_result = join_handle
        .await
        .expect("Failed to join")
        .expect("Failed write");

    let digest = DigestInfo::try_new(&hash, raw_data.len())?;
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?.as_ref(),
        raw_data,
        "server should store the decompressed bytes"
    );

    assert_eq!(
        server_result.into_inner().committed_size,
        compressed_data.len().try_into().unwrap_or(i64::MAX),
        "compressed write should report the compressed wire byte count"
    );

    Ok(())
}

#[nativelink_test]
pub async fn zstd_write_rejected_when_remote_cache_compression_disabled()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = b"compression disabled";
    let compressed_data = zstd::bulk::compress(raw_data, 3)?;

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server, None);
    let hash = sha256_hex(raw_data);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: make_compressed_resource_name(
            "4dcec57e-1389-4ab5-b188-4a59f22ceb54",
            &hash,
            raw_data.len(),
        ),
        write_offset: 0,
        finish_write: true,
        data: compressed_data.into(),
    })?))
    .await?;

    let Err(status) = join_handle.await.expect("Failed to join") else {
        panic!("zstd write should fail when remote cache compression is disabled");
    };
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(
        status
            .message()
            .contains("Remote cache compression is not supported"),
        "unexpected error: {}",
        status.message()
    );

    Ok(())
}

#[nativelink_test]
pub async fn zstd_write_rejects_decompressed_digest_mismatch()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = b"valid zstd payload with wrong digest";
    let compressed_data = zstd::bulk::compress(raw_data, 3)?;

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(store_manager.as_ref(), None, true)
            .expect("Failed to make server"),
    );

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server, None);
    let wrong_hash = sha256_hex(b"different data");
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: make_compressed_resource_name(
            "4dcec57e-1389-4ab5-b188-4a59f22ceb55",
            &wrong_hash,
            raw_data.len(),
        ),
        write_offset: 0,
        finish_write: true,
        data: compressed_data.into(),
    })?))
    .await?;

    let Err(status) = join_handle.await.expect("Failed to join") else {
        panic!("zstd write should fail when decompressed digest mismatches");
    };
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(
        status.message().contains("Decompressed digest"),
        "unexpected error: {}",
        status.message()
    );

    Ok(())
}

#[nativelink_test]
pub async fn compressed_blobs_identity_write_and_read_use_identity_path()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = Bytes::from_static(b"identity compressed-blobs payload");
    let hash = sha256_hex(raw_data.as_ref());

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: make_compressed_resource_name_with_compressor(
            "identity",
            "4dcec57e-1389-4ab5-b188-4a59f22ceb56",
            &hash,
            raw_data.len(),
        ),
        write_offset: 0,
        finish_write: true,
        data: raw_data.clone(),
    })?))
    .await?;

    let server_result = join_handle
        .await
        .expect("Failed to join")
        .expect("Failed write");
    assert_eq!(
        server_result.into_inner().committed_size,
        raw_data.len().try_into().unwrap_or(i64::MAX)
    );

    let digest = DigestInfo::try_new(&hash, raw_data.len())?;
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?,
        raw_data,
        "identity compressed-blobs write should store raw bytes"
    );

    let read_data = read_all_bytes(
        bs_server.as_ref(),
        ReadRequest {
            resource_name: format!(
                "{}/compressed-blobs/identity/{}/{}",
                INSTANCE_NAME,
                hash,
                raw_data.len()
            ),
            read_offset: 0,
            read_limit: raw_data.len().try_into().unwrap_or(i64::MAX),
        },
    )
    .await?;

    assert_eq!(read_data.as_slice(), raw_data.as_ref());

    Ok(())
}

#[nativelink_test]
pub async fn zstd_write_streams_chunked_compressed_upload()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = "streamed zstd upload ".repeat(4096);
    let compressed_data = zstd::bulk::compress(raw_data.as_bytes(), 3)?;
    assert!(
        compressed_data.len() > 16,
        "test data must produce multiple compressed chunks"
    );

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(store_manager.as_ref(), None, true)
            .expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server, None);
    let hash = sha256_hex(raw_data.as_bytes());
    let resource_name = make_compressed_resource_name(
        "4dcec57e-1389-4ab5-b188-4a59f22ceb4d",
        &hash,
        raw_data.len(),
    );

    let mut write_offset = 0usize;
    while write_offset < compressed_data.len() {
        let end = (write_offset + 7).min(compressed_data.len());
        tx.send(Frame::data(encode_stream_proto(&WriteRequest {
            resource_name: resource_name.clone(),
            write_offset: write_offset.try_into().unwrap_or(i64::MAX),
            finish_write: end == compressed_data.len(),
            data: Bytes::copy_from_slice(&compressed_data[write_offset..end]),
        })?))
        .await?;
        write_offset = end;
    }

    let server_result = join_handle
        .await
        .expect("Failed to join")
        .expect("Failed write");
    assert_eq!(
        server_result.into_inner().committed_size,
        compressed_data.len().try_into().unwrap_or(i64::MAX)
    );

    let digest = DigestInfo::try_new(&hash, raw_data.len())?;
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?.as_ref(),
        raw_data.as_bytes()
    );

    Ok(())
}

#[nativelink_test]
pub async fn zstd_write_rejects_mismatched_compressed_write_offset_before_decompressing()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = b"offset check";

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(store_manager.as_ref(), None, true)
            .expect("Failed to make server"),
    );

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server, None);
    let hash = sha256_hex(raw_data);
    let resource_name = make_compressed_resource_name(
        "4dcec57e-1389-4ab5-b188-4a59f22ceb50",
        &hash,
        raw_data.len(),
    );
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: 1,
        finish_write: true,
        data: Bytes::from_static(b"not zstd"),
    })?))
    .await?;

    let status = join_handle
        .await
        .expect("Failed to join")
        .expect_err("Expected compressed write to fail");
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(
        status.message().contains("out of order compressed data"),
        "unexpected error: {}",
        status.message()
    );

    Ok(())
}

#[nativelink_test]
pub async fn zstd_write_query_status_reports_compressed_wire_bytes()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = "compressed query progress ".repeat(128);
    let compressed_data = zstd::bulk::compress(raw_data.as_bytes(), 3)?;
    let first_chunk_len = compressed_data.len() / 2;
    assert!(first_chunk_len > 0);

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(store_manager.as_ref(), None, true)
            .expect("Failed to make server"),
    );

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    let hash = sha256_hex(raw_data.as_bytes());
    let resource_name = make_compressed_resource_name(
        "4dcec57e-1389-4ab5-b188-4a59f22ceb51",
        &hash,
        raw_data.len(),
    );

    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: false,
        data: Bytes::copy_from_slice(&compressed_data[..first_chunk_len]),
    })?))
    .await?;

    let mut status_response = None;
    for _ in 0..100 {
        yield_now().await;
        let response = bs_server
            .query_write_status(Request::new(QueryWriteStatusRequest {
                resource_name: resource_name.clone(),
            }))
            .await?
            .into_inner();
        if response.committed_size == first_chunk_len.try_into().unwrap_or(i64::MAX) {
            status_response = Some(response);
            break;
        }
    }
    assert_eq!(
        status_response.err_tip(|| "compressed write progress was not reported")?,
        QueryWriteStatusResponse {
            committed_size: first_chunk_len.try_into().unwrap_or(i64::MAX),
            complete: false,
        }
    );

    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: first_chunk_len.try_into().unwrap_or(i64::MAX),
        finish_write: true,
        data: Bytes::copy_from_slice(&compressed_data[first_chunk_len..]),
    })?))
    .await?;

    let server_result = join_handle
        .await
        .expect("Failed to join")
        .expect("Failed write");
    assert_eq!(
        server_result.into_inner().committed_size,
        compressed_data.len().try_into().unwrap_or(i64::MAX)
    );

    Ok(())
}

#[nativelink_test]
pub async fn out_of_order_data_fails() -> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &str = "12456789abcdefghijk";

    // Chunk our data into two chunks to simulate something a client
    // might do.
    const BYTE_SPLIT_OFFSET: usize = 8;

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );

    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server, Some(CompressionEncoding::Gzip));

    let resource_name = make_resource_name(WRITE_DATA.len());
    let mut write_request = WriteRequest {
        resource_name,
        write_offset: 0,
        finish_write: false,
        data: vec![].into(),
    };
    {
        // Write first chunk of data.
        write_request.write_offset = 0;
        write_request.data = WRITE_DATA[..BYTE_SPLIT_OFFSET].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    {
        // Write data it already has.
        write_request.write_offset = (BYTE_SPLIT_OFFSET - 1).try_into().unwrap_or(i64::MAX);
        write_request.data = WRITE_DATA[(BYTE_SPLIT_OFFSET - 1)..].into();
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
    }
    assert!(
        join_handle.await.expect("Failed to join").is_err(),
        "Expected error to be returned"
    );
    {
        // Make sure stream was closed.
        write_request.write_offset = (BYTE_SPLIT_OFFSET - 1).try_into().unwrap_or(i64::MAX);
        write_request.data = WRITE_DATA[(BYTE_SPLIT_OFFSET - 1)..].into();
        assert!(
            tx.send(Frame::data(encode_stream_proto(&write_request)?))
                .await
                .is_err(),
            "Expected error to be returned"
        );
    }
    Ok(())
}

#[nativelink_test]
pub async fn upload_zero_byte_chunk() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server, Some(CompressionEncoding::Gzip));

    let resource_name = make_resource_name(0);
    let write_request = WriteRequest {
        resource_name,
        write_offset: 0,
        finish_write: true,
        data: vec![].into(),
    };

    {
        // Write our zero byte data.
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
        // Wait for stream to finish.
        join_handle
            .await
            .expect("Failed to join")
            .expect("Failed write");
    }
    {
        // Check to make sure our store recorded the data properly.
        let data = store
            .get_part_unchunked(DigestInfo::try_new(HASH1, 0)?, 0, None)
            .await?;
        assert_eq!(data, "", "Expected data to exist and be empty");
    }
    Ok(())
}

#[nativelink_test]
pub async fn disallow_negative_write_offset() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );

    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server, Some(CompressionEncoding::Gzip));

    let resource_name = make_resource_name(0);
    let write_request = WriteRequest {
        resource_name,
        write_offset: -1,
        finish_write: true,
        data: vec![].into(),
    };

    {
        // Write our zero byte data.
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
        // Expect the write command to fail.
        assert!(join_handle.await.expect("Failed to join").is_err());
    }
    Ok(())
}

#[nativelink_test]
pub async fn out_of_sequence_write() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );

    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server, Some(CompressionEncoding::Gzip));

    let resource_name = make_resource_name(100);
    let write_request = WriteRequest {
        resource_name,
        write_offset: 10,
        finish_write: false,
        data: "TEST".into(),
    };

    {
        // Write our zero byte data.
        tx.send(Frame::data(encode_stream_proto(&write_request)?))
            .await?;
        // Expect the write command to fail.
        assert!(join_handle.await.expect("Failed to join").is_err());
    }
    Ok(())
}

#[nativelink_test]
pub async fn chunked_stream_reads_small_set_of_data() -> Result<(), Box<dyn core::error::Error>> {
    const VALUE1: &str = "12456789abcdefghijk";

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    store.update_oneshot(digest, VALUE1.into()).await?;

    let read_request = ReadRequest {
        resource_name: format!("{}/blobs/{}/{}", INSTANCE_NAME, HASH1, VALUE1.len()),
        read_offset: 0,
        read_limit: VALUE1.len().try_into().unwrap_or(i64::MAX),
    };
    let mut read_stream = bs_server
        .read(Request::new(read_request))
        .await?
        .into_inner();
    {
        let mut roundtrip_data = Vec::with_capacity(VALUE1.len());
        while let Some(result_read_response) = read_stream.next().await {
            roundtrip_data.append(&mut result_read_response?.data.to_vec());
        }
        assert_eq!(
            roundtrip_data,
            VALUE1.as_bytes(),
            "Expected response to match what is in store"
        );
    }

    assert!(logs_contain(
        "Starting bytestream request resource_name=\"foo_instance_name/blobs/0123456789abcdef000000000000000000000000000000000123456789abcdef/19\" instance_name=\"foo_instance_name\" expected_size=19"
    ));

    logs_assert(|lines| {
        for line in lines {
            // elapsed value varies due to timing, so can't exact match
            if line.contains("Completed bytestream request elapsed=") && line.contains("resource_name=\"foo_instance_name/blobs/0123456789abcdef000000000000000000000000000000000123456789abcdef/19\" instance_name=\"foo_instance_name\" expected_size=19") {
                return Ok(());
            }
        }
        Err("No completion log!".into())
    });

    Ok(())
}

#[nativelink_test]
pub async fn zstd_read_returns_compressed_bytes_that_decompress_to_stored_blob()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = Bytes::from("zstd ByteStream compressed read ".repeat(256));
    let hash = sha256_hex(raw_data.as_ref());

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(store_manager.as_ref(), None, true)
            .expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let digest = DigestInfo::try_new(&hash, raw_data.len())?;
    store.update_oneshot(digest, raw_data.clone()).await?;

    let read_request = ReadRequest {
        resource_name: format!(
            "{}/compressed-blobs/zstd/{}/{}",
            INSTANCE_NAME,
            hash,
            raw_data.len()
        ),
        read_offset: 0,
        read_limit: 0,
    };
    let mut read_stream = bs_server
        .read(Request::new(read_request))
        .await?
        .into_inner();

    let mut compressed_data = Vec::new();
    while let Some(result_read_response) = read_stream.next().await {
        compressed_data.extend_from_slice(&result_read_response?.data);
    }

    assert!(
        !compressed_data.is_empty(),
        "Expected compressed read response to contain data"
    );
    assert_ne!(
        compressed_data.as_slice(),
        raw_data.as_ref(),
        "Expected compressible test data to differ from zstd wire bytes"
    );

    let decompressed_data = zstd::bulk::decompress(&compressed_data, raw_data.len())?;
    assert_eq!(
        decompressed_data.as_slice(),
        raw_data.as_ref(),
        "Expected decompressed read response to match stored raw blob"
    );

    Ok(())
}

#[nativelink_test]
pub async fn zstd_read_rejected_when_remote_cache_compression_disabled()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = Bytes::from_static(b"compression disabled read");
    let hash = sha256_hex(raw_data.as_ref());

    let store_manager = make_store_manager().await?;
    let bs_server =
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server");

    let Err(status) = bs_server
        .read(Request::new(ReadRequest {
            resource_name: format!(
                "{}/compressed-blobs/zstd/{}/{}",
                INSTANCE_NAME,
                hash,
                raw_data.len()
            ),
            read_offset: 0,
            read_limit: 0,
        }))
        .await
    else {
        panic!("zstd read should fail when remote cache compression is disabled");
    };

    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(
        status
            .message()
            .contains("Remote cache compression is not supported"),
        "unexpected error: {}",
        status.message()
    );

    Ok(())
}

#[nativelink_test]
pub async fn zstd_read_chunks_compressed_wire_bytes_by_configured_stream_size()
-> Result<(), Box<dyn core::error::Error>> {
    const MAX_BYTES_PER_STREAM: usize = 1;

    let raw_data = Bytes::from("zstd ByteStream compressed chunked read ".repeat(256));
    let hash = sha256_hex(raw_data.as_ref());

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(
            store_manager.as_ref(),
            Some(vec![WithInstanceName {
                instance_name: INSTANCE_NAME.to_string(),
                config: ByteStreamConfig {
                    cas_store: "main_cas".to_string(),
                    max_bytes_per_stream: MAX_BYTES_PER_STREAM,
                    ..Default::default()
                },
            }]),
            true,
        )
        .expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let digest = DigestInfo::try_new(&hash, raw_data.len())?;
    store.update_oneshot(digest, raw_data.clone()).await?;

    let read_request = ReadRequest {
        resource_name: format!(
            "{}/compressed-blobs/zstd/{}/{}",
            INSTANCE_NAME,
            hash,
            raw_data.len()
        ),
        read_offset: 0,
        read_limit: 0,
    };
    let mut read_stream = bs_server
        .read(Request::new(read_request))
        .await?
        .into_inner();

    let mut compressed_data = Vec::new();
    let mut chunk_lengths = Vec::new();
    while let Some(result_read_response) = read_stream.next().await {
        let data = result_read_response?.data;
        chunk_lengths.push(data.len());
        compressed_data.extend_from_slice(&data);
    }

    assert!(
        chunk_lengths.len() > 1,
        "Expected compressed read response to be split into multiple chunks"
    );
    assert!(
        chunk_lengths
            .iter()
            .all(|chunk_len| *chunk_len <= MAX_BYTES_PER_STREAM),
        "Expected compressed read chunks {chunk_lengths:?} to respect max_bytes_per_stream {MAX_BYTES_PER_STREAM}"
    );

    let decompressed_data = zstd::bulk::decompress(&compressed_data, raw_data.len())?;
    assert_eq!(
        decompressed_data.as_slice(),
        raw_data.as_ref(),
        "Expected decompressed chunked read response to match stored raw blob"
    );

    Ok(())
}

#[nativelink_test]
pub async fn zstd_read_offset_applies_to_uncompressed_blob()
-> Result<(), Box<dyn core::error::Error>> {
    let raw_data = Bytes::from(
        (0usize..4096)
            .map(|i| u8::try_from((i * 31 + i / 7) % 251).expect("modulo 251 fits in u8"))
            .collect::<Vec<_>>(),
    );
    let hash = sha256_hex(raw_data.as_ref());

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(store_manager.as_ref(), None, true)
            .expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let digest = DigestInfo::try_new(&hash, raw_data.len())?;
    store.update_oneshot(digest, raw_data.clone()).await?;

    let read_offset = 13usize;

    let ranged_data = read_all_bytes(
        bs_server.as_ref(),
        ReadRequest {
            resource_name: format!(
                "{}/compressed-blobs/zstd/{}/{}",
                INSTANCE_NAME,
                hash,
                raw_data.len()
            ),
            read_offset: read_offset.try_into().unwrap_or(i64::MAX),
            read_limit: 0,
        },
    )
    .await?;

    let decompressed_data = zstd::bulk::decompress(&ranged_data, raw_data.len() - read_offset)?;
    assert_eq!(
        decompressed_data.as_slice(),
        &raw_data.as_ref()[read_offset..],
        "Expected read_offset to apply to the uncompressed blob before compression"
    );

    Ok(())
}

#[nativelink_test]
pub async fn zstd_read_rejects_nonzero_read_limit() -> Result<(), Box<dyn core::error::Error>> {
    let raw_data = Bytes::from(
        (0usize..8192)
            .map(|i| u8::try_from((i * 17 + i / 3) % 251).expect("modulo 251 fits in u8"))
            .collect::<Vec<_>>(),
    );
    let hash = sha256_hex(raw_data.as_ref());

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server_with_remote_cache_compression(store_manager.as_ref(), None, true)
            .expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let digest = DigestInfo::try_new(&hash, raw_data.len())?;
    store.update_oneshot(digest, raw_data.clone()).await?;

    let Err(status) = bs_server
        .read(Request::new(ReadRequest {
            resource_name: format!(
                "{}/compressed-blobs/zstd/{}/{}",
                INSTANCE_NAME,
                hash,
                raw_data.len()
            ),
            read_offset: 0,
            read_limit: 1,
        }))
        .await
    else {
        panic!("compressed read with read_limit should fail");
    };

    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(
        status.message().contains("read_limit must be 0"),
        "unexpected error: {}",
        status.message()
    );

    Ok(())
}

#[nativelink_test]
pub async fn chunked_stream_reads_10mb_of_data() -> Result<(), Box<dyn core::error::Error>> {
    const DATA_SIZE: usize = 10_000_000;

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();

    let mut raw_data = vec![41u8; DATA_SIZE];
    // Change just a few bits to ensure we don't get same packet
    // over and over.
    raw_data[5] = 42u8;
    raw_data[DATA_SIZE - 2] = 43u8;

    let data_len = raw_data.len();
    let digest = DigestInfo::try_new(HASH1, data_len)?;
    store
        .update_oneshot(digest, raw_data.clone().into())
        .await?;

    let read_request = ReadRequest {
        resource_name: format!("{}/blobs/{}/{}", INSTANCE_NAME, HASH1, raw_data.len()),
        read_offset: 0,
        read_limit: raw_data.len().try_into().unwrap_or(i64::MAX),
    };
    let mut read_stream = bs_server
        .read(Request::new(read_request))
        .await?
        .into_inner();
    {
        let mut roundtrip_data = Vec::with_capacity(raw_data.len());
        assert!(
            !raw_data.is_empty(),
            "Expected at least one byte to be sent"
        );
        while let Some(result_read_response) = read_stream.next().await {
            roundtrip_data.append(&mut result_read_response?.data.to_vec());
        }
        assert_eq!(
            roundtrip_data, raw_data,
            "Expected response to match what is in store"
        );
    }
    Ok(())
}

// An unknown instance name is a bad argument, not a server fault. Bazel
// retries INTERNAL with backoff but fails fast on INVALID_ARGUMENT.
#[nativelink_test]
pub async fn read_unknown_instance_is_invalid_argument() -> Result<(), Box<dyn core::error::Error>>
{
    let store_manager = make_store_manager().await?;
    let bs_server = make_bytestream_server(store_manager.as_ref(), None)?;
    let Err(status) = bs_server
        .read(Request::new(ReadRequest {
            resource_name: format!("unknown_instance/blobs/{HASH1}/55"),
            read_offset: 0,
            read_limit: 0,
        }))
        .await
    else {
        panic!("a read for an unknown instance must fail");
    };
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    Ok(())
}

/// A bug was found in early development where we could deadlock when reading a stream if the
/// store backend resulted in an error. This was because we were not shutting down the stream
/// when on the backend store error which caused the `AsyncReader` to block forever because the
/// stream was never shutdown.
#[nativelink_test]
pub async fn read_with_not_found_does_not_deadlock() -> Result<(), Error> {
    let store_manager = make_store_manager()
        .await
        .err_tip(|| "Couldn't get store manager")?;
    let mut read_stream = {
        let bs_server = make_bytestream_server(store_manager.as_ref(), None)
            .err_tip(|| "Couldn't make store")?;
        let read_request = ReadRequest {
            resource_name: format!(
                "{}/blobs/{}/{}",
                INSTANCE_NAME,
                HASH1,
                55, // Dummy value
            ),
            read_offset: 0,
            read_limit: 55,
        };
        // This should fail because there's no data in the store yet.
        bs_server
            .read(Request::new(read_request))
            .await
            .err_tip(|| "Couldn't send read")?
            .into_inner()
    };
    // We need to give a chance for the other spawns to do some work before we poll.
    yield_now().await;
    {
        let result_fut = read_stream.next();

        let result = result_fut.await.err_tip(|| "Expected result to be ready")?;
        let expected_err_str = "code: 'Some requested entity was not found', message: \"Key Digest(DigestInfo(\\\"0123456789abcdef000000000000000000000000000000000123456789abcdef-55\\\")) not found\"";
        assert_eq!(
            Error::from(result.unwrap_err()),
            make_err!(Code::NotFound, "{expected_err_str}"),
            "Expected error data to match"
        );
    }
    Ok(())
}

#[nativelink_test]
pub async fn test_query_write_status_smoke_test() -> Result<(), Box<dyn core::error::Error>> {
    const BYTE_SPLIT_OFFSET: usize = 8;

    let store_manager = make_store_manager()
        .await
        .expect("Failed to make store manager");
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );

    let raw_data = b"12456789abcdefghijk";
    let resource_name = make_resource_name(raw_data.len());

    {
        // If the write does not exist it should respond with a 0 size.
        // This is because the client may have tried to write, but the
        // connection closed before the payload had been received.
        let response = bs_server
            .query_write_status(Request::new(QueryWriteStatusRequest {
                resource_name: resource_name.clone(),
            }))
            .await;
        assert_eq!(
            response.unwrap().into_inner(),
            QueryWriteStatusResponse {
                committed_size: 0,
                complete: false,
            }
        );
    }

    // Setup stream.
    let (tx, join_handle) =
        make_stream_and_writer_spawn(bs_server.clone(), Some(CompressionEncoding::Gzip));

    let mut write_request = WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: false,
        data: vec![].into(),
    };

    // Write first chunk of data.
    write_request.write_offset = 0;
    write_request.data = raw_data[..BYTE_SPLIT_OFFSET].into();
    tx.send(Frame::data(encode_stream_proto(&write_request)?))
        .await?;

    {
        // Check to see if our request is active.
        yield_now().await;
        let data = bs_server
            .query_write_status(Request::new(QueryWriteStatusRequest {
                resource_name: resource_name.clone(),
            }))
            .await?;
        assert_eq!(
            data.into_inner(),
            QueryWriteStatusResponse {
                committed_size: write_request.data.len().try_into().unwrap_or(i64::MAX),
                complete: false,
            }
        );
    }

    // Finish writing our data.
    write_request.write_offset = BYTE_SPLIT_OFFSET.try_into().unwrap_or(i64::MAX);
    write_request.data = raw_data[BYTE_SPLIT_OFFSET..].into();
    write_request.finish_write = true;
    tx.send(Frame::data(encode_stream_proto(&write_request)?))
        .await?;

    {
        // Now that it's done uploading, ensure it returns a success when requested again.
        yield_now().await;
        let data = bs_server
            .query_write_status(Request::new(QueryWriteStatusRequest { resource_name }))
            .await?;
        assert_eq!(
            data.into_inner(),
            QueryWriteStatusResponse {
                committed_size: raw_data.len().try_into().unwrap_or(i64::MAX),
                complete: true,
            }
        );
    }
    join_handle
        .await
        .expect("Failed to join")
        .expect("Failed write");
    Ok(())
}

#[nativelink_test]
pub async fn max_decoding_message_size_test() -> Result<(), Box<dyn core::error::Error>> {
    const MAX_MESSAGE_SIZE: usize = 1024 * 1024; // 1MB.

    // This is the size of the wrapper proto around the data.
    const WRITE_REQUEST_MSG_WRAPPER_SIZE: usize = 150;

    let store_manager = make_store_manager().await?;
    let config = vec![WithInstanceName {
        instance_name: INSTANCE_NAME.to_string(),
        config: ByteStreamConfig {
            cas_store: "main_cas".to_string(),
            ..Default::default()
        },
    }];
    let bs_server = make_bytestream_server(store_manager.as_ref(), Some(config))
        .expect("Failed to make server");
    let (server_join_handle, mut bs_client) = server_and_client_stub(
        bs_server,
        HttpListener {
            max_decoding_message_size: MAX_MESSAGE_SIZE,
            ..Default::default()
        },
    )
    .await;

    {
        // Test to ensure if we send exactly our max message size, it will succeed.
        let data = Bytes::from(vec![0u8; MAX_MESSAGE_SIZE - WRITE_REQUEST_MSG_WRAPPER_SIZE]);
        let write_request = WriteRequest {
            resource_name: make_resource_name(data.len()),
            write_offset: 0,
            finish_write: true,
            data,
        };

        let (tx, rx) = unbounded_channel();
        let rx = UnboundedReceiverStream::new(rx);

        tx.send(write_request).expect("Failed to send data");

        let result = bs_client.write(Request::new(rx)).await;
        assert!(result.is_ok(), "Expected success, got {result:?}");
    }
    {
        // Test to ensure if we send exactly our max message size plus one, it will fail.
        let data = Bytes::from(vec![
            0u8;
            MAX_MESSAGE_SIZE - WRITE_REQUEST_MSG_WRAPPER_SIZE + 1
        ]);
        let write_request = WriteRequest {
            resource_name: make_resource_name(data.len()),
            write_offset: 0,
            finish_write: true,
            data,
        };

        let (tx, rx) = unbounded_channel();
        let rx = UnboundedReceiverStream::new(rx);

        tx.send(write_request).expect("Failed to send data");

        let result = bs_client.write(Request::new(rx)).await;
        assert!(result.is_err(), "Expected error, got {result:?}");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Error, decoded message length too large"),
            "Message should be too large message"
        );
    }

    drop(bs_client);
    // Wait for server to shutdown. This should happen when `bs_client` is dropped.
    server_join_handle.await.expect("Failed to join");

    Ok(())
}

#[nativelink_test]
async fn write_too_many_bytes_fails() -> Result<(), Box<dyn core::error::Error>> {
    const MAX_MESSAGE_SIZE: usize = 3;
    const DATA_SIZE: usize = 4;

    let (tx, join_handle) = make_stream_and_writer_spawn(
        Arc::new(make_bytestream_server(make_store_manager().await?.as_ref(), None).unwrap()),
        None,
    );

    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: make_resource_name(MAX_MESSAGE_SIZE),
        write_offset: 0,
        finish_write: true,
        data: vec![0u8; DATA_SIZE].into(),
    })?))
    .await?;

    drop(tx);

    let err = join_handle
        .await?
        .expect_err("Expected an error for sending too many bytes");

    assert!(
        err.to_string().contains("Sent too much data"),
        "Got wrong error: {err:?}"
    );
    Ok(())
}

// NOTE: UUID collision fix has been verified manually.
// When two uploads use the same UUID and one is active, the server generates
// a unique UUID using nanosecond timestamp for the second upload.
// This prevents the "Cannot upload same UUID simultaneously" error that occurred
// in production with large C++ builds using Bazel.
// Manual testing shows the warning: "UUID collision detected, generating unique UUID"
// and both uploads complete successfully.

#[nativelink_test]
async fn uuid_collision_does_not_deadlock() -> Result<(), Box<dyn core::error::Error>> {
    // Two Write RPCs share a UUID while the first is mid-stream
    // (Entry::Occupied + idle_stream == None — Case 3 in
    // create_or_join_upload_stream). The server must release the
    // active_uploads lock before re-acquiring it for the unique-key insert,
    // otherwise it self-deadlocks on parking_lot's non-reentrant Mutex.
    //
    // A std::thread watchdog hard-exits at 5 s: tokio::time::timeout does
    // not reliably fire when a runtime worker is parked on a sync mutex.
    use core::sync::atomic::{AtomicBool, Ordering};

    struct WatchdogGuard(Arc<AtomicBool>);
    impl Drop for WatchdogGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    const DATA: &[u8] = &[0u8; 10];
    let resource_name = make_resource_name(DATA.len());

    let done = Arc::new(AtomicBool::new(false));
    let _wd = WatchdogGuard(done.clone());
    std::thread::spawn({
        let done = done.clone();
        move || {
            std::thread::sleep(Duration::from_secs(5));
            if !done.load(Ordering::SeqCst) {
                eprintln!("watchdog: timed out — UUID collision deadlock still present");
                std::process::exit(2);
            }
        }
    });

    let bs_server = Arc::new(
        make_bytestream_server(make_store_manager().await?.as_ref(), None)
            .expect("Failed to make server"),
    );

    // Write 1: keep the stream open with partial data so the UUID lands in
    // active_uploads with idle_stream == None.
    let (tx1, _join1) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx1.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: false,
        data: DATA[..5].into(),
    })?))
    .await?;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Write 2: same UUID while write 1 is active — triggers Case 3.
    let (tx2, join2) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx2.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: true,
        data: DATA.into(),
    })?))
    .await?;
    drop(tx2);

    join2.await.expect("task panicked")?;
    drop(tx1);
    Ok(())
}

#[nativelink_test]
async fn resume_while_previous_stream_still_active() -> Result<(), Box<dyn core::error::Error>> {
    // A client's Write dies on the client side (deadline, dropped proxy or
    // tunnel connection) before the server has observed the stream ending, so
    // the server still holds it as active. The client follows the ByteStream
    // resume protocol: QueryWriteStatus, then Write at the reported
    // committed_size with the same UUID. The server reported that offset, so
    // it must not reject a write there as InvalidArgument: it fails retryably
    // while the old stream is still active, and the retry joins the stream
    // once it has gone idle.
    //
    // Previously this resume hit the UUID-collision path, got a fresh UUID
    // that expects offset 0, and failed with "Received out of order data. Got
    // 5, expected 0", which clients do not retry.
    const DATA: &[u8] = b"0123456789";
    const SPLIT: usize = 5;
    let resource_name = make_resource_name(DATA.len());

    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );

    // Writer 1: first half, stream left open so the server considers it active.
    let (tx1, join1) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx1.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: false,
        data: DATA[..SPLIT].into(),
    })?))
    .await?;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The client thinks writer 1 is dead and asks where to resume.
    let status = bs_server
        .query_write_status(Request::new(QueryWriteStatusRequest {
            resource_name: resource_name.clone(),
        }))
        .await?
        .into_inner();
    assert_eq!(
        status.committed_size,
        i64::try_from(SPLIT)?,
        "QueryWriteStatus should report the bytes received so far"
    );

    // Writer 2: resume at exactly the offset the server advertised.
    let (tx2, join2) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx2.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: status.committed_size,
        finish_write: true,
        data: DATA[SPLIT..].into(),
    })?))
    .await?;
    drop(tx2);

    let result = tokio::time::timeout(Duration::from_secs(5), join2)
        .await
        .expect("resume hung")
        .expect("task panicked");
    let status_code = result
        .expect_err("resume must not join a still-active stream")
        .code();
    assert_eq!(
        status_code,
        Code::Unavailable,
        "Resume while the old stream is active must fail retryably"
    );

    // The server now observes writer 1 ending, which parks its stream as idle.
    drop(tx1);
    assert!(
        join1.await.expect("task panicked").is_err(),
        "Writer 1 ended early, so its Write should fail"
    );

    // The client retries the resume, exactly as before.
    let status = bs_server
        .query_write_status(Request::new(QueryWriteStatusRequest {
            resource_name: resource_name.clone(),
        }))
        .await?
        .into_inner();
    assert_eq!(status.committed_size, i64::try_from(SPLIT)?);
    let (tx3, join3) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx3.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: status.committed_size,
        finish_write: true,
        data: DATA[SPLIT..].into(),
    })?))
    .await?;
    drop(tx3);
    join3
        .await
        .expect("task panicked")
        .expect("Retried resume should join the idle stream and complete the upload");

    let store = store_manager.get_store("main_cas").unwrap();
    let digest = DigestInfo::try_new(HASH1, DATA.len())?;
    assert_eq!(store.get_part_unchunked(digest, 0, None).await?, DATA);
    Ok(())
}

/// A store that takes the whole upload and then holds the commit until the
/// test lets it go, the way a filesystem store waits for a write permit, or
/// with `fail_after_eof` refuses it at once, the way a commit-time check does.
#[derive(Debug, MetricsComponent)]
struct GatedStore {
    inner: Store,
    gate: Arc<tokio::sync::Notify>,
    eof_received: Arc<AtomicBool>,
    fail_after_eof: bool,
    /// How long a read waits before it starts.
    read_delay: Duration,
    /// Whether a read sends its first 64 KiB, then waits for the gate.
    pause_mid_read: bool,
}

#[async_trait]
impl StoreDriver for GatedStore {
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
        self.eof_received.store(true, Ordering::Release);
        if self.fail_after_eof {
            return Err(make_err!(Code::InvalidArgument, "commit refused"));
        }
        self.gate.notified().await;
        let len = data.len() as u64;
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
        tokio::time::sleep(self.read_delay).await;
        if self.pause_mid_read {
            let data = self.inner.get_part_unchunked(key, offset, length).await?;
            writer.send(data.slice(..64 * 1024)).await?;
            self.gate.notified().await;
            writer.send(data.slice(64 * 1024..)).await?;
            return writer.send_eof();
        }
        self.inner.get_part(key, writer, offset, length).await
    }

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Ok(false)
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

default_health_status_indicator!(GatedStore);

/// A client that sends its last byte and gives up before the commit
/// answers leaves nothing to resume. The commit must still finish, on its
/// own, instead of sitting unpolled in the parked stream: unpolled, it
/// would keep its place in the store's commit queue, and take a permit
/// when its turn came, until the idle-stream sweeper dropped it.
#[nativelink_test]
async fn upload_abandoned_after_its_last_byte_still_commits()
-> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &str = "12456789abcdefghijk";
    let gate = Arc::new(tokio::sync::Notify::new());
    let eof_received = Arc::new(AtomicBool::new(false));
    let inner = store_factory(
        &StoreSpec::Memory(MemorySpec::default()),
        &Arc::new(StoreManager::new()),
        None,
    )
    .await?;
    let store = Store::new(Arc::new(GatedStore {
        inner: inner.clone(),
        gate: gate.clone(),
        eof_received: eof_received.clone(),
        fail_after_eof: false,
        read_delay: Duration::ZERO,
        pause_mid_read: false,
    }));
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store("main_cas", store)?;
    let bs_server = Arc::new(make_bytestream_server(store_manager.as_ref(), None)?);

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: make_resource_name(WRITE_DATA.len()),
        write_offset: 0,
        finish_write: true,
        data: WRITE_DATA.into(),
    })?))
    .await?;
    // The store has every byte and is waiting at the gate.
    for _ in 0..200 {
        if eof_received.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        eof_received.load(Ordering::Acquire),
        "the store never saw EOF"
    );

    // The client gives up: its deadline fires and the handler is dropped
    // mid-commit, which parks the stream.
    drop(join_handle);
    drop(tx);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The queue moves on. Before the fix the parked future was never
    // polled again, so the store never got past the gate.
    gate.notify_one();
    let digest = DigestInfo::try_new(HASH1, WRITE_DATA.len())?;
    let mut committed = None;
    for _ in 0..200 {
        committed = inner.has(digest).await?;
        if committed.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        committed,
        Some(WRITE_DATA.len() as u64),
        "the abandoned upload must still commit once the queue moves"
    );
    Ok(())
}

async fn make_gated_server(
    fail_after_eof: bool,
) -> Result<
    (
        Arc<ByteStreamServer>,
        Store,
        Arc<tokio::sync::Notify>,
        Arc<AtomicBool>,
    ),
    Box<dyn core::error::Error>,
> {
    let gate = Arc::new(tokio::sync::Notify::new());
    let eof_received = Arc::new(AtomicBool::new(false));
    let inner = store_factory(
        &StoreSpec::Memory(MemorySpec::default()),
        &Arc::new(StoreManager::new()),
        None,
    )
    .await?;
    let store = Store::new(Arc::new(GatedStore {
        inner: inner.clone(),
        gate: gate.clone(),
        eof_received: eof_received.clone(),
        fail_after_eof,
        read_delay: Duration::ZERO,
        pause_mid_read: false,
    }));
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store("main_cas", store)?;
    let bs_server = Arc::new(make_bytestream_server(store_manager.as_ref(), None)?);
    Ok((bs_server, inner, gate, eof_received))
}

/// A store that refuses the upload after reading all of it fails the
/// write with its own error, and so does a retry: the finished update is
/// not parked for a resume, where polling it again would panic.
#[nativelink_test]
async fn store_failing_after_eof_reports_its_error_on_every_attempt()
-> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &str = "12456789abcdefghijk";
    let (bs_server, _inner, _gate, _eof_received) = make_gated_server(true).await?;
    for attempt in 0..2 {
        let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
        tx.send(Frame::data(encode_stream_proto(&WriteRequest {
            resource_name: make_resource_name(WRITE_DATA.len()),
            write_offset: 0,
            finish_write: true,
            data: WRITE_DATA.into(),
        })?))
        .await?;
        let status = join_handle
            .await
            .expect("task panicked")
            .expect_err("the store refused the upload");
        assert_eq!(
            status.code(),
            Code::InvalidArgument,
            "attempt {attempt}: {status:?}"
        );
        assert!(
            status.message().contains("commit refused"),
            "attempt {attempt}: {status:?}"
        );
    }
    Ok(())
}

/// A client that resumes after its abandoned upload committed in the
/// background, at the full size with `finish_write`, gets the committed
/// size back.
#[nativelink_test]
async fn resume_after_a_background_commit_reports_the_full_size()
-> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &str = "12456789abcdefghijk";
    let (bs_server, inner, gate, eof_received) = make_gated_server(false).await?;
    let resource_name = make_resource_name(WRITE_DATA.len());

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: true,
        data: WRITE_DATA.into(),
    })?))
    .await?;
    for _ in 0..200 {
        if eof_received.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        eof_received.load(Ordering::Acquire),
        "the store never saw EOF"
    );
    drop(join_handle);
    drop(tx);
    tokio::time::sleep(Duration::from_millis(50)).await;

    gate.notify_one();
    let digest = DigestInfo::try_new(HASH1, WRITE_DATA.len())?;
    let mut committed = None;
    for _ in 0..200 {
        committed = inner.has(digest).await?;
        if committed.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(committed, Some(WRITE_DATA.len() as u64));

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: i64::try_from(WRITE_DATA.len())?,
        finish_write: true,
        data: Bytes::new(),
    })?))
    .await?;
    let response = tokio::time::timeout(Duration::from_secs(5), join_handle)
        .await
        .expect("resume hung")
        .expect("task panicked")?
        .into_inner();
    assert_eq!(response.committed_size, i64::try_from(WRITE_DATA.len())?);
    Ok(())
}

/// A retry that arrives while an abandoned upload commits in the background,
/// sees that commit finish, and then loses its own client, leaves nothing to
/// park: the finished update is not polled again, and the next resume gets
/// the committed size instead of an `Internal` error from a panicked task.
#[nativelink_test]
async fn retry_that_sees_the_commit_finish_and_then_disconnects_is_not_parked()
-> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &str = "12456789abcdefghijk";
    let (bs_server, inner, gate, eof_received) = make_gated_server(false).await?;
    let resource_name = make_resource_name(WRITE_DATA.len());

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: true,
        data: WRITE_DATA.into(),
    })?))
    .await?;
    for _ in 0..200 {
        if eof_received.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        eof_received.load(Ordering::Acquire),
        "the store never saw EOF"
    );
    drop(join_handle);
    drop(tx);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A retry resends a prefix and waits, so it is mid-stream when the
    // commit finishes.
    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: false,
        data: WRITE_DATA[..5].into(),
    })?))
    .await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    gate.notify_one();
    let digest = DigestInfo::try_new(HASH1, WRITE_DATA.len())?;
    let mut committed = None;
    for _ in 0..200 {
        committed = inner.has(digest).await?;
        if committed.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(committed, Some(WRITE_DATA.len() as u64));
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Then that client goes away too.
    drop(tx);
    drop(join_handle.await.expect("task panicked"));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: i64::try_from(WRITE_DATA.len())?,
        finish_write: true,
        data: Bytes::new(),
    })?))
    .await?;
    let response = tokio::time::timeout(Duration::from_secs(5), join_handle)
        .await
        .expect("resume hung")
        .expect("task panicked")?
        .into_inner();
    assert_eq!(response.committed_size, i64::try_from(WRITE_DATA.len())?);
    Ok(())
}

/// A resume that lands on an instance holding no state for its UUID (several
/// instances behind a load balancer that routes each request independently)
/// must fail retryably, so the client re-queries the write status and
/// restarts, instead of the non-retryable "out of order data" error a fresh
/// stream expecting offset 0 would produce.
#[nativelink_test]
async fn unknown_uuid_resume_restarts_when_blob_is_missing()
-> Result<(), Box<dyn core::error::Error>> {
    const DATA: &[u8] = b"0123456789";
    const SPLIT: usize = 5;
    let resource_name = make_resource_name(DATA.len());
    let bs_server = Arc::new(
        make_bytestream_server(make_store_manager().await?.as_ref(), None)
            .expect("Failed to make server"),
    );

    // This instance never saw the upload begin; the client resumes here.
    let (tx, join) = make_stream_and_writer_spawn(bs_server, None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: i64::try_from(SPLIT)?,
        finish_write: true,
        data: DATA[SPLIT..].into(),
    })?))
    .await?;

    let status_code = tokio::time::timeout(Duration::from_secs(5), join)
        .await
        .expect("resume hung")
        .expect("task panicked")
        .expect_err("a resume with no local state and no stored blob must fail")
        .code();
    assert_eq!(
        status_code,
        Code::Unavailable,
        "The client must see a retryable status so it re-queries and restarts"
    );
    drop(tx);
    Ok(())
}

/// The same landing, but the blob already exists (the instance holding the
/// upload finished it): the write completes immediately with the full
/// committed size.
#[nativelink_test]
async fn unknown_uuid_resume_completes_when_blob_exists() -> Result<(), Box<dyn core::error::Error>>
{
    const DATA: &[u8] = b"0123456789";
    const SPLIT: usize = 5;
    let resource_name = make_resource_name(DATA.len());
    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(
        make_bytestream_server(store_manager.as_ref(), None).expect("Failed to make server"),
    );
    let store = store_manager.get_store("main_cas").unwrap();
    store
        .update_oneshot(DigestInfo::try_new(HASH1, DATA.len())?, DATA.into())
        .await?;

    let (tx, join) = make_stream_and_writer_spawn(bs_server, None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: i64::try_from(SPLIT)?,
        finish_write: true,
        data: DATA[SPLIT..].into(),
    })?))
    .await?;

    let response = tokio::time::timeout(Duration::from_secs(5), join)
        .await
        .expect("resume hung")
        .expect("task panicked")?
        .into_inner();
    assert_eq!(
        response.committed_size,
        i64::try_from(DATA.len())?,
        "An already-stored blob answers the resume as complete"
    );
    drop(tx);
    Ok(())
}

/// `main_cas` as the core of every cloud composition: a fast tier in front
/// of a slow tier of record, both memory here.
async fn make_fast_slow_store_manager() -> Result<Arc<StoreManager>, Error> {
    let store_manager = Arc::new(StoreManager::new());
    let spec = StoreSpec::FastSlow(Box::new(FastSlowSpec {
        fast: StoreSpec::Memory(MemorySpec::default()),
        slow: StoreSpec::Memory(MemorySpec::default()),
        fast_direction: StoreDirection::default(),
        slow_direction: StoreDirection::default(),
        bypass_dedup_threshold_bytes: 0,
        has_slow_write_wait_timeout_s: 0,
        leader_inactivity_timeout_s: 0,
    }));
    store_manager.add_store(
        "main_cas",
        store_factory(&spec, &store_manager, None).await?,
    )?;
    Ok(store_manager)
}

fn make_cas_server(store_manager: &StoreManager) -> Result<CasServer, Error> {
    CasServer::new(
        &[WithInstanceName {
            instance_name: INSTANCE_NAME.to_string(),
            config: CasStoreConfig {
                cas_store: "main_cas".to_string(),
                experimental_chunking: None,
            },
        }],
        store_manager,
        &RemoteCacheCompressionInstances::default(),
    )
}

async fn query_write_status(
    bs_server: &ByteStreamServer,
    resource_name: &str,
) -> Result<QueryWriteStatusResponse, tonic::Status> {
    Ok(bs_server
        .query_write_status(Request::new(QueryWriteStatusRequest {
            resource_name: resource_name.to_string(),
        }))
        .await?
        .into_inner())
}

/// Sends the first `sent` bytes of `data` and leaves the client stream open,
/// returning once the server has taken them.
async fn start_upload(
    bs_server: &Arc<ByteStreamServer>,
    resource_name: &str,
    data: &[u8],
    sent: usize,
) -> Result<(mpsc::Sender<Frame<Bytes>>, JoinHandle), Error> {
    let frame = encode_stream_proto(&WriteRequest {
        resource_name: resource_name.to_string(),
        write_offset: 0,
        finish_write: false,
        data: Bytes::copy_from_slice(&data[..sent]),
    })
    .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(frame))
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let sent = i64::try_from(sent)?;
    while query_write_status(bs_server, resource_name)
        .await?
        .committed_size
        != sent
    {
        yield_now().await;
    }
    Ok((tx, join_handle))
}

/// A CAS wedge: an upload whose client went away is parked with its
/// store write open, and a `FindMissingBlobs` naming its digest waited for
/// as long as the parked write lived. It answers at once now: missing,
/// because the tier of record holds nothing yet. The clock is paused, so an
/// answer that waited would let the timeout fire instead.
#[nativelink_test(start_paused = true)]
async fn a_parked_upload_does_not_stall_find_missing_blobs()
-> Result<(), Box<dyn core::error::Error>> {
    const WRITE_DATA: &[u8] = b"12456789abcdefghijk";
    let store_manager = make_fast_slow_store_manager().await?;
    let bs_server = Arc::new(make_bytestream_server(store_manager.as_ref(), None)?);
    let cas_server = make_cas_server(&store_manager)?;
    let resource_name = make_resource_name(WRITE_DATA.len());

    let (tx, join_handle) = start_upload(&bs_server, &resource_name, WRITE_DATA, 8).await?;
    drop(tx);
    drop(join_handle);
    yield_now().await;

    let digest: nativelink_proto::build::bazel::remote::execution::v2::Digest =
        DigestInfo::try_new(HASH1, WRITE_DATA.len())?.into();
    let missing = tokio::time::timeout(
        Duration::from_secs(1),
        cas_server.find_missing_blobs(Request::new(FindMissingBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digests: vec![digest.clone()],
            ..Default::default()
        })),
    )
    .await
    .map_err(|_| "FindMissingBlobs waited on a parked upload")??
    .into_inner()
    .missing_blob_digests;
    assert_eq!(missing, vec![digest]);
    Ok(())
}

/// An empty copy under the digest, as a failed upload leaves, is not the
/// blob: `QueryWriteStatus` does not call the write complete, and a resume
/// that reaches a pod with no state for its upload is told to restart
/// instead of being told the blob is stored.
#[nativelink_test]
async fn query_write_status_reports_a_copy_of_another_length_incomplete()
-> Result<(), Box<dyn core::error::Error>> {
    const DATA: &[u8] = b"0123456789";
    let resource_name = make_resource_name(DATA.len());
    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(make_bytestream_server(store_manager.as_ref(), None)?);
    let store = store_manager.get_store("main_cas").unwrap();
    store
        .update_oneshot(DigestInfo::try_new(HASH1, DATA.len())?, Bytes::new())
        .await?;

    assert_eq!(
        query_write_status(&bs_server, &resource_name).await?,
        QueryWriteStatusResponse {
            committed_size: 0,
            complete: false,
        }
    );

    let (tx, join) = make_stream_and_writer_spawn(bs_server, None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name,
        write_offset: 5,
        finish_write: true,
        data: DATA[5..].into(),
    })?))
    .await?;
    let status = join
        .await
        .expect("task panicked")
        .expect_err("the resume must restart");
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    Ok(())
}

/// An upload whose client went away is kept for a resume for seconds,
/// whether the timeout is unset or set to 60 (the chart's default): within
/// them the stream is still there, after them it is gone. The client then
/// restarts the blob from zero, as it would on another pod, and it lands.
#[nativelink_test(start_paused = true)]
async fn a_parked_stream_is_dropped_after_ten_seconds() -> Result<(), Box<dyn core::error::Error>> {
    for configured in [0, 60] {
        a_parked_stream_is_dropped_after_ten_seconds_when_configured(configured).await?;
    }
    Ok(())
}

async fn a_parked_stream_is_dropped_after_ten_seconds_when_configured(
    configured: usize,
) -> Result<(), Error> {
    const DATA: &[u8] = b"12456789abcdefghijk";
    let store_manager = make_store_manager().await?;
    let bs_server = Arc::new(make_bytestream_server(
        store_manager.as_ref(),
        Some(vec![WithInstanceName {
            instance_name: INSTANCE_NAME.to_string(),
            config: ByteStreamConfig {
                cas_store: "main_cas".to_string(),
                persist_stream_on_disconnect_timeout_s: configured,
                max_bytes_per_stream: 1024,
                ..Default::default()
            },
        }]),
    )?);
    let resource_name = make_resource_name(DATA.len());
    let (tx, join_handle) = start_upload(&bs_server, &resource_name, DATA, 8).await?;
    drop(tx);
    drop(join_handle);

    let after = async |seconds: u64| {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        for _ in 0..10 {
            yield_now().await;
        }
        query_write_status(&bs_server, &resource_name).await
    };
    assert_eq!(
        after(9).await?.committed_size,
        8,
        "configured {configured}: still kept for a resume"
    );
    assert_eq!(
        after(11).await?.committed_size,
        0,
        "configured {configured}: kept past its seconds"
    );

    let frame = encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: true,
        data: DATA.into(),
    })
    .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(frame))
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    join_handle.await.expect("task panicked")?;
    let store = store_manager.get_store("main_cas").unwrap();
    assert_eq!(
        store.has(DigestInfo::try_new(HASH1, DATA.len())?).await?,
        Some(DATA.len() as u64)
    );
    Ok(())
}

/// A client that sent every byte and went away while the store committed
/// asks for the status: while the commit runs it has every byte and is not
/// complete, and once the store holds the blob the write is complete, even
/// though its stream is still parked for a resume.
#[nativelink_test(start_paused = true)]
async fn query_write_status_reports_a_parked_commit_complete()
-> Result<(), Box<dyn core::error::Error>> {
    const DATA: &[u8] = b"12456789abcdefghijk";
    let (bs_server, inner, gate, eof_received) = make_gated_server(false).await?;
    let resource_name = make_resource_name(DATA.len());
    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: true,
        data: DATA.into(),
    })?))
    .await?;
    while !eof_received.load(Ordering::Acquire) {
        yield_now().await;
    }
    drop(join_handle);
    drop(tx);
    yield_now().await;
    assert_eq!(
        query_write_status(&bs_server, &resource_name).await?,
        QueryWriteStatusResponse {
            committed_size: i64::try_from(DATA.len())?,
            complete: false,
        }
    );

    gate.notify_one();
    let digest = DigestInfo::try_new(HASH1, DATA.len())?;
    while inner.has(digest).await?.is_none() {
        yield_now().await;
    }
    assert_eq!(
        query_write_status(&bs_server, &resource_name).await?,
        QueryWriteStatusResponse {
            committed_size: i64::try_from(DATA.len())?,
            complete: true,
        }
    );
    Ok(())
}

/// Two CAS pods behind one Service, each with its own fast tier over the
/// one tier of record. A client loses its pod in the middle of an upload,
/// and its retry reaches the other pod, which knows nothing of the upload:
/// it says so (offset 0), the client restarts the blob there, and from then
/// on both pods report it present and the upload complete, including the
/// first pod, which still holds the abandoned stream.
#[nativelink_test]
async fn an_upload_resumed_on_another_pod_restarts_and_completes()
-> Result<(), Box<dyn core::error::Error>> {
    const DATA: &[u8] = b"12456789abcdefghijk";
    let tier_of_record = store_factory(
        &StoreSpec::Memory(MemorySpec::default()),
        &Arc::new(StoreManager::new()),
        None,
    )
    .await?;
    let pod = async || -> Result<(Arc<StoreManager>, Arc<ByteStreamServer>), Error> {
        let store_manager = Arc::new(StoreManager::new());
        store_manager.add_store("tier_of_record", tier_of_record.clone())?;
        let spec = StoreSpec::FastSlow(Box::new(FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::RefStore(nativelink_config::stores::RefSpec {
                name: "tier_of_record".to_string(),
            }),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        }));
        store_manager.add_store(
            "main_cas",
            store_factory(&spec, &store_manager, None).await?,
        )?;
        store_manager.run_post_init().await?;
        let bs_server = Arc::new(make_bytestream_server(store_manager.as_ref(), None)?);
        Ok((store_manager, bs_server))
    };
    let (manager_a, pod_a) = pod().await?;
    let (manager_b, pod_b) = pod().await?;
    let resource_name = make_resource_name(DATA.len());

    let (tx, join_handle) = start_upload(&pod_a, &resource_name, DATA, 8).await?;
    drop(tx);
    drop(join_handle);
    yield_now().await;

    assert_eq!(
        query_write_status(&pod_b, &resource_name).await?,
        QueryWriteStatusResponse {
            committed_size: 0,
            complete: false,
        },
        "the other pod has nothing to resume from"
    );
    let (tx, join_handle) = make_stream_and_writer_spawn(pod_b.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: true,
        data: DATA.into(),
    })?))
    .await?;
    join_handle.await.expect("task panicked")?;

    let digest = DigestInfo::try_new(HASH1, DATA.len())?;
    let complete = QueryWriteStatusResponse {
        committed_size: i64::try_from(DATA.len())?,
        complete: true,
    };
    for (name, manager, pod) in [("a", &manager_a, &pod_a), ("b", &manager_b, &pod_b)] {
        let missing = make_cas_server(manager)?
            .find_missing_blobs(Request::new(FindMissingBlobsRequest {
                instance_name: INSTANCE_NAME.to_string(),
                blob_digests: vec![digest.into()],
                ..Default::default()
            }))
            .await?
            .into_inner()
            .missing_blob_digests;
        assert!(missing.is_empty(), "pod {name}");
        assert_eq!(
            query_write_status(pod, &resource_name).await?,
            complete,
            "pod {name}"
        );
    }
    Ok(())
}

/// A store whose existence check fails, as a throttled object store's does,
/// and that otherwise behaves as the memory store it wraps.
#[derive(MetricsComponent)]
struct FailingHasStore {
    inner: Store,
}

#[async_trait]
impl StoreDriver for FailingHasStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _keys: &[StoreKey<'_>],
        _results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Err(make_err!(Code::Unavailable, "throttled"))
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.inner.update(key, reader, size_info).await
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

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Ok(false)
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

default_health_status_indicator!(FailingHasStore);

/// With the store's existence check failing, `QueryWriteStatus` for an
/// upload this instance holds still answers its offset, so a client does not
/// spend a retry on a store it did not need to ask. With no stream here the
/// store's answer is the only one and its error reaches the client.
#[nativelink_test]
async fn query_write_status_answers_from_a_live_stream_when_the_store_check_fails()
-> Result<(), Box<dyn core::error::Error>> {
    const DATA: &[u8] = b"12456789abcdefghijk";
    let inner = store_factory(
        &StoreSpec::Memory(MemorySpec::default()),
        &Arc::new(StoreManager::new()),
        None,
    )
    .await?;
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store("main_cas", Store::new(Arc::new(FailingHasStore { inner })))?;
    let bs_server = Arc::new(make_bytestream_server(store_manager.as_ref(), None)?);
    let resource_name = make_resource_name(DATA.len());

    let (tx, _join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: 0,
        finish_write: false,
        data: DATA[..8].into(),
    })?))
    .await?;
    let mut answer = query_write_status(&bs_server, &resource_name).await;
    for _ in 0..100 {
        if matches!(&answer, Ok(status) if status.committed_size == 8) {
            break;
        }
        yield_now().await;
        answer = query_write_status(&bs_server, &resource_name).await;
    }
    assert_eq!(
        answer?,
        QueryWriteStatusResponse {
            committed_size: 8,
            complete: false,
        }
    );

    let elsewhere = resource_name.replace("4dcec57e", "5dcec57e");
    let status = query_write_status(&bs_server, &elsewhere)
        .await
        .expect_err("no stream here, so the store's error is the answer");
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    Ok(())
}

const MIB: usize = 1024 * 1024;

/// A gated store over memory holding a 1 MiB blob under `HASH1`, whose
/// reads start after `read_delay`, served with a transfer budget of 4 MiB.
async fn charged_read_server(
    read_delay: Duration,
) -> Result<(ByteStreamServer, Arc<TransferBudget>), Box<dyn core::error::Error>> {
    let (server, budget, _gate) = gated_read_server(read_delay, false).await?;
    Ok((server, budget))
}

/// As [`charged_read_server`]; with `pause_mid_read` every read sends 64 KiB
/// and then waits for the returned gate.
async fn gated_read_server(
    read_delay: Duration,
    pause_mid_read: bool,
) -> Result<
    (
        ByteStreamServer,
        Arc<TransferBudget>,
        Arc<tokio::sync::Notify>,
    ),
    Box<dyn core::error::Error>,
> {
    let gate = Arc::new(tokio::sync::Notify::new());
    let inner = store_factory(
        &StoreSpec::Memory(MemorySpec::default()),
        &Arc::new(StoreManager::new()),
        None,
    )
    .await?;
    inner
        .update_oneshot(DigestInfo::try_new(HASH1, MIB)?, vec![7u8; MIB].into())
        .await?;
    let store_manager = StoreManager::new();
    store_manager.add_store(
        "main_cas",
        Store::new(Arc::new(GatedStore {
            inner,
            gate: Arc::clone(&gate),
            eof_received: Arc::new(AtomicBool::new(false)),
            fail_after_eof: false,
            read_delay,
            pause_mid_read,
        })),
    )?;
    let budget = TransferBudget::new(4 * MIB as u64);
    let server =
        make_bytestream_server(&store_manager, None)?.with_transfer_budget(Arc::clone(&budget));
    Ok((server, budget, gate))
}

fn read_of_the_blob() -> ReadRequest {
    ReadRequest {
        resource_name: format!("{INSTANCE_NAME}/blobs/{HASH1}/{MIB}"),
        read_offset: 0,
        read_limit: 0,
    }
}

/// A read whose client stops asking for messages gives its share of the
/// transfer budget back after 3 min, and is told so if it asks again.
#[nativelink_test(start_paused = true)]
async fn a_read_left_unread_gives_its_charge_back() -> Result<(), Box<dyn core::error::Error>> {
    let (bs_server, budget) = charged_read_server(Duration::ZERO).await?;
    let mut stream = bs_server
        .read(Request::new(read_of_the_blob()))
        .await?
        .into_inner();
    assert!(!stream.next().await.unwrap()?.data.is_empty());
    assert_eq!(budget.available_bytes(), 3 * MIB as u64, "charged in full");
    tokio::time::sleep(Duration::from_secs(181)).await;
    assert_eq!(budget.available_bytes(), 4 * MIB as u64, "given back");
    let status = stream.next().await.unwrap().unwrap_err();
    assert_eq!(status.code(), Code::DeadlineExceeded);
    assert!(stream.next().await.is_none());
    Ok(())
}

/// A client waiting on a slow store is not idle: the read is kept.
#[nativelink_test(start_paused = true)]
async fn a_read_waiting_on_a_slow_store_is_kept() -> Result<(), Box<dyn core::error::Error>> {
    let (bs_server, budget) = charged_read_server(Duration::from_secs(45)).await?;
    let data = tokio::time::timeout(
        Duration::from_mins(5),
        read_all_bytes(&bs_server, read_of_the_blob()),
    )
    .await
    .expect("the read was dropped under its waiting client")?;
    assert_eq!(data.len(), MIB);
    assert_eq!(
        budget.available_bytes(),
        4 * MIB as u64,
        "given back at the end"
    );
    Ok(())
}

/// A server over memory whose transfer budget is `budget` bytes.
async fn charged_write_server(
    budget: u64,
) -> Result<(Arc<ByteStreamServer>, Arc<TransferBudget>), Error> {
    let store_manager = make_store_manager().await?;
    let transfers = TransferBudget::new(budget);
    let server = make_bytestream_server(store_manager.as_ref(), None)?
        .with_transfer_budget(Arc::clone(&transfers));
    Ok((Arc::new(server), transfers))
}

/// An upload whose client stops sending fails after 3 min; it stays parked
/// for a resume with its charge, and the charge comes back when the parked
/// stream is swept.
#[nativelink_test(start_paused = true)]
async fn an_idle_upload_fails_and_its_charge_comes_back_when_swept()
-> Result<(), Box<dyn core::error::Error>> {
    let (bs_server, transfers) = charged_write_server(4 * MIB as u64).await?;
    let data = vec![7u8; 2 * MIB];
    let resource_name = make_resource_name(data.len());
    let (_tx, join_handle) = start_upload(&bs_server, &resource_name, &data, MIB).await?;
    assert_eq!(
        transfers.available_bytes(),
        2 * MIB as u64,
        "charged in full"
    );
    let status = tokio::time::timeout(Duration::from_mins(5), join_handle)
        .await
        .expect("the idle upload was kept open")
        .expect("task panicked")
        .unwrap_err();
    assert_eq!(status.code(), Code::DeadlineExceeded);
    assert_eq!(
        query_write_status(&bs_server, &resource_name)
            .await?
            .committed_size,
        i64::try_from(MIB)?,
        "parked for a resume"
    );
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(transfers.available_bytes(), 4 * MIB as u64, "swept");
    Ok(())
}

/// A resume carries on with the charge its parked stream holds: with the
/// whole budget held by that stream, a fresh charge could never be served.
#[nativelink_test(start_paused = true)]
async fn a_resumed_upload_keeps_its_parked_charge() -> Result<(), Box<dyn core::error::Error>> {
    let (bs_server, transfers) = charged_write_server(2 * MIB as u64).await?;
    let data = vec![7u8; 2 * MIB];
    let resource_name = make_resource_name(data.len());
    let (tx, join_handle) = start_upload(&bs_server, &resource_name, &data, MIB).await?;
    drop(tx);
    drop(join_handle);
    for _ in 0..10 {
        yield_now().await;
    }
    assert_eq!(transfers.available_bytes(), 0, "the parked stream keeps it");

    let frame = encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: i64::try_from(MIB)?,
        finish_write: true,
        data: Bytes::copy_from_slice(&data[MIB..]),
    })
    .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let (tx, join_handle) = make_stream_and_writer_spawn(bs_server.clone(), None);
    tx.send(Frame::data(frame))
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let response = join_handle.await.expect("task panicked")?.into_inner();
    assert_eq!(response.committed_size, i64::try_from(2 * MIB)?);
    assert_eq!(
        transfers.available_bytes(),
        2 * MIB as u64,
        "given back on commit"
    );
    Ok(())
}

/// An upload takes what its store tree buffers: at most a memory tier fill
/// without an object store underneath, up to ten 5 MiB parts with one.
#[nativelink_test(start_paused = true)]
async fn an_upload_is_charged_by_what_its_store_buffers() -> Result<(), Box<dyn core::error::Error>>
{
    for (object_store, held) in [(false, 16 * MIB), (true, 40 * MIB)] {
        let store_manager = make_store_manager().await?;
        let transfers = TransferBudget::new(64 * MIB as u64);
        let bs_server = Arc::new(
            make_bytestream_server(store_manager.as_ref(), None)?
                .with_transfer_budget(Arc::clone(&transfers))
                .with_object_store_backed(|cas_store| object_store && cas_store == "main_cas"),
        );
        let data = vec![7u8; 40 * MIB];
        let resource_name = make_resource_name(data.len());
        let (_tx, _join_handle) = start_upload(&bs_server, &resource_name, &data, 1024).await?;
        assert_eq!(
            transfers.available_bytes(),
            (64 * MIB - held) as u64,
            "object store underneath: {object_store}"
        );
    }
    Ok(())
}

/// A client that pauses for two minutes, as a stream stalled behind a
/// sibling on its HTTP/2 connection does, is not taken for an idle one:
/// neither its upload nor its read is cut.
#[nativelink_test(start_paused = true)]
async fn a_client_paused_for_two_minutes_is_not_cut() -> Result<(), Box<dyn core::error::Error>> {
    let (bs_server, _transfers) = charged_write_server(4 * MIB as u64).await?;
    let data = vec![7u8; 2 * MIB];
    let resource_name = make_resource_name(data.len());
    let (tx, join_handle) = start_upload(&bs_server, &resource_name, &data, MIB).await?;
    tokio::time::sleep(Duration::from_mins(2)).await;
    let rest = encode_stream_proto(&WriteRequest {
        resource_name: resource_name.clone(),
        write_offset: i64::try_from(MIB)?,
        finish_write: true,
        data: Bytes::copy_from_slice(&data[MIB..]),
    })
    .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    tx.send(Frame::data(rest))
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let response = join_handle.await.expect("task panicked")?.into_inner();
    assert_eq!(response.committed_size, i64::try_from(2 * MIB)?);

    let (bs_server, _budget) = charged_read_server(Duration::ZERO).await?;
    let mut stream = bs_server
        .read(Request::new(read_of_the_blob()))
        .await?
        .into_inner();
    let mut read = stream.next().await.unwrap()?.data.len();
    tokio::time::sleep(Duration::from_mins(2)).await;
    while let Some(message) = stream.next().await {
        read += message?.data.len();
    }
    assert_eq!(read, MIB);
    Ok(())
}

/// tonic polls a read again after a message under its yield threshold; when
/// that poll waits on the store, the bytes go to hyper, which waits on flow
/// control and polls no more. The store then wakes the read, and the client
/// never asks again: the read still gives its charge back.
#[nativelink_test(start_paused = true)]
async fn a_read_woken_after_its_client_stopped_gives_its_charge_back()
-> Result<(), Box<dyn core::error::Error>> {
    let (bs_server, budget, gate) = gated_read_server(Duration::ZERO, true).await?;
    let mut stream = bs_server
        .read(Request::new(read_of_the_blob()))
        .await?
        .into_inner();
    let mut got = 0;
    while got < 63 * 1024 {
        got += stream.next().await.unwrap()?.data.len();
    }
    {
        let next = stream.next();
        tokio::pin!(next);
        assert!(poll!(&mut next).is_pending(), "the store is paused");
    }
    gate.notify_one();
    assert_eq!(budget.available_bytes(), 3 * MIB as u64, "charged");
    tokio::time::sleep(Duration::from_mins(5)).await;
    assert_eq!(budget.available_bytes(), 4 * MIB as u64, "given back");
    Ok(())
}
