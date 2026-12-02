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

use core::pin::Pin;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::{StreamExt, stream};
use nativelink_config::cas_server::{ExecutionConfig, WithInstanceName};
use nativelink_config::stores::{MemorySpec, StoreSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::execution_server::Execution;
use nativelink_proto::build::bazel::remote::execution::v2::{
    Action, Command, ExecuteRequest, RequestMetadata, ToolDetails, WaitExecutionRequest,
    digest_function,
};
use nativelink_proto::google::longrunning::operations_server::Operations;
use nativelink_proto::google::longrunning::{
    CancelOperationRequest, DeleteOperationRequest, GetOperationRequest, ListOperationsRequest,
    WaitOperationRequest,
};
use nativelink_proto::google::rpc::{PreconditionFailure, Status as GrpcStatusProto};
use nativelink_scheduler::known_platform_property_provider::KnownPlatformPropertyProvider;
use nativelink_scheduler::mock_scheduler::MockActionScheduler;
use nativelink_service::execution_server::ExecutionServer;
use nativelink_store::ac_utils::serialize_and_upload_message;
use nativelink_store::default_store_factory::store_factory;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionState, ActionUniqueQualifier, OperationId, TypeUrl,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::leadership::not_leader;
use nativelink_util::operation_state_manager::{ActionStateResult, ActionStateResultStream};
use nativelink_util::origin_event::{
    BAZEL_METADATA_KEY, OriginMetadata, request_metadata_to_baggage,
};
use nativelink_util::store_trait::{StoreDriver, StoreLike};
use opentelemetry::KeyValue;
use opentelemetry::baggage::BaggageExt;
use opentelemetry::context::{Context, FutureExt};
use opentelemetry_semantic_conventions::attribute::ENDUSER_ID;
use prost::Message as _;
use tonic::{Code as TonicCode, Request};

const INSTANCE_NAME: &str = "instance_name";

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

fn make_execution_server(
    store_manager: &StoreManager,
) -> Result<(ExecutionServer, Arc<MockActionScheduler>), Error> {
    make_execution_server_with_isolation(store_manager, false)
}

fn make_execution_server_with_isolation(
    store_manager: &StoreManager,
    isolation: bool,
) -> Result<(ExecutionServer, Arc<MockActionScheduler>), Error> {
    make_execution_server_inner(store_manager, isolation, 0)
}

fn make_execution_server_with_heartbeat(
    store_manager: &StoreManager,
    heartbeat_s: usize,
) -> Result<(ExecutionServer, Arc<MockActionScheduler>), Error> {
    make_execution_server_inner(store_manager, false, heartbeat_s)
}

fn make_execution_server_inner(
    store_manager: &StoreManager,
    isolation: bool,
    heartbeat_s: usize,
) -> Result<(ExecutionServer, Arc<MockActionScheduler>), Error> {
    let mock_scheduler = Arc::new(MockActionScheduler::new());
    let mut action_schedulers: HashMap<String, Arc<dyn KnownPlatformPropertyProvider>> =
        HashMap::new();
    action_schedulers.insert("main_scheduler".to_string(), mock_scheduler.clone());
    let server = ExecutionServer::new(
        &[WithInstanceName {
            instance_name: INSTANCE_NAME.to_string(),
            config: ExecutionConfig {
                experimental_buck2_invocation_isolation: isolation,
                execute_stream_heartbeat_s: heartbeat_s,
                cas_store: "main_cas".to_string(),
                scheduler: "main_scheduler".to_string(),
            },
        }],
        &action_schedulers,
        store_manager,
    )?;
    Ok((server, mock_scheduler))
}

#[nativelink_test]
async fn instance_name_fail() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;

    let raw_response = execution_server
        .execute(Request::new(ExecuteRequest {
            instance_name: "foo".to_string(),
            digest_function: digest_function::Value::Sha256.into(),
            skip_cache_lookup: false,
            action_digest: None,
            execution_policy: None,
            results_cache_policy: None,
            ..Default::default()
        }))
        .await;

    match raw_response {
        Err(response_err) => {
            assert_eq!(
                response_err.message(),
                "'instance_name' not configured for 'foo' : Failed on execute() command"
            );
            // A bad argument, not a server fault: clients such as Bazel
            // retry INTERNAL but fail fast on INVALID_ARGUMENT.
            assert_eq!(response_err.code(), TonicCode::InvalidArgument);
        }
        Ok(_) => {
            panic!("Not expecting ok!");
        }
    }
    Ok(())
}

#[nativelink_test]
async fn operations_list_operations_unimplemented() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;

    let err = execution_server
        .list_operations(Request::new(ListOperationsRequest::default()))
        .await
        .unwrap_err();

    assert_eq!(err.code(), Code::Unimplemented);
    assert_eq!(err.message(), "list_operations not implemented");
    Ok(())
}

#[nativelink_test]
async fn operations_delete_operation_unimplemented() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;

    let err = execution_server
        .delete_operation(Request::new(DeleteOperationRequest::default()))
        .await
        .unwrap_err();

    assert_eq!(err.code(), Code::Unimplemented);
    assert_eq!(err.message(), "delete_operation not implemented");
    Ok(())
}

