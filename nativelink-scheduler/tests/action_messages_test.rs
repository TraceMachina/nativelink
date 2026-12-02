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

use std::collections::HashMap;
use std::time::SystemTime;

use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::{
    ActionResult as ProtoActionResult, ExecuteResponse,
};
use nativelink_proto::google::longrunning::{Operation, operation};
use nativelink_proto::google::rpc::Status;
use nativelink_util::action_messages::{
    ActionResult, ActionStage, ActionState, ActionUniqueKey, ActionUniqueQualifier,
    ExecutionMetadata, OperationId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use pretty_assertions::assert_eq;

#[nativelink_test]
async fn action_state_any_url_test() -> Result<(), Error> {
    let unique_qualifier = ActionUniqueQualifier::Cacheable(ActionUniqueKey {
        execution_scope: None,
        instance_name: "foo_instance".to_string(),
        digest_function: DigestHasherFunc::Sha256,
        digest: DigestInfo::new([1u8; 32], 5),
    });
    let action_digest = unique_qualifier.digest();
    let client_id = OperationId::default();
    let operation_id = OperationId::default();
    let action_state = ActionState {
        client_operation_id: operation_id.clone(),
        // Result is only populated if has_action_result.
        stage: ActionStage::Completed(ActionResult::default()),
        action_digest,
        last_transition_timestamp: SystemTime::now(),
    };
    let operation: Operation = action_state.as_operation(client_id);

    match &operation.result {
        Some(operation::Result::Response(any)) => assert_eq!(
            any.type_url,
            "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponse"
        ),
        other => panic!("Expected Some(Result(Any)), got: {other:?}"),
    }

    let action_state_round_trip = ActionState::try_from_operation(operation, operation_id)?;
    assert_eq!(action_state, action_state_round_trip);

    Ok(())
}

#[nativelink_test]
async fn execute_response_status_message_is_some_on_success_test() -> Result<(), Error> {
    let execute_response: ExecuteResponse = ActionStage::Completed(ActionResult {
        output_files: vec![],
        output_folders: vec![],
        output_file_symlinks: vec![],
        output_directory_symlinks: vec![],
        exit_code: 0,
        stdout_digest: DigestInfo::new([2u8; 32], 5),
        stderr_digest: DigestInfo::new([3u8; 32], 5),
        execution_metadata: ExecutionMetadata {
            worker: "foo_worker_id".to_string(),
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
        server_logs: HashMap::default(),
        error: None,
        message: String::new(),
    })
    .into();

    // This was once discovered to be None, which is why this test exists.
    assert_eq!(execute_response.status, Some(Status::default()));

    Ok(())
}

fn state_at(stage: ActionStage) -> ActionState {
    ActionState {
        client_operation_id: OperationId::from("the-operation"),
        stage,
        action_digest: DigestInfo::new([1u8; 32], 5),
        last_transition_timestamp: SystemTime::UNIX_EPOCH,
    }
}

/// A state travels to a client, and between schedulers, as an `Operation`
/// whose metadata and result are packed in `Any`. Each is packed under its
/// message's full type URL, and every stage reads back as it was sent.
#[nativelink_test]
async fn every_stage_round_trips_through_an_operation_under_full_type_urls() -> Result<(), Error> {
    const METADATA: &str =
        "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteOperationMetadata";
    const RESPONSE: &str = "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponse";
    for stage in [
        ActionStage::CacheCheck,
        ActionStage::Queued,
        ActionStage::Executing,
        ActionStage::Completed(ActionResult {
            exit_code: 3,
            ..ActionResult::default()
        }),
        // A cached result as a worker here wrote it, digests and timings set.
        ActionStage::CompletedFromCache(ProtoActionResult::try_from(ActionResult {
            exit_code: 3,
            ..ActionResult::default()
        })?),
        ActionStage::Completed(ActionResult {
            error: Some(make_err!(Code::Internal, "the worker failed")),
            ..ActionResult::default()
        }),
    ] {
        let state = state_at(stage);
        let operation = state.as_operation(state.client_operation_id.clone());
        assert_eq!(
            operation.metadata.as_ref().map(|any| any.type_url.as_str()),
            Some(METADATA),
            "{:?}",
            state.stage
        );
        match &operation.result {
            Some(operation::Result::Response(any)) => {
                assert_eq!(any.type_url, RESPONSE, "{:?}", state.stage);
            }
            None => assert!(!state.stage.is_finished(), "{:?}", state.stage),
            other => panic!("{:?}: unexpected result {other:?}", state.stage),
        }
        assert_eq!(operation.done, state.stage.is_finished());
        let read_back =
            ActionState::try_from_operation(operation, state.client_operation_id.clone())?;
        assert_eq!(read_back, state);
    }
    Ok(())
}

/// A message packed under another type's URL, or under a URL that is not
/// the full one, is refused; it is never read as whatever the slot expects.
#[nativelink_test]
async fn an_operation_packed_under_the_wrong_type_url_is_refused() -> Result<(), Error> {
    let state = state_at(ActionStage::Completed(ActionResult::default()));
    let operation = state.as_operation(state.client_operation_id.clone());
    let metadata = operation.metadata.clone().unwrap();
    let Some(operation::Result::Response(response)) = operation.result.clone() else {
        panic!("a completed state carries a response");
    };
    let mut short_metadata = metadata.clone();
    short_metadata.type_url = metadata.type_url.replace("type.googleapis.com/", "");
    let mut short_response = response.clone();
    short_response.type_url = response.type_url.replace("type.googleapis.com/", "");

    for (case, metadata, response) in [
        ("the response in the metadata's place", &response, &response),
        ("the metadata in the response's place", &metadata, &metadata),
        ("the metadata under a short URL", &short_metadata, &response),
        ("the response under a short URL", &metadata, &short_response),
    ] {
        let err = ActionState::try_from_operation(
            Operation {
                metadata: Some(metadata.clone()),
                result: Some(operation::Result::Response(response.clone())),
                ..operation.clone()
            },
            state.client_operation_id.clone(),
        )
        .expect_err(case);
        assert_eq!(err.code, Code::InvalidArgument, "{case}: {err:?}");
    }
    Ok(())
}

/// An open defect, kept here until it is fixed: a cached result need not
/// carry digests for its output streams or its timings, and an operation
/// carrying one without them cannot be read back. That is the read a
/// forwarding scheduler does of its upstream's answer, so its client gets
/// an error where the upstream had a result.
#[nativelink_test]
#[ignore = "a completed-from-cache response without stdout and stderr digests is refused"]
async fn a_cached_result_without_stream_digests_reads_back() -> Result<(), Error> {
    use prost::Message;

    let state = state_at(ActionStage::Completed(ActionResult::default()));
    let mut operation = state.as_operation(state.client_operation_id.clone());
    let Some(operation::Result::Response(response)) = &mut operation.result else {
        panic!("a completed state carries a response");
    };
    response.value = ExecuteResponse {
        result: Some(ProtoActionResult {
            exit_code: 3,
            ..ProtoActionResult::default()
        }),
        cached_result: true,
        status: Some(Status::default()),
        ..ExecuteResponse::default()
    }
    .encode_to_vec();

    let read_back = ActionState::try_from_operation(operation, state.client_operation_id)?;
    assert!(
        matches!(&read_back.stage, ActionStage::CompletedFromCache(result) if result.exit_code == 3),
        "{:?}",
        read_back.stage
    );
    Ok(())
}
