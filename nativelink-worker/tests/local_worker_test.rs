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
use core::time::Duration;
use std::collections::HashMap;
#[cfg(target_family = "unix")]
use std::env;
use std::ffi::OsString;
use std::io::Write;
#[cfg(target_family = "unix")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

mod utils {
    pub(crate) mod local_worker_test_utils;
    pub(crate) mod mock_running_actions_manager;
}

use hyper::body::Frame;
use nativelink_config::cas_server::{EndpointConfig, LocalWorkerConfig, WorkerProperty};
use nativelink_config::stores::{
    FastSlowSpec, FilesystemSpec, MemorySpec, StoreDirection, StoreSpec,
};
use nativelink_error::{Code, Error, ErrorContext, make_err, make_input_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::Platform;
use nativelink_proto::build::bazel::remote::execution::v2::platform::Property;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker::Update;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ConnectWorkerRequest, ConnectionResult, ExecuteComplete, ExecuteResult, ExecuteResultAccepted,
    KillOperationRequest, OperationMemory, RunningOperations, StartExecute, UpdateForWorker,
    execute_declined, execute_result,
};
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::filesystem_store::FilesystemStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionUniqueKey, ActionUniqueQualifier,
    ExecutionMetadata, OperationId,
};
use nativelink_util::common::{DigestInfo, encode_stream_proto, fs, make_temp_path};
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::health_utils::{HealthStatus, HealthStatusIndicator};
use nativelink_util::store_trait::Store;
use nativelink_worker::capacity::{free_memory_kb, host_cores, memory_is_limited};
use nativelink_worker::local_worker::new_local_worker;
#[cfg(target_family = "unix")]
use nativelink_worker::local_worker::preconditions_met;
use nativelink_worker::running_actions_manager::MISSING_INPUT_ERROR_TIP;
use pretty_assertions::assert_eq;
use prost::Message;
use tokio::io::AsyncWriteExt;
use tokio::time::sleep;
use utils::local_worker_test_utils::{
    TestContext, setup_grpc_stream, setup_local_worker, setup_local_worker_customized,
    setup_local_worker_with_config,
};
use utils::mock_running_actions_manager::{MockRunningAction, MockRunningActionsManager};

const INSTANCE_NAME: &str = "foo";

#[nativelink_test]
#[cfg_attr(feature = "nix", ignore)]
async fn platform_properties_smoke_test() -> Result<(), Error> {
    let mut platform_properties = HashMap::new();
    platform_properties.insert(
        "foo".to_string(),
        WorkerProperty::Values(vec!["bar1".to_string(), "bar2".to_string()]),
    );
    platform_properties.insert(
        "baz".to_string(),
        // Note: new lines will result in two entries for same key.
        #[cfg(target_family = "unix")]
        WorkerProperty::QueryCmd("printf 'hello\ngoodbye'".to_string()),
        #[cfg(target_family = "windows")]
        WorkerProperty::QueryCmd("cmd /C \"echo hello && echo goodbye\"".to_string()),
    );
    let mut test_context = setup_local_worker(platform_properties).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    // Now wait for our client to send `.connect_worker()` (which has our platform properties).
    let mut connect_worker_request = test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    // It is undefined which order these will be returned in, so we sort it.
    connect_worker_request
        .properties
        .sort_by_key(Message::encode_to_vec);
    assert_eq!(
        connect_worker_request,
        ConnectWorkerRequest {
            worker_id_prefix: String::new(),
            properties: vec![
                Property {
                    name: "baz".to_string(),
                    value: "hello".to_string(),
                },
                Property {
                    name: "baz".to_string(),
                    value: "goodbye".to_string(),
                },
                Property {
                    name: "foo".to_string(),
                    value: "bar1".to_string(),
                },
                Property {
                    name: "foo".to_string(),
                    value: "bar2".to_string(),
                }
            ],
            max_inflight_tasks: host_cores(),
            admits_when_idle: memory_is_limited(),
            worker_id: connect_worker_request.worker_id.clone(),
            running_operations: Some(RunningOperations::default()),
        }
    );

    Ok(())
}

#[nativelink_test]
async fn reconnect_on_server_disconnect_test() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::new()).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    {
        // Ensure our worker connects and properties were sent.
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: host_cores(),
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    // Disconnect our grpc stream.
    drop(test_context.maybe_tx_stream.take().unwrap());

    {
        // Client should try to auto reconnect and check our properties again.
        let (_, streaming_response) = setup_grpc_stream();
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: host_cores(),
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    Ok(())
}

#[nativelink_test]
async fn kill_all_called_on_disconnect() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::new()).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    {
        // Ensure our worker connects and properties were sent.
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: host_cores(),
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    // Handle registration (kill_all not called unless registered).
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    {
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::ConnectionResult(ConnectionResult {
                        worker_id: "foobar".to_string(),
                        dispatch_ack: false,
                        memory_property: String::new(),
                        adopts: false,
                        adoption_window_s: 0,
                        silence_timeout_s: 0,
                        disk_property: String::new(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    // Disconnect our grpc stream.
    drop(tx_stream);

    // Check that kill_all is called.
    test_context.actions_manager.expect_kill_all().await;

    Ok(())
}

/// A disconnect that catches an action mid-handoff must still reconnect.
/// Returning from the worker's main loop here aborts the process, so a
/// scheduler blip that happened to land while an action was in transit took
/// the whole worker down and every action it held had to run again elsewhere.
#[nativelink_test]
async fn reconnects_when_action_stuck_in_transit_on_disconnect() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::new()).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;

    let expected_worker_id = "foobar".to_string();
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: expected_worker_id.clone(),
                    dispatch_ack: false,
                    memory_property: String::new(),
                    adopts: false,
                    adoption_window_s: 0,
                    silence_timeout_s: 0,
                    disk_property: String::new(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: DigestInfo::new([3u8; 32], 10),
        }),
    };

    // Start an action, but deliberately never answer create_and_add_action.
    // The action stays counted as in transit, so the drain wait on disconnect
    // runs to its limit instead of settling.
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::StartAction(StartExecute {
                    request_metadata: None,
                    execute_request: Some((&action_info).into()),
                    operation_id: String::new(),
                    queued_timestamp: None,
                    platform: Some(Platform::default()),
                    worker_id: expected_worker_id,
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    // Disconnect while that action is still in transit.
    drop(tx_stream);

    test_context.actions_manager.expect_kill_all().await;

    // The worker must come back rather than exiting.
    let (_, streaming_response) = setup_grpc_stream();
    let props = test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    assert_eq!(
        props,
        ConnectWorkerRequest {
            max_inflight_tasks: host_cores(),
            admits_when_idle: memory_is_limited(),
            worker_id: props.worker_id.clone(),
            running_operations: Some(RunningOperations::default()),
            ..Default::default()
        }
    );

    Ok(())
}

#[nativelink_test]
async fn blake3_digest_function_registered_properly() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::new()).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    {
        // Ensure our worker connects and properties were sent.
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: host_cores(),
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    let expected_worker_id = "foobar".to_string();

    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    {
        // First initialize our worker by sending the response to the connection request.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::ConnectionResult(ConnectionResult {
                        worker_id: expected_worker_id.clone(),
                        dispatch_ack: false,
                        memory_property: String::new(),
                        adopts: false,
                        adoption_window_s: 0,
                        silence_timeout_s: 0,
                        disk_property: String::new(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let action_digest = DigestInfo::new([3u8; 32], 10);
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Blake3,
            digest: action_digest,
        }),
    };

    {
        // Send execution request.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::StartAction(StartExecute {
                        request_metadata: None,
                        execute_request: Some((&action_info).into()),
                        operation_id: String::new(),
                        queued_timestamp: None,
                        platform: Some(Platform::default()),
                        worker_id: expected_worker_id.clone(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }
    // The running action reports `do_not_cache`, as one created from an
    // Action with `do_not_cache` set would.
    let running_action = Arc::new(MockRunningAction::with_do_not_cache(true));

    // Send and wait for response from create_and_add_action to RunningActionsManager.
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(running_action.clone()))
        .await;

    // Now the RunningAction needs to send a series of state updates. This shortcuts them
    // into a single call (shortcut for prepare, execute, upload, collect_results, cleanup).
    running_action
        .simple_expect_get_finished_result(Ok(ActionResult::default()))
        .await?;

    // Expect the action to be updated in the action cache.
    let (_stored_digest, _stored_result, digest_hasher, do_not_cache) = test_context
        .actions_manager
        .expect_cache_action_result()
        .await;
    assert_eq!(digest_hasher, DigestHasherFunc::Blake3);
    // REv2 `Action.do_not_cache`: "If true, then the Action's result cannot
    // be cached". The running action's flag must reach `cache_action_result`,
    // which decides whether to write the Action Cache.
    assert!(do_not_cache);

    Ok(())
}

#[nativelink_test]
async fn simple_worker_start_action_test() -> Result<(), Error> {
    start_action_lifecycle_test(false).await
}

#[nativelink_test]
async fn single_use_worker_rejects_second_action_and_waits_for_uploads() -> Result<(), Error> {
    start_action_lifecycle_test(true).await
}

async fn start_action_lifecycle_test(single_use: bool) -> Result<(), Error> {
    let mut test_context = setup_local_worker_with_config(LocalWorkerConfig {
        single_use,
        max_inflight_tasks: if single_use { 9 } else { 0 },
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10000.),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    {
        // Ensure our worker connects and properties were sent.
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: if single_use { 1 } else { host_cores() },
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    let expected_worker_id = "foobar".to_string();

    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    {
        // First initialize our worker by sending the response to the connection request.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::ConnectionResult(ConnectionResult {
                        worker_id: expected_worker_id.clone(),
                        dispatch_ack: false,
                        memory_property: String::new(),
                        adopts: false,
                        adoption_window_s: 0,
                        silence_timeout_s: 0,
                        disk_property: String::new(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let action_digest = DigestInfo::new([3u8; 32], 10);
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    };

    {
        // Send execution request.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::StartAction(StartExecute {
                        request_metadata: None,
                        execute_request: Some((&action_info).into()),
                        operation_id: String::new(),
                        queued_timestamp: None,
                        platform: Some(Platform::default()),
                        worker_id: expected_worker_id.clone(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }
    let action_result = ActionResult {
        output_files: vec![],
        output_folders: vec![],
        output_file_symlinks: vec![],
        output_directory_symlinks: vec![],
        exit_code: 5,
        stdout_digest: DigestInfo::new([21u8; 32], 10),
        stderr_digest: DigestInfo::new([22u8; 32], 10),
        execution_metadata: ExecutionMetadata {
            worker: expected_worker_id.clone(),
            queued_timestamp: SystemTime::UNIX_EPOCH,
            worker_start_timestamp: SystemTime::UNIX_EPOCH,
            worker_completed_timestamp: SystemTime::UNIX_EPOCH,
            input_fetch_start_timestamp: SystemTime::UNIX_EPOCH,
            input_fetch_completed_timestamp: SystemTime::UNIX_EPOCH,
            execution_start_timestamp: SystemTime::UNIX_EPOCH,
            execution_completed_timestamp: SystemTime::UNIX_EPOCH,
            output_upload_start_timestamp: SystemTime::UNIX_EPOCH,
            output_upload_completed_timestamp: SystemTime::UNIX_EPOCH,
        },
        server_logs: HashMap::new(),
        error: None,
        message: String::new(),
    };
    let running_action = Arc::new(MockRunningAction::new());

    // Send and wait for response from create_and_add_action to RunningActionsManager.
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(running_action.clone()))
        .await;

    if single_use {
        // Even a scheduler that sends more than our advertised capacity must
        // not run a second action in this container.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::StartAction(StartExecute {
                        request_metadata: None,
                        execute_request: Some((&action_info).into()),
                        operation_id: "second-action".to_string(),
                        worker_id: expected_worker_id.clone(),
                        ..Default::default()
                    })),
                })
                .unwrap(),
            ))
            .await
            .unwrap();
        let rejected = test_context.client.expect_execution_response(Ok(())).await;
        assert_eq!(rejected.operation_id, "second-action");
        let Some(execute_result::Result::InternalError(status)) = rejected.result else {
            panic!("Second action must be rejected before execution");
        };
        assert_eq!(status.code, Code::ResourceExhausted as i32);
    }

    // Now the RunningAction needs to send a series of state updates. This shortcuts them
    // into a single call (shortcut for prepare, execute, upload, collect_results, cleanup).
    running_action
        .simple_expect_get_finished_result(Ok(action_result.clone()))
        .await?;

    // Expect the action to be updated in the action cache.
    let (stored_digest, stored_result, digest_hasher, do_not_cache) = test_context
        .actions_manager
        .expect_cache_action_result()
        .await;
    assert_eq!(stored_digest, action_digest);
    assert_eq!(stored_result, action_result.clone());
    assert_eq!(digest_hasher, DigestHasherFunc::Sha256);
    assert!(!do_not_cache);
    assert_eq!(
        test_context.client.going_away_count.load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        test_context
            .client
            .execution_complete_count
            .load(Ordering::Relaxed),
        u64::from(!single_use)
    );
    // The mock's processes are not known to have ended: nothing claims it.
    if !single_use {
        assert_eq!(
            *test_context.client.execution_completes.lock().unwrap(),
            vec![ExecuteComplete {
                operation_id: String::new(),
                processes_ended: None,
            }]
        );
    }

    // Now our client should be notified that our runner finished.
    let execution_response = test_context.client.expect_execution_response(Ok(())).await;

    // Now ensure the final results match our expectations.
    assert_eq!(
        execution_response,
        ExecuteResult {
            instance_name: INSTANCE_NAME.to_string(),
            operation_id: String::new(),
            result: Some(execute_result::Result::ExecuteResponse(
                ActionStage::Completed(action_result).into()
            )),
            resource_usage: None,
        }
    );

    if single_use {
        let going_away = test_context.client.going_away_count.clone();
        tokio::time::timeout(Duration::from_secs(5), test_context.finish())
            .await
            .map_err(|_| make_input_err!("Single-use worker did not exit"))??;
        assert_eq!(going_away.load(Ordering::Relaxed), 1);
    }

    Ok(())
}