#[nativelink_test]
async fn operations_cancel_operation_unimplemented() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;

    let err = execution_server
        .cancel_operation(Request::new(CancelOperationRequest::default()))
        .await
        .unwrap_err();

    assert_eq!(err.code(), Code::Unimplemented);
    assert_eq!(err.message(), "cancel_operation not implemented");
    Ok(())
}

struct MockActionStateResult {
    states: Vec<Arc<ActionState>>,
}

#[async_trait]
impl ActionStateResult for MockActionStateResult {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        Ok((self.states.first().unwrap().clone(), None))
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        if self.states.is_empty() {
            return Err(make_err!(Code::Internal, "No more states"));
        }
        let state = self.states.remove(0);
        Ok((state, None))
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        Err(make_err!(
            Code::Unimplemented,
            "as_action_info not implemented"
        ))
    }
}

#[nativelink_test]
async fn operations_get_operation() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, mock_scheduler) = make_execution_server(&store_manager)?;

    let operation_name = format!("{INSTANCE_NAME}/some_operation_id");

    let action_state = Arc::new(ActionState {
        client_operation_id: OperationId::from("some_operation_id"),
        stage: ActionStage::Queued,
        action_digest: DigestInfo::new([0u8; 32], 0),
        last_transition_timestamp: SystemTime::UNIX_EPOCH,
    });

    let mock_action_state_result = MockActionStateResult {
        states: vec![action_state.clone()],
    };

    let stream: ActionStateResultStream = Box::pin(stream::once(async move {
        let result: Box<dyn ActionStateResult> = Box::new(mock_action_state_result);
        result
    }));

    let request_fut = execution_server.get_operation(Request::new(GetOperationRequest {
        name: operation_name.clone(),
    }));

    let (request_res, filter) = tokio::join!(
        request_fut,
        mock_scheduler.expect_filter_operations(Ok(stream)),
    );

    assert_eq!(
        filter.client_operation_id,
        Some(OperationId::from("some_operation_id"))
    );

    let operation = request_res?.into_inner();
    assert_eq!(operation.name, operation_name);
    assert!(!operation.done);

    Ok(())
}

#[nativelink_test]
async fn operations_get_operation_not_found() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, mock_scheduler) = make_execution_server(&store_manager)?;

    let operation_name = format!("{INSTANCE_NAME}/some_operation_id");

    let stream: ActionStateResultStream = Box::pin(stream::empty());

    let request_fut = execution_server.get_operation(Request::new(GetOperationRequest {
        name: operation_name.clone(),
    }));

    let (request_res, filter) = tokio::join!(
        request_fut,
        mock_scheduler.expect_filter_operations(Ok(stream)),
    );

    assert_eq!(
        filter.client_operation_id,
        Some(OperationId::from("some_operation_id"))
    );

    let err = request_res.unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert_eq!(err.message(), "Failed to find existing task");

    Ok(())
}

#[nativelink_test]
async fn operations_wait_operation_finishes() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, mock_scheduler) = make_execution_server(&store_manager)?;

    let operation_name = format!("{INSTANCE_NAME}/some_operation_id");

    let state1 = Arc::new(ActionState {
        client_operation_id: OperationId::from("some_operation_id"),
        stage: ActionStage::Queued,
        action_digest: DigestInfo::new([0u8; 32], 0),
        last_transition_timestamp: SystemTime::UNIX_EPOCH,
    });

    let state2 = Arc::new(ActionState {
        client_operation_id: OperationId::from("some_operation_id"),
        stage: ActionStage::Completed(ActionResult::default()),
        action_digest: DigestInfo::new([0u8; 32], 0),
        last_transition_timestamp: SystemTime::UNIX_EPOCH,
    });

    let mock_action_state_result = MockActionStateResult {
        states: vec![state1.clone(), state2.clone()],
    };

    let stream: ActionStateResultStream = Box::pin(stream::once(async move {
        let result: Box<dyn ActionStateResult> = Box::new(mock_action_state_result);
        result
    }));

    let request_fut = execution_server.wait_operation(Request::new(WaitOperationRequest {
        name: operation_name.clone(),
        timeout: None,
    }));

    let (request_res, _) = tokio::join!(
        request_fut,
        mock_scheduler.expect_filter_operations(Ok(stream)),
    );

    let operation = request_res?.into_inner();
    assert_eq!(operation.name, operation_name);
    assert!(operation.done);

    Ok(())
}

