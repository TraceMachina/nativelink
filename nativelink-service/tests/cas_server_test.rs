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
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use nativelink_config::cas_server::{CasChunkingFunction, WithInstanceName};
use nativelink_config::stores::{
    CommonObjectSpec, ExperimentalAwsSpec, MemorySpec, StoreSpec, VerifySpec,
};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::build::bazel::remote::execution::v2::content_addressable_storage_server::ContentAddressableStorage;
use nativelink_proto::build::bazel::remote::execution::v2::{
    BatchReadBlobsRequest, BatchReadBlobsResponse, BatchUpdateBlobsRequest,
    BatchUpdateBlobsResponse, Digest, Directory, DirectoryNode, FindMissingBlobsRequest,
    GetTreeRequest, GetTreeResponse, NodeProperties, SpliceBlobRequest, SplitBlobRequest,
    SplitBlobResponse, batch_read_blobs_response, batch_update_blobs_request,
    batch_update_blobs_response, chunking_function, compressor, digest_function,
};
use nativelink_proto::google::rpc::Status as GrpcStatus;
use nativelink_service::cas_server::CasServer;
use nativelink_service::wire_compression::RemoteCacheCompressionInstances;
use nativelink_store::ac_utils::serialize_and_upload_message;
use nativelink_store::common_s3_utils::TlsClient;
use nativelink_store::default_store_factory::store_factory;
use nativelink_store::s3_store::S3Store;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::{
    DigestHasher, DigestHasherFunc, digest_hasher_func_from_context, make_ctx_for_hash_func,
};
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};
use opentelemetry::context::FutureExt;
use opentelemetry::trace::{SpanContext, TraceContextExt, TracerProvider};
use opentelemetry_sdk::trace::SdkTracerProvider;
use pretty_assertions::assert_eq;
use prost::Message;
use prost_types::Timestamp;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tonic::{Code, Request};
use tracing::Instrument;
use tracing::instrument::WithSubscriber;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::layer::SubscriberExt;

const INSTANCE_NAME: &str = "foo_instance_name";
const HASH1: &str = "0123456789abcdef000000000000000000000000000000000123456789abcdef";
const HASH2: &str = "9993456789abcdef000000000000000000000000000000000123456789abc999";
const HASH3: &str = "7773456789abcdef000000000000000000000000000000000123456789abc777";
const BAD_HASH: &str = "BAD_HASH";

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

fn make_cas_server(store_manager: &StoreManager) -> Result<CasServer, Error> {
    CasServer::new(
        &[WithInstanceName::new(
            "foo_instance_name".to_string(),
            nativelink_config::cas_server::CasStoreConfig {
                cas_store: "main_cas".to_string(),
                experimental_chunking: None,
            },
        )],
        store_manager,
        &RemoteCacheCompressionInstances::default(),
    )
}

fn make_cas_server_with_zstd(store_manager: &StoreManager) -> Result<CasServer, Error> {
    CasServer::new(
        &[WithInstanceName::new(
            "foo_instance_name".to_string(),
            nativelink_config::cas_server::CasStoreConfig {
                cas_store: "main_cas".to_string(),
                experimental_chunking: None,
            },
        )],
        store_manager,
        &RemoteCacheCompressionInstances::from_enabled_instance_names([
            "foo_instance_name".to_string()
        ]),
    )
}