#[nativelink_test]
async fn new_local_worker_creates_work_directory_test() -> Result<(), Error> {
    let cas_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            // Note: These are not needed for this test, so we put dummy memory stores here.
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(
            <FilesystemStore>::new(&FilesystemSpec {
                content_path: make_temp_path("content_path"),
                temp_path: make_temp_path("temp_path"),
                ..Default::default()
            })
            .await?,
        ),
        Store::new(MemoryStore::new(&MemorySpec::default())),
    ));
    let ac_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let work_directory = make_temp_path("foo");
    new_local_worker(
        Arc::new(LocalWorkerConfig {
            work_directory: work_directory.clone(),
            ..Default::default()
        }),
        cas_store.clone(),
        Some(ac_store),
        cas_store,
    )
    .await?;

    assert!(
        fs::metadata(work_directory).await.is_ok(),
        "Expected work_directory to be created"
    );

    Ok(())
}

#[nativelink_test]
async fn new_local_worker_removes_work_directory_before_start_test() -> Result<(), Error> {
    let cas_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            // Note: These are not needed for this test, so we put dummy memory stores here.
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(
            <FilesystemStore>::new(&FilesystemSpec {
                content_path: make_temp_path("content_path"),
                temp_path: make_temp_path("temp_path"),
                ..Default::default()
            })
            .await?,
        ),
        Store::new(MemoryStore::new(&MemorySpec::default())),
    ));
    let ac_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    let work_directory = make_temp_path("foo");
    fs::create_dir_all(format!("{}/{}", work_directory, "another_dir")).await?;
    let mut file =
        fs::create_file(OsString::from(format!("{}/{}", work_directory, "foo.txt"))).await?;
    file.write_all(b"Hello, world!").await?;
    file.as_mut().sync_all().await?;
    drop(file);
    new_local_worker(
        Arc::new(LocalWorkerConfig {
            work_directory: work_directory.clone(),
            ..Default::default()
        }),
        cas_store.clone(),
        Some(ac_store),
        cas_store,
    )
    .await?;

    let work_directory_path_buf = PathBuf::from(work_directory);

    assert!(
        work_directory_path_buf.read_dir()?.next().is_none(),
        "Expected work_directory to have removed all files and to be empty"
    );

    Ok(())
}