/// With a heartbeat configured, a stream whose operation produces no stage
/// changes re-sends the last state at the interval instead of going silent,
/// so the client and every intermediary see a live stream.
#[nativelink_test(start_paused = true)]
async fn wait_execution_heartbeats_while_idle() -> Result<(), Box<dyn core::error::Error>> {
    struct QueuedThenSilent {
        state: Arc<ActionState>,
        sent_first: bool,
    }

    #[async_trait]
    impl ActionStateResult for QueuedThenSilent {
        async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
            Ok((self.state.clone(), None))
        }

        async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
            if !self.sent_first {
                self.sent_first = true;
                return Ok((self.state.clone(), None));
            }
            futures::future::pending().await
        }

        async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
            Err(make_err!(
                Code::Unimplemented,
                "as_action_info not implemented"
            ))
        }
    }

    let store_manager = make_store_manager().await?;
    let (execution_server, mock_scheduler) =
        make_execution_server_with_heartbeat(&store_manager, 1)?;

    let operation_name = format!("{INSTANCE_NAME}/heartbeat_operation_id");
    let mock_result = QueuedThenSilent {
        state: Arc::new(ActionState {
            client_operation_id: OperationId::from("heartbeat_operation_id"),
            stage: ActionStage::Queued,
            action_digest: DigestInfo::new([0u8; 32], 0),
            last_transition_timestamp: SystemTime::UNIX_EPOCH,
        }),
        sent_first: false,
    };
    let stream: ActionStateResultStream = Box::pin(stream::once(async move {
        let result: Box<dyn ActionStateResult> = Box::new(mock_result);
        result
    }));

    let request_fut = execution_server.wait_execution(Request::new(WaitExecutionRequest {
        name: operation_name.clone(),
    }));
    let (request_res, _) = tokio::join!(
        request_fut,
        mock_scheduler.expect_filter_operations(Ok(stream)),
    );
    let mut response_stream = request_res?.into_inner();

    // Two items arrive immediately: the seed the drive task sends from
    // as_state(), and the one update changed() yields before going silent.
    let first = response_stream
        .next()
        .await
        .expect("stream ended before first update")?;
    assert_eq!(first.name, operation_name);
    assert!(!first.done);
    let duplicate = response_stream
        .next()
        .await
        .expect("stream ended before the first changed() update")?;
    assert_eq!(duplicate.name, first.name);

    // No stage change follows, so the next items can only be timer-driven
    // heartbeats: the same operation state, each a full interval later on
    // the paused clock (auto-advance jumps to the timer).
    for _ in 0..2 {
        let before = tokio::time::Instant::now();
        let heartbeat = response_stream
            .next()
            .await
            .expect("stream went silent instead of heartbeating")?;
        assert_eq!(heartbeat.name, first.name);
        assert_eq!(heartbeat.metadata, first.metadata);
        assert!(!heartbeat.done);
        assert!(
            before.elapsed() >= core::time::Duration::from_secs(1),
            "heartbeat arrived without the interval elapsing, so it was not timer-driven",
        );
    }

    Ok(())
}

struct TimeoutActionStateResult {
    state: Arc<ActionState>,
    first_called: bool,
}

#[async_trait]
impl ActionStateResult for TimeoutActionStateResult {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        Ok((self.state.clone(), None))
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        if !self.first_called {
            self.first_called = true;
            return Ok((self.state.clone(), None));
        }
        tokio::time::sleep(core::time::Duration::from_secs(1)).await;
        Ok((self.state.clone(), None))
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        Err(make_err!(
            Code::Unimplemented,
            "as_action_info not implemented"
        ))
    }
}

/// Encodes a digest into the `REv2` missing-blob subject format.
fn blob_subject(d: &DigestInfo) -> String {
    format!("blobs/{}/{}", d.packed_hash(), d.size_bytes())
}

/// Decode the `FAILED_PRECONDITION` detail bytes that the server placed
/// in `grpc-status-details-bin`. Returns the inner `PreconditionFailure`.
fn decode_precondition_failure(
    status: &tonic::Status,
) -> Result<PreconditionFailure, Box<dyn core::error::Error>> {
    let outer = GrpcStatusProto::decode(status.details())?;
    assert_eq!(
        outer.code,
        TonicCode::FailedPrecondition as i32,
        "inner google.rpc.Status code should match the tonic FAILED_PRECONDITION",
    );
    assert_eq!(outer.details.len(), 1, "expected exactly one detail");
    assert_eq!(
        outer.details[0].type_url,
        PreconditionFailure::TYPE_URL,
        "detail type_url must match PreconditionFailure",
    );
    Ok(PreconditionFailure::decode(&*outer.details[0].value)?)
}