#[nativelink_test]
async fn empty_store() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;

    let raw_response = cas_server
        .find_missing_blobs(Request::new(FindMissingBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digests: vec![Digest {
                hash: HASH1.to_string(),
                size_bytes: 0,
            }],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await;
    assert!(raw_response.is_ok());
    let response = raw_response.unwrap().into_inner();
    assert_eq!(response.missing_blob_digests.len(), 1);
    Ok(())
}

/// A copy whose length is not the digest's (empty after a failed upload, or
/// truncated) is reported missing, so the client uploads the blob, and the
/// upload replaces the bad copy.
#[nativelink_test]
async fn find_missing_blobs_reports_a_copy_of_another_length_missing()
-> Result<(), Box<dyn core::error::Error>> {
    const VALUE: &[u8] = b"the bytes this digest names";
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();
    let good = DigestInfo::try_new(HASH1, VALUE.len())?;
    let empty = DigestInfo::try_new(HASH2, VALUE.len())?;
    let truncated = DigestInfo::try_new(HASH3, VALUE.len())?;
    store.update_oneshot(good, VALUE.into()).await?;
    // A store that skips the size check on a write is how the bad copies get in.
    store.update_oneshot(empty, Bytes::new()).await?;
    store
        .update_oneshot(truncated, VALUE[..VALUE.len() - 4].to_vec().into())
        .await?;

    let find_missing = async || {
        cas_server
            .find_missing_blobs(Request::new(FindMissingBlobsRequest {
                instance_name: INSTANCE_NAME.to_string(),
                blob_digests: vec![good.into(), empty.into(), truncated.into()],
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await
            .map(|response| response.into_inner().missing_blob_digests)
    };
    assert_eq!(
        find_missing().await?,
        vec![Digest::from(empty), Digest::from(truncated)]
    );

    for digest in [empty, truncated] {
        store.update_oneshot(digest, VALUE.into()).await?;
    }
    assert_eq!(find_missing().await?, vec![]);
    Ok(())
}

// An unknown instance name, or a GetTree without its root digest, is a bad
// argument. Bazel retries INTERNAL but fails fast on INVALID_ARGUMENT.
#[nativelink_test]
async fn bad_arguments_are_invalid_argument() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;

    let unknown_instance = cas_server
        .find_missing_blobs(Request::new(FindMissingBlobsRequest {
            instance_name: "unknown_instance".to_string(),
            blob_digests: vec![],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(unknown_instance.code(), Code::InvalidArgument);

    let Err(no_root) = cas_server
        .get_tree(Request::new(GetTreeRequest {
            instance_name: INSTANCE_NAME.to_string(),
            page_size: 0,
            page_token: String::new(),
            root_digest: None,
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await
    else {
        panic!("GetTree without a root digest must fail");
    };
    assert_eq!(no_root.code(), Code::InvalidArgument);
    Ok(())
}

#[nativelink_test]
async fn store_one_item_existence() -> Result<(), Box<dyn core::error::Error>> {
    const VALUE: &str = "1";

    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    store
        .update_oneshot(DigestInfo::try_new(HASH1, VALUE.len())?, VALUE.into())
        .await?;
    let raw_response = cas_server
        .find_missing_blobs(Request::new(FindMissingBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digests: vec![Digest {
                hash: HASH1.to_string(),
                size_bytes: VALUE.len().try_into().unwrap_or(i64::MAX),
            }],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await;
    assert!(raw_response.is_ok());
    let response = raw_response.unwrap().into_inner();
    assert_eq!(response.missing_blob_digests.len(), 0); // All items should have been found.
    Ok(())
}

#[nativelink_test]
async fn has_three_requests_one_bad_hash() -> Result<(), Box<dyn core::error::Error>> {
    const VALUE: &str = "1";

    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    store
        .update_oneshot(DigestInfo::try_new(HASH1, VALUE.len())?, VALUE.into())
        .await?;
    let raw_response = cas_server
        .find_missing_blobs(Request::new(FindMissingBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digests: vec![
                Digest {
                    hash: HASH1.to_string(),
                    size_bytes: VALUE.len().try_into().unwrap_or(i64::MAX),
                },
                Digest {
                    hash: BAD_HASH.to_string(),
                    size_bytes: VALUE.len().try_into().unwrap_or(i64::MAX),
                },
                Digest {
                    hash: HASH1.to_string(),
                    size_bytes: VALUE.len().try_into().unwrap_or(i64::MAX),
                },
            ],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await;
    let error = raw_response.unwrap_err();
    assert!(
        error.to_string().contains("Invalid sha256 hash: BAD_HASH"),
        "'Invalid sha256 hash: BAD_HASH' not found in: {error:?}"
    );
    Ok(())
}

#[nativelink_test]
async fn update_existing_item() -> Result<(), Box<dyn core::error::Error>> {
    const VALUE1: &str = "1";
    const VALUE2: &str = "2";

    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    let digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: VALUE2.len().try_into().unwrap_or(i64::MAX),
    };

    store
        .update_oneshot(DigestInfo::try_new(HASH1, VALUE1.len())?, VALUE1.into())
        .await
        .expect("Update should have succeeded");

    let raw_response = cas_server
        .batch_update_blobs(Request::new(BatchUpdateBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            requests: vec![batch_update_blobs_request::Request {
                digest: Some(digest.clone()),
                data: VALUE2.into(),
                compressor: compressor::Value::Identity.into(),
            }],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await;
    assert!(raw_response.is_ok());
    assert_eq!(
        raw_response.unwrap().into_inner(),
        BatchUpdateBlobsResponse {
            responses: vec![batch_update_blobs_response::Response {
                digest: Some(digest),
                status: Some(GrpcStatus {
                    code: 0, // Status Ok.
                    message: String::new(),
                    details: vec![],
                }),
            },],
        }
    );
    let new_data = store
        .get_part_unchunked(DigestInfo::try_new(HASH1, VALUE1.len())?, 0, None)
        .await
        .expect("Get should have succeeded");
    assert_eq!(
        new_data,
        VALUE2.as_bytes(),
        "Expected store to have been updated to new value"
    );
    Ok(())
}

#[nativelink_test]
async fn batch_read_blobs_read_two_blobs_success_one_fail()
-> Result<(), Box<dyn core::error::Error>> {
    const VALUE1: &str = "1";
    const VALUE2: &str = "23";

    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    let digest1 = Digest {
        hash: HASH1.to_string(),
        size_bytes: VALUE1.len().try_into().unwrap_or(i64::MAX),
    };
    let digest2 = Digest {
        hash: HASH2.to_string(),
        size_bytes: VALUE2.len().try_into().unwrap_or(i64::MAX),
    };
    {
        // Insert dummy data.
        store
            .update_oneshot(DigestInfo::try_new(HASH1, VALUE1.len())?, VALUE1.into())
            .await
            .expect("Update should have succeeded");
        store
            .update_oneshot(DigestInfo::try_new(HASH2, VALUE2.len())?, VALUE2.into())
            .await
            .expect("Update should have succeeded");
    }
    {
        // Read two blobs and additional blob should come back not found.
        let digest3 = Digest {
            hash: HASH3.to_string(),
            size_bytes: 3,
        };
        let raw_response = cas_server
            .batch_read_blobs(Request::new(BatchReadBlobsRequest {
                instance_name: INSTANCE_NAME.to_string(),
                digests: vec![digest1.clone(), digest2.clone(), digest3.clone()],
                acceptable_compressors: vec![compressor::Value::Identity.into()],
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await;
        assert!(raw_response.is_ok());
        assert_eq!(
            raw_response.unwrap().into_inner(),
            BatchReadBlobsResponse {
                responses: vec![
                    batch_read_blobs_response::Response {
                        digest: Some(digest1),
                        data: VALUE1.into(),
                        status: Some(GrpcStatus {
                            code: 0, // Status Ok.
                            message: String::new(),
                            details: vec![],
                        }),
                        compressor: compressor::Value::Identity.into(),
                    },
                    batch_read_blobs_response::Response {
                        digest: Some(digest2),
                        data: VALUE2.into(),
                        status: Some(GrpcStatus {
                            code: 0, // Status Ok.
                            message: String::new(),
                            details: vec![],
                        }),
                        compressor: compressor::Value::Identity.into(),
                    },
                    batch_read_blobs_response::Response {
                        digest: Some(digest3.clone()),
                        data: vec![].into(),
                        status: Some(GrpcStatus {
                            code: Code::NotFound as i32,
                            message: format!(
                                "Key {:?} not found",
                                StoreKey::from(DigestInfo::try_from(digest3)?)
                            ),
                            details: vec![],
                        }),
                        compressor: compressor::Value::Identity.into(),
                    }
                ],
            }
        );
    }
    Ok(())
}

struct SetupDirectoryResult {
    root_directory: Directory,
    root_directory_digest_info: DigestInfo,
    sub_directories: Vec<Directory>,
    sub_directory_digest_infos: Vec<DigestInfo>,
}
async fn setup_directory_structure(
    store_pinned: Pin<&impl StoreLike>,
) -> Result<SetupDirectoryResult, Error> {
    // Set up 5 sub-directories.
    const SUB_DIRECTORIES_LENGTH: i32 = 5;
    let mut sub_directory_nodes: Vec<DirectoryNode> = vec![];
    let mut sub_directories: Vec<Directory> = vec![];
    let mut sub_directory_digest_infos: Vec<DigestInfo> = vec![];

    for i in 0..SUB_DIRECTORIES_LENGTH {
        let sub_directory: Directory = Directory {
            files: vec![],
            directories: vec![],
            symlinks: vec![],
            node_properties: Some(NodeProperties {
                properties: vec![],
                mtime: Some(Timestamp {
                    seconds: i64::from(i),
                    nanos: 0,
                }),
                unix_mode: Some(0o755),
            }),
        };
        let sub_directory_digest_info: DigestInfo = serialize_and_upload_message(
            &sub_directory,
            store_pinned,
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        sub_directory_digest_infos.push(sub_directory_digest_info);
        sub_directory_nodes.push(DirectoryNode {
            name: format!("sub_directory_{i}"),
            digest: Some(sub_directory_digest_info.into()),
        });
        sub_directories.push(sub_directory);
    }

    // Set up a root directory.
    let root_directory: Directory = Directory {
        files: vec![],
        directories: sub_directory_nodes,
        symlinks: vec![],
        node_properties: None,
    };
    let root_directory_digest_info: DigestInfo = serialize_and_upload_message(
        &root_directory,
        store_pinned,
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;

    Ok(SetupDirectoryResult {
        root_directory,
        root_directory_digest_info,
        sub_directories,
        sub_directory_digest_infos,
    })
}

// REv2 GetTree: "If part of the tree is missing from the CAS, the server will
// return the portion present and omit the rest." Only a missing root is an
// error, and it is `NOT_FOUND`.
#[nativelink_test]
async fn get_tree_omits_missing_subdirectories() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    let present = Directory {
        node_properties: Some(NodeProperties {
            properties: vec![],
            mtime: Some(Timestamp {
                seconds: 1,
                nanos: 0,
            }),
            unix_mode: None,
        }),
        ..Default::default()
    };
    let present_digest = serialize_and_upload_message(
        &present,
        store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    // Never uploaded.
    let missing_digest = DigestInfo::new([0xee; 32], 77);
    let root = Directory {
        directories: vec![
            DirectoryNode {
                name: "missing".to_string(),
                digest: Some(missing_digest.into()),
            },
            DirectoryNode {
                name: "present".to_string(),
                digest: Some(present_digest.into()),
            },
        ],
        ..Default::default()
    };
    let root_digest = serialize_and_upload_message(
        &root,
        store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;

    let get_tree = |root_digest: DigestInfo| {
        cas_server.get_tree(Request::new(GetTreeRequest {
            instance_name: INSTANCE_NAME.to_string(),
            page_size: 0,
            page_token: String::new(),
            root_digest: Some(root_digest.into()),
            digest_function: digest_function::Value::Sha256.into(),
        }))
    };

    let responses = get_tree(root_digest)
        .await?
        .into_inner()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        responses,
        vec![GetTreeResponse {
            directories: vec![root, present],
            next_page_token: String::new(),
        }]
    );

    let Err(status) = get_tree(missing_digest).await else {
        panic!("a missing root must fail");
    };
    assert_eq!(status.code(), Code::NotFound);
    Ok(())
}

#[nativelink_test]
async fn get_tree_read_directories_without_paging() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    // Setup directory structure.
    let SetupDirectoryResult {
        root_directory,
        root_directory_digest_info,
        sub_directories,
        sub_directory_digest_infos: _,
    } = setup_directory_structure(store.as_pin()).await?;

    // Must work when paging is disabled ( `page_size` is 0 ).
    // It reads all directories at once.

    // First verify that using an empty page token is treated as if the client had sent the root
    // digest.
    {
        let raw_response = cas_server
            .get_tree(Request::new(GetTreeRequest {
                instance_name: INSTANCE_NAME.to_string(),
                page_size: 0,
                page_token: String::new(),
                root_digest: Some(root_directory_digest_info.into()),
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await;
        assert_eq!(
            raw_response
                .unwrap()
                .into_inner()
                .filter_map(|x| async move { Some(x.unwrap()) })
                .collect::<Vec<_>>()
                .await,
            vec![GetTreeResponse {
                directories: vec![
                    root_directory.clone(),
                    sub_directories[0].clone(),
                    sub_directories[1].clone(),
                    sub_directories[2].clone(),
                    sub_directories[3].clone(),
                    sub_directories[4].clone()
                ],
                next_page_token: String::new()
            }]
        );
    }

    // Also verify that sending the root digest returns the entire tree as well.
    {
        let raw_response = cas_server
            .get_tree(Request::new(GetTreeRequest {
                instance_name: INSTANCE_NAME.to_string(),
                page_size: 0,
                page_token: format!("{root_directory_digest_info}"),
                root_digest: Some(root_directory_digest_info.into()),
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await;
        assert_eq!(
            raw_response
                .unwrap()
                .into_inner()
                .filter_map(|x| async move { Some(x.unwrap()) })
                .collect::<Vec<_>>()
                .await,
            vec![GetTreeResponse {
                directories: vec![
                    root_directory.clone(),
                    sub_directories[0].clone(),
                    sub_directories[1].clone(),
                    sub_directories[2].clone(),
                    sub_directories[3].clone(),
                    sub_directories[4].clone()
                ],
                next_page_token: String::new()
            }]
        );
    }

    Ok(())
}

#[nativelink_test]
async fn get_tree_read_directories_with_paging() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    // Setup directory structure.
    let SetupDirectoryResult {
        root_directory,
        root_directory_digest_info,
        sub_directories,
        sub_directory_digest_infos,
    } = setup_directory_structure(store.as_pin()).await?;

    // Must work when paging is enabled ( `page_size` is 2 ).
    // First, it reads `root_directory` and `sub_directory[0]`.
    // Then, it reads `sub_directory[1]` and `sub_directory[2]`.
    // Finally, it reads `sub_directory[3]` and `sub_directory[4]`.

    // First, verify that an empty initial page token is treated as if the client had sent the
    // root digest and respects the page size.
    {
        let raw_response = cas_server
            .get_tree(Request::new(GetTreeRequest {
                instance_name: INSTANCE_NAME.to_string(),
                page_size: 2,
                page_token: String::new(),
                root_digest: Some(root_directory_digest_info.into()),
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await;
        assert_eq!(
            raw_response
                .unwrap()
                .into_inner()
                .filter_map(|x| async move { Some(x.unwrap()) })
                .collect::<Vec<_>>()
                .await,
            vec![GetTreeResponse {
                directories: vec![root_directory.clone(), sub_directories[0].clone()],
                next_page_token: format!("{}", sub_directory_digest_infos[1]),
            }]
        );
    }

    // Also verify that sending the root digest as the page token is treated as paging from the
    // beginning and respects page size.
    {
        let raw_response = cas_server
            .get_tree(Request::new(GetTreeRequest {
                instance_name: INSTANCE_NAME.to_string(),
                page_size: 2,
                page_token: format!("{root_directory_digest_info}"),
                root_digest: Some(root_directory_digest_info.into()),
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await;
        assert_eq!(
            raw_response
                .unwrap()
                .into_inner()
                .filter_map(|x| async move { Some(x.unwrap()) })
                .collect::<Vec<_>>()
                .await,
            vec![GetTreeResponse {
                directories: vec![root_directory.clone(), sub_directories[0].clone()],
                next_page_token: format!("{}", sub_directory_digest_infos[1]),
            }]
        );
    }

    // Verify that paging from a non-initial page token will return the expected content.
    {
        let raw_response = cas_server
            .get_tree(Request::new(GetTreeRequest {
                instance_name: INSTANCE_NAME.to_string(),
                page_size: 2,
                page_token: format!("{}", sub_directory_digest_infos[1]),
                root_digest: Some(root_directory_digest_info.into()),
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await;
        assert_eq!(
            raw_response
                .unwrap()
                .into_inner()
                .filter_map(|x| async move { Some(x.unwrap()) })
                .collect::<Vec<_>>()
                .await,
            vec![GetTreeResponse {
                directories: vec![sub_directories[1].clone(), sub_directories[2].clone()],
                next_page_token: format!("{}", sub_directory_digest_infos[3]),
            }]
        );

        let raw_response = cas_server
            .get_tree(Request::new(GetTreeRequest {
                instance_name: INSTANCE_NAME.to_string(),
                page_size: 2,
                page_token: format!("{}", sub_directory_digest_infos[3]),
                root_digest: Some(root_directory_digest_info.into()),
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await;
        assert_eq!(
            raw_response
                .unwrap()
                .into_inner()
                .filter_map(|x| async move { Some(x.unwrap()) })
                .collect::<Vec<_>>()
                .await,
            vec![GetTreeResponse {
                directories: vec![sub_directories[3].clone(), sub_directories[4].clone()],
                next_page_token: String::new(),
            }]
        );
    }

    Ok(())
}

#[nativelink_test]
async fn batch_update_blobs_two_items_existence_with_third_missing()
-> Result<(), Box<dyn core::error::Error>> {
    const VALUE1: &str = "1";
    const VALUE2: &str = "23";

    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;

    let digest1 = Digest {
        hash: HASH1.to_string(),
        size_bytes: VALUE1.len().try_into().unwrap_or(i64::MAX),
    };
    let digest2 = Digest {
        hash: HASH2.to_string(),
        size_bytes: VALUE2.len().try_into().unwrap_or(i64::MAX),
    };

    {
        // Send update to insert two entries into backend.
        let raw_response = cas_server
            .batch_update_blobs(Request::new(BatchUpdateBlobsRequest {
                instance_name: INSTANCE_NAME.to_string(),
                requests: vec![
                    batch_update_blobs_request::Request {
                        digest: Some(digest1.clone()),
                        data: VALUE1.into(),
                        compressor: compressor::Value::Identity.into(),
                    },
                    batch_update_blobs_request::Request {
                        digest: Some(digest2.clone()),
                        data: VALUE2.into(),
                        compressor: compressor::Value::Identity.into(),
                    },
                ],
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await;
        assert!(raw_response.is_ok());
        assert_eq!(
            raw_response.unwrap().into_inner(),
            BatchUpdateBlobsResponse {
                responses: vec![
                    batch_update_blobs_response::Response {
                        digest: Some(digest1),
                        status: Some(GrpcStatus {
                            code: 0, // Status Ok.
                            message: String::new(),
                            details: vec![],
                        }),
                    },
                    batch_update_blobs_response::Response {
                        digest: Some(digest2),
                        status: Some(GrpcStatus {
                            code: 0, // Status Ok.
                            message: String::new(),
                            details: vec![],
                        }),
                    }
                ],
            }
        );
    }
    {
        // Query the backend for inserted entries plus one that is not
        // present and ensure it only returns the one that is missing.
        let missing_digest = Digest {
            hash: HASH3.to_string(),
            size_bytes: 1,
        };
        let raw_response = cas_server
            .find_missing_blobs(Request::new(FindMissingBlobsRequest {
                instance_name: INSTANCE_NAME.to_string(),
                blob_digests: vec![
                    Digest {
                        hash: HASH1.to_string(),
                        size_bytes: VALUE1.len().try_into().unwrap_or(i64::MAX),
                    },
                    missing_digest.clone(),
                    Digest {
                        hash: HASH2.to_string(),
                        size_bytes: VALUE2.len().try_into().unwrap_or(i64::MAX),
                    },
                ],
                digest_function: digest_function::Value::Sha256.into(),
            }))
            .await;
        assert!(raw_response.is_ok());
        let response = raw_response.unwrap().into_inner();
        assert_eq!(response.missing_blob_digests, vec![missing_digest]);
    }
    Ok(())
}

#[derive(Debug, MetricsComponent)]
struct StallStore {
    delay: Duration,
}

#[async_trait]
impl StoreDriver for StallStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _digests: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        for r in results.iter_mut() {
            *r = None;
        }
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        tokio::time::sleep(self.delay).await;
        Ok(0)
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        tokio::time::sleep(self.delay).await;
        Ok(())
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &'_ dyn StoreDriver {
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

default_health_status_indicator!(StallStore);

fn make_cas_server_with_stall_store(delay: Duration) -> Result<CasServer, Error> {
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store("main_cas", Store::new(Arc::new(StallStore { delay })))?;
    CasServer::new(
        &[WithInstanceName::new(
            INSTANCE_NAME.to_string(),
            nativelink_config::cas_server::CasStoreConfig {
                cas_store: "main_cas".to_string(),
                experimental_chunking: None,
            },
        )],
        &store_manager,
        &RemoteCacheCompressionInstances::default(),
    )
}

#[nativelink_test(start_paused = true)]
async fn batch_update_blobs_per_blob_timeout_returns_deadline_exceeded()
-> Result<(), Box<dyn core::error::Error>> {
    const VALUE: &str = "1";

    // Stall longer than `BATCH_PER_BLOB_TIMEOUT` (30 s) so the
    // per-blob timeout fires before the store ever resolves.
    let cas_server = make_cas_server_with_stall_store(Duration::from_mins(2))?;

    let digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: VALUE.len().try_into().unwrap_or(i64::MAX),
    };
    let start = tokio::time::Instant::now();
    let raw_response = cas_server
        .batch_update_blobs(Request::new(BatchUpdateBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            requests: vec![batch_update_blobs_request::Request {
                digest: Some(digest.clone()),
                data: VALUE.into(),
                compressor: compressor::Value::Identity.into(),
            }],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await;

    let response = raw_response.unwrap().into_inner();
    assert_eq!(response.responses.len(), 1);
    let entry = &response.responses[0];
    assert_eq!(entry.digest.as_ref(), Some(&digest));
    let status = entry.status.as_ref().expect("status set");
    assert_eq!(
        status.code,
        Code::DeadlineExceeded as i32,
        "expected DeadlineExceeded, got status: {status:?}",
    );
    assert!(
        status
            .message
            .contains("BatchUpdateBlobs per-blob timeout (30 s)"),
        "unexpected message: {}",
        status.message,
    );
    assert!(
        start.elapsed() < Duration::from_secs(31),
        "a small blob waited {:?}",
        start.elapsed()
    );
    Ok(())
}

/// An object store over plain HTTP/1.1 that takes each upload's body and
/// answers it, all but the first, which it never answers, as an upload lost
/// inside the object store would be.
async fn object_store_that_loses_the_first_upload() -> Result<
    (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        nativelink_util::task::JoinHandleDropGuard<()>,
    ),
    Error,
> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let puts = Arc::new(AtomicUsize::new(0));
    let counted = puts.clone();
    let endpoint = nativelink_util::spawn!("object_store", async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let puts = counted.clone();
            drop(nativelink_util::background_spawn!(
                "object_store_connection",
                async move {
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
                        while buf.len() < end + length {
                            if !matches!(socket.read_buf(&mut buf).await, Ok(n) if n > 0) {
                                return;
                            }
                        }
                        drop(buf.split_to(end + length));
                        if head.starts_with("put ") && puts.fetch_add(1, Ordering::SeqCst) == 0 {
                            core::future::pending::<()>().await;
                        }
                        if socket
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            ));
        }
    });
    Ok((address, puts, endpoint))
}

/// A 4 MiB blob in `BatchUpdateBlobs` whose first upload to the object store
/// is never answered: the store gives up on it at its stall bound for that
/// size (42 s) and retries, and the retry lands inside the blob's deadline.
/// On the real clock, as the sockets are real.
#[nativelink_test]
async fn batch_update_blobs_leaves_a_stalled_large_upload_room_to_retry()
-> Result<(), Box<dyn core::error::Error>> {
    const SIZE: usize = 4 * 1024 * 1024;
    let (address, puts, _endpoint) = object_store_that_loses_the_first_upload().await?;
    let common = CommonObjectSpec {
        insecure_allow_http: true,
        disable_http2: true,
        retry: nativelink_config::stores::Retry {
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
    let store_manager = StoreManager::new();
    store_manager.add_store("main_cas", Store::new(store))?;
    let cas_server = make_cas_server(&store_manager)?;

    let digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: SIZE.try_into()?,
    };
    let start = tokio::time::Instant::now();
    let response = cas_server
        .batch_update_blobs(Request::new(BatchUpdateBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            requests: vec![batch_update_blobs_request::Request {
                digest: Some(digest.clone()),
                data: vec![7u8; SIZE].into(),
                compressor: compressor::Value::Identity.into(),
            }],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await?
        .into_inner();

    assert_eq!(
        response.responses,
        vec![batch_update_blobs_response::Response {
            digest: Some(digest),
            status: Some(GrpcStatus::default()),
        }]
    );
    assert_eq!(puts.load(Ordering::SeqCst), 2);
    assert!(
        start.elapsed() >= Duration::from_secs(42),
        "{:?}",
        start.elapsed()
    );
    Ok(())
}

#[nativelink_test(start_paused = true)]
async fn batch_read_blobs_per_blob_timeout_returns_deadline_exceeded()
-> Result<(), Box<dyn core::error::Error>> {
    let cas_server = make_cas_server_with_stall_store(Duration::from_mins(2))?;

    let digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: 1,
    };
    let raw_response = cas_server
        .batch_read_blobs(Request::new(BatchReadBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            digests: vec![digest.clone()],
            acceptable_compressors: vec![compressor::Value::Identity.into()],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await;

    let response = raw_response.unwrap().into_inner();
    assert_eq!(response.responses.len(), 1);
    let entry = &response.responses[0];
    assert_eq!(entry.digest.as_ref(), Some(&digest));
    assert!(
        entry.data.is_empty(),
        "no data should be returned on timeout"
    );
    let status = entry.status.as_ref().expect("status set");
    assert_eq!(
        status.code,
        Code::DeadlineExceeded as i32,
        "expected DeadlineExceeded, got status: {status:?}",
    );
    assert!(
        status.message.contains("BatchReadBlobs per-blob timeout"),
        "unexpected message: {}",
        status.message,
    );
    Ok(())
}

#[nativelink_test]
async fn batch_update_blobs_zstd_compressed() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server_with_zstd(&store_manager)?;

    // Use repetitive data so zstd compresses well.
    let raw_data: Vec<u8> = "hello world ".repeat(100).into_bytes();

    // Compute the sha256 digest.
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    DigestHasher::update(&mut hasher, &raw_data);
    let digest_info = hasher.finalize_digest();
    let digest = Digest::from(&digest_info);
    let compressed_data = zstd::bulk::compress(&raw_data, 3)?;

    let raw_response = cas_server
        .batch_update_blobs(Request::new(BatchUpdateBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            requests: vec![batch_update_blobs_request::Request {
                digest: Some(digest.clone()),
                data: compressed_data.into(),
                compressor: compressor::Value::Zstd.into(),
            }],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await;

    let response = raw_response.unwrap().into_inner();
    assert_eq!(response.responses.len(), 1);
    let entry = &response.responses[0];
    assert_eq!(entry.status.as_ref().map(|s| s.code), Some(Code::Ok as i32));

    // Verify we can read the data back uncompressed (store holds raw data).
    let raw_response = cas_server
        .batch_read_blobs(Request::new(BatchReadBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            digests: vec![digest.clone()],
            acceptable_compressors: vec![compressor::Value::Identity.into()],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await;

    let response = raw_response.unwrap().into_inner();
    assert_eq!(response.responses.len(), 1);
    let entry = &response.responses[0];
    assert_eq!(entry.data.as_ref(), &raw_data);
    assert_eq!(entry.compressor, compressor::Value::Identity as i32);
    Ok(())
}

#[nativelink_test]
async fn batch_update_blobs_zstd_rejected_when_remote_cache_compression_disabled()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;

    let raw_data = b"zstd disabled batch update";
    let compressed_data = zstd::bulk::compress(raw_data, 3)?;
    let digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: raw_data.len().try_into().unwrap_or(i64::MAX),
    };

    let Err(status) = cas_server
        .batch_update_blobs(Request::new(BatchUpdateBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            requests: vec![batch_update_blobs_request::Request {
                digest: Some(digest),
                data: compressed_data.into(),
                compressor: compressor::Value::Zstd.into(),
            }],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await
    else {
        panic!("zstd BatchUpdateBlobs should fail when compression is disabled");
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
async fn batch_read_blobs_zstd_compressed() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server_with_zstd(&store_manager)?;

    // Upload uncompressed data first.
    let raw_data: Vec<u8> = "hello world ".repeat(100).into_bytes();
    let raw_size = raw_data.len().try_into().unwrap_or(i64::MAX);

    // Compute the sha256 digest.
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    DigestHasher::update(&mut hasher, &raw_data);
    let digest_info = hasher.finalize_digest();
    let digest = Digest::from(&digest_info);

    cas_server
        .batch_update_blobs(Request::new(BatchUpdateBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            requests: vec![batch_update_blobs_request::Request {
                digest: Some(digest.clone()),
                data: raw_data.clone().into(),
                compressor: compressor::Value::Identity.into(),
            }],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await?;

    // Request compressed data.
    let raw_response = cas_server
        .batch_read_blobs(Request::new(BatchReadBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            digests: vec![digest.clone()],
            acceptable_compressors: vec![compressor::Value::Zstd.into()],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await;

    let response = raw_response.unwrap().into_inner();
    assert_eq!(response.responses.len(), 1);
    let entry = &response.responses[0];
    assert_eq!(entry.compressor, compressor::Value::Zstd as i32);

    // Decompress and verify the data matches.
    let decompressed = zstd::bulk::decompress(&entry.data, usize::try_from(raw_size)?)?;
    assert_eq!(decompressed.as_slice(), raw_data.as_slice());
    Ok(())
}

#[nativelink_test]
async fn batch_read_blobs_zstd_falls_back_to_identity_when_not_smaller()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server_with_zstd(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    let raw_data = Bytes::from_static(b"x");
    let digest_info = DigestInfo::try_new(HASH1, raw_data.len())?;
    store.update_oneshot(digest_info, raw_data.clone()).await?;

    let digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: raw_data.len().try_into().unwrap_or(i64::MAX),
    };
    let response = cas_server
        .batch_read_blobs(Request::new(BatchReadBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            digests: vec![digest.clone()],
            acceptable_compressors: vec![9999, compressor::Value::Zstd.into()],
            digest_function: digest_function::Value::Sha256.into(),
        }))
        .await?
        .into_inner();

    assert_eq!(response.responses.len(), 1);
    let entry = &response.responses[0];
    assert_eq!(entry.digest.as_ref(), Some(&digest));
    assert_eq!(entry.status, Some(GrpcStatus::default()));
    assert_eq!(entry.compressor, compressor::Value::Identity as i32);
    assert_eq!(entry.data, raw_data);

    Ok(())
}

const CHUNK1_VALUE: &str = "hello ";
const CHUNK2_VALUE: &str = "world";

async fn make_chunking_store_manager() -> Result<Arc<StoreManager>, Error> {
    let store_manager = make_store_manager().await?;
    store_manager.add_store(
        "chunk_index",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    Ok(store_manager)
}

fn make_chunking_cas_server(store_manager: &StoreManager) -> Result<CasServer, Error> {
    make_chunking_cas_server_with_avg(store_manager, 0)
}

fn make_chunking_cas_server_with_avg(
    store_manager: &StoreManager,
    avg_chunk_size_bytes: u64,
) -> Result<CasServer, Error> {
    CasServer::new(
        &[WithInstanceName::new(
            INSTANCE_NAME.to_string(),
            nativelink_config::cas_server::CasStoreConfig {
                cas_store: "main_cas".to_string(),
                experimental_chunking: Some(nativelink_config::cas_server::CasChunkingConfig {
                    index_store: Some("chunk_index".to_string()),
                    chunking_function: CasChunkingFunction::default(),
                    avg_chunk_size_bytes,
                    max_chunk_count: 0,
                    min_chunk_size_bytes: 0,
                    horizon_size_bytes: None,
                }),
            },
        )],
        store_manager,
        &RemoteCacheCompressionInstances::default(),
    )
}

/// Uploads the two test chunks to the store and returns their digests and
/// the digest of their concatenation.
async fn upload_test_chunks(store: &Store) -> Result<(Digest, Digest, Digest), Error> {
    let chunk1_digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: CHUNK1_VALUE.len().try_into().unwrap_or(i64::MAX),
    };
    let chunk2_digest = Digest {
        hash: HASH2.to_string(),
        size_bytes: CHUNK2_VALUE.len().try_into().unwrap_or(i64::MAX),
    };
    store
        .update_oneshot(
            DigestInfo::try_from(chunk1_digest.clone())?,
            CHUNK1_VALUE.into(),
        )
        .await?;
    store
        .update_oneshot(
            DigestInfo::try_from(chunk2_digest.clone())?,
            CHUNK2_VALUE.into(),
        )
        .await?;
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(CHUNK1_VALUE.as_bytes());
    hasher.update(CHUNK2_VALUE.as_bytes());
    let blob_digest: Digest = hasher.finalize_digest().into();
    Ok((chunk1_digest, chunk2_digest, blob_digest))
}

#[nativelink_test]
async fn splice_and_split_round_trip() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    let (chunk1_digest, chunk2_digest, blob_digest) = upload_test_chunks(&store).await?;

    let splice_response = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            chunk_digests: vec![chunk1_digest.clone(), chunk2_digest.clone()],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    assert_eq!(splice_response.blob_digest.as_ref(), Some(&blob_digest));

    // The spliced blob must be materialized in the CAS so non-chunking
    // clients can read it.
    let blob_data = store
        .get_part_unchunked(DigestInfo::try_from(blob_digest.clone())?, 0, None)
        .await?;
    assert_eq!(blob_data, format!("{CHUNK1_VALUE}{CHUNK2_VALUE}"));

    let split_response = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    assert_eq!(
        split_response.chunk_digests,
        vec![chunk1_digest, chunk2_digest]
    );
    assert_eq!(
        split_response.chunking_function,
        i32::from(chunking_function::Value::FastCdc2020)
    );

    let metrics = cas_server.chunking_metrics();
    assert_eq!(metrics.splice_requests_total.load(Ordering::Relaxed), 1);
    assert_eq!(
        metrics.splice_bytes_total.load(Ordering::Relaxed),
        (CHUNK1_VALUE.len() + CHUNK2_VALUE.len()) as u64
    );
    assert_eq!(metrics.split_requests_total.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.split_hits.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.split_misses.load(Ordering::Relaxed), 0);
    Ok(())
}

#[nativelink_test]
async fn splice_blob_rejects_mismatched_chunks_even_when_blob_and_layout_exist()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    let (chunk1_digest, chunk2_digest, blob_digest) = upload_test_chunks(&store).await?;

    // First splice registers both the blob and its valid chunk layout.
    cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            chunk_digests: vec![chunk1_digest.clone(), chunk2_digest.clone()],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?;

    // Re-splicing with the exact same verified chunk layout hits the fast path.
    cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            chunk_digests: vec![chunk1_digest.clone(), chunk2_digest.clone()],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?;
    assert_eq!(
        cas_server
            .chunking_metrics()
            .splice_already_exists
            .load(Ordering::Relaxed),
        1
    );

    // Submitting a different chunk order that still sums to the same size must
    // NOT bypass verification just because the blob and a layout already exist.
    let err = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest),
            chunk_digests: vec![chunk2_digest, chunk1_digest],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .expect_err("wrong chunk order must be rejected even when blob+layout exist");
    assert_eq!(err.code(), Code::InvalidArgument);
    Ok(())
}

#[derive(Debug, MetricsComponent)]
struct CountingIndexStore {
    inner: Store,
    has_calls: Arc<AtomicUsize>,
    get_calls: Arc<AtomicUsize>,
    update_calls: Arc<AtomicUsize>,
    fail_reads: Arc<AtomicBool>,
}

#[async_trait]
impl StoreDriver for CountingIndexStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.has_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.has_with_results(keys, results).await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.update_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.update(key, reader, size_info).await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        self.get_calls.fetch_add(1, Ordering::Relaxed);
        if self.fail_reads.load(Ordering::Relaxed) {
            return Err(nativelink_error::make_err!(
                Code::Internal,
                "injected index store read error"
            ));
        }
        self.inner.get_part(key, writer, offset, length).await
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &'_ dyn StoreDriver {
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

default_health_status_indicator!(CountingIndexStore);

#[nativelink_test]
async fn splice_blob_fast_path_folds_layout_read_and_falls_through_on_read_error()
-> Result<(), Box<dyn core::error::Error>> {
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
    let has_calls = Arc::new(AtomicUsize::new(0));
    let get_calls = Arc::new(AtomicUsize::new(0));
    let update_calls = Arc::new(AtomicUsize::new(0));
    let fail_reads = Arc::new(AtomicBool::new(false));
    let index_inner = store_factory(
        &StoreSpec::Memory(MemorySpec::default()),
        &store_manager,
        None,
    )
    .await?;
    store_manager.add_store(
        "chunk_index",
        Store::new(Arc::new(CountingIndexStore {
            inner: index_inner,
            has_calls: Arc::clone(&has_calls),
            get_calls: Arc::clone(&get_calls),
            update_calls: Arc::clone(&update_calls),
            fail_reads: Arc::clone(&fail_reads),
        })),
    )?;

    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();
    let (chunk1_digest, chunk2_digest, blob_digest) = upload_test_chunks(&store).await?;

    // First splice misses the layout and registers both blob and layout.
    cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            chunk_digests: vec![chunk1_digest.clone(), chunk2_digest.clone()],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?;
    assert_eq!(has_calls.load(Ordering::Relaxed), 0);
    assert_eq!(get_calls.load(Ordering::Relaxed), 1);
    assert_eq!(update_calls.load(Ordering::Relaxed), 1);

    // Second splice hits the fast path with a single folded get_part (no has call).
    cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            chunk_digests: vec![chunk1_digest.clone(), chunk2_digest.clone()],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?;
    assert_eq!(has_calls.load(Ordering::Relaxed), 0);
    assert_eq!(get_calls.load(Ordering::Relaxed), 2);
    assert_eq!(update_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        cas_server
            .chunking_metrics()
            .splice_already_exists
            .load(Ordering::Relaxed),
        1
    );

    // A non-NotFound index read error (e.g. a damaged compressed entry returning
    // Internal) must be treated as "no usable layout" so splice falls through,
    // reassembles the blob, and rewrites the layout instead of failing forever.
    fail_reads.store(true, Ordering::Relaxed);
    cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            chunk_digests: vec![chunk1_digest.clone(), chunk2_digest.clone()],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?;
    assert_eq!(has_calls.load(Ordering::Relaxed), 0);
    assert_eq!(get_calls.load(Ordering::Relaxed), 3);
    assert_eq!(update_calls.load(Ordering::Relaxed), 2);
    assert_eq!(
        cas_server
            .chunking_metrics()
            .splice_already_exists
            .load(Ordering::Relaxed),
        1
    );

    // A new blob not yet in the CAS must also succeed even if the speculative
    // layout read returns an error.
    let blob_info = DigestInfo::try_from(blob_digest.clone())?;
    store.as_store_driver_pin().remove(blob_info.into()).await?;
    cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest),
            chunk_digests: vec![chunk1_digest, chunk2_digest],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?;
    assert_eq!(update_calls.load(Ordering::Relaxed), 3);
    Ok(())
}

#[nativelink_test]
async fn splice_blob_rejects_digest_mismatch() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    let (chunk1_digest, chunk2_digest, _blob_digest) = upload_test_chunks(&store).await?;
    let total_size = chunk1_digest.size_bytes + chunk2_digest.size_bytes;
    let wrong_blob_digest = Digest {
        hash: HASH3.to_string(),
        size_bytes: total_size,
    };

    let status = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(wrong_blob_digest.clone()),
            chunk_digests: vec![chunk1_digest, chunk2_digest],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(
        status
            .message()
            .contains("does not match the expected digest"),
        "unexpected message: {}",
        status.message()
    );

    // The blob must not have been committed to the CAS.
    let blob_exists = store.has(DigestInfo::try_from(wrong_blob_digest)?).await?;
    assert_eq!(blob_exists, None);
    assert_eq!(
        cas_server
            .chunking_metrics()
            .splice_verification_failures
            .load(Ordering::Relaxed),
        1
    );
    Ok(())
}

#[nativelink_test]
async fn splice_blob_rejects_size_mismatch() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    let (chunk1_digest, chunk2_digest, blob_digest) = upload_test_chunks(&store).await?;
    let wrong_blob_digest = Digest {
        size_bytes: blob_digest.size_bytes + 1,
        ..blob_digest
    };

    let status = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(wrong_blob_digest),
            chunk_digests: vec![chunk1_digest, chunk2_digest],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(
        status
            .message()
            .contains("does not match the expected blob size"),
        "unexpected message: {}",
        status.message()
    );
    Ok(())
}

#[nativelink_test]
async fn splice_blob_missing_chunk_returns_not_found() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    // Only upload the first chunk.
    let chunk1_digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: CHUNK1_VALUE.len().try_into().unwrap_or(i64::MAX),
    };
    store
        .update_oneshot(
            DigestInfo::try_from(chunk1_digest.clone())?,
            CHUNK1_VALUE.into(),
        )
        .await?;
    let missing_chunk_digest = Digest {
        hash: HASH2.to_string(),
        size_bytes: CHUNK2_VALUE.len().try_into().unwrap_or(i64::MAX),
    };
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(CHUNK1_VALUE.as_bytes());
    hasher.update(CHUNK2_VALUE.as_bytes());
    let blob_digest: Digest = hasher.finalize_digest().into();

    let status = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest),
            chunk_digests: vec![chunk1_digest, missing_chunk_digest],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    Ok(())
}

/// A chunk the CAS holds at another length than its digest names is
/// missing to a splice, so the client uploads it again instead of the splice
/// reading a short chunk.
#[nativelink_test]
async fn splice_blob_reports_a_short_chunk_missing() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();
    let (chunk1_digest, chunk2_digest, blob_digest) = upload_test_chunks(&store).await?;
    store
        .update_oneshot(
            DigestInfo::try_from(chunk2_digest.clone())?,
            CHUNK2_VALUE[..2].into(),
        )
        .await?;

    let status = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest),
            chunk_digests: vec![chunk1_digest, chunk2_digest.clone()],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::NotFound, "{status:?}");
    assert!(status.message().contains(&chunk2_digest.hash), "{status:?}");
    Ok(())
}

/// A splice of a blob already registered, whose stored copy has since been
/// left short, is not a no-op: the blob counts as missing, and the splice
/// writes it whole again.
#[nativelink_test]
async fn splice_blob_rewrites_a_short_blob_it_already_registered()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();
    let (chunk1_digest, chunk2_digest, blob_digest) = upload_test_chunks(&store).await?;
    let splice = async || {
        cas_server
            .splice_blob(Request::new(SpliceBlobRequest {
                instance_name: INSTANCE_NAME.to_string(),
                blob_digest: Some(blob_digest.clone()),
                chunk_digests: vec![chunk1_digest.clone(), chunk2_digest.clone()],
                digest_function: digest_function::Value::Sha256.into(),
                chunking_function: chunking_function::Value::FastCdc2020.into(),
            }))
            .await
    };
    splice().await?;
    let blob = DigestInfo::try_from(blob_digest.clone())?;
    store.update_oneshot(blob, CHUNK1_VALUE.into()).await?;

    splice().await?;
    assert_eq!(
        store.get_part_unchunked(blob, 0, None).await?,
        format!("{CHUNK1_VALUE}{CHUNK2_VALUE}")
    );
    Ok(())
}

/// Chunking a blob on demand writes a chunk again when the copy the CAS
/// holds has another length than its digest names.
#[nativelink_test]
async fn split_blob_on_demand_uploads_over_a_short_chunk() -> Result<(), Box<dyn core::error::Error>>
{
    const BLOB_SIZE: usize = 16 * 1024;
    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server_with_avg(&store_manager, 1024)?;
    let store = store_manager.get_store("main_cas").unwrap();
    let mut state = 0x9e37_79b9_u32;
    let data: Vec<u8> = (0..BLOB_SIZE)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let blob_digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: BLOB_SIZE.try_into().unwrap_or(i64::MAX),
    };
    let blob = DigestInfo::try_from(blob_digest.clone())?;
    store.update_oneshot(blob, Bytes::from(data)).await?;
    let split = async || {
        cas_server
            .split_blob(Request::new(SplitBlobRequest {
                instance_name: INSTANCE_NAME.to_string(),
                blob_digest: Some(blob_digest.clone()),
                digest_function: digest_function::Value::Sha256.into(),
                chunking_function: chunking_function::Value::FastCdc2020.into(),
            }))
            .await
    };
    let chunks = split().await?.into_inner().chunk_digests;
    let first = DigestInfo::try_from(chunks[0].clone())?;
    let whole = store.get_part_unchunked(first, 0, None).await?;
    store.update_oneshot(first, whole.slice(..1)).await?;
    // Without the registered layout the next split chunks the blob again.
    let index_store = store_manager.get_store("chunk_index").unwrap();
    index_store
        .as_store_driver_pin()
        .remove(blob.into())
        .await?;

    assert_eq!(split().await?.into_inner().chunk_digests, chunks);
    assert_eq!(store.get_part_unchunked(first, 0, None).await?, whole);
    Ok(())
}

/// A blob the CAS holds at another length than its digest names is missing
/// to a split, as an absent one is, so the client uploads it again.
#[nativelink_test]
async fn split_blob_reports_a_short_blob_missing() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();
    let blob_digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: 10,
    };
    store
        .update_oneshot(DigestInfo::try_from(blob_digest.clone())?, "short".into())
        .await?;
    let status = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::NotFound, "{status:?}");
    Ok(())
}

#[nativelink_test]
async fn split_blob_absent_blob_returns_not_found() -> Result<(), Box<dyn core::error::Error>> {
    const VALUE: &str = "1";

    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;

    // The blob was never uploaded.
    let status = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(Digest {
                hash: HASH1.to_string(),
                size_bytes: VALUE.len().try_into().unwrap_or(i64::MAX),
            }),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    let metrics = cas_server.chunking_metrics();
    assert_eq!(metrics.split_requests_total.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.split_hits.load(Ordering::Relaxed), 0);
    assert_eq!(metrics.split_misses.load(Ordering::Relaxed), 1);
    Ok(())
}

#[nativelink_test]
async fn split_and_splice_disabled_return_unimplemented() -> Result<(), Box<dyn core::error::Error>>
{
    const VALUE: &str = "1";

    let store_manager = make_store_manager().await?;
    let cas_server = make_cas_server(&store_manager)?;

    let digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: VALUE.len().try_into().unwrap_or(i64::MAX),
    };
    let split_status = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(digest.clone()),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(split_status.code(), Code::Unimplemented);

    let splice_status = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(digest.clone()),
            chunk_digests: vec![digest],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(splice_status.code(), Code::Unimplemented);
    Ok(())
}

#[nativelink_test]
async fn split_blob_chunks_small_blob_on_demand() -> Result<(), Box<dyn core::error::Error>> {
    const VALUE: &str = "1";

    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    // Upload the blob whole (as a remote execution worker would) under its
    // real digest, without ever calling SpliceBlob.
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(VALUE.as_bytes());
    let blob_digest: Digest = hasher.finalize_digest().into();
    store
        .update_oneshot(DigestInfo::try_from(blob_digest.clone())?, VALUE.into())
        .await?;

    let split_response = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    // A blob smaller than the minimum chunk size is a single chunk whose
    // digest equals the blob digest.
    assert_eq!(split_response.chunk_digests, vec![blob_digest]);
    assert_eq!(
        split_response.chunking_function,
        i32::from(chunking_function::Value::FastCdc2020)
    );
    let metrics = cas_server.chunking_metrics();
    assert_eq!(metrics.split_chunked_on_demand.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.split_hits.load(Ordering::Relaxed), 0);
    Ok(())
}

#[nativelink_test]
async fn split_blob_chunks_large_blob_on_demand_and_reuses_layout()
-> Result<(), Box<dyn core::error::Error>> {
    // Use the smallest allowed average (1 KiB -> min 256, max 4096) so a
    // small test blob still produces multiple chunks.
    const AVG_CHUNK_SIZE: u64 = 1024;
    const BLOB_SIZE: usize = 16 * 1024;

    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server_with_avg(&store_manager, AVG_CHUNK_SIZE)?;
    let store = store_manager.get_store("main_cas").unwrap();

    // Deterministic pseudo-random content so FastCDC finds content-defined
    // boundaries.
    let mut state = 0x9e37_79b9_u32;
    let data: Vec<u8> = (0..BLOB_SIZE)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let blob_digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: BLOB_SIZE.try_into().unwrap_or(i64::MAX),
    };
    store
        .update_oneshot(
            DigestInfo::try_from(blob_digest.clone())?,
            Bytes::from(data.clone()),
        )
        .await?;

    let split_response = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    assert!(
        split_response.chunk_digests.len() > 1,
        "expected multiple chunks, got {}",
        split_response.chunk_digests.len()
    );

    // All chunks must be stored in the CAS and concatenate to the original
    // blob in order.
    let mut reassembled = Vec::with_capacity(BLOB_SIZE);
    for chunk_digest in &split_response.chunk_digests {
        let chunk_data = store
            .get_part_unchunked(DigestInfo::try_from(chunk_digest.clone())?, 0, None)
            .await?;
        reassembled.extend_from_slice(&chunk_data);
    }
    assert_eq!(reassembled, data);

    // A second split must be served from the stored layout.
    let second_response = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    assert_eq!(second_response.chunk_digests, split_response.chunk_digests);
    let metrics = cas_server.chunking_metrics();
    assert_eq!(metrics.split_requests_total.load(Ordering::Relaxed), 2);
    assert_eq!(metrics.split_chunked_on_demand.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.split_hits.load(Ordering::Relaxed), 1);
    Ok(())
}

#[nativelink_test]
async fn split_blob_falls_back_when_layout_unusable() -> Result<(), Box<dyn core::error::Error>> {
    const VALUE: &str = "1";

    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();
    let index_store = store_manager.get_store("chunk_index").unwrap();

    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(VALUE.as_bytes());
    let blob_digest: Digest = hasher.finalize_digest().into();
    store
        .update_oneshot(DigestInfo::try_from(blob_digest.clone())?, VALUE.into())
        .await?;

    // Register a layout whose only chunk is not present in the CAS,
    // simulating a chunk that was evicted after the layout was stored.
    let stale_layout = SplitBlobResponse {
        chunk_digests: vec![Digest {
            hash: HASH2.to_string(),
            size_bytes: VALUE.len().try_into().unwrap_or(i64::MAX),
        }],
        chunking_function: chunking_function::Value::FastCdc2020.into(),
    };
    index_store
        .update_oneshot(
            DigestInfo::try_from(blob_digest.clone())?,
            stale_layout.encode_to_vec().into(),
        )
        .await?;

    // The unusable layout must be ignored and the blob re-chunked on demand.
    let split_response = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    assert_eq!(split_response.chunk_digests, vec![blob_digest]);
    let metrics = cas_server.chunking_metrics();
    assert_eq!(metrics.split_hits.load(Ordering::Relaxed), 0);
    assert_eq!(metrics.split_chunked_on_demand.load(Ordering::Relaxed), 1);
    Ok(())
}

#[nativelink_test]
async fn chunking_rejects_index_store_same_as_cas_store() -> Result<(), Box<dyn core::error::Error>>
{
    let store_manager = make_store_manager().await?;
    let error = CasServer::new(
        &[WithInstanceName::new(
            INSTANCE_NAME.to_string(),
            nativelink_config::cas_server::CasStoreConfig {
                cas_store: "main_cas".to_string(),
                experimental_chunking: Some(nativelink_config::cas_server::CasChunkingConfig {
                    index_store: Some("main_cas".to_string()),
                    chunking_function: CasChunkingFunction::default(),
                    avg_chunk_size_bytes: 0,
                    max_chunk_count: 0,
                    min_chunk_size_bytes: 0,
                    horizon_size_bytes: None,
                }),
            },
        )],
        &store_manager,
        &RemoteCacheCompressionInstances::default(),
    )
    .expect_err("expected same-store index_store to be rejected");
    assert!(
        error
            .to_string()
            .contains("must not be the same store as 'cas_store'"),
        "unexpected error: {error}"
    );
    Ok(())
}

#[nativelink_test]
async fn chunking_on_grpc_store_forbids_index_store() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "grpc_cas",
        store_factory(
            &StoreSpec::Grpc(nativelink_config::stores::GrpcSpec {
                instance_name: "backend".to_string(),
                endpoints: vec![nativelink_config::stores::GrpcEndpoint {
                    address: "http://localhost:1".to_string(),
                    tls_config: None,
                    concurrency_limit: None,
                    connect_timeout_s: 0,
                    tcp_keepalive_s: 0,
                    http2_keepalive_interval_s: 0,
                    http2_keepalive_timeout_s: 0,
                }],
                store_type: nativelink_config::stores::StoreType::Cas,
                retry: nativelink_config::stores::Retry::default(),
                max_concurrent_requests: 0,
                connections_per_endpoint: 0,
                rpc_timeout_s: 1,
                connection_wait_timeout_s: 0,
                use_legacy_resource_names: false,
                headers: std::collections::HashMap::new(),
                forward_headers: vec![],
                experimental_read_batching: None,
                experimental_remote_cache_compression: Some(false),
            }),
            &store_manager,
            None,
        )
        .await?,
    )?;

    let make_config = |index_store: Option<String>| {
        vec![WithInstanceName::new(
            INSTANCE_NAME.to_string(),
            nativelink_config::cas_server::CasStoreConfig {
                cas_store: "grpc_cas".to_string(),
                experimental_chunking: Some(nativelink_config::cas_server::CasChunkingConfig {
                    index_store,
                    chunking_function: CasChunkingFunction::default(),
                    avg_chunk_size_bytes: 0,
                    max_chunk_count: 0,
                    min_chunk_size_bytes: 0,
                    horizon_size_bytes: None,
                }),
            },
        )]
    };

    // A local index store is meaningless when the RPCs are forwarded.
    let error = CasServer::new(
        &make_config(Some("grpc_cas".to_string())),
        &store_manager,
        &RemoteCacheCompressionInstances::default(),
    )
    .expect_err("expected index_store on grpc store to be rejected");
    assert!(
        error.to_string().contains("must not be set"),
        "unexpected error: {error}"
    );

    // Without an `index_store` the configuration is valid: SplitBlob and
    // SpliceBlob are forwarded to the backend.
    CasServer::new(
        &make_config(None),
        &store_manager,
        &RemoteCacheCompressionInstances::default(),
    )?;
    Ok(())
}

#[nativelink_test]
async fn max_chunk_count_limits_split_and_splice() -> Result<(), Box<dyn core::error::Error>> {
    // avg 1024 (min allowed) with `max_chunk_count` 2: the 16 KiB test blob
    // chunks to more than 2 pieces, so on-demand splitting must refuse.
    const AVG_CHUNK_SIZE: u64 = 1024;
    const BLOB_SIZE: usize = 16 * 1024;

    let store_manager = make_chunking_store_manager().await?;
    let cas_server = CasServer::new(
        &[WithInstanceName::new(
            INSTANCE_NAME.to_string(),
            nativelink_config::cas_server::CasStoreConfig {
                cas_store: "main_cas".to_string(),
                experimental_chunking: Some(nativelink_config::cas_server::CasChunkingConfig {
                    index_store: Some("chunk_index".to_string()),
                    chunking_function: CasChunkingFunction::default(),
                    avg_chunk_size_bytes: AVG_CHUNK_SIZE,
                    max_chunk_count: 2,
                    min_chunk_size_bytes: 0,
                    horizon_size_bytes: None,
                }),
            },
        )],
        &store_manager,
        &RemoteCacheCompressionInstances::default(),
    )?;
    let store = store_manager.get_store("main_cas").unwrap();

    let mut state = 0x9e37_79b9_u32;
    let data: Vec<u8> = (0..BLOB_SIZE)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let blob_digest = Digest {
        hash: HASH1.to_string(),
        size_bytes: BLOB_SIZE.try_into().unwrap_or(i64::MAX),
    };
    store
        .update_oneshot(
            DigestInfo::try_from(blob_digest.clone())?,
            Bytes::from(data),
        )
        .await?;

    let status = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    assert!(
        status.message().contains("max_chunk_count"),
        "unexpected message: {}",
        status.message()
    );

    // Splices above the cap are rejected outright.
    let chunk_digest = Digest {
        hash: HASH2.to_string(),
        size_bytes: 1,
    };
    let status = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest),
            chunk_digests: vec![chunk_digest.clone(), chunk_digest.clone(), chunk_digest],
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(
        status.message().contains("expected at most 2"),
        "unexpected message: {}",
        status.message()
    );
    Ok(())
}

// Bazel sets `digest_function` in SplitBlob/SpliceBlob requests, but another
// client may leave it unset, which is length-ambiguous (SHA256 and BLAKE3 are
// both 32 bytes). The server must infer the function instead of assuming the
// default.
#[nativelink_test]
async fn chunking_infers_blake3_when_digest_function_unset()
-> Result<(), Box<dyn core::error::Error>> {
    const VALUE: &str = "blake3 blob content";

    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_chunking_cas_server(&store_manager)?;
    let store = store_manager.get_store("main_cas").unwrap();

    let mut hasher = DigestHasherFunc::Blake3.hasher();
    hasher.update(VALUE.as_bytes());
    let blob_digest: Digest = hasher.finalize_digest().into();

    // Splice: the single chunk is the blob itself, uploaded under its
    // BLAKE3 digest, with `digest_function` left unset.
    store
        .update_oneshot(DigestInfo::try_from(blob_digest.clone())?, VALUE.into())
        .await?;
    let splice_response = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            chunk_digests: vec![blob_digest.clone()],
            digest_function: 0,
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    assert_eq!(splice_response.blob_digest.as_ref(), Some(&blob_digest));

    // On-demand split of a fresh blob uploaded whole: the returned chunk
    // digests must be BLAKE3 (here a single chunk equal to the blob).
    let mut hasher = DigestHasherFunc::Blake3.hasher();
    hasher.update(b"other blake3 content");
    let other_digest: Digest = hasher.finalize_digest().into();
    store
        .update_oneshot(
            DigestInfo::try_from(other_digest.clone())?,
            Bytes::from_static(b"other blake3 content"),
        )
        .await?;
    let split_response = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(other_digest.clone()),
            digest_function: 0,
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    assert_eq!(split_response.chunk_digests, vec![other_digest]);
    Ok(())
}

// The same, with the CAS behind a verify store that checks hashes, as a
// deployed CAS usually is. The verify store checks a write against the
// function in context, and an unset request leaves the global default
// (SHA256) there, so chunks of a BLAKE3 blob were rejected unless the
// server writes them under the function it inferred.
#[nativelink_test]
async fn chunking_writes_blake3_through_a_hash_verifying_cas()
-> Result<(), Box<dyn core::error::Error>> {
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
    store_manager.add_store(
        "chunk_index",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    // The smallest average chunk size, so the blob below splits into many
    // chunks that are not yet in the CAS.
    let cas_server = make_chunking_cas_server_with_avg(&store_manager, 1024)?;
    let store = store_manager.get_store("main_cas").unwrap();
    let blake3 = || make_ctx_for_hash_func(DigestHasherFunc::Blake3);
    let blake3_digest = |data: &[u8]| -> Digest {
        let mut hasher = DigestHasherFunc::Blake3.hasher();
        hasher.update(data);
        hasher.finalize_digest().into()
    };

    // A blob that does not repeat, so FastCDC finds real boundaries.
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let blob: Vec<u8> = (0..20_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect();
    let blob_digest = blake3_digest(&blob);
    store
        .update_oneshot(
            DigestInfo::try_from(blob_digest.clone())?,
            blob.clone().into(),
        )
        .with_context(blake3()?)
        .await?;

    // Split with `digest_function` unset: the chunks are written through the
    // verifying CAS and come back as BLAKE3 digests.
    let split_response = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest.clone()),
            digest_function: 0,
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    assert!(split_response.chunk_digests.len() > 1);
    let mut offset = 0;
    for chunk_digest in &split_response.chunk_digests {
        let size = usize::try_from(chunk_digest.size_bytes)?;
        assert_eq!(chunk_digest, &blake3_digest(&blob[offset..offset + size]));
        offset += size;
    }
    assert_eq!(offset, blob.len());

    // Splice two chunks into a new blob with `digest_function` unset: the
    // spliced blob is written through the verifying CAS too.
    let spliced = &split_response.chunk_digests[..2];
    let spliced_size = usize::try_from(spliced[0].size_bytes + spliced[1].size_bytes)?;
    let spliced_digest = blake3_digest(&blob[..spliced_size]);
    let splice_response = cas_server
        .splice_blob(Request::new(SpliceBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(spliced_digest.clone()),
            chunk_digests: spliced.to_vec(),
            digest_function: 0,
            chunking_function: chunking_function::Value::FastCdc2020.into(),
        }))
        .await?
        .into_inner();
    assert_eq!(splice_response.blob_digest, Some(spliced_digest.clone()));
    let spliced_data = store
        .get_part_unchunked(DigestInfo::try_from(spliced_digest)?, 0, None)
        .await?;
    assert_eq!(&spliced_data[..], &blob[..spliced_size]);
    Ok(())
}

/// Records the digest function and OpenTelemetry span each write runs under,
/// and the span tracing says it runs in.
#[derive(Debug, MetricsComponent)]
struct ContextProbeStore {
    inner: Store,
    seen: Arc<parking_lot::Mutex<Vec<(DigestHasherFunc, SpanContext, SpanContext)>>>,
}

#[async_trait]
impl StoreDriver for ContextProbeStore {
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
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.seen.lock().push((
            digest_hasher_func_from_context(),
            opentelemetry::Context::current()
                .span()
                .span_context()
                .clone(),
            tracing::Span::current()
                .context()
                .span()
                .span_context()
                .clone(),
        ));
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

    fn inner_store(&self, _digest: Option<StoreKey>) -> &'_ dyn StoreDriver {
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

default_health_status_indicator!(ContextProbeStore);

// Behind a verify store, as the Helm chart renders the CAS, and under the
// OpenTelemetry layer the server runs with: entering a span makes the span's
// own context current, so the request's digest function must be set inside it,
// from the span's context, or spans made in the handler lose their parent.
#[nativelink_test]
async fn batch_update_blobs_runs_in_its_span_with_the_request_digest_function()
-> Result<(), Box<dyn core::error::Error>> {
    for func in [DigestHasherFunc::Sha256, DigestHasherFunc::Blake3] {
        let store_manager = Arc::new(StoreManager::new());
        let spec = StoreSpec::Verify(Box::new(VerifySpec {
            verify_size: true,
            verify_hash: true,
            backend: StoreSpec::Memory(MemorySpec::default()),
        }));
        let seen = Arc::default();
        store_manager.add_store(
            "main_cas",
            Store::new(Arc::new(ContextProbeStore {
                inner: store_factory(&spec, &store_manager, None).await?,
                seen: Arc::clone(&seen),
            })),
        )?;
        let cas_server = make_cas_server(&store_manager)?;
        let data = format!("a blob hashed with {func}").into_bytes();
        let mut hasher = func.hasher();
        hasher.update(&data);
        let request = BatchUpdateBlobsRequest {
            instance_name: INSTANCE_NAME.to_string(),
            requests: vec![batch_update_blobs_request::Request {
                digest: Some(hasher.finalize_digest().into()),
                data: data.into(),
                compressor: compressor::Value::Identity.into(),
            }],
            digest_function: func.proto_digest_func().into(),
        };
        let tracer = SdkTracerProvider::builder().build().tracer("test");
        let (response, trace_id) = async {
            let outer = tracing::info_span!("outer");
            let trace_id = outer.context().span().span_context().trace_id();
            let response = cas_server
                .batch_update_blobs(Request::new(request))
                .instrument(outer)
                .await;
            (response, trace_id)
        }
        .with_subscriber(
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer)),
        )
        .await;
        assert_eq!(
            response?.into_inner().responses[0].status,
            Some(GrpcStatus::default()),
            "{func}"
        );
        let (seen_func, otel_span, tracing_span) =
            seen.lock().pop().expect("the store saw the write");
        assert_eq!(seen_func, func);
        assert_eq!(otel_span, tracing_span, "{func}");
        assert_eq!(otel_span.trace_id(), trace_id, "{func}");
    }
    Ok(())
}

fn make_rep_max_cdc_cas_server(
    store_manager: &StoreManager,
    avg_chunk_size_bytes: u64,
    min_chunk_size_bytes: u64,
    horizon_size_bytes: Option<u64>,
) -> Result<CasServer, Error> {
    CasServer::new(
        &[WithInstanceName::new(
            INSTANCE_NAME.to_string(),
            nativelink_config::cas_server::CasStoreConfig {
                cas_store: "main_cas".to_string(),
                experimental_chunking: Some(nativelink_config::cas_server::CasChunkingConfig {
                    index_store: Some("chunk_index".to_string()),
                    chunking_function: CasChunkingFunction::RepMaxCdc,
                    avg_chunk_size_bytes,
                    min_chunk_size_bytes,
                    horizon_size_bytes,
                    max_chunk_count: 0,
                }),
            },
        )],
        store_manager,
        &RemoteCacheCompressionInstances::default(),
    )
}

/// On-demand chunking with `RepMaxCDC` must cut exactly where the REAPI test
/// vectors (`MinSize=4096 HorizonSize=32768` on `SekienAkashita.jpg`) say,
/// so the chunk digests match what clients compute.
#[nativelink_test]
async fn split_blob_on_demand_with_rep_max_cdc_matches_test_vectors()
-> Result<(), Box<dyn core::error::Error>> {
    const TEST_INPUT: &[u8] = include_bytes!("../../nativelink-util/tests/data/SekienAkashita.jpg");
    #[rustfmt::skip]
    const EXPECTED_CHUNKS: [(i64, &str); 19] = [
        (7026, "3c386537b8c3200dd2ab6623f6096a576d07844a4a0d5d2994d13e24887dae46"),
        (5198, "cc7fb08694b471e3ba660b700b347775d1e7a55db8f308c176e2eb6776b5222c"),
        (5310, "096a3e0e42f0a8b7a5a3a337e9b5b4c7fc59abcd6f69486fb68fe4c5c156300f"),
        (4271, "3f4a0b00f9a04959806c9ce9e530fa5d761930ef6c8477117b58eb93196342e8"),
        (5278, "d0c2f82664d8887bd2d289a75baea1d5688e6ee586f8767149bfef9c6df8fe63"),
        (5588, "558e6b58c659f7463c846a0d18c155a86520d1ca69102f102635c08e8b0897e2"),
        (5017, "c3c66478eb8e1632768e6e13dc31e492ac78befca38e9db85525b4b274c5b5d7"),
        (6761, "a5ce22ca3a02323451ddca6db5319c26b5fc1abc5621a033c98cd3de154cd29d"),
        (5541, "ec4752962eda083bf78b24cb087e07451ced85d8c0d719f32c474f7dae8fd764"),
        (7612, "3d9e8dc0a5f14dee7db5eabf99bb636352081423f122a84fdb160cecc2ad01bb"),
        (5501, "f8c747a292f7fd6433945356ee314b978b423ac4c3d248c8fdf36c0693eb6006"),
        (4695, "71249e1031dc237ab6393381a30a10ef90d9a93f532c135b11cc0df60a767b5f"),
        (4362, "95c42ec307be0ce1efde6de814c668f05a31887fde9501b478faca225cf9b8c7"),
        (6221, "8869f4871a0f3fb63775e0fb7f10e170a59b71a6fa0a91a18fa3cf5fff987eba"),
        (7190, "d2f91644457863f716071e76e9b1046408820aa95b36471d5e70ee5c91b611a2"),
        (5858, "3507024624db4ff48ee546e984d7c60461d6a526aba7e4aa33833b162785e79e"),
        (4382, "9b19e98bc5d9b6f486c7c7281fd61044b8e5333363048b20ce3dcb2ee0172980"),
        (8022, "e56dbfa2a82695fed3c565857dbc644af91c983b55c13fe20d9e03bb89e009e2"),
        (5633, "7d76fde9af9a911c4e580db9227e5109c5de28101f3f26637c527e80215aad38"),
    ];

    let store_manager = make_chunking_store_manager().await?;
    let cas_server = make_rep_max_cdc_cas_server(&store_manager, 0, 4096, Some(32768))?;
    let store = store_manager.get_store("main_cas").unwrap();

    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(TEST_INPUT);
    let blob_digest: Digest = hasher.finalize_digest().into();
    store
        .update_oneshot(
            DigestInfo::try_from(blob_digest.clone())?,
            Bytes::from_static(TEST_INPUT),
        )
        .await?;

    let split_response = cas_server
        .split_blob(Request::new(SplitBlobRequest {
            instance_name: INSTANCE_NAME.to_string(),
            blob_digest: Some(blob_digest),
            digest_function: digest_function::Value::Sha256.into(),
            chunking_function: chunking_function::Value::RepMaxCdc.into(),
        }))
        .await?
        .into_inner();
    assert_eq!(
        split_response.chunking_function,
        i32::from(chunking_function::Value::RepMaxCdc)
    );
    let expected: Vec<Digest> = EXPECTED_CHUNKS
        .iter()
        .map(|(size_bytes, hash)| Digest {
            hash: (*hash).to_string(),
            size_bytes: *size_bytes,
        })
        .collect();
    assert_eq!(split_response.chunk_digests, expected);

    for digest in &split_response.chunk_digests {
        let held = store.has(DigestInfo::try_from(digest.clone())?).await?;
        assert!(held.is_some(), "chunk {} was not stored", digest.hash);
    }
    let metrics = cas_server.chunking_metrics();
    assert_eq!(metrics.split_chunked_on_demand.load(Ordering::Relaxed), 1);
    Ok(())
}

#[nativelink_test]
async fn chunking_rejects_invalid_rep_max_cdc_config() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_chunking_store_manager().await?;
    let cases: [(u64, u64, Option<u64>, &str); 3] = [
        (
            524_288,
            0,
            None,
            "'experimental_chunking.avg_chunk_size_bytes' only applies",
        ),
        (
            0,
            63,
            None,
            "'experimental_chunking.min_chunk_size_bytes' is 63",
        ),
        (
            0,
            4096,
            Some(64 * 1024 * 1024 + 1),
            "'experimental_chunking.horizon_size_bytes' is 67108865",
        ),
    ];
    for (avg, min, horizon, expected) in cases {
        let error = make_rep_max_cdc_cas_server(&store_manager, avg, min, horizon)
            .expect_err("expected the config to be rejected");
        assert!(
            error.to_string().contains(expected),
            "unexpected error: {error}"
        );
    }

    // RepMaxCDC options are rejected when FastCDC is selected.
    let error = CasServer::new(
        &[WithInstanceName::new(
            INSTANCE_NAME.to_string(),
            nativelink_config::cas_server::CasStoreConfig {
                cas_store: "main_cas".to_string(),
                experimental_chunking: Some(nativelink_config::cas_server::CasChunkingConfig {
                    index_store: Some("chunk_index".to_string()),
                    chunking_function: CasChunkingFunction::FastCdc2020,
                    avg_chunk_size_bytes: 0,
                    min_chunk_size_bytes: 4096,
                    horizon_size_bytes: None,
                    max_chunk_count: 0,
                }),
            },
        )],
        &store_manager,
        &RemoteCacheCompressionInstances::default(),
    )
    .expect_err("expected the config to be rejected");
    assert!(
        error
            .to_string()
            .contains("only apply when 'chunking_function' is 'rep_max_cdc'"),
        "unexpected error: {error}"
    );
    Ok(())
}