#[nativelink_test]
async fn experimental_precondition_script_fails() -> Result<(), Error> {
    #[cfg(target_family = "unix")]
    const EXPECTED_MSG: &str = "Preconditions script returned status exit status: 1 - ";
    #[cfg(target_family = "windows")]
    const EXPECTED_MSG: &str = "Preconditions script returned status exit code: 1 - ";

    let temp_path = make_temp_path("scripts");
    fs::create_dir_all(temp_path.clone()).await?;
    #[cfg(target_family = "unix")]
    let precondition_script = {
        let precondition_script = format!("{temp_path}/precondition.sh");
        let precondition_script_tmp = format!("{precondition_script}.tmp");

        // We use std::fs::File here because we sometimes get strange bugs here
        // that result in: "Text file busy (os error 26)" if it is an executable.
        // It is likely because somewhere the file descriptor does not get closed
        // in tokio's async context.
        {
            // We write to a temporary file and then rename it to force the kernel
            // to flush all related file descriptors fully before we use it.
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o777)
                .open(OsString::from(&precondition_script_tmp))
                .unwrap();
            file.write_all(b"#!/bin/sh\nexit 1\n").unwrap();
            file.sync_all().unwrap();
            // Note: Github runners appear to use some kind of filesystem driver
            // that does not sync data as expected. This is the easiest solution.
            // See: https://github.com/pantsbuild/pants/issues/10507
            // See: https://github.com/moby/moby/issues/9547
            std::process::Command::new("sync").output().unwrap();
        }
        std::fs::rename(&precondition_script_tmp, &precondition_script).unwrap();
        // Add a small delay to ensure the file system has fully released the file
        // This helps avoid "Text file busy" errors on some Linux environments
        sleep(Duration::from_millis(100)).await;
        precondition_script
    };
    #[cfg(target_family = "windows")]
    let precondition_script = {
        let precondition_script = format!("{}/precondition.bat", temp_path);
        let mut file = std::fs::File::create(OsString::from(&precondition_script))?;
        file.write_all(b"@echo off\r\nexit 1")?;
        file.sync_all().unwrap();
        precondition_script
    };

    let local_worker_config = LocalWorkerConfig {
        experimental_precondition_script: Some(precondition_script),
        ..Default::default()
    };

    let mut test_context = setup_local_worker_with_config(local_worker_config).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    {
        // Ensure our worker connects and properties were sent.
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: host_cores(),
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    let expected_worker_id = "foobar".to_string();

    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    {
        // First initialize our worker by sending the response to the connection request.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::ConnectionResult(ConnectionResult {
                        worker_id: expected_worker_id.clone(),
                        dispatch_ack: false,
                        memory_property: String::new(),
                        adopts: false,
                        adoption_window_s: 0,
                        silence_timeout_s: 0,
                        disk_property: String::new(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let action_digest = DigestInfo::new([3u8; 32], 10);
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    };

    {
        // Send execution request.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::StartAction(StartExecute {
                        request_metadata: None,
                        execute_request: Some((&action_info).into()),
                        operation_id: String::new(),
                        queued_timestamp: None,
                        platform: Some(Platform::default()),
                        worker_id: expected_worker_id.clone(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    // Now our client should be notified that our runner finished.
    let execution_response = test_context.client.expect_execution_response(Ok(())).await;

    // Now ensure the final results match our expectations.
    assert_eq!(
        execution_response,
        ExecuteResult {
            instance_name: INSTANCE_NAME.to_string(),
            operation_id: String::new(),
            result: Some(execute_result::Result::InternalError(
                make_err!(Code::ResourceExhausted, "{}", EXPECTED_MSG,).into()
            )),
            resource_usage: None,
        }
    );

    Ok(())
}

#[nativelink_test]
async fn kill_action_request_kills_action() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::new()).await;

    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    {
        // Ensure our worker connects and properties were sent.
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: host_cores(),
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    let expected_worker_id = "foobar".to_string();

    // Handle registration (kill_all not called unless registered).
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    {
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::ConnectionResult(ConnectionResult {
                        worker_id: expected_worker_id.clone(),
                        dispatch_ack: false,
                        memory_property: String::new(),
                        adopts: false,
                        adoption_window_s: 0,
                        silence_timeout_s: 0,
                        disk_property: String::new(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let action_digest = DigestInfo::new([3u8; 32], 10);
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Blake3,
            digest: action_digest,
        }),
    };

    let operation_id = OperationId::default();
    {
        // Send execution request.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::StartAction(StartExecute {
                        request_metadata: None,
                        execute_request: Some((&action_info).into()),
                        operation_id: operation_id.to_string(),
                        queued_timestamp: None,
                        platform: Some(Platform::default()),
                        worker_id: expected_worker_id.clone(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }
    let running_action = Arc::new(MockRunningAction::new());

    // Send and wait for response from create_and_add_action to RunningActionsManager.
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(running_action.clone()))
        .await;

    {
        // Send kill request.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::KillOperationRequest(KillOperationRequest {
                        operation_id: operation_id.to_string(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let killed_operation_id = test_context.actions_manager.expect_kill_operation().await;

    // Make sure that the killed action is the one we intended
    assert_eq!(killed_operation_id, operation_id);

    Ok(())
}

#[nativelink_test]
async fn cas_not_found_returns_failed_precondition_test() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::new()).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    {
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: host_cores(),
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    let expected_worker_id = "foobar".to_string();

    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    {
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::ConnectionResult(ConnectionResult {
                        worker_id: expected_worker_id.clone(),
                        dispatch_ack: false,
                        memory_property: String::new(),
                        adopts: false,
                        adoption_window_s: 0,
                        silence_timeout_s: 0,
                        disk_property: String::new(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let action_digest = DigestInfo::new([3u8; 32], 10);
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    };

    {
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::StartAction(StartExecute {
                        request_metadata: None,
                        execute_request: Some((&action_info).into()),
                        operation_id: String::new(),
                        queued_timestamp: None,
                        platform: Some(Platform::default()),
                        worker_id: expected_worker_id.clone(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let running_action = Arc::new(MockRunningAction::new());

    // Send and wait for response from create_and_add_action.
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(running_action.clone()))
        .await;

    // Simulate prepare_action failing the way the manager fails a missing
    // input: NotFound tagged with the missing-input tip, whatever the store
    // itself said.
    let missing_input = make_err!(Code::NotFound, "Hash 0123456789abcdef not found")
        .append(MISSING_INPUT_ERROR_TIP)
        .with_context(ErrorContext::MissingDigest {
            hash: "0123456789abcdef".to_string(),
            size: 42,
            digest_function: None,
        });
    running_action
        .expect_prepare_action(Err(missing_input.clone()))
        .await?;

    // Cleanup is still called even when prepare_action fails.
    running_action.cleanup(Ok(())).await?;

    // The worker should respond with FailedPrecondition wrapped in an ExecuteResponse,
    // NOT an InternalError. This allows Bazel to re-upload the missing artifacts.
    let execution_response = test_context.client.expect_execution_response(Ok(())).await;

    // The digest rides along as context, which the execute response turns
    // into the PreconditionFailure detail Bazel re-uploads on.
    let expected_action_result = ActionResult {
        error: Some(
            make_err!(
                Code::FailedPrecondition,
                "{}",
                missing_input.message_string()
            )
            .with_context(missing_input.context.clone()),
        ),
        ..ActionResult::default()
    };
    assert_eq!(
        execution_response,
        ExecuteResult {
            instance_name: INSTANCE_NAME.to_string(),
            operation_id: String::new(),
            result: Some(execute_result::Result::ExecuteResponse(
                ActionStage::Completed(expected_action_result).into()
            )),
            resource_usage: None,
        }
    );

    Ok(())
}

#[nativelink_test]
async fn non_cas_not_found_returns_internal_error_test() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::new()).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    {
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: host_cores(),
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    let expected_worker_id = "foobar".to_string();

    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    {
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::ConnectionResult(ConnectionResult {
                        worker_id: expected_worker_id.clone(),
                        dispatch_ack: false,
                        memory_property: String::new(),
                        adopts: false,
                        adoption_window_s: 0,
                        silence_timeout_s: 0,
                        disk_property: String::new(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let action_digest = DigestInfo::new([3u8; 32], 10);
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    };

    {
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::StartAction(StartExecute {
                        request_metadata: None,
                        execute_request: Some((&action_info).into()),
                        operation_id: String::new(),
                        queued_timestamp: None,
                        platform: Some(Platform::default()),
                        worker_id: expected_worker_id.clone(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let running_action = Arc::new(MockRunningAction::new());

    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(running_action.clone()))
        .await;

    // A tip without a typed missing digest must not request a client re-upload.
    let other_not_found_error = make_err!(Code::NotFound, "No such file or directory (os error 2)")
        .append("Could not open worker input path")
        .append(MISSING_INPUT_ERROR_TIP);
    running_action
        .expect_prepare_action(Err(other_not_found_error.clone()))
        .await?;

    // Cleanup is still called even when prepare_action fails.
    running_action.cleanup(Ok(())).await?;

    // The worker should respond with InternalError since this is not a CAS blob miss.
    let execution_response = test_context.client.expect_execution_response(Ok(())).await;

    assert_eq!(
        execution_response,
        ExecuteResult {
            instance_name: INSTANCE_NAME.to_string(),
            operation_id: String::new(),
            result: Some(execute_result::Result::InternalError(
                other_not_found_error.into()
            )),
            resource_usage: None,
        }
    );

    Ok(())
}

#[cfg(target_family = "unix")]
#[nativelink_test]
async fn preconditions_met_extra_envs() -> Result<(), Error> {
    let mut extra_envs = HashMap::new();
    extra_envs.insert("DEMO_ENV".into(), "test_value_for_demo_env".into());

    // So we have bash for nix cases, because the PATH gets reset
    extra_envs.insert("PATH".into(), env::var("PATH").unwrap());

    preconditions_met(
        Some("bash -c \"echo $DEMO_ENV\"".to_string()),
        &extra_envs,
        Duration::from_secs(30),
    )
    .await?;
    assert!(logs_contain("test_value_for_demo_env"));
    Ok(())
}

#[nativelink_test]
async fn keep_alive_fail_logs() -> Result<(), Error> {
    let local_worker_config = LocalWorkerConfig {
        platform_properties: HashMap::new(),
        worker_api_endpoint: EndpointConfig {
            timeout: Some(0.01),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut test_context = setup_local_worker_with_config(local_worker_config).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    // Ensure our worker connects and properties were sent.
    let props = test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    assert_eq!(
        props,
        ConnectWorkerRequest {
            max_inflight_tasks: host_cores(),
            admits_when_idle: memory_is_limited(),
            worker_id: props.worker_id.clone(),
            running_operations: Some(RunningOperations::default()),
            ..Default::default()
        }
    );

    // handle connection result to scheduler
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: "foobar".to_string(),
                    dispatch_ack: false,
                    memory_property: String::new(),
                    adopts: false,
                    adoption_window_s: 0,
                    silence_timeout_s: 0,
                    disk_property: String::new(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    for _ in 0..30 {
        if logs_contain("Started KeepAlive timeout=0.0") // plus some extra digits, because floating point fun
            && logs_contain("nativelink_worker::local_worker: Sent KeepAlive") // first one succeeds
            && logs_contain(
                "Failed to send KeepAlive in LocalWorker e=Error { code: Internal, messages: [\"KeepAlive fail\"] }", // second should fail
            )
        {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(make_err!(
        Code::DeadlineExceeded,
        "Timed out looking for KeepAlive logs"
    ))
}

/// RFC-0018: every keepalive carries each running action's sampled peak, so
/// a scheduler that loses this worker can tell which action outgrew its
/// reservation.
#[nativelink_test]
async fn keepalive_reports_running_peaks() -> Result<(), Error> {
    let local_worker_config = LocalWorkerConfig {
        platform_properties: HashMap::new(),
        worker_api_endpoint: EndpointConfig {
            timeout: Some(0.01),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut test_context = setup_local_worker_with_config(local_worker_config).await;
    *test_context.actions_manager.memory_peaks.lock().unwrap() =
        vec![("op-a".to_string(), 15_000_000), ("op-b".to_string(), 800)];
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: "foobar".to_string(),
                    dispatch_ack: false,
                    memory_property: String::new(),
                    adopts: false,
                    adoption_window_s: 0,
                    silence_timeout_s: 0,
                    disk_property: String::new(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    for _ in 0..30 {
        let first = test_context
            .client
            .keep_alive_requests
            .lock()
            .unwrap()
            .first()
            .cloned();
        if let Some(request) = first {
            let mut memory = request
                .running_operations
                .expect("the keepalive reports running operations")
                .memory;
            memory.sort_by(|a, b| a.operation_id.cmp(&b.operation_id));
            assert_eq!(
                memory,
                vec![
                    OperationMemory {
                        operation_id: "op-a".to_string(),
                        peak_memory_kb: 15_000_000,
                    },
                    OperationMemory {
                        operation_id: "op-b".to_string(),
                        peak_memory_kb: 800,
                    },
                ]
            );
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(make_err!(Code::DeadlineExceeded, "No keepalive was sent"))
}

/// Connects the test worker and answers its registration, so its keepalive
/// task starts. Returns the scheduler's end of the stream.
async fn connected_worker(
    test_context: &mut TestContext,
) -> Result<tokio::sync::mpsc::Sender<Frame<bytes::Bytes>>, Error> {
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: "foobar".to_string(),
                    dispatch_ack: false,
                    memory_property: String::new(),
                    adopts: false,
                    adoption_window_s: 0,
                    silence_timeout_s: 0,
                    disk_property: String::new(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    Ok(tx_stream)
}

/// When each of the first `sends` keepalives started, measured from the
/// first, with the n-th send taking `send_times[n]` (later ones the last).
/// The worker's timeout is 2 s, so it sends every second.
async fn keepalive_starts(send_times: &[Duration], sends: usize) -> Result<Vec<Duration>, Error> {
    let mut test_context = setup_local_worker_with_config(LocalWorkerConfig {
        platform_properties: HashMap::new(),
        worker_api_endpoint: EndpointConfig {
            timeout: Some(2.0),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let client = test_context.client.clone();
    client.keep_alives_succeed.store(true, Ordering::Release);
    *client.keep_alive_send_times.lock().unwrap() = send_times.to_vec();
    let _tx_stream = connected_worker(&mut test_context).await?;

    while client.keep_alive_starts.lock().unwrap().len() < sends {
        sleep(Duration::from_millis(250)).await;
    }
    let starts = client.keep_alive_starts.lock().unwrap().clone();
    Ok(starts[..sends]
        .iter()
        .map(|&start| start - starts[0])
        .collect())
}

/// Keepalives go out every half timeout, on a fixed grid from the first: a
/// send that takes up to the interval does not push the next one later, so
/// they never drift toward the scheduler's timeout.
#[nativelink_test(start_paused = true)]
async fn keepalives_stay_on_their_grid_when_each_send_is_slow() -> Result<(), Error> {
    let interval = Duration::from_secs(1);
    for send_time_ms in [0u64, 500, 999, 1_000] {
        let starts = keepalive_starts(&[Duration::from_millis(send_time_ms)], 12).await?;
        let grid: Vec<Duration> = (0..12u32).map(|nth| interval * nth).collect();
        assert_eq!(
            starts, grid,
            "each send {send_time_ms} ms: keepalives left the grid"
        );
    }
    Ok(())
}

/// One send that takes three and a half intervals, among fast ones. The
/// next keepalive goes the moment it ends, the ticks it missed are dropped
/// rather than fired one after another, and the rest are back on the grid.
#[nativelink_test(start_paused = true)]
async fn after_one_slow_keepalive_the_next_goes_at_once_and_the_rest_keep_the_grid()
-> Result<(), Error> {
    let interval = Duration::from_secs(1);
    let slow = interval * 7 / 2;
    let starts =
        keepalive_starts(&[Duration::ZERO, Duration::ZERO, slow, Duration::ZERO], 8).await?;
    // The third send starts at 2 s and ends at 5.5 s; the ticks at 3, 4 and
    // 5 s are missed. Fired in a burst they would all start at 5.5 s; on a
    // grid restarted from the late one they would start at 6.5, 7.5 s.
    let expected: Vec<Duration> = [0, 1_000, 2_000, 5_500, 6_000, 7_000, 8_000, 9_000]
        .into_iter()
        .map(Duration::from_millis)
        .collect();
    assert_eq!(starts, expected);
    Ok(())
}

/// A keepalive task that fails or panics is this worker's failure: the
/// connection ends, the running actions are killed, and the worker
/// registers again, rather than running on without keepalives until the
/// scheduler evicts it.
#[nativelink_test]
async fn a_failed_or_panicking_keepalive_ends_the_connection_and_the_worker_reconnects()
-> Result<(), Error> {
    for panics in [false, true] {
        let mut test_context = setup_local_worker_with_config(LocalWorkerConfig {
            platform_properties: HashMap::new(),
            worker_api_endpoint: EndpointConfig {
                timeout: Some(0.2),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        // Without a panic the second keepalive fails.
        test_context
            .client
            .keep_alive_panics
            .store(panics, Ordering::Release);
        let _tx_stream = connected_worker(&mut test_context).await?;

        tokio::time::timeout(Duration::from_secs(10), async {
            test_context.actions_manager.expect_kill_all().await;
            let (tx_stream2, streaming_response2) = setup_grpc_stream();
            test_context
                .client
                .expect_connect_worker(Ok(streaming_response2))
                .await;
            drop(tx_stream2);
        })
        .await
        .map_err(|_| {
            make_err!(
                Code::DeadlineExceeded,
                "panics={panics}: the worker did not end the connection and register again"
            )
        })?;
    }
    Ok(())
}

/// A keepalive that never completes does not end the connection by itself:
/// a send waits behind whatever the scheduler is still processing, and the
/// scheduler's liveness timeout is the clock. When the scheduler closes the
/// stream, the loop sees it, the running actions are killed, and the worker
/// registers again.
#[nativelink_test]
async fn a_hung_keepalive_waits_for_the_scheduler_to_close_the_stream() -> Result<(), Error> {
    let local_worker_config = LocalWorkerConfig {
        platform_properties: HashMap::new(),
        worker_api_endpoint: EndpointConfig {
            timeout: Some(0.2),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut test_context = setup_local_worker_with_config(local_worker_config).await;
    test_context
        .client
        .keep_alive_hangs
        .store(true, Ordering::Release);
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: "foobar".to_string(),
                    dispatch_ack: false,
                    memory_property: String::new(),
                    adopts: false,
                    adoption_window_s: 0,
                    silence_timeout_s: 0,
                    disk_property: String::new(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    // The first keepalive is held and stays held: no deadline on it ends the
    // connection.
    while test_context
        .client
        .keep_alives_hanging
        .load(Ordering::Acquire)
        == 0
    {
        sleep(Duration::from_millis(10)).await;
    }
    assert!(
        tokio::time::timeout(
            Duration::from_millis(500),
            test_context.actions_manager.expect_kill_all()
        )
        .await
        .is_err(),
        "a hung keepalive must not end the connection"
    );

    // The scheduler closes the stream (it evicted the worker): the loop sees
    // it, the actions are killed, and the worker comes back to register.
    drop(tx_stream);
    tokio::time::timeout(Duration::from_secs(10), async {
        test_context.actions_manager.expect_kill_all().await;
        let (tx_stream2, streaming_response2) = setup_grpc_stream();
        test_context
            .client
            .expect_connect_worker(Ok(streaming_response2))
            .await;
        drop(tx_stream2);
    })
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the worker did not reconnect"))?;
    logs_assert(|lines: &[&str]| {
        if lines.iter().any(|line| {
            line.contains("Worker disconnected from scheduler, reconnecting")
                && line.contains("ERROR")
        }) {
            Ok(())
        } else {
            Err("a disconnect after registration must log at ERROR".to_string())
        }
    });
    Ok(())
}

/// The run loop is the only reader of the scheduler's stream, so no call to
/// the scheduler is awaited inside it: a dispatch acknowledgement that hangs
/// leaves the loop reading, and a kill that arrives next is still acted on.
#[nativelink_test]
async fn a_hung_acknowledgement_does_not_block_the_loop() -> Result<(), Error> {
    let mut test_context = setup_local_worker_with_config(LocalWorkerConfig {
        max_inflight_tasks: 2,
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10000.),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;

    let worker_id = "foobar".to_string();
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: worker_id.clone(),
                    dispatch_ack: true,
                    memory_property: String::new(),
                    adopts: false,
                    adoption_window_s: 0,
                    silence_timeout_s: 0,
                    disk_property: String::new(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Blake3,
            digest: DigestInfo::new([3u8; 32], 10),
        }),
    };
    // The dispatch's acknowledgement is never answered: the mock holds it.
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::StartAction(StartExecute {
                    request_metadata: None,
                    execute_request: Some((&action_info).into()),
                    operation_id: "first".to_string(),
                    queued_timestamp: None,
                    platform: Some(Platform::default()),
                    worker_id: worker_id.clone(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    // A kill for it arrives while the acknowledgement hangs; the loop reads
    // it and passes it on.
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::KillOperationRequest(KillOperationRequest {
                    operation_id: "first".to_string(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    let killed = tokio::time::timeout(
        Duration::from_secs(10),
        test_context.actions_manager.expect_kill_operation(),
    )
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the loop never read the kill"))?;
    assert_eq!(killed, OperationId::from("first"));
    // The action waits on its acknowledgement; it has not started.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(300),
            test_context
                .actions_manager
                .expect_create_and_add_action_no_reply()
        )
        .await
        .is_err(),
        "the action must not start before its acknowledgement is sent"
    );
    Ok(())
}

/// An acknowledgement that fails leaves the action unstarted and a
/// single-use worker unspent: the loop ends on the error, the worker
/// registers again, and the next dispatch runs.
#[nativelink_test]
async fn a_failed_acknowledgement_leaves_a_single_use_worker_unspent() -> Result<(), Error> {
    let mut test_context = setup_local_worker_with_config(LocalWorkerConfig {
        single_use: true,
        max_inflight_tasks: 1,
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10000.),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;

    let worker_id = "foobar".to_string();
    let connection_result = UpdateForWorker {
        update: Some(Update::ConnectionResult(ConnectionResult {
            worker_id: worker_id.clone(),
            dispatch_ack: true,
            memory_property: String::new(),
            adopts: false,
            adoption_window_s: 0,
            silence_timeout_s: 0,
            disk_property: String::new(),
        })),
    };
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&connection_result).unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Blake3,
            digest: DigestInfo::new([3u8; 32], 10),
        }),
    };
    let start = |operation_id: &str| UpdateForWorker {
        update: Some(Update::StartAction(StartExecute {
            request_metadata: None,
            execute_request: Some((&action_info).into()),
            operation_id: operation_id.to_string(),
            queued_timestamp: None,
            platform: Some(Platform::default()),
            worker_id: worker_id.clone(),
        })),
    };

    // The acknowledgement of the first dispatch is lost.
    tx_stream
        .send(Frame::data(encode_stream_proto(&start("first")).unwrap()))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    let accepted = test_context
        .client
        .expect_execute_accepted(Err(make_err!(Code::Unavailable, "acknowledgement lost")))
        .await;
    assert_eq!(accepted.operation_id, "first");

    // The loop ends on it and the worker, not spent, registers again.
    let tx_stream2 = tokio::time::timeout(Duration::from_secs(10), async {
        test_context.actions_manager.expect_kill_all().await;
        let (tx_stream2, streaming_response2) = setup_grpc_stream();
        test_context
            .client
            .expect_connect_worker(Ok(streaming_response2))
            .await;
        tx_stream2
    })
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the worker did not reconnect"))?;
    tx_stream2
        .send(Frame::data(
            encode_stream_proto(&connection_result).unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    // The next dispatch is acknowledged and is the first action to start.
    tx_stream2
        .send(Frame::data(encode_stream_proto(&start("second")).unwrap()))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    let accepted = test_context.client.expect_execute_accepted(Ok(())).await;
    assert_eq!(accepted.operation_id, "second");
    let (_, started) = test_context
        .actions_manager
        .expect_create_and_add_action(Ok(Arc::new(MockRunningAction::new())))
        .await;
    assert_eq!(started.operation_id, "second");
    assert!(logs_contain("Could not send ExecuteAccepted"));
    Ok(())
}

/// Regression test: a disconnect from the scheduler while an action is still
/// "in transit" (`StartAction` received, inputs still downloading) must lead to
/// kill-all + reconnect like any other disconnect. It used to strand the
/// `actions_in_transit` counter — the decrement lived inside the action
/// future, which is aborted by the disconnect — so the drain loop always
/// timed out and `LocalWorker::run` returned a fatal error that took down the
/// whole process in colocated deployments.
#[nativelink_test]
async fn disconnect_with_action_in_transit_reconnects_test() -> Result<(), Error> {
    disconnect_with_action_in_transit(false).await
}

#[nativelink_test]
async fn single_use_worker_never_reconnects_after_accepting_an_action() -> Result<(), Error> {
    disconnect_with_action_in_transit(true).await
}

async fn disconnect_with_action_in_transit(single_use: bool) -> Result<(), Error> {
    let mut test_context = setup_local_worker_with_config(LocalWorkerConfig {
        single_use,
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10000.),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();

    {
        // Ensure our worker connects and properties were sent.
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: if single_use { 1 } else { host_cores() },
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    }

    let expected_worker_id = "foobar".to_string();

    // Handle registration.
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    {
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::ConnectionResult(ConnectionResult {
                        worker_id: expected_worker_id.clone(),
                        dispatch_ack: false,
                        memory_property: String::new(),
                        adopts: false,
                        adoption_window_s: 0,
                        silence_timeout_s: 0,
                        disk_property: String::new(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    let action_digest = DigestInfo::new([3u8; 32], 10);
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    };

    {
        // Send execution request.
        tx_stream
            .send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(Update::StartAction(StartExecute {
                        request_metadata: None,
                        execute_request: Some((&action_info).into()),
                        operation_id: String::new(),
                        queued_timestamp: None,
                        platform: Some(Platform::default()),
                        worker_id: expected_worker_id.clone(),
                    })),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    }

    // Wait until the action reaches create_and_add_action, but never answer:
    // the action stays in transit, like an input download in progress.
    test_context
        .actions_manager
        .expect_create_and_add_action_no_reply()
        .await;

    // Sever the scheduler connection while the action is still in transit.
    drop(tx_stream);

    tokio::time::timeout(Duration::from_secs(10), async {
        // The worker must clean up...
        test_context.actions_manager.expect_kill_all().await;

        if single_use {
            assert!(test_context.finish().await.is_err());
            return;
        }

        // ...and auto reconnect, checking our properties again.
        let (_, streaming_response) = setup_grpc_stream();
        let props = test_context
            .client
            .expect_connect_worker(Ok(streaming_response))
            .await;
        assert_eq!(
            props,
            ConnectWorkerRequest {
                max_inflight_tasks: host_cores(),
                admits_when_idle: memory_is_limited(),
                worker_id: props.worker_id.clone(),
                running_operations: Some(RunningOperations::default()),
                ..Default::default()
            }
        );
    })
    .await
    .map_err(|_| {
        make_input_err!(
            "Worker did not kill-all and reconnect after a disconnect with an action in transit"
        )
    })?;

    Ok(())
}

/// With a scheduler that speaks the acknowledgement, a worker at its
/// `max_inflight_tasks` declines the next dispatch instead of running it,
/// and says why; the first dispatch was acknowledged before it ran.
#[nativelink_test]
async fn a_worker_at_capacity_declines_the_next_dispatch() -> Result<(), Error> {
    let mut test_context = setup_local_worker_with_config(LocalWorkerConfig {
        max_inflight_tasks: 1,
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10000.),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;

    let worker_id = "foobar".to_string();
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: worker_id.clone(),
                    dispatch_ack: true,
                    memory_property: String::new(),
                    adopts: false,
                    adoption_window_s: 0,
                    silence_timeout_s: 0,
                    disk_property: String::new(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;

    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Blake3,
            digest: DigestInfo::new([3u8; 32], 10),
        }),
    };
    let start = |operation_id: &str| UpdateForWorker {
        update: Some(Update::StartAction(StartExecute {
            request_metadata: None,
            execute_request: Some((&action_info).into()),
            operation_id: operation_id.to_string(),
            queued_timestamp: None,
            platform: Some(Platform::default()),
            worker_id: worker_id.clone(),
        })),
    };

    // The first dispatch is acknowledged, then runs (and stays running:
    // nothing answers its prepare).
    tx_stream
        .send(Frame::data(encode_stream_proto(&start("first")).unwrap()))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    let accepted = test_context.client.expect_execute_accepted(Ok(())).await;
    assert_eq!(accepted.operation_id, "first");
    let running_action = Arc::new(MockRunningAction::new());
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(running_action.clone()))
        .await;

    // The second finds the worker full and is declined with the reason.
    tx_stream
        .send(Frame::data(encode_stream_proto(&start("second")).unwrap()))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    let declined = test_context.client.expect_execute_declined(Ok(())).await;
    assert_eq!(declined.operation_id, "second");
    assert_eq!(declined.reason, execute_declined::Reason::AtCapacity as i32);
    assert_eq!(declined.detail, "1 of 1 in flight");
    Ok(())
}

/// A worker connected to a scheduler that speaks the acknowledgement and
/// reads memory reservations from `memory_kb`, as worker "foobar".
async fn connect_memory_worker(config: LocalWorkerConfig) -> Result<TestContext, Error> {
    let mut test_context = setup_local_worker_with_config(LocalWorkerConfig {
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10000.),
            ..Default::default()
        },
        ..config
    })
    .await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    send_update(
        &test_context,
        &UpdateForWorker {
            update: Some(Update::ConnectionResult(ConnectionResult {
                worker_id: "foobar".to_string(),
                dispatch_ack: true,
                memory_property: "memory_kb".to_string(),
                adopts: false,
                adoption_window_s: 0,
                silence_timeout_s: 0,
                disk_property: String::new(),
            })),
        },
    )
    .await?;
    Ok(test_context)
}

async fn send_update(test_context: &TestContext, update: &UpdateForWorker) -> Result<(), Error> {
    test_context
        .maybe_tx_stream
        .as_ref()
        .unwrap()
        .send(Frame::data(encode_stream_proto(update).unwrap()))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))
}

/// A dispatch to worker "foobar" of `operation_id`, reserving `memory_kb`.
fn start_reserving(operation_id: &str, memory_kb: u64) -> UpdateForWorker {
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Blake3,
            digest: DigestInfo::new([3u8; 32], 10),
        }),
    };
    UpdateForWorker {
        update: Some(Update::StartAction(StartExecute {
            request_metadata: None,
            execute_request: Some((&action_info).into()),
            operation_id: operation_id.to_string(),
            queued_timestamp: None,
            platform: Some(Platform {
                properties: vec![Property {
                    name: "memory_kb".to_string(),
                    value: memory_kb.to_string(),
                }],
            }),
            worker_id: "foobar".to_string(),
        })),
    }
}

/// Under a cgroup memory limit an idle worker admits an action whatever it
/// reads free: with nothing else in flight, waiting frees nothing, and a
/// decline would have the scheduler wait for a figure the worker never
/// reports. Once it holds an action, the same reservation is declined for
/// load. Without a limit, free memory is the host's and can come back, so
/// even an idle worker declines. With no free-memory reading at all (not
/// Linux), nothing is ever refused for load, so there is nothing to see.
#[nativelink_test]
async fn an_idle_worker_under_a_limit_admits_what_a_busy_one_declines() -> Result<(), Error> {
    if free_memory_kb().is_none() {
        return Ok(());
    }
    let test_context = connect_memory_worker(LocalWorkerConfig::default()).await?;

    // More memory than any machine has free.
    send_update(&test_context, &start_reserving("idle", u64::MAX)).await?;
    if !memory_is_limited() {
        let declined = test_context.client.expect_execute_declined(Ok(())).await;
        assert_eq!(declined.operation_id, "idle");
        assert_eq!(declined.reason, execute_declined::Reason::Load as i32);
        return Ok(());
    }
    // Idle: admitted, and it stays running (nothing answers its prepare).
    let accepted = test_context.client.expect_execute_accepted(Ok(())).await;
    assert_eq!(accepted.operation_id, "idle");
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(Arc::new(MockRunningAction::new())))
        .await;

    // Busy: the same reservation is declined for load.
    send_update(&test_context, &start_reserving("busy", u64::MAX)).await?;
    let declined = test_context.client.expect_execute_declined(Ok(())).await;
    assert_eq!(declined.operation_id, "busy");
    assert_eq!(declined.reason, execute_declined::Reason::Load as i32);
    assert_eq!(declined.needed_kb, u64::MAX);
    Ok(())
}

/// A single-use worker is always idle when its one action arrives, so
/// under a memory limit, or with no free-memory reading, it admits that
/// action whatever it reads free. Only a worker reading the host's memory
/// still declines it, and a decline does not spend it: the next dispatch
/// is still admitted.
#[nativelink_test]
async fn a_single_use_worker_admits_its_action_unless_host_memory_says_no() -> Result<(), Error> {
    let test_context = connect_memory_worker(LocalWorkerConfig {
        single_use: true,
        ..Default::default()
    })
    .await?;

    send_update(&test_context, &start_reserving("greedy", u64::MAX)).await?;
    if free_memory_kb().is_some() && !memory_is_limited() {
        let declined = test_context.client.expect_execute_declined(Ok(())).await;
        assert_eq!(declined.operation_id, "greedy");
        assert_eq!(declined.reason, execute_declined::Reason::Load as i32);
        // Not spent: an action reserving nothing is admitted next.
        send_update(&test_context, &start_reserving("modest", 0)).await?;
        let accepted = test_context.client.expect_execute_accepted(Ok(())).await;
        assert_eq!(accepted.operation_id, "modest");
        test_context
            .actions_manager
            .expect_create_and_add_action(Ok(Arc::new(MockRunningAction::new())))
            .await;
        return Ok(());
    }
    let accepted = test_context.client.expect_execute_accepted(Ok(())).await;
    assert_eq!(accepted.operation_id, "greedy");
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(Arc::new(MockRunningAction::new())))
        .await;
    Ok(())
}

/// A precondition script that hangs is refused as backpressure after the
/// timeout instead of holding the action forever.
#[cfg(target_family = "unix")]
#[nativelink_test]
async fn precondition_script_that_hangs_times_out() -> Result<(), Error> {
    let extra_envs: HashMap<String, String> = HashMap::new();
    // A busy loop rather than `sleep`: the script runs with a cleared
    // environment, and in a build sandbox only `/bin/sh` is on any path.
    let err = preconditions_met(
        Some("/bin/sh -c 'while :; do :; done'".to_string()),
        &extra_envs,
        Duration::from_millis(200),
    )
    .await
    .expect_err("a hanging script must not pass");
    assert_eq!(err.code, Code::ResourceExhausted, "{err}");
    assert!(err.to_string().contains("did not finish"), "{err}");
    Ok(())
}

/// The readiness flag follows the registration: off until the scheduler's
/// `ConnectionResult`, on after it, off again when the connection is lost.
/// The lost state reads Initializing, not Failed, so only the readiness
/// check drops and a liveness probe on the plain status stays green.
#[nativelink_test]
async fn registration_flag_follows_the_scheduler_connection() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::new()).await;
    assert!(!test_context.registration.is_registered());
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    assert!(!test_context.registration.is_registered());

    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: "foobar".to_string(),
                    dispatch_ack: false,
                    memory_property: String::new(),
                    adopts: false,
                    adoption_window_s: 0,
                    silence_timeout_s: 0,
                    disk_property: String::new(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    let mut registered = false;
    for _ in 0..1_000 {
        if test_context.registration.is_registered() {
            registered = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(registered, "registration flag never turned on");

    drop(tx_stream);
    test_context.actions_manager.expect_kill_all().await;
    let mut lost = false;
    for _ in 0..1_000 {
        if !test_context.registration.is_registered() {
            lost = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        lost,
        "registration flag never turned off after the disconnect"
    );
    match test_context.registration.check_health("".into()).await {
        HealthStatus::Initializing { message, .. } => {
            assert!(message.contains("reconnecting"), "{message}");
        }
        other => panic!("a lost registration must read Initializing, got {other:?}"),
    }
    Ok(())
}

/// The reconnect backoff takes its jitter from `with_jitter_fn`: with the
/// lowest jitter the first two delays are half the 0.5 s and 1 s figures.
#[nativelink_test]
async fn reconnect_backoff_takes_its_jitter_from_the_jitter_fn() -> Result<(), Error> {
    use utils::local_worker_test_utils::MockWorkerApiClient;

    let delays = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let done_tx = std::sync::Mutex::new(Some(done_tx));
    let recorded = delays.clone();
    let worker = nativelink_worker::local_worker::LocalWorker::<MockWorkerApiClient, _>::new_with_connection_factory_and_actions_manager(
        Arc::new(LocalWorkerConfig::default()),
        Arc::new(MockRunningActionsManager::new()),
        Box::new(|| Box::pin(async { Err(make_err!(Code::Unavailable, "no scheduler")) })),
        Box::new(move |delay| {
            let mut delays = recorded.lock().unwrap();
            delays.push(delay);
            let done = (delays.len() == 2)
                .then(|| done_tx.lock().unwrap().take())
                .flatten();
            if let Some(done) = done {
                done.send(()).unwrap();
            }
            // Yield, so the reconnect loop lets this test run.
            Box::pin(tokio::task::yield_now())
        }),
    )
    .with_jitter_fn(Box::new(|| 0));
    let (shutdown, _) = tokio::sync::broadcast::channel(1);
    let run = nativelink_util::spawn!("jitter_test_worker", worker.run(shutdown.subscribe()));
    done_rx.await.unwrap();
    drop(run);
    let delays = delays.lock().unwrap().clone();
    assert_eq!(
        delays[..2],
        [Duration::from_millis(250), Duration::from_millis(500)]
    );
    Ok(())
}

/// A worker that starts before its scheduler is reachable retries; those
/// startup misses are warnings, not errors.
#[nativelink_test]
async fn startup_scheduler_connect_failure_logs_a_warning() -> Result<(), Error> {
    use utils::local_worker_test_utils::MockWorkerApiClient;

    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let done_tx = std::sync::Mutex::new(Some(done_tx));
    let worker = nativelink_worker::local_worker::LocalWorker::<MockWorkerApiClient, _>::new_with_connection_factory_and_actions_manager(
        Arc::new(LocalWorkerConfig::default()),
        Arc::new(MockRunningActionsManager::new()),
        Box::new(|| Box::pin(async { Err(make_err!(Code::Unavailable, "no scheduler")) })),
        Box::new(move |_delay| {
            let done = done_tx.lock().unwrap().take();
            if let Some(done) = done {
                done.send(()).unwrap();
            }
            // Yield, so the reconnect loop lets this test run.
            Box::pin(tokio::task::yield_now())
        }),
    );
    let (shutdown, _) = tokio::sync::broadcast::channel(1);
    let run = nativelink_util::spawn!("startup_warn_test_worker", worker.run(shutdown.subscribe()));
    done_rx.await.unwrap();
    drop(run);
    logs_assert(|lines: &[&str]| {
        let attempt = lines.iter().find(|line| {
            line.contains("Scheduler connection attempt failed, retrying")
                && line.contains("failure=\"connect\"")
        });
        match attempt {
            Some(line) if line.contains("WARN") => Ok(()),
            Some(line) => Err(format!("startup connect failure must be a warning: {line}")),
            None => Err("no startup connect failure was logged".to_string()),
        }
    });
    Ok(())
}

// A worker that keeps its actions across a lost connection, against a mock
// scheduler that adopts it (or not).

const ADOPTION_WINDOW_S: u64 = 60;

type SchedulerEnd = tokio::sync::mpsc::Sender<Frame<bytes::Bytes>>;

async fn tell(tx: &SchedulerEnd, update: Update) -> Result<(), Error> {
    tx.send(Frame::data(
        encode_stream_proto(&UpdateForWorker {
            update: Some(update),
        })
        .unwrap(),
    ))
    .await
    .map_err(|e| make_input_err!("Could not send : {:?}", e))
}

/// The scheduler's answer to a registration from `worker_id`: it takes the
/// worker's own name, so it acknowledges results, and adopts when told.
fn answer(worker_id: &str, adopts: bool) -> ConnectionResult {
    ConnectionResult {
        worker_id: worker_id.to_string(),
        dispatch_ack: false,
        memory_property: String::new(),
        adopts,
        adoption_window_s: if adopts { ADOPTION_WINDOW_S } else { 0 },
        silence_timeout_s: 0,
        disk_property: String::new(),
    }
}

/// Answers the registration the worker already sent with `answer` made
/// from it. Returns the scheduler's end of the new connection.
async fn answer_with(
    test_context: &TestContext,
    request: &ConnectWorkerRequest,
    answer: impl FnOnce(&ConnectWorkerRequest) -> ConnectionResult,
) -> Result<SchedulerEnd, Error> {
    let (tx, response) = setup_grpc_stream();
    test_context.client.answer_connect_worker(Ok(response));
    tell(&tx, Update::ConnectionResult(answer(request))).await?;
    Ok(tx)
}

/// Plays the scheduler for the worker's next connection.
async fn accept(
    test_context: &TestContext,
    answer: impl FnOnce(&ConnectWorkerRequest) -> ConnectionResult,
) -> Result<(ConnectWorkerRequest, SchedulerEnd), Error> {
    let request = test_context.client.take_connect_worker().await;
    let tx = answer_with(test_context, &request, answer).await?;
    Ok((request, tx))
}

fn adopting(request: &ConnectWorkerRequest) -> ConnectionResult {
    answer(&request.worker_id, true)
}

fn not_adopting(request: &ConnectWorkerRequest) -> ConnectionResult {
    answer(&request.worker_id, false)
}

fn reported(operation_ids: &[&str]) -> RunningOperations {
    RunningOperations {
        operation_ids: operation_ids.iter().map(ToString::to_string).collect(),
        memory: Vec::new(),
        uploading: Vec::new(),
    }
}

fn start_action(operation_id: &str) -> Update {
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: DigestInfo::new([3u8; 32], 10),
        }),
    };
    Update::StartAction(StartExecute {
        execute_request: Some((&action_info).into()),
        operation_id: operation_id.to_string(),
        platform: Some(Platform::default()),
        ..Default::default()
    })
}

fn accepted(operation_id: &str) -> Update {
    Update::ExecuteResultAccepted(ExecuteResultAccepted {
        operation_id: operation_id.to_string(),
    })
}

/// Dispatches `operation_id` on `tx` and has the worker start it.
async fn dispatch(
    test_context: &TestContext,
    tx: &SchedulerEnd,
    operation_id: &str,
) -> Result<Arc<MockRunningAction>, Error> {
    tell(tx, start_action(operation_id)).await?;
    let action = Arc::new(MockRunningAction::new());
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(action.clone()))
        .await;
    Ok(action)
}

/// Runs a started action to a result the worker then holds.
async fn finish(test_context: &TestContext, action: &Arc<MockRunningAction>) -> Result<(), Error> {
    action
        .simple_expect_get_finished_result(Ok(ActionResult::default()))
        .await?;
    test_context
        .actions_manager
        .expect_cache_action_result()
        .await;
    Ok(())
}

/// A worker whose keepalives all succeed.
async fn keeping_worker() -> TestContext {
    let test_context = setup_local_worker(HashMap::new()).await;
    test_context
        .client
        .keep_alives_succeed
        .store(true, Ordering::Release);
    test_context
}

/// The worker's task still owned the `index`th action handed out when
/// `kill_all` ran: the kill reached its process before the task ended.
fn owned_at_kill(test_context: &TestContext, index: usize) -> bool {
    test_context
        .actions_manager
        .owners_at_last_kill_all()
        .get(index)
        .is_some_and(|owners| *owners >= 2)
}

/// Lets every task that can run, run.
async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

/// A scheduler that adopts finds what the worker ran across a lost
/// connection still running: the worker reconnects under the same name,
/// reports it, stops nothing, and delivers its result on the new connection.
#[nativelink_test]
async fn a_lost_connection_keeps_actions_for_a_scheduler_that_adopts() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (first, tx) = accept(&test_context, adopting).await?;
    assert!(!first.worker_id.is_empty(), "the worker names itself");
    assert_eq!(first.running_operations, Some(reported(&[])));
    let action = dispatch(&test_context, &tx, "kept").await?;

    drop(tx);
    let (again, tx) = accept(&test_context, adopting).await?;
    assert_eq!(again.worker_id, first.worker_id);
    assert_eq!(again.running_operations, Some(reported(&["kept"])));
    settle().await;
    assert_eq!(test_context.actions_manager.kill_all_calls().await, 0);

    finish(&test_context, &action).await?;
    let result = test_context.client.expect_execution_response(Ok(())).await;
    assert_eq!(result.operation_id, "kept");
    tell(&tx, accepted("kept")).await?;
    Ok(())
}

/// A result produced while the worker had no connection, here one whose
/// upload was under way when the connection was lost, is held and sent on
/// the next connection, and sent again on the one after until the
/// scheduler acknowledges it. Until then the worker reports it as held.
#[nativelink_test]
async fn a_result_is_held_across_losses_until_acknowledged() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let action = dispatch(&test_context, &tx, "uploading").await?;
    action.expect_prepare_action(Ok(())).await?;
    action.expect_execute(Ok(())).await?;

    // Lost in the middle of the upload; the upload goes on.
    drop(tx);
    let request = test_context.client.take_connect_worker().await;
    assert_eq!(request.running_operations, Some(reported(&["uploading"])));
    action.upload_results(Ok(())).await?;
    action
        .get_finished_result(Ok(ActionResult::default()))
        .await?;
    action.cleanup(Ok(())).await?;
    test_context
        .actions_manager
        .expect_cache_action_result()
        .await;
    let tx = answer_with(&test_context, &request, adopting).await?;
    let sent = test_context.client.expect_execution_response(Ok(())).await;
    assert_eq!(sent.operation_id, "uploading");
    settle().await;

    // Sent, never acknowledged, and the connection is lost again.
    drop(tx);
    let (again, tx) = accept(&test_context, adopting).await?;
    assert_eq!(again.running_operations, Some(reported(&["uploading"])));
    let resent = test_context.client.expect_execution_response(Ok(())).await;
    assert_eq!(resent, sent);
    tell(&tx, accepted("uploading")).await?;
    settle().await;

    drop(tx);
    let (after, _tx) = accept(&test_context, adopting).await?;
    assert_eq!(after.running_operations, Some(reported(&[])));
    Ok(())
}

/// An action whose processes all ended says so on its `ExecuteComplete`,
/// and a connection made while its outputs upload reports it uploading, so
/// a scheduler adopting it holds only its disk. Once its result is produced
/// it is held, no longer uploading.
#[nativelink_test]
async fn a_reconnect_during_the_upload_reports_the_action_uploading() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let action = dispatch(&test_context, &tx, "uploading").await?;
    action.processes_ended.store(true, Ordering::Relaxed);
    action.expect_prepare_action(Ok(())).await?;
    action.expect_execute(Ok(())).await?;
    let completes = test_context.client.execution_completes.clone();
    tokio::time::timeout(Duration::from_secs(30), async {
        while completes.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| make_input_err!("no ExecuteComplete was sent"))?;
    assert_eq!(
        *completes.lock().unwrap(),
        vec![ExecuteComplete {
            operation_id: "uploading".to_string(),
            processes_ended: Some(()),
        }]
    );

    drop(tx);
    let request = test_context.client.take_connect_worker().await;
    assert_eq!(
        request.running_operations,
        Some(RunningOperations {
            uploading: vec!["uploading".to_string()],
            ..reported(&["uploading"])
        })
    );
    action.upload_results(Ok(())).await?;
    action
        .get_finished_result(Ok(ActionResult::default()))
        .await?;
    action.cleanup(Ok(())).await?;
    test_context
        .actions_manager
        .expect_cache_action_result()
        .await;
    let tx = answer_with(&test_context, &request, adopting).await?;
    test_context.client.expect_execution_response(Ok(())).await;
    settle().await;

    drop(tx);
    let (again, _tx) = accept(&test_context, adopting).await?;
    assert_eq!(again.running_operations, Some(reported(&["uploading"])));
    Ok(())
}

/// On one connection, a result the scheduler has not acknowledged by the
/// keepalive after the next is sent again (a scheduler that lost a write
/// race does not acknowledge it), and once acknowledged it is not.
#[nativelink_test(start_paused = true)]
async fn an_unacknowledged_result_is_resent_on_the_same_connection() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let action = dispatch(&test_context, &tx, "done").await?;
    finish(&test_context, &action).await?;
    let sent = test_context.client.expect_execution_response(Ok(())).await;
    // Paused time runs to the resend.
    let resent = test_context.client.expect_execution_response(Ok(())).await;
    assert_eq!(resent, sent);
    tell(&tx, accepted("done")).await?;
    settle().await;
    tokio::time::advance(Duration::from_mins(1_000)).await;
    settle().await;
    assert!(
        !test_context.client.has_unread_call().await,
        "an acknowledged result was sent again"
    );
    Ok(())
}

/// A result the scheduler never acknowledges is sent again less and less
/// often, and after the last resend dropped and counted: it neither loads
/// the scheduler for ever nor stays held.
#[nativelink_test(start_paused = true)]
async fn an_unacknowledged_result_is_resent_with_backoff_then_dropped() -> Result<(), Error> {
    // A keepalive, and so a resend tick, every 5 s.
    let test_context = setup_local_worker_with_config(LocalWorkerConfig {
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10.),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    test_context
        .client
        .keep_alives_succeed
        .store(true, Ordering::Release);
    let (_, tx) = accept(&test_context, adopting).await?;
    let action = dispatch(&test_context, &tx, "ignored").await?;
    finish(&test_context, &action).await?;
    let mut sent_at = Vec::new();
    for _ in 0..20 {
        let Ok(sent) = tokio::time::timeout(
            Duration::from_mins(10),
            test_context.client.expect_execution_response(Ok(())),
        )
        .await
        else {
            break;
        };
        assert_eq!(sent.operation_id, "ignored");
        sent_at.push(tokio::time::Instant::now());
    }
    // The first send and eight resends.
    assert_eq!(sent_at.len(), 9);
    let gaps: Vec<Duration> = sent_at.windows(2).map(|w| w[1] - w[0]).collect();
    // The first tick after a send only waits for the acknowledgement.
    assert!(gaps[0] > Duration::from_secs(5), "{gaps:?}");
    assert!(gaps.windows(2).all(|g| g[1] >= g[0]), "{gaps:?}");
    assert!(gaps[gaps.len() - 1] > gaps[1], "{gaps:?}");
    assert_eq!(test_context.metrics.results_dropped(), 1);
    drop(tx);
    let (again, _tx) = accept(&test_context, adopting).await?;
    assert_eq!(again.running_operations, Some(reported(&[])));
    Ok(())
}

/// A short keepalive reaches the resend limit early, and a reconnect starts
/// its count again: a result is still dropped no sooner than five minutes
/// after it first went out, counted from then across connections.
#[nativelink_test(start_paused = true)]
async fn an_unacknowledged_result_is_kept_five_minutes_across_connections() -> Result<(), Error> {
    // A keepalive, and so a resend tick, every half second.
    let test_context = setup_local_worker_with_config(LocalWorkerConfig {
        worker_api_endpoint: EndpointConfig {
            timeout: Some(1.),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    test_context
        .client
        .keep_alives_succeed
        .store(true, Ordering::Release);
    let (_, tx) = accept(&test_context, adopting).await?;
    let action = dispatch(&test_context, &tx, "ignored").await?;
    finish(&test_context, &action).await?;
    test_context.client.expect_execution_response(Ok(())).await;
    let first_sent = tokio::time::Instant::now();
    // Sent again and again on this connection, for four minutes.
    while first_sent.elapsed() < Duration::from_mins(4) {
        tokio::time::timeout(
            Duration::from_mins(2),
            test_context.client.expect_execution_response(Ok(())),
        )
        .await
        .map_err(|_| make_input_err!("Dropped before five minutes"))?;
    }
    assert_eq!(test_context.metrics.results_dropped(), 0);
    settle().await;
    drop(tx);
    let (again, tx) = accept(&test_context, adopting).await?;
    assert_eq!(again.running_operations, Some(reported(&["ignored"])));
    let mut last_sent = tokio::time::Instant::now();
    while first_sent.elapsed() < Duration::from_mins(20)
        && tokio::time::timeout(
            Duration::from_mins(2),
            test_context.client.expect_execution_response(Ok(())),
        )
        .await
        .is_ok()
    {
        last_sent = tokio::time::Instant::now();
    }
    assert_eq!(test_context.metrics.results_dropped(), 1);
    // Dropped once the second connection's resends ran out, five minutes
    // from the first send, not five minutes from the reconnect.
    assert!(last_sent - first_sent >= Duration::from_mins(4));
    assert!(last_sent - first_sent < Duration::from_mins(8));
    drop(tx);
    Ok(())
}

/// A scheduler that names the worker itself (an older one) acknowledges
/// nothing: each result is sent once, as before.
#[nativelink_test(start_paused = true)]
async fn a_scheduler_that_names_the_worker_gets_each_result_once() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, |_| answer("named-by-the-scheduler", false)).await?;
    let action = dispatch(&test_context, &tx, "done").await?;
    finish(&test_context, &action).await?;
    test_context.client.expect_execution_response(Ok(())).await;
    tokio::time::advance(Duration::from_mins(1_000)).await;
    settle().await;
    assert!(!test_context.client.has_unread_call().await);
    Ok(())
}

/// With no adopting connection by the end of the window the scheduler
/// named, the worker stops what it kept and drops the results it could not
/// deliver, counting them; it then goes on as a fresh worker.
#[nativelink_test(start_paused = true)]
async fn no_adoption_within_the_window_stops_what_was_kept() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let running = dispatch(&test_context, &tx, "running").await?;
    let done = dispatch(&test_context, &tx, "done").await?;
    finish(&test_context, &done).await?;
    test_context.client.expect_execution_response(Ok(())).await;
    // The worker takes the answer before the connection goes.
    settle().await;

    drop(tx);
    let unanswered = test_context.client.take_connect_worker().await;
    assert_eq!(
        unanswered.running_operations,
        Some(reported(&["done", "running"]))
    );
    // Nothing answers; paused time runs to the end of the window.
    test_context.actions_manager.expect_kill_all().await;
    assert!(owned_at_kill(&test_context, 0), "ended before the kill");
    assert!(logs_contain("results_dropped=1"));
    assert_eq!(test_context.metrics.results_dropped(), 1);
    drop(running);

    // The late answer meets the next attempt, which reports nothing.
    test_context
        .client
        .answer_connect_worker(Err(tonic::Status::unavailable("too late")));
    let fresh = test_context.client.take_connect_worker().await;
    assert_eq!(fresh.running_operations, Some(reported(&[])));
    Ok(())
}

/// The window starts when the worker notices a loss, and an adopting
/// connection ends it: lost again inside the first window, the worker
/// keeps its actions for a whole window from the second loss.
#[nativelink_test(start_paused = true)]
async fn a_second_loss_inside_the_window_starts_a_new_window() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let action = dispatch(&test_context, &tx, "kept").await?;

    drop(tx);
    let request = test_context.client.take_connect_worker().await;
    tokio::time::advance(Duration::from_secs(50)).await;
    let tx = answer_with(&test_context, &request, adopting).await?;
    settle().await;

    // Lost again 50 s into the first window, and away for 20 s more: past
    // the first window's end, inside the second's.
    drop(tx);
    let request = test_context.client.take_connect_worker().await;
    assert_eq!(request.running_operations, Some(reported(&["kept"])));
    tokio::time::advance(Duration::from_secs(20)).await;
    settle().await;
    assert_eq!(test_context.actions_manager.kill_all_calls().await, 0);

    let _tx = answer_with(&test_context, &request, adopting).await?;
    finish(&test_context, &action).await?;
    let result = test_context.client.expect_execution_response(Ok(())).await;
    assert_eq!(result.operation_id, "kept");
    Ok(())
}

/// At the very end of the window an answer that arrives in the same
/// instant is too late: the window wins, and a result held until then is
/// dropped, not delivered.
#[nativelink_test(start_paused = true)]
async fn at_the_window_end_the_window_wins() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let action = dispatch(&test_context, &tx, "last").await?;
    drop(tx);
    let request = test_context.client.take_connect_worker().await;
    // The result lands while the worker is away.
    finish(&test_context, &action).await?;
    settle().await;
    tokio::time::advance(Duration::from_secs(ADOPTION_WINDOW_S)).await;
    // The answer and the window's end, together.
    let tx = answer_with(&test_context, &request, adopting).await?;
    test_context.actions_manager.expect_kill_all().await;
    assert!(logs_contain("results_dropped=1"));
    assert_eq!(test_context.metrics.results_dropped(), 1);
    // That answer reaches the next attempt, which holds nothing.
    let fresh = test_context.client.take_connect_worker().await;
    assert_eq!(fresh.running_operations, Some(reported(&[])));
    drop(tx);
    Ok(())
}

/// A scheduler that answers a worker that kept actions without adopting
/// it (an older one, or one that declines) does not know them: the worker
/// stops what it kept and goes on as a fresh worker.
#[nativelink_test]
async fn a_scheduler_that_does_not_adopt_has_what_was_kept_stopped() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let _kept = dispatch(&test_context, &tx, "kept").await?;
    drop(tx);
    let (request, tx) = accept(&test_context, not_adopting).await?;
    assert_eq!(request.running_operations, Some(reported(&["kept"])));
    test_context.actions_manager.expect_kill_all().await;
    assert!(owned_at_kill(&test_context, 0), "ended before the kill");
    // Fresh: it takes and runs new work.
    let action = dispatch(&test_context, &tx, "fresh").await?;
    finish(&test_context, &action).await?;
    let result = test_context.client.expect_execution_response(Ok(())).await;
    assert_eq!(result.operation_id, "fresh");
    Ok(())
}

/// Without adoption the connection's loss is today's: the worker stops
/// what it runs and its next registration reports nothing.
#[nativelink_test]
async fn without_adoption_a_lost_connection_stops_the_actions() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, not_adopting).await?;
    let _action = dispatch(&test_context, &tx, "lost").await?;
    drop(tx);
    test_context.actions_manager.expect_kill_all().await;
    assert!(owned_at_kill(&test_context, 0), "ended before the kill");
    let (request, _tx) = accept(&test_context, not_adopting).await?;
    assert_eq!(request.running_operations, Some(reported(&[])));
    Ok(())
}

/// After an adoption the scheduler may still want an operation stopped
/// (it was requeued meanwhile): a running one is killed and answered with
/// its error result as any kill is, and a held result it no longer wants
/// is dropped rather than sent again.
#[nativelink_test]
async fn a_kill_after_adoption_is_answered_as_any_kill() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let running = dispatch(&test_context, &tx, "running").await?;
    let done = dispatch(&test_context, &tx, "done").await?;
    finish(&test_context, &done).await?;
    test_context.client.expect_execution_response(Ok(())).await;
    // The worker takes the answer before the connection goes.
    settle().await;

    drop(tx);
    let (_, tx) = accept(&test_context, adopting).await?;
    // The held result goes out again first.
    test_context.client.expect_execution_response(Ok(())).await;
    for operation_id in ["running", "done"] {
        tell(
            &tx,
            Update::KillOperationRequest(KillOperationRequest {
                operation_id: operation_id.to_string(),
            }),
        )
        .await?;
        assert_eq!(
            test_context.actions_manager.expect_kill_operation().await,
            OperationId::from(operation_id)
        );
    }
    running
        .expect_prepare_action(Err(make_err!(Code::Aborted, "killed")))
        .await?;
    running.cleanup(Ok(())).await?;
    let killed = test_context.client.expect_execution_response(Ok(())).await;
    assert_eq!(killed.operation_id, "running");
    assert!(matches!(
        killed.result,
        Some(execute_result::Result::InternalError(_))
    ));
    tell(&tx, accepted("running")).await?;
    settle().await;

    drop(tx);
    let (after, _tx) = accept(&test_context, adopting).await?;
    assert_eq!(after.running_operations, Some(reported(&[])));
    Ok(())
}

/// An adopting answer to a worker that holds nothing is an ordinary
/// connection: nothing is stopped and work goes on.
#[nativelink_test]
async fn an_adopting_answer_with_nothing_held_goes_on_as_usual() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    drop(tx);
    let (request, tx) = accept(&test_context, adopting).await?;
    assert_eq!(request.running_operations, Some(reported(&[])));
    let action = dispatch(&test_context, &tx, "next").await?;
    finish(&test_context, &action).await?;
    test_context.client.expect_execution_response(Ok(())).await;
    assert_eq!(test_context.actions_manager.kill_all_calls().await, 0);
    Ok(())
}

/// A worker process restarted in place, given its predecessor's id (from
/// the id file), reconnects under it reporting nothing: its predecessor's
/// actions died with it, so the scheduler requeues them at once. A process
/// without that id is a new worker.
#[nativelink_test]
async fn a_restarted_worker_process_names_itself_as_its_predecessor_did() -> Result<(), Error> {
    let config = || LocalWorkerConfig {
        name: "pod-1".to_string(),
        ..Default::default()
    };
    let before = setup_local_worker_with_config(config()).await;
    let (first, _tx) = accept(&before, adopting).await?;
    assert!(first.worker_id.starts_with("pod-1"));
    let predecessor = first.worker_id.clone();
    let restarted =
        setup_local_worker_customized(config(), |worker| worker.with_worker_id(predecessor)).await;
    let (second, _tx) = accept(&restarted, adopting).await?;
    assert_eq!(second.worker_id, first.worker_id);
    assert_eq!(second.running_operations, Some(reported(&[])));
    let fresh = setup_local_worker_with_config(config()).await;
    let (third, _tx) = accept(&fresh, adopting).await?;
    assert_ne!(third.worker_id, first.worker_id);
    Ok(())
}

/// Kept actions take their slots on the next connection: a worker of one
/// slot still running a kept action declines a new one.
#[nativelink_test]
async fn kept_actions_take_their_slots_after_adoption() -> Result<(), Error> {
    let test_context = setup_local_worker_with_config(LocalWorkerConfig {
        max_inflight_tasks: 1,
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10_000.),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let acknowledging = |request: &ConnectWorkerRequest| ConnectionResult {
        dispatch_ack: true,
        ..adopting(request)
    };
    let (_, tx) = accept(&test_context, acknowledging).await?;
    tell(&tx, start_action("kept")).await?;
    test_context.client.expect_execute_accepted(Ok(())).await;
    let kept = Arc::new(MockRunningAction::new());
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(kept.clone()))
        .await;

    drop(tx);
    let (_, tx) = accept(&test_context, acknowledging).await?;
    tell(&tx, start_action("one-too-many")).await?;
    let declined = test_context.client.expect_execute_declined(Ok(())).await;
    assert_eq!(declined.operation_id, "one-too-many");
    assert_eq!(declined.reason, execute_declined::Reason::AtCapacity as i32);
    Ok(())
}

/// A shutdown that comes while the worker is away stops what it kept and
/// ends the worker; with nothing kept a shutdown waits for a connection to
/// drain on, as before.
#[nativelink_test]
async fn a_shutdown_while_disconnected_stops_what_was_kept() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let _kept = dispatch(&test_context, &tx, "kept").await?;
    drop(tx);
    let _unanswered = test_context.client.take_connect_worker().await;
    test_context
        .shutdown_tx
        .send(nativelink_util::shutdown_guard::ShutdownGuard::default())
        .map_err(|_| make_input_err!("The worker is not listening for shutdown"))?;
    test_context.actions_manager.expect_kill_all().await;
    assert!(owned_at_kill(&test_context, 0), "ended before the kill");
    tokio::time::timeout(Duration::from_secs(10), test_context.finish())
        .await
        .map_err(|_| make_input_err!("The worker did not stop"))??;
    Ok(())
}

/// The scheduler ends its stream while the worker drains an action. The
/// drain goes on, with no new connection, and the worker's loop lets its
/// runtime go rather than poll the ended stream again. On a thread of its
/// own: a loop that spins holds that thread, and the wait turns it into a
/// failure instead of a hung test.
#[expect(
    clippy::disallowed_methods,
    reason = "a loop that spins must hold a thread the test can give up on"
)]
#[test]
fn a_stream_that_ends_while_draining_leaves_the_loop_waiting() {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let drained = runtime.block_on(async {
            let test_context = keeping_worker().await;
            let (_, tx) = accept(&test_context, adopting).await?;
            let _running = dispatch(&test_context, &tx, "running").await?;
            test_context
                .shutdown_tx
                .send(nativelink_util::shutdown_guard::ShutdownGuard::default())
                .map_err(|_| make_input_err!("The worker is not listening for shutdown"))?;
            for _ in 0..10_000 {
                if test_context.client.going_away_count.load(Ordering::Relaxed) > 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(
                test_context.client.going_away_drain.load(Ordering::Relaxed),
                "the worker did not start draining"
            );
            drop(tx);
            settle().await;
            assert!(
                !test_context.client.has_unread_call().await,
                "the drain did not go on"
            );
            Ok::<_, Error>(())
        });
        drop(done_tx.send(drained.map_err(|err| format!("{err:?}"))));
    });
    done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the draining worker's loop never let its runtime go")
        .unwrap();
}

/// A scheduler that sends keepalives says how long the worker may hear
/// nothing: past that, a silent (half open) connection is taken for lost
/// and the worker reconnects, keeping its actions. Anything heard resets
/// the clock.
#[nativelink_test(start_paused = true)]
async fn silence_from_the_scheduler_is_a_lost_connection() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let heartbeating = |request: &ConnectWorkerRequest| ConnectionResult {
        silence_timeout_s: 30,
        ..adopting(request)
    };
    let (_, tx) = accept(&test_context, heartbeating).await?;
    let _kept = dispatch(&test_context, &tx, "kept").await?;
    tokio::time::advance(Duration::from_secs(20)).await;
    tell(&tx, Update::KeepAlive(())).await?;
    settle().await;
    tokio::time::advance(Duration::from_secs(20)).await;
    settle().await;
    assert!(
        !test_context.client.has_unread_call().await,
        "the worker gave up 20 s after the last thing it heard"
    );

    // Silence from here on, with the stream still open.
    let request = tokio::time::timeout(
        Duration::from_mins(2),
        test_context.client.take_connect_worker(),
    )
    .await
    .map_err(|_| make_input_err!("A silent connection was never given up"))?;
    assert_eq!(request.running_operations, Some(reported(&["kept"])));
    assert_eq!(test_context.actions_manager.kill_all_calls().await, 0);
    drop(tx);
    Ok(())
}

/// While it keeps actions for a scheduler to adopt, the worker retries at
/// most every 5 s, so it gets back inside the window; otherwise its delay
/// grows to 30 s as before.
#[nativelink_test]
async fn a_worker_that_keeps_actions_retries_within_five_seconds() -> Result<(), Error> {
    use utils::local_worker_test_utils::MockWorkerApiClient;

    let client = MockWorkerApiClient::new();
    let manager = Arc::new(MockRunningActionsManager::new());
    let connects = Arc::new(core::sync::atomic::AtomicU32::new(0));
    let delays = Arc::new(std::sync::Mutex::new(Vec::new()));
    let worker = {
        let client = client.clone();
        let connects = connects.clone();
        let delays = delays.clone();
        nativelink_worker::local_worker::LocalWorker::new_with_connection_factory_and_actions_manager(
            Arc::new(LocalWorkerConfig {
                worker_api_endpoint: EndpointConfig {
                    timeout: Some(10_000.),
                    ..Default::default()
                },
                ..Default::default()
            }),
            manager.clone(),
            // The first connection works; every later one fails.
            Box::new(move || {
                let first = connects.fetch_add(1, Ordering::AcqRel) == 0;
                let client = client.clone();
                Box::pin(async move {
                    if first {
                        Ok(client)
                    } else {
                        Err(make_err!(Code::Unavailable, "no scheduler"))
                    }
                })
            }),
            Box::new(move |delay| {
                delays.lock().unwrap().push(delay);
                Box::pin(tokio::task::yield_now())
            }),
        )
        .with_jitter_fn(Box::new(|| 999))
        .with_observed_capacity(None)
    };
    let (shutdown, _) = tokio::sync::broadcast::channel(1);
    let _run = nativelink_util::spawn!("kept_retry_worker", worker.run(shutdown.subscribe()));

    let request = client.take_connect_worker().await;
    let (tx, response) = setup_grpc_stream();
    client.answer_connect_worker(Ok(response));
    tell(&tx, Update::ConnectionResult(adopting(&request))).await?;
    tell(&tx, start_action("kept")).await?;
    manager
        .expect_create_and_add_action(Ok(Arc::new(MockRunningAction::new())))
        .await;
    drop(tx);

    // Enough attempts for the uncapped delay to pass 5 s.
    while delays.lock().unwrap().len() < 8 {
        tokio::task::yield_now().await;
    }
    let delays = delays.lock().unwrap().clone();
    assert!(
        delays.iter().all(|delay| *delay <= Duration::from_secs(5)),
        "{delays:?}"
    );
    Ok(())
}

/// A scheduler that removes the worker (`Disconnect`) has requeued what it
/// holds: the worker stops it and forgets its results, adoption or not.
#[nativelink_test]
async fn a_disconnect_from_the_scheduler_stops_what_is_held() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let kept = dispatch(&test_context, &tx, "requeued").await?;
    tell(&tx, Update::Disconnect(())).await?;
    test_context.actions_manager.expect_kill_all().await;
    assert!(owned_at_kill(&test_context, 0), "ended before the kill");
    settle().await;
    assert_eq!(Arc::strong_count(&kept), 1, "its task outlived the kill");
    drop(tx);
    let (request, _tx) = accept(&test_context, adopting).await?;
    assert_eq!(request.running_operations, Some(reported(&[])));
    Ok(())
}

/// A dispatch whose acknowledgement is still on its way when a `Disconnect`
/// comes was requeued with the rest: it never starts.
#[nativelink_test(start_paused = true)]
async fn a_dispatch_given_up_before_its_acknowledgement_never_starts() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let acknowledging = |request: &ConnectWorkerRequest| ConnectionResult {
        dispatch_ack: true,
        ..adopting(request)
    };
    let (_, tx) = accept(&test_context, acknowledging).await?;
    tell(&tx, start_action("late")).await?;
    settle().await;
    tell(&tx, Update::Disconnect(())).await?;
    test_context.actions_manager.expect_kill_all().await;
    // The acknowledgement goes out only now.
    test_context.client.expect_execute_accepted(Ok(())).await;
    let started = tokio::time::timeout(
        Duration::from_mins(1),
        test_context
            .actions_manager
            .expect_create_and_add_action(Ok(Arc::new(MockRunningAction::new()))),
    )
    .await;
    assert!(started.is_err(), "the given-up dispatch started");
    drop(tx);
    let (request, _tx) = accept(&test_context, acknowledging).await?;
    assert_eq!(request.running_operations, Some(reported(&[])));
    Ok(())
}

/// A dispatch still being created when a `Disconnect` gives it up registers
/// after the kill has looked: it stops there, cleaned up and never run,
/// rather than run while the kill waits for the rest to drain.
#[nativelink_test(start_paused = true)]
async fn a_dispatch_created_while_the_kill_drains_stops_before_it_runs() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    test_context
        .actions_manager
        .kill_all_holds
        .store(true, Ordering::Release);
    tell(&tx, start_action("late")).await?;
    settle().await;
    tell(&tx, Update::Disconnect(())).await?;
    // The kill has looked and drains.
    test_context.actions_manager.expect_kill_all().await;
    // Only now is the action created.
    let late = Arc::new(MockRunningAction::new());
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(late.clone()))
        .await;
    late.cleanup(Ok(())).await?;
    test_context.actions_manager.kill_all_release.notify_one();
    drop(tx);
    let (request, _tx) = accept(&test_context, adopting).await?;
    assert_eq!(request.running_operations, Some(reported(&[])));
    Ok(())
}

/// A dropped worker (its process ends) ends its actions' tasks: nothing an
/// action's task holds keeps what the worker holds, and so the task, alive.
#[nativelink_test]
async fn a_dropped_worker_ends_its_actions() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let (_, tx) = accept(&test_context, adopting).await?;
    let action = dispatch(&test_context, &tx, "running").await?;
    settle().await;
    assert!(Arc::strong_count(&action) >= 2, "its task owns it");
    drop(test_context);
    settle().await;
    assert_eq!(
        Arc::strong_count(&action),
        1,
        "the action's task outlived its worker"
    );
    drop(tx);
    Ok(())
}

/// A `Disconnect` the stream's close follows at once still stops what the
/// worker held, however the worker's loop takes the two.
#[nativelink_test(start_paused = true)]
async fn a_disconnect_and_a_close_together_still_stop_what_is_held() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    for round in 0..20 {
        let (_, tx) = accept(&test_context, adopting).await?;
        let _requeued = dispatch(&test_context, &tx, &format!("requeued-{round}")).await?;
        tell(&tx, Update::Disconnect(())).await?;
        drop(tx);
        tokio::time::timeout(
            Duration::from_mins(1),
            test_context.actions_manager.expect_kill_all(),
        )
        .await
        .map_err(|_| make_input_err!("round {round}: nothing was stopped"))?;
    }
    Ok(())
}

/// A scheduler's adoption window past ten minutes is taken as ten minutes,
/// so a huge one neither holds the worker's slots for ever nor overflows
/// its deadline.
#[nativelink_test(start_paused = true)]
async fn an_adoption_window_past_the_cap_is_taken_at_the_cap() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let endless = |request: &ConnectWorkerRequest| ConnectionResult {
        adoption_window_s: u64::MAX,
        ..adopting(request)
    };
    let (_, tx) = accept(&test_context, endless).await?;
    let _kept = dispatch(&test_context, &tx, "kept").await?;
    drop(tx);
    let _unanswered = test_context.client.take_connect_worker().await;
    tokio::time::advance(Duration::from_mins(9)).await;
    settle().await;
    assert_eq!(test_context.actions_manager.kill_all_calls().await, 0);
    tokio::time::timeout(
        Duration::from_mins(2),
        test_context.actions_manager.expect_kill_all(),
    )
    .await
    .map_err(|_| make_input_err!("Nothing was stopped at the capped window's end"))?;
    Ok(())
}

/// A scheduler's silence timeout past ten minutes is taken as ten minutes.
#[nativelink_test(start_paused = true)]
async fn a_silence_timeout_past_the_cap_is_taken_at_the_cap() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let endless = |request: &ConnectWorkerRequest| ConnectionResult {
        silence_timeout_s: u64::MAX,
        ..adopting(request)
    };
    let (_, tx) = accept(&test_context, endless).await?;
    let heard_at = tokio::time::Instant::now();
    tokio::time::timeout(
        Duration::from_mins(11),
        test_context.client.take_connect_worker(),
    )
    .await
    .map_err(|_| make_input_err!("The capped silence never gave the connection up"))?;
    assert!(heard_at.elapsed() >= Duration::from_mins(10));
    drop(tx);
    Ok(())
}

/// A worker name that makes an id a scheduler refuses (spaces, or over 256
/// bytes) leaves the naming to the scheduler, as before, rather than never
/// registering.
#[nativelink_test]
async fn a_name_a_scheduler_would_refuse_leaves_the_naming_to_it() -> Result<(), Error> {
    for name in ["pod 1".to_string(), "p".repeat(300)] {
        let test_context = setup_local_worker_with_config(LocalWorkerConfig {
            name: name.clone(),
            ..Default::default()
        })
        .await;
        let (request, _tx) =
            accept(&test_context, |_| answer("named-by-the-scheduler", false)).await?;
        assert_eq!(request.worker_id, "", "{name}");
        assert_eq!(request.worker_id_prefix, name);
    }
    assert!(logs_contain("this worker lets the scheduler name it"));
    Ok(())
}

/// An operation dispatched again while it runs here is answered by the run
/// under way: accepted, not started a second time, and reported once.
#[nativelink_test(start_paused = true)]
async fn a_second_dispatch_of_a_running_operation_starts_nothing() -> Result<(), Error> {
    let test_context = keeping_worker().await;
    let acknowledging = |request: &ConnectWorkerRequest| ConnectionResult {
        dispatch_ack: true,
        ..adopting(request)
    };
    let (_, tx) = accept(&test_context, acknowledging).await?;
    tell(&tx, start_action("twice")).await?;
    test_context.client.expect_execute_accepted(Ok(())).await;
    let action = Arc::new(MockRunningAction::new());
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(action.clone()))
        .await;

    tell(&tx, start_action("twice")).await?;
    let again = test_context.client.expect_execute_accepted(Ok(())).await;
    assert_eq!(again.operation_id, "twice");
    let started = tokio::time::timeout(
        Duration::from_mins(1),
        test_context
            .actions_manager
            .expect_create_and_add_action(Ok(Arc::new(MockRunningAction::new()))),
    )
    .await;
    assert!(started.is_err(), "a second copy started");
    drop(tx);
    let (request, _tx) = accept(&test_context, acknowledging).await?;
    assert_eq!(request.running_operations, Some(reported(&["twice"])));
    Ok(())
}

/// A scheduler that does not lead (a standby behind the same Service)
/// refuses the registration with the not-leader marker: the worker connects
/// again at once, eight times in a row before one backoff step, and
/// registers with the leader when it reaches it. A refusal without the
/// marker backs off as before.
#[nativelink_test]
async fn a_not_leader_refusal_is_retried_at_once_on_a_new_connection() -> Result<(), Error> {
    use utils::local_worker_test_utils::MockWorkerApiClient;

    let client = MockWorkerApiClient::new();
    let manager = Arc::new(MockRunningActionsManager::new());
    let connections = Arc::new(core::sync::atomic::AtomicU32::new(0));
    let delays = Arc::new(std::sync::Mutex::new(Vec::new()));
    let worker = {
        let client = client.clone();
        let connections = connections.clone();
        let delays = delays.clone();
        nativelink_worker::local_worker::LocalWorker::new_with_connection_factory_and_actions_manager(
            Arc::new(LocalWorkerConfig::default()),
            manager,
            Box::new(move || {
                connections.fetch_add(1, Ordering::AcqRel);
                let client = client.clone();
                Box::pin(async move { Ok(client) })
            }),
            Box::new(move |delay| {
                delays.lock().unwrap().push(delay);
                Box::pin(tokio::task::yield_now())
            }),
        )
        .with_observed_capacity(None)
    };
    let registration = worker.registration();
    let (shutdown, _) = tokio::sync::broadcast::channel(1);
    let _run = nativelink_util::spawn!("not_leader_worker", worker.run(shutdown.subscribe()));

    let not_leader = || {
        let mut status = tonic::Status::unavailable("not the scheduler leader");
        status
            .metadata_mut()
            .insert("nativelink-not-leader", "1".parse().unwrap());
        status
    };
    for _ in 0..10 {
        drop(client.take_connect_worker().await);
        client.answer_connect_worker(Err(not_leader()));
    }
    let request = client.take_connect_worker().await;
    let (tx, response) = setup_grpc_stream();
    client.answer_connect_worker(Ok(response));
    tell(&tx, Update::ConnectionResult(adopting(&request))).await?;
    while !registration.is_registered() {
        tokio::task::yield_now().await;
    }
    // Eight at once, one backoff step, two more at once.
    assert_eq!(delays.lock().unwrap().len(), 1);
    assert_eq!(connections.load(Ordering::Acquire), 11);

    drop(tx);
    drop(client.take_connect_worker().await);
    client.answer_connect_worker(Err(tonic::Status::unavailable("down")));
    drop(client.take_connect_worker().await);
    assert_eq!(delays.lock().unwrap().len(), 3, "a plain refusal backs off");
    // The words alone, without the metadata key, are a plain refusal too.
    client.answer_connect_worker(Err(tonic::Status::unavailable("not the scheduler leader")));
    drop(client.take_connect_worker().await);
    assert_eq!(
        delays.lock().unwrap().len(),
        4,
        "told by its words, not its key"
    );
    Ok(())
}

/// A connection whose scheduler never sends its `ConnectionResult` is given
/// up after the endpoint timeout, and the worker connects again.
#[nativelink_test(start_paused = true)]
async fn a_registration_without_an_answer_is_given_up_after_the_endpoint_timeout()
-> Result<(), Error> {
    let test_context = setup_local_worker_with_config(LocalWorkerConfig {
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10.),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let _request = test_context.client.take_connect_worker().await;
    let (_tx, response) = setup_grpc_stream();
    test_context.client.answer_connect_worker(Ok(response));
    let asked_at = tokio::time::Instant::now();
    tokio::time::timeout(
        Duration::from_mins(5),
        test_context.client.take_connect_worker(),
    )
    .await
    .map_err(|_| make_input_err!("The unanswered registration was never given up"))?;
    assert!(asked_at.elapsed() >= Duration::from_secs(10));
    Ok(())
}

/// Behind standbys that keep answering that they do not lead, a worker
/// that keeps nothing still retries at most 5 s apart once its at-once
/// retries run out: the leader may have just taken over.
#[nativelink_test]
async fn not_leader_answers_back_off_no_more_than_five_seconds() -> Result<(), Error> {
    use utils::local_worker_test_utils::MockWorkerApiClient;

    let client = MockWorkerApiClient::new();
    let delays = Arc::new(std::sync::Mutex::new(Vec::new()));
    let worker = {
        let client = client.clone();
        let delays = delays.clone();
        nativelink_worker::local_worker::LocalWorker::new_with_connection_factory_and_actions_manager(
            Arc::new(LocalWorkerConfig::default()),
            Arc::new(MockRunningActionsManager::new()),
            Box::new(move || {
                let client = client.clone();
                Box::pin(async move { Ok(client) })
            }),
            Box::new(move |delay| {
                delays.lock().unwrap().push(delay);
                Box::pin(tokio::task::yield_now())
            }),
        )
        .with_jitter_fn(Box::new(|| 999))
        .with_observed_capacity(None)
    };
    let (shutdown, _) = tokio::sync::broadcast::channel(1);
    let _run = nativelink_util::spawn!("standby_worker", worker.run(shutdown.subscribe()));

    let not_leader = || {
        let mut status = tonic::Status::unavailable("not the scheduler leader");
        status
            .metadata_mut()
            .insert("nativelink-not-leader", "1".parse().unwrap());
        status
    };
    // Enough answers for six backoff steps, past where the uncapped delay
    // passes 5 s.
    for _ in 0..54 {
        drop(client.take_connect_worker().await);
        client.answer_connect_worker(Err(not_leader()));
    }
    drop(client.take_connect_worker().await);
    let delays = delays.lock().unwrap().clone();
    assert_eq!(delays.len(), 6, "{delays:?}");
    assert!(
        delays.iter().all(|delay| *delay <= Duration::from_secs(5)),
        "{delays:?}"
    );
    Ok(())
}

/// A slow Action Cache save is waited for at most the bound, and carries on
/// in the background past it; a quick one is waited for whole.
#[nativelink_test(start_paused = true)]
async fn an_action_cache_save_is_waited_for_at_most_the_bound() -> Result<(), Error> {
    use core::sync::atomic::{AtomicBool, Ordering};

    use nativelink_util::background_spawn;
    use nativelink_worker::local_worker::wait_at_most;

    let saved = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&saved);
    let slow = background_spawn!("slow_save", async move {
        sleep(Duration::from_mins(1)).await;
        flag.store(true, Ordering::Release);
    });
    let start = tokio::time::Instant::now();
    assert!(wait_at_most(Duration::from_secs(15), slow).await.is_none());
    assert_eq!(start.elapsed(), Duration::from_secs(15));
    sleep(Duration::from_mins(1)).await;
    assert!(saved.load(Ordering::Acquire), "the save carried on");

    let quick = background_spawn!("quick_save", async { 7 });
    assert_eq!(
        wait_at_most(Duration::from_secs(15), quick)
            .await
            .map(Result::ok),
        Some(Some(7))
    );
    Ok(())
}

fn saving_manager(delay: Duration, failure: Option<&str>) -> Arc<MockRunningActionsManager> {
    let manager = Arc::new(MockRunningActionsManager::new());
    *manager.cache_save.lock().unwrap() = (delay, failure.map(str::to_string));
    manager
}

/// A save the Action Cache refuses still hands back the message it set on
/// the result, as when the worker saved inline.
#[nativelink_test]
async fn a_refused_action_cache_save_keeps_its_message() -> Result<(), Error> {
    use nativelink_worker::local_worker::save_action_result;
    let slots = Arc::new(tokio::sync::Semaphore::new(4));
    let saved = save_action_result(
        Arc::clone(&slots),
        saving_manager(Duration::ZERO, Some("see the results page")),
        DigestInfo::new([1u8; 32], 10),
        ActionResult::default(),
        DigestHasherFunc::Sha256,
        false,
    )
    .await;
    assert_eq!(saved.message, "see the results page");
    Ok(())
}

/// A save that fails after the completion stopped waiting for it is still
/// logged, by its own task.
#[nativelink_test(start_paused = true)]
async fn an_action_cache_save_failing_after_the_wait_is_logged() -> Result<(), Error> {
    use nativelink_worker::local_worker::save_action_result;
    let slots = Arc::new(tokio::sync::Semaphore::new(4));
    save_action_result(
        Arc::clone(&slots),
        saving_manager(Duration::from_mins(1), Some("late")),
        DigestInfo::new([1u8; 32], 10),
        ActionResult::default(),
        DigestHasherFunc::Sha256,
        false,
    )
    .await;
    assert!(!logs_contain("Error saving action in store"));
    sleep(Duration::from_mins(1)).await;
    assert!(logs_contain("Error saving action in store"));
    Ok(())
}

/// Saves still going hold their slots; with every slot taken, the next
/// completion waits for one before starting its save.
#[nativelink_test(start_paused = true)]
async fn an_action_cache_save_waits_for_a_free_slot() -> Result<(), Error> {
    use nativelink_worker::local_worker::save_action_result;
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let manager = saving_manager(Duration::from_secs(20), None);
    let save = || {
        save_action_result(
            Arc::clone(&slots),
            Arc::clone(&manager),
            DigestInfo::new([1u8; 32], 10),
            ActionResult::default(),
            DigestHasherFunc::Sha256,
            false,
        )
    };
    let start = tokio::time::Instant::now();
    save().await;
    assert_eq!(start.elapsed(), Duration::from_secs(15));
    save().await;
    assert_eq!(
        start.elapsed(),
        Duration::from_secs(35),
        "the second save started before the first gave its slot back"
    );
    Ok(())
}

/// With every slot still taken once the wait is up, the completion is
/// reported without saving the result.
#[nativelink_test(start_paused = true)]
async fn an_action_cache_save_with_no_free_slot_is_skipped() -> Result<(), Error> {
    use nativelink_worker::local_worker::save_action_result;
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let manager = saving_manager(Duration::from_mins(1), None);
    let save = || {
        save_action_result(
            Arc::clone(&slots),
            Arc::clone(&manager),
            DigestInfo::new([1u8; 32], 10),
            ActionResult::default(),
            DigestHasherFunc::Sha256,
            false,
        )
    };
    let start = tokio::time::Instant::now();
    save().await;
    save().await;
    assert_eq!(start.elapsed(), Duration::from_secs(30));
    assert!(logs_contain("Every Action Cache save slot is taken"));
    Ok(())
}

/// The worker tells its manager how many actions it registered to run at
/// once, which sizes its upload pool.
#[nativelink_test]
async fn the_manager_learns_the_registered_slots() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::new()).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    let request = test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: "foobar".to_string(),
                    ..Default::default()
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    let registered = &test_context.actions_manager.registered_slots;
    tokio::time::timeout(Duration::from_secs(10), async {
        while registered.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| make_input_err!("the manager never heard the slots"))?;
    assert!(request.max_inflight_tasks > 0);
    assert_eq!(
        *test_context
            .actions_manager
            .registered_slots
            .lock()
            .unwrap(),
        vec![request.max_inflight_tasks]
    );
    Ok(())
}

/// The worker tells its manager what it advertised for disk and which
/// property the scheduler vetoes disk on, so the guard holds actions to the
/// one and reads reservations from the other.
#[nativelink_test]
async fn the_guard_learns_the_advertised_disk_and_the_schedulers_property() -> Result<(), Error> {
    let mut test_context = setup_local_worker(HashMap::from([(
        "disk_kb".to_string(),
        WorkerProperty::Values(vec!["5000000".to_string()]),
    )]))
    .await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: "foobar".to_string(),
                    disk_property: "disk_kb".to_string(),
                    ..Default::default()
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    while test_context
        .actions_manager
        .registered_disk
        .lock()
        .unwrap()
        .is_empty()
    {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        test_context.actions_manager.registered_disk.lock().unwrap()[0],
        (Some(5_000_000), Some("disk_kb".to_string()))
    );
    Ok(())
}