async fn upload_action(
    cas_store: &nativelink_util::store_trait::Store,
    action: &Action,
) -> Result<DigestInfo, Error> {
    serialize_and_upload_message(
        action,
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await
}

const fn make_fake_digest(byte: u8, size: u64) -> DigestInfo {
    DigestInfo::new([byte; 32], size)
}

fn make_execute_request(action_digest: DigestInfo) -> ExecuteRequest {
    ExecuteRequest {
        instance_name: INSTANCE_NAME.to_string(),
        digest_function: digest_function::Value::Sha256.into(),
        skip_cache_lookup: false,
        action_digest: Some(action_digest.into()),
        execution_policy: None,
        results_cache_policy: None,
        ..Default::default()
    }
}

#[nativelink_test]
async fn buck2_execution_scope_preserves_cache_key_and_isolates_invocations() -> Result<(), Error> {
    let store_manager = make_store_manager().await?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = upload_action(
        &cas_store,
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
    )
    .await?;
    let mut scopes = Vec::new();
    for (enabled, tool, invocation, identity) in [
        (true, "buck2", "build-one", "person-one"),
        (true, "buck2", "build-one", "person-one"),
        (true, "Buck2", "build-two", "person-one"),
        (true, "buck2", "build-one", "person-two"),
        (false, "buck2", "build-one", "person-one"),
        (true, "bazel", "build-one", "person-one"),
        (true, "buck2", "", "person-one"),
        (true, "", "", ""),
    ] {
        let (server, scheduler) = make_execution_server_with_isolation(&store_manager, enabled)?;
        let mut baggage = vec![KeyValue::new(ENDUSER_ID, identity)];
        if !tool.is_empty() {
            baggage.push(KeyValue::new(
                BAZEL_METADATA_KEY,
                request_metadata_to_baggage(&RequestMetadata {
                    tool_details: Some(ToolDetails {
                        tool_name: tool.to_string(),
                        ..Default::default()
                    }),
                    tool_invocation_id: invocation.to_string(),
                    ..Default::default()
                }),
            ));
        }
        let state = MockActionStateResult {
            states: vec![Arc::new(ActionState {
                client_operation_id: OperationId::default(),
                stage: ActionStage::Queued,
                action_digest,
                last_transition_timestamp: SystemTime::now(),
            })],
        };
        let (response, (_, info)) = tokio::join!(
            server
                .execute(Request::new(make_execute_request(action_digest)))
                .with_context(Context::current_with_baggage(baggage)),
            scheduler.expect_add_action(Ok(Box::new(state))),
        );
        assert!(response.is_ok());
        let ActionUniqueQualifier::Cacheable(key) = info.unique_qualifier else {
            panic!("Isolation must preserve cacheability");
        };
        assert_eq!(key.digest, action_digest);
        assert_eq!(key.instance_name, INSTANCE_NAME);
        assert_eq!(key.digest_function, DigestHasherFunc::Sha256);
        scopes.push(key.execution_scope);
    }
    assert!(scopes[0].is_some());
    assert_eq!(scopes[0], scopes[1], "Retries in one invocation can join");
    assert_ne!(scopes[0], scopes[2], "Different invocations cannot join");
    assert_ne!(scopes[0], scopes[3], "Different identities cannot join");
    assert!(scopes[4..].iter().all(Option::is_none));
    Ok(())
}

// REv2 `Action.do_not_cache`: "the Action's result cannot be cached, and
// in-flight requests for the same Action may not be merged". The scheduler
// must therefore receive the action as `Uncacheable`, the qualifier that
// skips the Action Cache lookup and the in-flight merge. Bazel sets it for
// targets tagged `no-remote-cache`.
#[nativelink_test]
async fn do_not_cache_action_is_scheduled_uncacheable() -> Result<(), Error> {
    let store_manager = make_store_manager().await?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;

    for do_not_cache in [false, true] {
        let action_digest = upload_action(
            &cas_store,
            &Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(command_digest.into()),
                do_not_cache,
                ..Default::default()
            },
        )
        .await?;
        let (server, scheduler) = make_execution_server(&store_manager)?;
        let state = MockActionStateResult {
            states: vec![Arc::new(ActionState {
                client_operation_id: OperationId::default(),
                stage: ActionStage::Queued,
                action_digest,
                last_transition_timestamp: SystemTime::now(),
            })],
        };
        let (response, (_, info)) = tokio::join!(
            server.execute(Request::new(make_execute_request(action_digest))),
            scheduler.expect_add_action(Ok(Box::new(state))),
        );
        assert!(response.is_ok());
        assert_eq!(
            matches!(info.unique_qualifier, ActionUniqueQualifier::Uncacheable(_)),
            do_not_cache,
            "do_not_cache={do_not_cache} gave {:?}",
            info.unique_qualifier,
        );
    }
    Ok(())
}

#[nativelink_test]
async fn execute_missing_action_returns_precondition_failure()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;

    let action_digest = make_fake_digest(0xaa, 16);

    let Err(status) = execution_server
        .execute(Request::new(make_execute_request(action_digest)))
        .await
    else {
        panic!("execute should fail when the Action is missing");
    };

    assert_eq!(status.code(), TonicCode::FailedPrecondition);
    let pf = decode_precondition_failure(&status)?;
    assert_eq!(pf.violations.len(), 1);
    let v = &pf.violations[0];
    assert_eq!(v.r#type, "MISSING");
    assert_eq!(v.subject, blob_subject(&action_digest));
    assert_eq!(v.description, "Action");
    Ok(())
}

#[nativelink_test]
async fn execute_missing_command_returns_precondition_failure()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;
    let cas_store = store_manager.get_store("main_cas").unwrap();

    let command_digest = make_fake_digest(0xc1, 8);
    let input_root = Action::default();
    let input_root_digest = upload_action(&cas_store, &input_root).await?;

    let action = Action {
        command_digest: Some(command_digest.into()),
        input_root_digest: Some(input_root_digest.into()),
        ..Default::default()
    };
    let action_digest = upload_action(&cas_store, &action).await?;

    let Err(status) = execution_server
        .execute(Request::new(make_execute_request(action_digest)))
        .await
    else {
        panic!("execute should fail when command_digest is missing");
    };

    assert_eq!(status.code(), TonicCode::FailedPrecondition);
    let pf = decode_precondition_failure(&status)?;
    assert_eq!(pf.violations.len(), 1);
    assert_eq!(pf.violations[0].r#type, "MISSING");
    assert_eq!(pf.violations[0].subject, blob_subject(&command_digest));
    assert_eq!(pf.violations[0].description, "Action.command_digest");
    Ok(())
}

/// A command the CAS holds at another length than its digest names (empty,
/// as a failed upload leaves it) is reported missing like an absent one, so
/// the client uploads it again instead of a worker failing to read it.
#[nativelink_test]
async fn execute_reports_a_short_command_missing() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = make_fake_digest(0xc1, 8);
    cas_store
        .update_oneshot(command_digest, bytes::Bytes::new())
        .await?;
    let input_root_digest = upload_action(&cas_store, &Action::default()).await?;
    let action_digest = upload_action(
        &cas_store,
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        },
    )
    .await?;

    let Err(status) = execution_server
        .execute(Request::new(make_execute_request(action_digest)))
        .await
    else {
        panic!("execute should fail while the command is short");
    };
    assert_eq!(status.code(), TonicCode::FailedPrecondition);
    let pf = decode_precondition_failure(&status)?;
    assert_eq!(pf.violations.len(), 1);
    assert_eq!(pf.violations[0].subject, blob_subject(&command_digest));
    Ok(())
}

// REv2 (remote_execution.proto, Execution.Execute): the MISSING subject is
// `blobs/{digest_function/}{hash}/{size}`, and the digest function may only
// be omitted for MD5, MURMUR3, SHA1, SHA256, SHA384, SHA512 or VSO. A BLAKE3
// hash has the same length as a SHA256 one, so leaving it out would tell
// the client to upload a SHA256 blob.
#[nativelink_test]
async fn execute_missing_blake3_command_names_the_digest_function()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;
    let cas_store = store_manager.get_store("main_cas").unwrap();

    let command_digest = make_fake_digest(0xc2, 8);
    let input_root_digest = serialize_and_upload_message(
        &Action::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Blake3.hasher(),
    )
    .await?;
    let action = Action {
        command_digest: Some(command_digest.into()),
        input_root_digest: Some(input_root_digest.into()),
        ..Default::default()
    };
    let action_digest = serialize_and_upload_message(
        &action,
        cas_store.as_pin(),
        &mut DigestHasherFunc::Blake3.hasher(),
    )
    .await?;

    let mut request = make_execute_request(action_digest);
    request.digest_function = digest_function::Value::Blake3.into();
    let Err(status) = execution_server.execute(Request::new(request)).await else {
        panic!("execute should fail when command_digest is missing");
    };

    assert_eq!(status.code(), TonicCode::FailedPrecondition);
    let pf = decode_precondition_failure(&status)?;
    assert_eq!(pf.violations.len(), 1);
    assert_eq!(
        pf.violations[0].subject,
        format!(
            "blobs/blake3/{}/{}",
            command_digest.packed_hash(),
            command_digest.size_bytes()
        ),
    );
    Ok(())
}

// REAPI `Action.timeout` is a `google.protobuf.Duration`. A negative field, or
// `nanos` outside 0..1e9, is malformed: the server must reject it rather than
// read it as a huge timeout. `seconds: -1, nanos: -1` used to panic.
#[nativelink_test]
async fn execute_malformed_timeout_returns_invalid_argument()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;
    let cas_store = store_manager.get_store("main_cas").unwrap();

    // An empty message decodes as both an empty Command and an empty Directory.
    let empty_digest = upload_action(&cas_store, &Action::default()).await?;

    for (seconds, nanos) in [(-1, -1), (-5, 0), (0, -1), (1, 1_000_000_000)] {
        let action = Action {
            command_digest: Some(empty_digest.into()),
            input_root_digest: Some(empty_digest.into()),
            timeout: Some(prost_types::Duration { seconds, nanos }),
            ..Default::default()
        };
        let action_digest = upload_action(&cas_store, &action).await?;

        let Err(status) = execution_server
            .execute(Request::new(make_execute_request(action_digest)))
            .await
        else {
            panic!("execute should reject timeout {seconds}s {nanos}ns");
        };
        assert_eq!(
            status.code(),
            TonicCode::InvalidArgument,
            "timeout {seconds}s {nanos}ns: {status:?}",
        );
    }
    Ok(())
}

#[nativelink_test]
async fn execute_missing_input_root_returns_precondition_failure()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;
    let cas_store = store_manager.get_store("main_cas").unwrap();

    // Upload command, omit input_root.
    let command_proto = Command::default();
    let command_digest = serialize_and_upload_message(
        &command_proto,
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let input_root_digest = make_fake_digest(0xd2, 16);

    let action = Action {
        command_digest: Some(command_digest.into()),
        input_root_digest: Some(input_root_digest.into()),
        ..Default::default()
    };
    let action_digest = upload_action(&cas_store, &action).await?;

    let Err(status) = execution_server
        .execute(Request::new(make_execute_request(action_digest)))
        .await
    else {
        panic!("execute should fail when input_root_digest is missing");
    };

    assert_eq!(status.code(), TonicCode::FailedPrecondition);
    let pf = decode_precondition_failure(&status)?;
    assert_eq!(pf.violations.len(), 1);
    assert_eq!(pf.violations[0].r#type, "MISSING");
    assert_eq!(pf.violations[0].subject, blob_subject(&input_root_digest));
    assert_eq!(pf.violations[0].description, "Action.input_root_digest");
    Ok(())
}

#[nativelink_test]
async fn execute_missing_command_and_input_root_returns_both_violations()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, _) = make_execution_server(&store_manager)?;
    let cas_store = store_manager.get_store("main_cas").unwrap();

    let command_digest = make_fake_digest(0xe3, 8);
    let input_root_digest = make_fake_digest(0xf4, 16);

    let action = Action {
        command_digest: Some(command_digest.into()),
        input_root_digest: Some(input_root_digest.into()),
        ..Default::default()
    };
    let action_digest = upload_action(&cas_store, &action).await?;

    let Err(status) = execution_server
        .execute(Request::new(make_execute_request(action_digest)))
        .await
    else {
        panic!("execute should fail when both blobs are missing");
    };

    assert_eq!(status.code(), TonicCode::FailedPrecondition);
    let pf = decode_precondition_failure(&status)?;
    assert_eq!(pf.violations.len(), 2);
    assert_eq!(pf.violations[0].subject, blob_subject(&command_digest));
    assert_eq!(pf.violations[0].description, "Action.command_digest");
    assert_eq!(pf.violations[1].subject, blob_subject(&input_root_digest));
    assert_eq!(pf.violations[1].description, "Action.input_root_digest");
    Ok(())
}

#[nativelink_test]
async fn operations_wait_operation_timeout() -> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, mock_scheduler) = make_execution_server(&store_manager)?;

    let operation_name = format!("{INSTANCE_NAME}/some_operation_id");

    let state1 = Arc::new(ActionState {
        client_operation_id: OperationId::from("some_operation_id"),
        stage: ActionStage::Queued,
        action_digest: DigestInfo::new([0u8; 32], 0),
        last_transition_timestamp: SystemTime::UNIX_EPOCH,
    });

    let mock_action_state_result = TimeoutActionStateResult {
        state: state1.clone(),
        first_called: false,
    };

    let stream: ActionStateResultStream = Box::pin(stream::once(async move {
        let result: Box<dyn ActionStateResult> = Box::new(mock_action_state_result);
        result
    }));

    let request_fut = execution_server.wait_operation(Request::new(WaitOperationRequest {
        name: operation_name.clone(),
        timeout: Some(prost_types::Duration {
            seconds: 0,
            nanos: 10_000_000, // 10ms
        }),
    }));

    let (request_res, _) = tokio::join!(
        request_fut,
        mock_scheduler.expect_filter_operations(Ok(stream)),
    );

    let operation = request_res?.into_inner();
    assert_eq!(operation.name, operation_name);
    assert!(!operation.done);

    Ok(())
}

/// A store that loses a blob without telling anyone, as an object store
/// does when its lifecycle rule or an operator deletes it.
#[derive(nativelink_metric::MetricsComponent)]
struct SilentStore {
    inner: Arc<nativelink_store::memory_store::MemoryStore>,
}

#[async_trait]
impl StoreDriver for SilentStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[nativelink_util::store_trait::StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Pin::new(self.inner.as_ref())
            .has_with_results(keys, results)
            .await
    }

    async fn update(
        self: Pin<&Self>,
        key: nativelink_util::store_trait::StoreKey<'_>,
        reader: nativelink_util::buf_channel::DropCloserReadHalf,
        size_info: nativelink_util::store_trait::UploadSizeInfo,
    ) -> Result<u64, Error> {
        Pin::new(self.inner.as_ref())
            .update(key, reader, size_info)
            .await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: nativelink_util::store_trait::StoreKey<'_>,
        writer: &mut nativelink_util::buf_channel::DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        Pin::new(self.inner.as_ref())
            .get_part(key, writer, offset, length)
            .await
    }

    async fn remove_cached(
        self: Pin<&Self>,
        _key: nativelink_util::store_trait::StoreKey<'_>,
    ) -> Result<bool, Error> {
        Ok(false)
    }

    fn inner_store(
        &self,
        _key: Option<nativelink_util::store_trait::StoreKey>,
    ) -> &dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(
        self: Arc<Self>,
        _callback: nativelink_util::store_trait::RemoveCallback,
    ) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(SilentStore);

/// A blob can leave the object store after the existence cache learned it,
/// and the cache is told nothing. The action that needs it then fails with
/// the blob missing; the execution server must stop vouching for it before
/// the client hears, or the client's retry asks `FindMissingBlobs`, is told
/// the blob is present, uploads nothing, and fails the same way until the
/// cache entry expires.
#[nativelink_test]
async fn missing_input_drops_the_blob_from_the_existence_cache()
-> Result<(), Box<dyn core::error::Error>> {
    use futures::StreamExt as _;
    use nativelink_config::stores::{ExistenceCacheSpec, NoopSpec};
    use nativelink_error::ErrorContext;
    use nativelink_store::existence_cache_store::ExistenceCacheStore;
    use nativelink_store::memory_store::MemoryStore;
    use nativelink_util::store_trait::Store;

    let inner = Arc::new(SilentStore {
        inner: MemoryStore::new(&MemorySpec::default()),
    });
    let cache = ExistenceCacheStore::new(
        &ExistenceCacheSpec {
            backend: StoreSpec::Noop(NoopSpec::default()),
            eviction_policy: None,
        },
        Store::new(inner.clone()),
    );
    let store_manager = StoreManager::new();
    store_manager.add_store("main_cas", Store::new(cache.clone()))?;
    let (execution_server, mock_scheduler) = make_execution_server(&store_manager)?;

    let digest = make_fake_digest(0xbb, 3);
    Store::new(inner.clone())
        .update_oneshot(digest, "abc".into())
        .await?;
    assert_eq!(Store::new(cache.clone()).has(digest).await?, Some(3));
    // Gone below the cache, which still vouches for it.
    assert!(inner.inner.remove_entry(digest.into()).await);
    assert!(cache.exists_in_cache(&digest).await);

    let mut error = make_err!(
        Code::NotFound,
        "Object {digest} not found in either fast or slow store"
    );
    error.context = ErrorContext::MissingDigest {
        hash: digest.packed_hash().to_string(),
        size: 3,
        digest_function: None,
    };
    let failed = Arc::new(ActionState {
        client_operation_id: OperationId::from("some_operation_id"),
        stage: ActionStage::Completed(ActionResult {
            error: Some(error),
            ..ActionResult::default()
        }),
        action_digest: make_fake_digest(0xaa, 16),
        last_transition_timestamp: SystemTime::UNIX_EPOCH,
    });
    let stream: ActionStateResultStream = Box::pin(stream::once(async move {
        let result: Box<dyn ActionStateResult> = Box::new(MockActionStateResult {
            states: vec![failed],
        });
        result
    }));
    let (response, _) = tokio::join!(
        execution_server.wait_execution(Request::new(WaitExecutionRequest {
            name: format!("{INSTANCE_NAME}/some_operation_id"),
        })),
        mock_scheduler.expect_filter_operations(Ok(stream)),
    );
    let mut updates = response?.into_inner();
    while let Some(update) = updates.next().await {
        update?;
    }
    assert!(
        !cache.exists_in_cache(&digest).await,
        "the execution server must drop a missing input from the existence cache"
    );
    assert_eq!(Store::new(cache).has(digest).await?, None);
    Ok(())
}

/// Two CAS pods over one tier of record. The tier holds a short copy of a
/// command, and pod C's existence cache learned that copy. The client
/// uploads the command through pod B, which replaces the copy, and then
/// executes through pod C. C's cache still answers the short copy, so its
/// first Execute is refused, but the refusal drops the entry, and the
/// client's retry passes the check instead of failing until the TTL runs
/// out.
#[nativelink_test]
async fn a_refused_input_is_dropped_from_the_existence_cache()
-> Result<(), Box<dyn core::error::Error>> {
    use nativelink_config::stores::{ExistenceCacheSpec, NoopSpec};
    use nativelink_store::existence_cache_store::ExistenceCacheStore;
    use nativelink_store::memory_store::MemoryStore;
    use nativelink_util::store_trait::Store;

    let tier_of_record = Store::new(Arc::new(SilentStore {
        inner: MemoryStore::new(&MemorySpec::default()),
    }));
    let cache = ExistenceCacheStore::new(
        &ExistenceCacheSpec {
            backend: StoreSpec::Noop(NoopSpec::default()),
            eviction_policy: None,
        },
        tier_of_record.clone(),
    );
    let pod_c = StoreManager::new();
    pod_c.add_store("main_cas", Store::new(cache.clone()))?;
    let pod_c_cas = pod_c.get_store("main_cas").unwrap();
    let (execution_server, mock_scheduler) = make_execution_server(&pod_c)?;

    let command = Command {
        arguments: vec!["true".to_string()],
        ..Default::default()
    }
    .encode_to_vec();
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(&command);
    let command_digest = hasher.finalize_digest();
    tier_of_record
        .update_oneshot(command_digest, command[..command.len() - 1].to_vec().into())
        .await?;
    assert_eq!(
        pod_c_cas.has(command_digest).await?,
        Some(command.len() as u64 - 1),
        "pod C learned the short copy"
    );
    // Pod B takes the upload and the tier holds the command whole.
    tier_of_record
        .update_oneshot(command_digest, command.clone().into())
        .await?;

    let input_root_digest = upload_action(&pod_c_cas, &Action::default()).await?;
    let action = Action {
        command_digest: Some(command_digest.into()),
        input_root_digest: Some(input_root_digest.into()),
        ..Default::default()
    };
    let action_digest = upload_action(&pod_c_cas, &action).await?;

    let Err(status) = execution_server
        .execute(Request::new(make_execute_request(action_digest)))
        .await
    else {
        panic!("pod C's cache still answers the short copy");
    };
    assert_eq!(status.code(), TonicCode::FailedPrecondition);
    assert!(!cache.exists_in_cache(&command_digest).await);

    let state = MockActionStateResult {
        states: vec![Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest,
            last_transition_timestamp: SystemTime::now(),
        })],
    };
    let (response, _) = tokio::join!(
        execution_server.execute(Request::new(make_execute_request(action_digest))),
        mock_scheduler.expect_add_action(Ok(Box::new(state))),
    );
    if let Err(status) = response {
        panic!("the retry is refused again: {status:?}");
    }
    Ok(())
}

/// A queued action is stamped from the clock `with_now_fn` gives, so it
/// shares the scheduler's clock in a test that injects one.
#[nativelink_test]
async fn queued_actions_are_stamped_from_the_injected_clock() -> Result<(), Error> {
    let store_manager = make_store_manager().await?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = upload_action(
        &cas_store,
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
    )
    .await?;
    let (server, scheduler) = make_execution_server(&store_manager)?;
    let stamp = SystemTime::UNIX_EPOCH + core::time::Duration::from_secs(1_234);
    let server = server.with_now_fn(move || stamp);
    let state = MockActionStateResult {
        states: vec![Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest,
            last_transition_timestamp: SystemTime::now(),
        })],
    };
    let (response, (_, info)) = tokio::join!(
        server.execute(Request::new(make_execute_request(action_digest))),
        scheduler.expect_add_action(Ok(Box::new(state))),
    );
    assert!(response.is_ok());
    assert_eq!(info.insert_timestamp, stamp);
    Ok(())
}

/// The name `Execute` hands a client is the name it waits by once its stream
/// has broken. Whatever the case of its letters, `WaitExecution` asks the
/// scheduler for the id the scheduler gave that client, whether the id is a
/// UUID, as a scheduler here hands out, or another scheduler's own name, as
/// a forwarding scheduler does.
#[nativelink_test]
async fn wait_execution_by_the_name_execute_returned_asks_for_the_same_operation()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = upload_action(
        &cas_store,
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
    )
    .await?;

    for client_operation_id in [OperationId::default(), OperationId::from("main/op-1")] {
        let (server, scheduler) = make_execution_server(&store_manager)?;
        let state = Arc::new(ActionState {
            client_operation_id: client_operation_id.clone(),
            stage: ActionStage::Queued,
            action_digest,
            last_transition_timestamp: SystemTime::UNIX_EPOCH,
        });
        let (response, _) = tokio::join!(
            server.execute(Request::new(make_execute_request(action_digest))),
            scheduler.expect_add_action(Ok(Box::new(MockActionStateResult {
                states: vec![state.clone()],
            }))),
        );
        let name = response?
            .into_inner()
            .next()
            .await
            .expect("Execute answers with the operation")?
            .name;
        assert_eq!(name, format!("{INSTANCE_NAME}/{client_operation_id}"));

        let mut names = vec![name];
        if matches!(client_operation_id, OperationId::Uuid(_)) {
            // A UUID reads the same in either case.
            names.push(format!(
                "{INSTANCE_NAME}/{}",
                client_operation_id.to_string().to_uppercase()
            ));
        }
        for name in names {
            let found: ActionStateResultStream = Box::pin(stream::once({
                let state = state.clone();
                async move {
                    let result: Box<dyn ActionStateResult> = Box::new(MockActionStateResult {
                        states: vec![state],
                    });
                    result
                }
            }));
            let (waited, filter) = tokio::join!(
                server.wait_execution(Request::new(WaitExecutionRequest { name: name.clone() })),
                scheduler.expect_filter_operations(Ok(found)),
            );
            assert_eq!(
                filter.client_operation_id,
                Some(client_operation_id.clone()),
                "waiting by {name}"
            );
            assert!(waited.is_ok(), "waiting by {name}: {:?}", waited.err());
        }
    }
    Ok(())
}

/// A standby turns away every client that reaches it: that answer is
/// `Unavailable` as before, and no error line. Another failure still logs
/// one.
#[nativelink_test]
async fn a_standby_turns_a_client_away_without_an_error_line()
-> Result<(), Box<dyn core::error::Error>> {
    let store_manager = make_store_manager().await?;
    let (execution_server, mock_scheduler) = make_execution_server(&store_manager)?;
    let wait = |id: &str| {
        execution_server.wait_execution(Request::new(WaitExecutionRequest {
            name: format!("{INSTANCE_NAME}/{id}"),
        }))
    };
    let (refused, _) = tokio::join!(
        wait("standby-operation"),
        mock_scheduler.expect_filter_operations(Err(not_leader())),
    );
    assert_eq!(
        refused.err().map(|status| status.code()),
        Some(TonicCode::Unavailable)
    );
    assert!(!logs_contain("ERROR"));

    let (failed, _) = tokio::join!(
        wait("failing-operation"),
        mock_scheduler.expect_filter_operations(Err(make_err!(Code::Internal, "the store failed"))),
    );
    assert!(failed.is_err());
    assert!(logs_contain("ERROR"));
    Ok(())
}

/// A client's stream that a step-down ends, as not the leader, ends
/// without an error line; one that ends any other way still logs one.
#[nativelink_test]
async fn a_stream_a_step_down_ends_logs_no_error_line() -> Result<(), Box<dyn core::error::Error>> {
    struct EndsWith(Arc<ActionState>, Option<Error>);

    #[async_trait]
    impl ActionStateResult for EndsWith {
        async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
            Ok((self.0.clone(), None))
        }

        async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
            Err(self.1.take().expect("changed once"))
        }

        async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
            Err(make_err!(Code::Unimplemented, "not here"))
        }
    }

    let store_manager = make_store_manager().await?;
    let (execution_server, mock_scheduler) = make_execution_server(&store_manager)?;
    let state = Arc::new(ActionState {
        client_operation_id: OperationId::from("ended"),
        stage: ActionStage::Queued,
        action_digest: DigestInfo::new([0u8; 32], 0),
        last_transition_timestamp: SystemTime::UNIX_EPOCH,
    });
    for (ending, logged) in [
        (not_leader(), false),
        (make_err!(Code::Internal, "the store failed"), true),
    ] {
        let result: Box<dyn ActionStateResult> = Box::new(EndsWith(state.clone(), Some(ending)));
        let stream: ActionStateResultStream = Box::pin(stream::once(async move { result }));
        let (response, _) = tokio::join!(
            execution_server.wait_execution(Request::new(WaitExecutionRequest {
                name: format!("{INSTANCE_NAME}/ended"),
            })),
            mock_scheduler.expect_filter_operations(Ok(stream)),
        );
        let mut operations = response?.into_inner();
        while let Some(Ok(_)) = operations.next().await {}
        assert_eq!(logs_contain("ERROR"), logged);
    }
    Ok(())
}
