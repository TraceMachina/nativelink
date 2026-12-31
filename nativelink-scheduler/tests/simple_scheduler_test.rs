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

use core::future::Future;
use core::ops::Bound;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_lock::Mutex;
use futures::task::Poll;
use futures::{Stream, StreamExt, poll};
use mock_instant::thread_local::{MockClock, SystemTime as MockSystemTime};
use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::build::bazel::remote::execution::v2::{
    ExecuteRequest, Platform, RequestMetadata, digest_function, platform,
};
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    OriginEvent, event, request_event, response_event,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionAttemptEnded, ActionResourceUsage, AttemptEndReason, ConnectionResult,
    KillOperationRequest, StartExecute, UpdateForWorker, WorkerLoad, update_for_worker,
};
use nativelink_redis_tester::{FakeRedisBackend, Fault};
use nativelink_scheduler::api_worker_scheduler::AVOID_FALLBACK_AFTER;
use nativelink_scheduler::awaited_action_db::{
    AwaitedAction, AwaitedActionDb, AwaitedActionSubscriber, SortedAwaitedAction,
    SortedAwaitedActionState,
};
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::redis_store::RedisSubscriptionManager;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionState, ActionUniqueQualifier, DirectoryInfo,
    ExecutionMetadata, FileInfo, INTERNAL_ERROR_EXIT_CODE, MISSING_INPUT_ERROR_TIP, NameOrPath,
    OperationId, STORE_UNREACHABLE_ERROR_TIP, SymlinkInfo, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, OperationFilter, OperationStageFlags, OrderDirection,
    UpdateOperationType,
};
use nativelink_util::origin_event::{BAZEL_METADATA_KEY, request_metadata_to_baggage};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use opentelemetry::KeyValue;
use opentelemetry::baggage::BaggageExt;
use opentelemetry::context::{Context, FutureExt as OtelFutureExt};
use opentelemetry_semantic_conventions::attribute::ENDUSER_ID;
use pretty_assertions::assert_eq;
use tokio::sync::{Notify, mpsc};
use utils::scheduler_utils::{
    Backend, BackendScheduler, GatedQueueDb, INSTANCE_NAME, gated_scheduler_on,
    make_base_action_info, scheduler_on, update_eq,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

async fn verify_initial_connection_message(
    worker_id: WorkerId,
    rx: &mut mpsc::Receiver<UpdateForWorker>,
) {
    // The first message names the worker and announces the acknowledgement;
    // the memory property follows each test's own veto setting.
    let msg_for_worker = rx.recv().await.unwrap();
    let Some(update_for_worker::Update::ConnectionResult(ConnectionResult {
        worker_id: sent_worker_id,
        dispatch_ack,
        ..
    })) = msg_for_worker.update
    else {
        panic!("expected a ConnectionResult, got {msg_for_worker:?}");
    };
    assert_eq!(sent_worker_id, String::from(worker_id));
    assert!(dispatch_ack);
}

const NOW_TIME: u64 = 10000;

fn make_system_time(add_time: u64) -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_secs(NOW_TIME + add_time))
        .unwrap()
}

async fn setup_new_worker(
    scheduler: &SimpleScheduler,
    worker_id: WorkerId,
    props: PlatformProperties,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    let (tx, mut rx) = mpsc::channel(64);
    let worker = Worker::new(worker_id.clone(), props, tx, NOW_TIME, 0);
    scheduler
        .add_worker(worker)
        .await
        .err_tip(|| "Failed to add worker")?;
    tokio::task::yield_now().await; // Allow task<->worker matcher to run.
    verify_initial_connection_message(worker_id, &mut rx).await;
    Ok(rx)
}

async fn setup_action(
    scheduler: &SimpleScheduler,
    action_digest: DigestInfo,
    platform_properties: HashMap<String, String>,
    insert_timestamp: SystemTime,
) -> Result<Box<dyn ActionStateResult>, Error> {
    let mut action_info = make_base_action_info(insert_timestamp, action_digest);
    Arc::make_mut(&mut action_info).platform_properties = platform_properties;
    let client_id = OperationId::default();
    let result = scheduler.add_action(client_id, action_info).await;
    tokio::task::yield_now().await; // Allow task<->worker matcher to run.
    result
}

const WORKER_TIMEOUT_S: u64 = 100;

#[nativelink_test]
async fn basic_add_action_with_one_worker_test() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp)
            .await
            .unwrap();

    {
        // Worker should have been sent an execute command.
        let expected_msg_for_worker = UpdateForWorker {
            update: Some(update_for_worker::Update::StartAction(StartExecute {
                request_metadata: None,
                execute_request: Some(ExecuteRequest {
                    instance_name: INSTANCE_NAME.to_string(),
                    action_digest: Some(action_digest.into()),
                    digest_function: digest_function::Value::Sha256.into(),
                    ..Default::default()
                }),
                operation_id: "Unknown Generated internally".to_string(),
                queued_timestamp: Some(insert_timestamp.into()),
                platform: Some(Platform::default()),
                worker_id: worker_id.into(),
            })),
        };
        let msg_for_worker = rx_from_worker.recv().await.unwrap();
        // Operation ID is random so we ignore it.
        assert!(update_eq(expected_msg_for_worker, msg_for_worker, true));
    }
    {
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Executing,
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    Ok(())
}

#[nativelink_test]
async fn scheduler_start_execute_origin_event_includes_resource_hints() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let task_change_notify = Arc::new(Notify::new());
    let (origin_event_tx, mut origin_event_rx) = mpsc::channel(8);
    let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([
                ("cpu_count".to_string(), PropertyType::Minimum),
                ("memory_kb".to_string(), PropertyType::Minimum),
            ])),
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        Some(origin_event_tx),
    );
    let mut rx_from_worker = setup_new_worker(
        &scheduler,
        worker_id.clone(),
        PlatformProperties::new(HashMap::from([
            ("cpu_count".to_string(), PlatformPropertyValue::Minimum(8)),
            (
                "memory_kb".to_string(),
                PlatformPropertyValue::Minimum(16_000_000),
            ),
        ])),
    )
    .await?;

    let action_digest = DigestInfo::new([42u8; 32], 512);
    let insert_timestamp = make_system_time(2);
    let mut action_info = make_base_action_info(insert_timestamp, action_digest);
    Arc::make_mut(&mut action_info).platform_properties = HashMap::from([
        ("cpu_count".to_string(), "2".to_string()),
        ("memory_kb".to_string(), "12_000_000".replace('_', "")),
    ]);
    let request_metadata = RequestMetadata {
        tool_invocation_id: "00000000-0000-0000-0000-000000000001".to_string(),
        target_id: "//pkg:high_mem_test".to_string(),
        action_mnemonic: "TestRunner".to_string(),
        ..Default::default()
    };
    let context = Context::current_with_baggage(vec![
        KeyValue::new(ENDUSER_ID, "dev@example.com"),
        KeyValue::new(
            BAZEL_METADATA_KEY,
            request_metadata_to_baggage(&request_metadata),
        ),
    ]);

    let mut action_listener = scheduler
        .add_action(OperationId::from("client-op"), action_info)
        .with_context(context)
        .await?;
    tokio::task::yield_now().await;
    scheduler.do_try_match_for_test().await?;

    let start_action = match rx_from_worker.recv().await.unwrap().update.unwrap() {
        update_for_worker::Update::StartAction(start_action) => start_action,
        update_for_worker::Update::ConnectionResult(connection_result) => {
            panic!("Unexpected connection result: {connection_result:?}");
        }
        update_for_worker::Update::Disconnect(()) => {
            panic!("Unexpected disconnect");
        }
        event => {
            panic!("Unexpected worker update: {event:?}");
        }
    };
    assert_eq!(start_action.worker_id, "worker_id");
    let start_action_platform = start_action.platform.unwrap();
    assert_eq!(
        start_action_platform.properties,
        vec![
            platform::Property {
                name: "cpu_count".to_string(),
                value: "2".to_string(),
            },
            platform::Property {
                name: "memory_kb".to_string(),
                value: "12000000".to_string(),
            },
        ]
    );

    let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
    assert_eq!(action_state.stage, ActionStage::Executing);

    let scheduler_start_execute_event = origin_event_rx.recv().await.unwrap();
    let scheduler_start_execute_event_id = scheduler_start_execute_event.event_id.clone();
    assert_eq!(scheduler_start_execute_event.identity, "dev@example.com");
    assert_eq!(
        scheduler_start_execute_event
            .bazel_request_metadata
            .unwrap(),
        request_metadata
    );
    let origin_event = scheduler_start_execute_event.event.unwrap().event.unwrap();
    let request_event = match origin_event {
        event::Event::Request(request_event) => request_event,
        event => panic!("Unexpected origin event: {event:?}"),
    };
    let scheduler_start_execute = match request_event.event.unwrap() {
        request_event::Event::SchedulerStartExecute(scheduler_start_execute) => {
            scheduler_start_execute
        }
        event => panic!("Unexpected request event: {event:?}"),
    };
    assert_eq!(scheduler_start_execute.worker_id, "worker_id");
    assert_eq!(
        scheduler_start_execute.platform.unwrap().properties,
        start_action_platform.properties
    );

    worker_scheduler
        .record_action_resource_usage(
            &worker_id,
            &OperationId::from(start_action.operation_id.as_str()),
            ActionResourceUsage {
                peak_memory_kb: 12_345,
                sampled: true,
                ..Default::default()
            },
        )
        .await?;

    let resource_usage_event = origin_event_rx.recv().await.unwrap();
    assert_eq!(
        resource_usage_event.parent_event_id,
        scheduler_start_execute_event_id
    );
    let origin_event = resource_usage_event.event.unwrap().event.unwrap();
    let response_event = match origin_event {
        event::Event::Response(response_event) => response_event,
        event => panic!("Unexpected origin event: {event:?}"),
    };
    let resource_usage = match response_event.event.unwrap() {
        response_event::Event::ActionResourceUsage(resource_usage) => resource_usage,
        event => panic!("Unexpected response event: {event:?}"),
    };
    assert_eq!(resource_usage.operation_id, start_action.operation_id);
    assert_eq!(resource_usage.worker_id, "worker_id");
    assert_eq!(resource_usage.peak_memory_kb, 12_345);
    assert!(resource_usage.sampled);

    Ok(())
}

// A full origin event queue that nothing drains (the event store is slow or
// gone) must not hold a dispatch or a worker's usage report.
#[nativelink_test(start_paused = true)]
async fn origin_events_never_wait_on_a_full_queue() -> Result<(), Error> {
    const WAIT: Duration = Duration::from_secs(5);
    let worker_id = WorkerId("worker_id".to_string());
    let task_change_notify = Arc::new(Notify::new());
    let (origin_event_tx, origin_event_rx) = mpsc::channel(1);
    origin_event_tx.try_send(OriginEvent::default()).unwrap();
    let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        Some(origin_event_tx),
    );
    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;

    // Two dispatches: a first one left waiting on the queue would hold the
    // matching pass, and the second action would never reach the worker.
    let mut operation_ids = Vec::new();
    let mut listeners = Vec::new();
    for digest_byte in [44u8, 45u8] {
        let action_info =
            make_base_action_info(make_system_time(2), DigestInfo::new([digest_byte; 32], 512));
        listeners.push(
            scheduler
                .add_action(
                    OperationId::from(format!("client-op-{digest_byte}")),
                    action_info,
                )
                .await?,
        );
        tokio::task::yield_now().await;
        tokio::time::timeout(WAIT, scheduler.do_try_match_for_test())
            .await
            .expect("the matching pass waited on the origin event queue")?;
        let update = tokio::time::timeout(WAIT, rx_from_worker.recv())
            .await
            .expect("the dispatch waited on the origin event queue");
        match update.unwrap().update.unwrap() {
            update_for_worker::Update::StartAction(start) => {
                operation_ids.push(OperationId::from(start.operation_id.as_str()));
            }
            update => panic!("Unexpected worker update: {update:?}"),
        }
    }

    tokio::time::timeout(
        WAIT,
        worker_scheduler.record_action_resource_usage(
            &worker_id,
            &operation_ids[0],
            ActionResourceUsage {
                peak_memory_kb: 12_345,
                sampled: true,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("the usage report waited on the origin event queue")?;

    // Every event was dropped: the queue still holds only what filled it.
    assert_eq!(origin_event_rx.len(), 1);
    // Held to here so neither client operation looked abandoned.
    drop(listeners);
    Ok(())
}

// A start event that found no room is not published, so its id must not be
// handed to the attempt: the usage event that follows would name a parent
// no reader ever received.
#[nativelink_test(start_paused = true)]
async fn a_dropped_start_event_is_not_named_as_a_parent() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let task_change_notify = Arc::new(Notify::new());
    let (origin_event_tx, mut origin_event_rx) = mpsc::channel(1);
    // The queue is full when the first action is dispatched.
    origin_event_tx
        .try_send(OriginEvent {
            event_id: "filler".to_string(),
            ..Default::default()
        })
        .unwrap();
    let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        Some(origin_event_tx),
    );
    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;

    let mut listeners = Vec::new();
    let mut dispatch = async |digest_byte: u8| -> Result<OperationId, Error> {
        let action_info =
            make_base_action_info(make_system_time(2), DigestInfo::new([digest_byte; 32], 512));
        listeners.push(
            scheduler
                .add_action(
                    OperationId::from(format!("client-op-{digest_byte}")),
                    action_info,
                )
                .await?,
        );
        tokio::task::yield_now().await;
        scheduler.do_try_match_for_test().await?;
        match rx_from_worker.recv().await.unwrap().update.unwrap() {
            update_for_worker::Update::StartAction(start) => {
                Ok(OperationId::from(start.operation_id.as_str()))
            }
            update => panic!("Unexpected worker update: {update:?}"),
        }
    };
    let usage = ActionResourceUsage {
        peak_memory_kb: 12_345,
        sampled: true,
        ..Default::default()
    };

    // Dispatched with no room: the start event is dropped.
    let dropped_start = dispatch(46).await?;
    assert_eq!(origin_event_rx.recv().await.unwrap().event_id, "filler");
    assert!(
        origin_event_rx.try_recv().is_err(),
        "the start event was queued"
    );
    // Its usage event has room, and names no parent.
    worker_scheduler
        .record_action_resource_usage(&worker_id, &dropped_start, usage.clone())
        .await?;
    let orphan = origin_event_rx.recv().await.unwrap();
    assert_eq!(orphan.parent_event_id, "");

    // Dispatched with room: the start event is queued and is the parent.
    let queued_start = dispatch(47).await?;
    let start_event = origin_event_rx.recv().await.unwrap();
    assert!(!start_event.event_id.is_empty());
    worker_scheduler
        .record_action_resource_usage(&worker_id, &queued_start, usage)
        .await?;
    let child = origin_event_rx.recv().await.unwrap();
    assert_eq!(child.parent_event_id, start_event.event_id);
    drop(listeners);
    Ok(())
}

/// Starts one action on a fresh worker with origin events on, and returns
/// the worker scheduler, the operation the worker was told to run, the
/// start event's id, and the event receiver.
async fn start_one_action_with_origin_events() -> Result<
    (
        Arc<SimpleScheduler>,
        Arc<dyn WorkerScheduler>,
        WorkerId,
        OperationId,
        String,
        mpsc::Receiver<OriginEvent>,
        mpsc::Receiver<UpdateForWorker>,
    ),
    Error,
> {
    let worker_id = WorkerId("worker_id".to_string());
    let task_change_notify = Arc::new(Notify::new());
    let (origin_event_tx, mut origin_event_rx) = mpsc::channel(8);
    let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        Some(origin_event_tx),
    );
    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let action_info = make_base_action_info(make_system_time(2), DigestInfo::new([43u8; 32], 512));
    let _listener = scheduler
        .add_action(OperationId::from("client-op"), action_info)
        .await?;
    tokio::task::yield_now().await;
    scheduler.do_try_match_for_test().await?;
    let operation_id = match rx_from_worker.recv().await.unwrap().update.unwrap() {
        update_for_worker::Update::StartAction(start) => {
            OperationId::from(start.operation_id.as_str())
        }
        update => panic!("Unexpected worker update: {update:?}"),
    };
    let start_event_id = origin_event_rx.recv().await.unwrap().event_id;
    Ok((
        scheduler,
        worker_scheduler,
        worker_id,
        operation_id,
        start_event_id,
        origin_event_rx,
        rx_from_worker,
    ))
}

fn attempt_ended(event: OriginEvent) -> ActionAttemptEnded {
    match event.event.unwrap().event.unwrap() {
        event::Event::Response(response) => match response.event.unwrap() {
            response_event::Event::ActionAttemptEnded(ended) => ended,
            other => panic!("Unexpected response event: {other:?}"),
        },
        other => panic!("Unexpected origin event: {other:?}"),
    }
}

// An input fetch the worker reports as past its deadline is published as
// ended for that, as a child of its start event, once the requeue is stored.
#[nativelink_test]
async fn attempt_ended_event_names_an_input_fetch_timeout() -> Result<(), Error> {
    let (_scheduler, worker_scheduler, worker_id, operation_id, start_event_id, mut rx, _w) =
        start_one_action_with_origin_events().await?;
    worker_scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithError(make_err!(
                Code::DeadlineExceeded,
                "ran past its deadline"
            )),
        )
        .await?;
    let event = rx.recv().await.unwrap();
    assert_eq!(event.parent_event_id, start_event_id);
    let ended = attempt_ended(event);
    assert_eq!(ended.reason, i32::from(AttemptEndReason::InputFetchTimeout));
    assert_eq!(ended.operation_id, operation_id.to_string());
    assert_eq!(ended.worker_id, "worker_id");
    assert!(
        ended.detail.contains("ran past its deadline"),
        "{}",
        ended.detail
    );
    Ok(())
}

// The worker hands a missing CAS input back as a FAILED_PRECONDITION result,
// not an error; that result is what names the attempt as missing an input.
#[nativelink_test]
async fn attempt_ended_event_names_a_missing_input() -> Result<(), Error> {
    let (_scheduler, worker_scheduler, worker_id, operation_id, start_event_id, mut rx, _w) =
        start_one_action_with_origin_events().await?;
    worker_scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(ActionResult {
                error: Some(make_err!(
                    Code::FailedPrecondition,
                    "Object not found : {MISSING_INPUT_ERROR_TIP}"
                )),
                ..ActionResult::default()
            })),
        )
        .await?;
    let event = rx.recv().await.unwrap();
    assert_eq!(event.parent_event_id, start_event_id);
    assert_eq!(
        attempt_ended(event).reason,
        i32::from(AttemptEndReason::MissingInput)
    );
    Ok(())
}

// A command past its own timeout comes back as a DEADLINE_EXCEEDED result;
// that is the command's timeout, not the scheduler's sweep.
#[nativelink_test]
async fn attempt_ended_event_names_a_command_timeout() -> Result<(), Error> {
    let (_scheduler, worker_scheduler, worker_id, operation_id, start_event_id, mut rx, _w) =
        start_one_action_with_origin_events().await?;
    worker_scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(ActionResult {
                error: Some(make_err!(Code::DeadlineExceeded, "command timed out")),
                ..ActionResult::default()
            })),
        )
        .await?;
    let event = rx.recv().await.unwrap();
    assert_eq!(event.parent_event_id, start_event_id);
    assert_eq!(
        attempt_ended(event).reason,
        i32::from(AttemptEndReason::CommandTimeout)
    );
    Ok(())
}

// Any other NotFound the worker reports is its own error, not a missing input.
#[nativelink_test]
async fn attempt_ended_event_names_other_not_found_a_worker_error() -> Result<(), Error> {
    let (_scheduler, worker_scheduler, worker_id, operation_id, _start, mut rx, _w) =
        start_one_action_with_origin_events().await?;
    worker_scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithError(make_err!(Code::NotFound, "no such directory")),
        )
        .await?;
    assert_eq!(
        attempt_ended(rx.recv().await.unwrap()).reason,
        i32::from(AttemptEndReason::WorkerError)
    );
    Ok(())
}

// A worker that goes away ends the attempts it held as worker lost.
#[nativelink_test]
async fn attempt_ended_event_names_a_lost_worker() -> Result<(), Error> {
    let (_scheduler, worker_scheduler, worker_id, _operation_id, start_event_id, mut rx, _w) =
        start_one_action_with_origin_events().await?;
    worker_scheduler.remove_worker(&worker_id).await?;
    let event = rx.recv().await.unwrap();
    assert_eq!(event.parent_event_id, start_event_id);
    assert_eq!(
        attempt_ended(event).reason,
        i32::from(AttemptEndReason::WorkerLost)
    );
    Ok(())
}

#[nativelink_test]
async fn bad_worker_match_logging_interval() -> Result<(), Error> {
    let task_change_notify = Arc::new(Notify::new());
    let (_scheduler, _worker_scheduler) = SimpleScheduler::new(
        &SimpleSpec {
            worker_match_logging_interval_s: -2,
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        task_change_notify,
        None,
    );
    assert!(logs_contain(
        "nativelink_scheduler::simple_scheduler: Valid values for worker_match_logging_interval_s are -1, 0, or a positive integer, setting to disabled worker_match_logging_interval_s=-2"
    ));
    Ok(())
}

#[nativelink_test]
async fn client_does_not_receive_update_timeout() -> Result<(), Error> {
    async fn advance_time<T>(duration: Duration, poll_fut: &mut Pin<&mut impl Future<Output = T>>) {
        const STEP_AMOUNT: Duration = Duration::from_millis(100);
        for _ in 0..(duration.as_millis() / STEP_AMOUNT.as_millis()) {
            MockClock::advance(STEP_AMOUNT);
            tokio::task::yield_now().await;
            assert!(poll!(&mut *poll_fut).is_pending());
        }
    }

    MockClock::set_time(Duration::from_secs(NOW_TIME));

    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            worker_timeout_s: WORKER_TIMEOUT_S,
            worker_match_logging_interval_s: 1,
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify.clone(),
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let _rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let mut action_listener = setup_action(
        &scheduler,
        action_digest,
        HashMap::new(),
        make_system_time(1),
    )
    .await
    .unwrap();

    // Trigger a do_try_match to ensure we get a state change.
    scheduler.do_try_match_for_test().await?;
    assert_eq!(
        action_listener.changed().await.unwrap().0.stage,
        ActionStage::Executing
    );

    let changed_fut = action_listener.changed();
    tokio::pin!(changed_fut);

    {
        // No update should have been received yet.
        assert_eq!(poll!(&mut changed_fut).is_ready(), false);
    }
    // Advance our time by just under the timeout.
    advance_time(Duration::from_secs(WORKER_TIMEOUT_S - 1), &mut changed_fut).await;
    {
        // Still no update should have been received yet.
        assert_eq!(poll!(&mut changed_fut).is_ready(), false);
    }
    // Advance it by just over the timeout.
    MockClock::advance(Duration::from_secs(2));
    {
        // Now we should have received a timeout and the action should have been
        // put back in the queue.
        assert_eq!(changed_fut.await.unwrap().0.stage, ActionStage::Queued);
    }

    Ok(())
}

#[nativelink_test]
async fn find_executing_action() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let insert_timestamp = make_system_time(1);
    let action_listener = setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp)
        .await
        .unwrap();

    let client_operation_id = action_listener
        .as_state()
        .await
        .unwrap()
        .0
        .client_operation_id
        .clone();
    // Drop our receiver and look up a new one.
    drop(action_listener);
    let mut action_listener = scheduler
        .filter_operations(OperationFilter {
            client_operation_id: Some(client_operation_id.clone()),
            ..Default::default()
        })
        .await
        .unwrap()
        .next()
        .await
        .expect("Action not found");

    {
        // Worker should have been sent an execute command.
        let expected_msg_for_worker = UpdateForWorker {
            update: Some(update_for_worker::Update::StartAction(StartExecute {
                request_metadata: None,
                execute_request: Some(ExecuteRequest {
                    instance_name: INSTANCE_NAME.to_string(),
                    action_digest: Some(action_digest.into()),
                    digest_function: digest_function::Value::Sha256.into(),
                    ..Default::default()
                }),
                operation_id: "Unknown Generated internally".to_string(),
                queued_timestamp: Some(insert_timestamp.into()),
                platform: Some(Platform::default()),
                worker_id: worker_id.into(),
            })),
        };
        let msg_for_worker = rx_from_worker.recv().await.unwrap();
        // Operation ID is random so we ignore it.
        assert!(update_eq(expected_msg_for_worker, msg_for_worker, true));
    }
    {
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Executing,
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    Ok(())
}

#[nativelink_test]
async fn remove_worker_reschedules_multiple_running_job_test() -> Result<(), Error> {
    let worker_id1 = WorkerId("worker1".to_string());
    let worker_id2 = WorkerId("worker2".to_string());
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            worker_timeout_s: WORKER_TIMEOUT_S,
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest1 = DigestInfo::new([99u8; 32], 512);
    let action_digest2 = DigestInfo::new([88u8; 32], 512);

    let mut rx_from_worker1 = setup_new_worker(
        &scheduler,
        worker_id1.clone(),
        PlatformProperties::default(),
    )
    .await?;
    let insert_timestamp1 = make_system_time(1);
    let mut client1_action_listener = setup_action(
        &scheduler,
        action_digest1,
        HashMap::new(),
        insert_timestamp1,
    )
    .await?;
    let insert_timestamp2 = make_system_time(2);
    let mut client2_action_listener = setup_action(
        &scheduler,
        action_digest2,
        HashMap::new(),
        insert_timestamp2,
    )
    .await?;

    let mut expected_start_execute_for_worker1 = StartExecute {
        request_metadata: None,
        execute_request: Some(ExecuteRequest {
            instance_name: INSTANCE_NAME.to_string(),
            action_digest: Some(action_digest1.into()),
            digest_function: digest_function::Value::Sha256.into(),
            ..Default::default()
        }),
        operation_id: "WILL BE SET BELOW".to_string(),
        queued_timestamp: Some(insert_timestamp1.into()),
        platform: Some(Platform::default()),
        worker_id: worker_id1.to_string(),
    };

    let mut expected_start_execute_for_worker2 = StartExecute {
        request_metadata: None,
        execute_request: Some(ExecuteRequest {
            instance_name: INSTANCE_NAME.to_string(),
            action_digest: Some(action_digest2.into()),
            digest_function: digest_function::Value::Sha256.into(),
            ..Default::default()
        }),
        operation_id: "WILL BE SET BELOW".to_string(),
        queued_timestamp: Some(insert_timestamp2.into()),
        platform: Some(Platform::default()),
        worker_id: worker_id1.to_string(),
    };
    let operation_id1 = {
        // Worker1 should now see first execution request.
        let update_for_worker = rx_from_worker1
            .recv()
            .await
            .expect("Worker terminated stream")
            .update
            .expect("`update` should be set on UpdateForWorker");
        let (operation_id, rx_start_execute) = match update_for_worker {
            update_for_worker::Update::StartAction(start_execute) => (
                OperationId::from(start_execute.operation_id.as_str()),
                start_execute,
            ),
            v => panic!("Expected StartAction, got : {v:?}"),
        };
        expected_start_execute_for_worker1.operation_id = operation_id.to_string();
        assert_eq!(expected_start_execute_for_worker1, rx_start_execute);
        operation_id
    };
    let operation_id2 = {
        // Worker1 should now see second execution request.
        let update_for_worker = rx_from_worker1
            .recv()
            .await
            .expect("Worker terminated stream")
            .update
            .expect("`update` should be set on UpdateForWorker");
        let (operation_id, rx_start_execute) = match update_for_worker {
            update_for_worker::Update::StartAction(start_execute) => (
                OperationId::from(start_execute.operation_id.as_str()),
                start_execute,
            ),
            v => panic!("Expected StartAction, got : {v:?}"),
        };
        expected_start_execute_for_worker2.operation_id = operation_id.to_string();
        assert_eq!(expected_start_execute_for_worker2, rx_start_execute);
        operation_id
    };

    // Add a second worker that can take jobs if the first dies.
    let mut rx_from_worker2 = setup_new_worker(
        &scheduler,
        worker_id2.clone(),
        PlatformProperties::default(),
    )
    .await?;

    {
        let expected_action_stage = ActionStage::Executing;
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) =
            client1_action_listener.changed().await.unwrap();
        // We now know the name of the action so populate it.
        assert_eq!(&action_state.stage, &expected_action_stage);
    }
    {
        let expected_action_stage = ActionStage::Executing;
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) =
            client2_action_listener.changed().await.unwrap();
        // We now know the name of the action so populate it.
        assert_eq!(&action_state.stage, &expected_action_stage);
    }

    // Now remove worker.
    drop(scheduler.remove_worker(&worker_id1).await);
    tokio::task::yield_now().await; // Allow task<->worker matcher to run.

    {
        // Worker1 should have received a disconnect message.
        let msg_for_worker = rx_from_worker1.recv().await.unwrap();
        assert_eq!(
            msg_for_worker,
            UpdateForWorker {
                update: Some(update_for_worker::Update::Disconnect(()))
            }
        );
    }
    {
        let expected_action_stage = ActionStage::Executing;
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) =
            client1_action_listener.changed().await.unwrap();
        // We now know the name of the action so populate it.
        assert_eq!(&action_state.stage, &expected_action_stage);
    }
    {
        let expected_action_stage = ActionStage::Executing;
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) =
            client2_action_listener.changed().await.unwrap();
        // We now know the name of the action so populate it.
        assert_eq!(&action_state.stage, &expected_action_stage);
    }
    {
        // Worker2 should now see execution request.
        let msg_for_worker = rx_from_worker2.recv().await.unwrap();
        expected_start_execute_for_worker1.operation_id = operation_id1.to_string();
        expected_start_execute_for_worker1.worker_id = worker_id2.to_string();
        assert_eq!(
            msg_for_worker,
            UpdateForWorker {
                update: Some(update_for_worker::Update::StartAction(
                    expected_start_execute_for_worker1
                )),
            }
        );
    }
    {
        // Worker2 should now see execution request.
        let msg_for_worker = rx_from_worker2.recv().await.unwrap();
        expected_start_execute_for_worker2.operation_id = operation_id2.to_string();
        expected_start_execute_for_worker2.worker_id = worker_id2.to_string();
        assert_eq!(
            msg_for_worker,
            UpdateForWorker {
                update: Some(update_for_worker::Update::StartAction(
                    expected_start_execute_for_worker2
                )),
            }
        );
    }

    Ok(())
}

#[nativelink_test]
async fn set_drain_worker_pauses_and_resumes_worker_test() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    let _operation_id = {
        // Other tests check full data. We only care if we got StartAction.
        let operation_id = match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(start_execute)) => {
                OperationId::from(start_execute.operation_id)
            }
            v => panic!("Expected StartAction, got : {v:?}"),
        };
        // Other tests check full data. We only care if client thinks we are Executing.
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
        operation_id
    };

    // Set the worker draining.
    scheduler.set_drain_worker(&worker_id, true).await?;
    tokio::task::yield_now().await;

    let action_digest = DigestInfo::new([88u8; 32], 512);
    let insert_timestamp = make_system_time(14);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    {
        // Client should get notification saying it's been queued.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Queued,
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    // Set the worker not draining.
    scheduler.set_drain_worker(&worker_id, false).await?;
    tokio::task::yield_now().await;

    {
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Executing,
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    Ok(())
}

#[nativelink_test]
async fn worker_should_not_queue_if_properties_dont_match_test() -> Result<(), Error> {
    let worker_id1 = WorkerId("worker1".to_string());
    let worker_id2 = WorkerId("worker2".to_string());

    let mut prop_defs = HashMap::new();
    prop_defs.insert("prop".to_string(), PropertyType::Exact);

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(prop_defs),
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);
    let mut platform_properties = HashMap::new();
    platform_properties.insert("prop".to_string(), "1".to_string());
    let mut worker1_properties = PlatformProperties::default();
    worker1_properties.properties.insert(
        "prop".to_string(),
        PlatformPropertyValue::Exact("2".to_string()),
    );

    let mut rx_from_worker1 =
        setup_new_worker(&scheduler, worker_id1, worker1_properties.clone()).await?;
    let insert_timestamp = make_system_time(1);
    let mut action_listener = setup_action(
        &scheduler,
        action_digest,
        platform_properties,
        insert_timestamp,
    )
    .await?;

    {
        // Client should get notification saying it's been queued.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Queued,
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }
    let mut worker2_properties = PlatformProperties::default();
    worker2_properties.properties.insert(
        "prop".to_string(),
        PlatformPropertyValue::Exact("1".to_string()),
    );
    let mut rx_from_worker2 =
        setup_new_worker(&scheduler, worker_id2.clone(), worker2_properties.clone()).await?;
    {
        // Worker should have been sent an execute command.
        let expected_msg_for_worker = UpdateForWorker {
            update: Some(update_for_worker::Update::StartAction(StartExecute {
                request_metadata: None,
                execute_request: Some(ExecuteRequest {
                    instance_name: INSTANCE_NAME.to_string(),
                    action_digest: Some(action_digest.into()),
                    digest_function: digest_function::Value::Sha256.into(),
                    ..Default::default()
                }),
                operation_id: "Unknown Generated internally".to_string(),
                queued_timestamp: Some(insert_timestamp.into()),
                platform: Some((&worker2_properties).into()),
                worker_id: worker_id2.to_string(),
            })),
        };
        let msg_for_worker = rx_from_worker2.recv().await.unwrap();
        assert!(update_eq(expected_msg_for_worker, msg_for_worker, true));
    }
    {
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Executing,
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    // Our first worker should have no updates over this test.
    assert_eq!(
        rx_from_worker1.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );

    Ok(())
}

#[nativelink_test]
async fn cacheable_items_join_same_action_queued_test() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let client_operation_id = OperationId::default();
    let mut expected_action_state = ActionState {
        client_operation_id,
        stage: ActionStage::Queued,
        action_digest,
        last_transition_timestamp: SystemTime::now(),
    };

    let insert_timestamp1 = make_system_time(1);
    let insert_timestamp2 = make_system_time(2);
    let mut client1_action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp1).await?;
    let mut client2_action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp2).await?;

    let (operation_id1, operation_id2) = {
        // Clients should get notification saying it's been queued.
        let (action_state1, _maybe_origin_metadata) =
            client1_action_listener.changed().await.unwrap();
        let (action_state2, _maybe_origin_metadata) =
            client2_action_listener.changed().await.unwrap();
        let operation_id1 = action_state1.client_operation_id.clone();
        let operation_id2 = action_state2.client_operation_id.clone();
        // Name is random so we set force it to be the same.
        expected_action_state.client_operation_id = operation_id1.clone();
        assert_eq!(action_state1.as_ref(), &expected_action_state);
        expected_action_state.client_operation_id = operation_id2.clone();
        assert_eq!(action_state2.as_ref(), &expected_action_state);
        // Both clients should have unique operation ID.
        assert_ne!(
            action_state2.client_operation_id,
            action_state1.client_operation_id
        );
        (operation_id1, operation_id2)
    };

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;

    {
        // Worker should have been sent an execute command.
        let expected_msg_for_worker = UpdateForWorker {
            update: Some(update_for_worker::Update::StartAction(StartExecute {
                request_metadata: None,
                execute_request: Some(ExecuteRequest {
                    instance_name: INSTANCE_NAME.to_string(),
                    action_digest: Some(action_digest.into()),
                    digest_function: digest_function::Value::Sha256.into(),
                    ..Default::default()
                }),
                operation_id: "Unknown Generated internally".to_string(),
                queued_timestamp: Some(insert_timestamp1.into()),
                platform: Some(Platform::default()),
                worker_id: worker_id.into(),
            })),
        };
        let msg_for_worker = rx_from_worker.recv().await.unwrap();
        // Operation ID is random so we ignore it.
        assert!(update_eq(expected_msg_for_worker, msg_for_worker, true));
    }

    // Action should now be executing.
    expected_action_state.stage = ActionStage::Executing;
    expected_action_state.last_transition_timestamp = SystemTime::now();
    {
        // Both client1 and client2 should be receiving the same updates.
        // Most importantly the `name` (which is random) will be the same.
        expected_action_state.client_operation_id = operation_id1.clone();
        assert_eq!(
            client1_action_listener.changed().await.unwrap().0.as_ref(),
            &expected_action_state
        );
        expected_action_state.client_operation_id = operation_id2.clone();
        assert_eq!(
            client2_action_listener.changed().await.unwrap().0.as_ref(),
            &expected_action_state
        );
    }

    {
        // Now if another action is requested it should also join with executing action.
        let insert_timestamp3 = make_system_time(2);
        let mut client3_action_listener =
            setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp3).await?;
        let (action_state, _maybe_origin_metadata) =
            client3_action_listener.changed().await.unwrap();
        expected_action_state.client_operation_id = action_state.client_operation_id.clone();
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    Ok(())
}

#[nativelink_test]
async fn overlapping_invocations_use_separate_workers() -> Result<(), Error> {
    let notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(0, &notify, MockInstantWrapped::default),
        || async {},
        notify,
        MockInstantWrapped::default,
        None,
    );
    utils::scheduler_utils::verify_overlapping_invocations(&scheduler).await
}

#[nativelink_test]
async fn worker_disconnects_does_not_schedule_for_execution_test() -> Result<(), Error> {
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let worker_id = WorkerId("worker_id".to_string());
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;

    // Now act like the worker disconnected.
    drop(rx_from_worker);

    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;
    {
        // Client should get notification saying it's being queued not executed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Queued,
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    Ok(())
}

// TODO(palfrey) These should be gneralized and expanded for more tests.
struct MockAwaitedActionSubscriber {}
impl AwaitedActionSubscriber for MockAwaitedActionSubscriber {
    async fn changed(&mut self) -> Result<AwaitedAction, Error> {
        unreachable!();
    }

    fn borrow(&self) -> impl Future<Output = Result<AwaitedAction, Error>> {
        std::future::ready(Ok(AwaitedAction::new(
            OperationId::default(),
            make_base_action_info(SystemTime::UNIX_EPOCH, DigestInfo::zero_digest()),
            MockSystemTime::now().into(),
        )))
    }
}

struct TxMockSenders {
    get_awaited_action_by_id:
        mpsc::UnboundedSender<Result<Option<MockAwaitedActionSubscriber>, Error>>,
    get_by_operation_id: mpsc::UnboundedSender<Result<Option<MockAwaitedActionSubscriber>, Error>>,
    get_range_of_actions: mpsc::UnboundedSender<Vec<Result<MockAwaitedActionSubscriber, Error>>>,
    update_awaited_action: mpsc::UnboundedSender<Result<(), Error>>,
}

#[derive(MetricsComponent)]
struct RxMockAwaitedAction {
    get_awaited_action_by_id:
        Mutex<mpsc::UnboundedReceiver<Result<Option<MockAwaitedActionSubscriber>, Error>>>,
    get_by_operation_id:
        Mutex<mpsc::UnboundedReceiver<Result<Option<MockAwaitedActionSubscriber>, Error>>>,
    get_range_of_actions:
        Mutex<mpsc::UnboundedReceiver<Vec<Result<MockAwaitedActionSubscriber, Error>>>>,
    update_awaited_action: Mutex<mpsc::UnboundedReceiver<Result<(), Error>>>,
}
impl RxMockAwaitedAction {
    fn new() -> (TxMockSenders, Self) {
        let (tx_get_awaited_action_by_id, rx_get_awaited_action_by_id) = mpsc::unbounded_channel();
        let (tx_get_by_operation_id, rx_get_by_operation_id) = mpsc::unbounded_channel();
        let (tx_get_range_of_actions, rx_get_range_of_actions) = mpsc::unbounded_channel();
        let (tx_update_awaited_action, rx_update_awaited_action) = mpsc::unbounded_channel();
        (
            TxMockSenders {
                get_awaited_action_by_id: tx_get_awaited_action_by_id,
                get_by_operation_id: tx_get_by_operation_id,
                get_range_of_actions: tx_get_range_of_actions,
                update_awaited_action: tx_update_awaited_action,
            },
            Self {
                get_awaited_action_by_id: Mutex::new(rx_get_awaited_action_by_id),
                get_by_operation_id: Mutex::new(rx_get_by_operation_id),
                get_range_of_actions: Mutex::new(rx_get_range_of_actions),
                update_awaited_action: Mutex::new(rx_update_awaited_action),
            },
        )
    }
}
impl AwaitedActionDb for RxMockAwaitedAction {
    type Subscriber = MockAwaitedActionSubscriber;

    async fn get_awaited_action_by_id(
        &self,
        _client_operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        let mut rx_get_awaited_action_by_id = self.get_awaited_action_by_id.lock().await;
        rx_get_awaited_action_by_id
            .try_recv()
            .expect("Could not receive msg in mpsc")
    }

    fn get_all_awaited_actions(
        &self,
    ) -> impl Future<Output = Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error>>
    {
        std::future::ready(Ok(futures::stream::empty()))
    }

    async fn get_by_operation_id(
        &self,
        _operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        let mut rx_get_by_operation_id = self.get_by_operation_id.lock().await;
        rx_get_by_operation_id
            .try_recv()
            .expect("Could not receive msg in mpsc")
    }

    async fn get_range_of_actions(
        &self,
        _state: SortedAwaitedActionState,
        _start: Bound<SortedAwaitedAction>,
        _end: Bound<SortedAwaitedAction>,
        _desc: bool,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        let mut rx_get_range_of_actions = self.get_range_of_actions.lock().await;
        let items = rx_get_range_of_actions
            .try_recv()
            .expect("Could not receive msg in mpsc");
        Ok(futures::stream::iter(items))
    }

    async fn update_awaited_action(&self, _new_awaited_action: AwaitedAction) -> Result<(), Error> {
        let mut rx_update_awaited_action = self.update_awaited_action.lock().await;
        rx_update_awaited_action
            .try_recv()
            .expect("Could not receive msg in mpsc")
    }

    async fn add_action(
        &self,
        _client_operation_id: OperationId,
        _action_info: Arc<ActionInfo>,
        _no_event_action_timeout: Duration,
    ) -> Result<Self::Subscriber, Error> {
        unreachable!();
    }
}

#[nativelink_test]
async fn matching_engine_fails_sends_abort() -> Result<(), Error> {
    {
        let task_change_notify = Arc::new(Notify::new());
        let (senders, awaited_action) = RxMockAwaitedAction::new();

        let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
            &SimpleSpec::default(),
            awaited_action,
            || async move {},
            task_change_notify,
            MockInstantWrapped::default,
            None,
        );
        // Initial worker calls do_try_match, so send it no items.
        senders.get_range_of_actions.send(vec![]).unwrap();
        let _worker_rx = setup_new_worker(
            &scheduler,
            WorkerId("worker_id".to_string()),
            PlatformProperties::default(),
        )
        .await
        .unwrap();

        senders
            .get_awaited_action_by_id
            .send(Ok(Some(MockAwaitedActionSubscriber {})))
            .unwrap();
        senders
            .get_by_operation_id
            .send(Ok(Some(MockAwaitedActionSubscriber {})))
            .unwrap();
        // This one gets called twice because of Abort triggers retry, just return item not exist on retry.
        senders.get_by_operation_id.send(Ok(None)).unwrap();
        senders
            .get_range_of_actions
            .send(vec![Ok(MockAwaitedActionSubscriber {})])
            .unwrap();
        senders
            .update_awaited_action
            .send(Err(make_err!(
                Code::Aborted,
                "This means data version did not match."
            )))
            .unwrap();

        assert_eq!(scheduler.do_try_match_for_test().await, Ok(()));
    }
    {
        let task_change_notify = Arc::new(Notify::new());
        let (senders, awaited_action) = RxMockAwaitedAction::new();

        let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
            &SimpleSpec::default(),
            awaited_action,
            || async move {},
            task_change_notify,
            MockInstantWrapped::default,
            None,
        );
        // senders.tx_get_awaited_action_by_id.send(Ok(None)).unwrap();
        senders.get_range_of_actions.send(vec![]).unwrap();
        let _worker_rx = setup_new_worker(
            &scheduler,
            WorkerId("worker_id".to_string()),
            PlatformProperties::default(),
        )
        .await
        .unwrap();

        senders
            .get_awaited_action_by_id
            .send(Ok(Some(MockAwaitedActionSubscriber {})))
            .unwrap();
        senders
            .get_by_operation_id
            .send(Ok(Some(MockAwaitedActionSubscriber {})))
            .unwrap();
        senders
            .get_range_of_actions
            .send(vec![Ok(MockAwaitedActionSubscriber {})])
            .unwrap();
        senders
            .update_awaited_action
            .send(Err(make_err!(
                Code::Internal,
                "This means an internal error happened."
            )))
            .unwrap();

        assert_eq!(
            scheduler.do_try_match_for_test().await.unwrap_err().code,
            Code::Internal
        );
    }

    Ok(())
}

#[nativelink_test]
async fn worker_timesout_reschedules_running_job_test() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));

    let worker_id1 = WorkerId("worker1".to_string());
    let worker_id2 = WorkerId("worker2".to_string());
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            worker_timeout_s: WORKER_TIMEOUT_S,
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    // Note: This needs to stay in scope or a disconnect will trigger.
    let mut rx_from_worker1 = setup_new_worker(
        &scheduler,
        worker_id1.clone(),
        PlatformProperties::default(),
    )
    .await?;
    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    // Note: This needs to stay in scope or a disconnect will trigger.
    let mut rx_from_worker2 = setup_new_worker(
        &scheduler,
        worker_id2.clone(),
        PlatformProperties::default(),
    )
    .await?;

    let mut start_execute = StartExecute {
        request_metadata: None,
        execute_request: Some(ExecuteRequest {
            instance_name: INSTANCE_NAME.to_string(),
            action_digest: Some(action_digest.into()),
            digest_function: digest_function::Value::Sha256.into(),
            ..Default::default()
        }),
        operation_id: "UNKNOWN HERE, WE WILL SET IT LATER".to_string(),
        queued_timestamp: Some(insert_timestamp.into()),
        platform: Some(Platform::default()),
        worker_id: worker_id1.to_string(),
    };

    {
        // Worker1 should now see execution request.
        let msg_for_worker = rx_from_worker1.recv().await.unwrap();
        let operation_id = if let update_for_worker::Update::StartAction(start_execute) =
            msg_for_worker.update.as_ref().unwrap()
        {
            start_execute.operation_id.clone()
        } else {
            panic!("Expected StartAction, got : {msg_for_worker:?}");
        };
        start_execute.operation_id.clone_from(&operation_id);
        assert_eq!(
            msg_for_worker,
            UpdateForWorker {
                update: Some(update_for_worker::Update::StartAction(
                    start_execute.clone()
                )),
            }
        );
    }

    {
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        assert_eq!(
            action_state.as_ref(),
            &ActionState {
                client_operation_id: action_state.client_operation_id.clone(),
                stage: ActionStage::Executing,
                action_digest: action_state.action_digest,
                last_transition_timestamp: SystemTime::now(),
            }
        );
    }

    // Keep worker 2 alive.
    scheduler
        .worker_keep_alive_received(&worker_id2, NOW_TIME + WORKER_TIMEOUT_S, None)
        .await?;
    // This should remove worker 1 (the one executing our job).
    scheduler
        .remove_timedout_workers(NOW_TIME + WORKER_TIMEOUT_S)
        .await?;
    tokio::task::yield_now().await; // Allow task<->worker matcher to run.

    {
        // Worker1 should have received a disconnect message.
        let msg_for_worker = rx_from_worker1.recv().await.unwrap();
        assert_eq!(
            msg_for_worker,
            UpdateForWorker {
                update: Some(update_for_worker::Update::Disconnect(()))
            }
        );
    }
    {
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        assert_eq!(
            action_state.as_ref(),
            &ActionState {
                client_operation_id: action_state.client_operation_id.clone(),
                stage: ActionStage::Executing,
                action_digest: action_state.action_digest,
                last_transition_timestamp: SystemTime::now(),
            }
        );
    }
    {
        start_execute.worker_id = worker_id2.to_string();
        // Worker2 should now see execution request.
        let msg_for_worker = rx_from_worker2.recv().await.unwrap();
        assert_eq!(
            msg_for_worker,
            UpdateForWorker {
                update: Some(update_for_worker::Update::StartAction(start_execute)),
            }
        );
    }

    Ok(())
}

#[nativelink_test]
async fn update_action_sends_completed_result_to_client_test() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    let operation_id = {
        // Other tests check full data. We only care if we got StartAction.
        match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(start_execute)) => {
                // Other tests check full data. We only care if client thinks we are Executing.
                assert_eq!(
                    action_listener.changed().await.unwrap().0.stage,
                    ActionStage::Executing
                );
                start_execute.operation_id
            }
            v => panic!("Expected StartAction, got : {v:?}"),
        }
    };

    let action_result = ActionResult {
        output_files: vec![FileInfo {
            name_or_path: NameOrPath::Name("hello".to_string()),
            digest: DigestInfo::new([5u8; 32], 18),
            is_executable: true,
        }],
        output_folders: vec![DirectoryInfo {
            path: "123".to_string(),
            tree_digest: DigestInfo::new([9u8; 32], 100),
        }],
        output_file_symlinks: vec![SymlinkInfo {
            name_or_path: NameOrPath::Name("foo".to_string()),
            target: "bar".to_string(),
        }],
        output_directory_symlinks: vec![SymlinkInfo {
            name_or_path: NameOrPath::Name("foo2".to_string()),
            target: "bar2".to_string(),
        }],
        exit_code: 0,
        stdout_digest: DigestInfo::new([6u8; 32], 19),
        stderr_digest: DigestInfo::new([7u8; 32], 20),
        execution_metadata: ExecutionMetadata {
            worker: worker_id.to_string(),
            queued_timestamp: make_system_time(5),
            worker_start_timestamp: make_system_time(6),
            worker_completed_timestamp: make_system_time(7),
            input_fetch_start_timestamp: make_system_time(8),
            input_fetch_completed_timestamp: make_system_time(9),
            execution_start_timestamp: make_system_time(10),
            execution_completed_timestamp: make_system_time(11),
            output_upload_start_timestamp: make_system_time(12),
            output_upload_completed_timestamp: make_system_time(13),
        },
        server_logs: HashMap::default(),
        error: None,
        message: String::new(),
    };
    scheduler
        .update_action(
            &worker_id,
            &OperationId::from(operation_id),
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                action_result.clone(),
            )),
        )
        .await?;

    {
        // Client should get notification saying it has been completed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Completed(action_result),
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    Ok(())
}

#[nativelink_test]
async fn update_action_sends_completed_result_after_disconnect() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let insert_timestamp = make_system_time(1);
    let action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    let client_id = action_listener
        .as_state()
        .await
        .unwrap()
        .0
        .client_operation_id
        .clone();

    // Drop our receiver and don't reconnect until completed.
    drop(action_listener);

    let operation_id = {
        // Other tests check full data. We only care if we got StartAction.
        let operation_id = match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(exec)) => exec.operation_id,
            v => panic!("Expected StartAction, got : {v:?}"),
        };
        // Other tests check full data. We only care if client thinks we are Executing.
        OperationId::from(operation_id)
    };

    let action_result = ActionResult {
        output_files: vec![FileInfo {
            name_or_path: NameOrPath::Name("hello".to_string()),
            digest: DigestInfo::new([5u8; 32], 18),
            is_executable: true,
        }],
        output_folders: vec![DirectoryInfo {
            path: "123".to_string(),
            tree_digest: DigestInfo::new([9u8; 32], 100),
        }],
        output_file_symlinks: vec![SymlinkInfo {
            name_or_path: NameOrPath::Name("foo".to_string()),
            target: "bar".to_string(),
        }],
        output_directory_symlinks: vec![SymlinkInfo {
            name_or_path: NameOrPath::Name("foo2".to_string()),
            target: "bar2".to_string(),
        }],
        exit_code: 0,
        stdout_digest: DigestInfo::new([6u8; 32], 19),
        stderr_digest: DigestInfo::new([7u8; 32], 20),
        execution_metadata: ExecutionMetadata {
            worker: worker_id.to_string(),
            queued_timestamp: make_system_time(5),
            worker_start_timestamp: make_system_time(6),
            worker_completed_timestamp: make_system_time(7),
            input_fetch_start_timestamp: make_system_time(8),
            input_fetch_completed_timestamp: make_system_time(9),
            execution_start_timestamp: make_system_time(10),
            execution_completed_timestamp: make_system_time(11),
            output_upload_start_timestamp: make_system_time(12),
            output_upload_completed_timestamp: make_system_time(13),
        },
        server_logs: HashMap::default(),
        error: None,
        message: String::new(),
    };
    scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                action_result.clone(),
            )),
        )
        .await?;

    // Now look up a channel after the action has completed.
    let mut action_listener = scheduler
        .filter_operations(OperationFilter {
            client_operation_id: Some(client_id.clone()),
            ..Default::default()
        })
        .await
        .unwrap()
        .next()
        .await
        .expect("Action not found");
    {
        // Client should get notification saying it has been completed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Completed(action_result),
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    Ok(())
}

#[nativelink_test]
async fn update_action_with_wrong_worker_id_errors_test() -> Result<(), Error> {
    let good_worker_id = WorkerId("good_worker_id".to_string());
    let rogue_worker_id = WorkerId("rogue_worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker = setup_new_worker(
        &scheduler,
        good_worker_id.clone(),
        PlatformProperties::default(),
    )
    .await?;
    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    {
        // Other tests check full data. We only care if we got StartAction.
        match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(_)) => { /* Success */ }
            v => panic!("Expected StartAction, got : {v:?}"),
        }
        // Other tests check full data. We only care if client thinks we are Executing.
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
    }
    drop(
        setup_new_worker(
            &scheduler,
            rogue_worker_id.clone(),
            PlatformProperties::default(),
        )
        .await?,
    );

    let action_result = ActionResult {
        output_files: Vec::default(),
        output_folders: Vec::default(),
        output_file_symlinks: Vec::default(),
        output_directory_symlinks: Vec::default(),
        exit_code: 0,
        stdout_digest: DigestInfo::new([6u8; 32], 19),
        stderr_digest: DigestInfo::new([7u8; 32], 20),
        execution_metadata: ExecutionMetadata {
            worker: good_worker_id.to_string(),
            queued_timestamp: make_system_time(5),
            worker_start_timestamp: make_system_time(6),
            worker_completed_timestamp: make_system_time(7),
            input_fetch_start_timestamp: make_system_time(8),
            input_fetch_completed_timestamp: make_system_time(9),
            execution_start_timestamp: make_system_time(10),
            execution_completed_timestamp: make_system_time(11),
            output_upload_start_timestamp: make_system_time(12),
            output_upload_completed_timestamp: make_system_time(13),
        },
        server_logs: HashMap::default(),
        error: None,
        message: String::new(),
    };
    let update_action_result = scheduler
        .update_action(
            &rogue_worker_id,
            &OperationId::default(),
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                action_result.clone(),
            )),
        )
        .await;

    {
        const EXPECTED_ERR: &str = "should not be running on worker";
        // Our request should have sent an error back.
        assert!(
            update_action_result.is_err(),
            "Expected error, got: {update_action_result:?}",
        );
        let err = update_action_result.unwrap_err();
        assert!(
            err.to_string().contains(EXPECTED_ERR),
            "Error should contain '{EXPECTED_ERR}', got: {err:?}",
        );
    }
    {
        // Ensure client did not get notified.
        assert_eq!(
            poll!(action_listener.changed()),
            Poll::Pending,
            "Client should not have been notified of event"
        );
    }
    // The stale result is refused, but the worker stays: evicting it would
    // requeue everything else it holds for one late message.
    worker_scheduler
        .set_drain_worker(&rogue_worker_id, false)
        .await
        .expect("worker reporting a stale result must still be in the pool");

    Ok(())
}

#[nativelink_test]
async fn does_not_crash_if_operation_joined_then_relaunched() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let client_operation_id = OperationId::default();
    let mut expected_action_state = ActionState {
        client_operation_id,
        stage: ActionStage::Executing,
        action_digest,
        last_transition_timestamp: SystemTime::now(),
    };

    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp)
            .await
            .unwrap();
    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default())
            .await
            .unwrap();

    let operation_id = {
        // Worker should have been sent an execute command.
        let expected_msg_for_worker = UpdateForWorker {
            update: Some(update_for_worker::Update::StartAction(StartExecute {
                request_metadata: None,
                execute_request: Some(ExecuteRequest {
                    instance_name: INSTANCE_NAME.to_string(),
                    action_digest: Some(action_digest.into()),
                    digest_function: digest_function::Value::Sha256.into(),
                    ..Default::default()
                }),
                operation_id: "Unknown Generated internally".to_string(),
                queued_timestamp: Some(insert_timestamp.into()),
                platform: Some(Platform::default()),
                worker_id: worker_id.clone().into(),
            })),
        };
        let msg_for_worker = rx_from_worker.recv().await.unwrap();
        // Operation ID is random so we ignore it.
        assert!(update_eq(
            expected_msg_for_worker,
            msg_for_worker.clone(),
            true
        ));
        match msg_for_worker.update.unwrap() {
            update_for_worker::Update::StartAction(start_execute) => {
                OperationId::from(start_execute.operation_id)
            }
            v => panic!("Expected StartAction, got : {v:?}"),
        }
    };

    {
        // Client should get notification saying it's being executed.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        // We now know the name of the action so populate it.
        expected_action_state.client_operation_id = action_state.client_operation_id.clone();
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    let action_result = ActionResult {
        output_files: Vec::default(),
        output_folders: Vec::default(),
        output_directory_symlinks: Vec::default(),
        output_file_symlinks: Vec::default(),
        exit_code: Default::default(),
        stdout_digest: DigestInfo::new([1u8; 32], 512),
        stderr_digest: DigestInfo::new([2u8; 32], 512),
        execution_metadata: ExecutionMetadata {
            worker: String::new(),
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
    };

    scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                action_result.clone(),
            )),
        )
        .await
        .unwrap();

    {
        // Action should now be executing.
        expected_action_state.stage = ActionStage::Completed(action_result.clone());
        expected_action_state.last_transition_timestamp = SystemTime::now();
        assert_eq!(
            action_listener.changed().await.unwrap().0.as_ref(),
            &expected_action_state
        );
    }

    // Now we need to ensure that if we schedule another execution of the same job it doesn't
    // fail.

    {
        let insert_timestamp = make_system_time(1);
        let mut action_listener =
            setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp)
                .await
                .unwrap();
        // We didn't disconnect our worker, so it will have scheduled it to the worker.
        expected_action_state.stage = ActionStage::Executing;
        expected_action_state.last_transition_timestamp = SystemTime::now();
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        // The name of the action changed (since it's a new action), so update it.
        expected_action_state.client_operation_id = action_state.client_operation_id.clone();
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    Ok(())
}

/// A worker's `ExecuteComplete` (process exited, upload still running) must
/// not release the action's `Minimum` budget: the action is still resident and
/// at its memory peak. Only the final result frees the capacity.
#[nativelink_test]
async fn execution_complete_keeps_platform_properties_reserved() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let mut supported_props = HashMap::new();
    supported_props.insert("prop1".to_string(), PropertyType::Minimum);
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(supported_props),
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let mut properties = HashMap::new();
    properties.insert("prop1".to_string(), PlatformPropertyValue::Minimum(1));
    let platform_properties = PlatformProperties {
        properties: properties.clone(),
    };
    let action_props: HashMap<String, String> = properties
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().into_owned()))
        .collect();
    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), platform_properties.clone())
            .await
            .unwrap();
    let mut client1_action_listener = setup_action(
        &scheduler,
        DigestInfo::new([11u8; 32], 512),
        action_props.clone(),
        make_system_time(1),
    )
    .await
    .unwrap();
    let mut client2_action_listener = setup_action(
        &scheduler,
        DigestInfo::new([99u8; 32], 512),
        action_props,
        make_system_time(1),
    )
    .await
    .unwrap();
    let operation_id1 = match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(start_execute)) => {
            OperationId::from(start_execute.operation_id)
        }
        v => panic!("Expected StartAction, got : {v:?}"),
    };
    {
        let (state_1, _) = client1_action_listener.changed().await.unwrap();
        let (state_2, _) = client2_action_listener.changed().await.unwrap();
        assert_eq!(state_1.stage, ActionStage::Executing);
        assert_eq!(state_2.stage, ActionStage::Queued);
    }

    // The worker reports the process finished; the upload is still ahead.
    scheduler
        .update_action(
            &worker_id,
            &operation_id1,
            UpdateOperationType::ExecutionComplete,
        )
        .await
        .unwrap();
    tokio::task::yield_now().await; // Let a matching pass run if one was notified.

    // The worker's one unit of `prop1` is still held, so the second action
    // must not have been dispatched.
    assert!(
        rx_from_worker.try_recv().is_err(),
        "second action was dispatched while the first was still uploading"
    );

    // The final result releases the budget and the second action goes out.
    let action_result = ActionResult {
        output_files: Vec::default(),
        output_folders: Vec::default(),
        output_file_symlinks: Vec::default(),
        output_directory_symlinks: Vec::default(),
        exit_code: 0,
        stdout_digest: DigestInfo::new([6u8; 32], 19),
        stderr_digest: DigestInfo::new([7u8; 32], 20),
        execution_metadata: ExecutionMetadata {
            worker: worker_id.to_string(),
            queued_timestamp: make_system_time(5),
            worker_start_timestamp: make_system_time(6),
            worker_completed_timestamp: make_system_time(7),
            input_fetch_start_timestamp: make_system_time(8),
            input_fetch_completed_timestamp: make_system_time(9),
            execution_start_timestamp: make_system_time(10),
            execution_completed_timestamp: make_system_time(11),
            output_upload_start_timestamp: make_system_time(12),
            output_upload_completed_timestamp: make_system_time(13),
        },
        server_logs: HashMap::default(),
        error: None,
        message: String::new(),
    };
    scheduler
        .update_action(
            &worker_id,
            &operation_id1,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(action_result)),
        )
        .await
        .unwrap();
    match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(_)) => {}
        v => panic!("Expected StartAction for the second action, got : {v:?}"),
    }
    let (state_2, _) = client2_action_listener.changed().await.unwrap();
    assert_eq!(state_2.stage, ActionStage::Executing);
    Ok(())
}

/// This tests to ensure that platform property restrictions allow jobs to continue to run after
/// a job finished on a specific worker (eg: restore platform properties).
#[nativelink_test]
async fn run_two_jobs_on_same_worker_with_platform_properties_restrictions() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let mut supported_props = HashMap::new();
    supported_props.insert("prop1".to_string(), PropertyType::Minimum);
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(supported_props),
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest1 = DigestInfo::new([11u8; 32], 512);
    let action_digest2 = DigestInfo::new([99u8; 32], 512);

    let mut properties = HashMap::new();
    properties.insert("prop1".to_string(), PlatformPropertyValue::Minimum(1));
    let platform_properties = PlatformProperties {
        properties: properties.clone(),
    };
    let action_props: HashMap<String, String> = properties
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().into_owned()))
        .collect();
    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), platform_properties.clone())
            .await
            .unwrap();
    let insert_timestamp1 = make_system_time(1);
    let mut client1_action_listener = setup_action(
        &scheduler,
        action_digest1,
        action_props.clone(),
        insert_timestamp1,
    )
    .await
    .unwrap();
    let insert_timestamp2 = make_system_time(1);
    let mut client2_action_listener =
        setup_action(&scheduler, action_digest2, action_props, insert_timestamp2)
            .await
            .unwrap();

    let operation_id1 = match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(start_execute)) => {
            OperationId::from(start_execute.operation_id)
        }
        v => panic!("Expected StartAction, got : {v:?}"),
    };
    {
        let (state_1, _maybe_origin_metadata) = client1_action_listener.changed().await.unwrap();
        let (state_2, _maybe_origin_metadata) = client2_action_listener.changed().await.unwrap();
        // First client should be in an Executing state.
        assert_eq!(state_1.stage, ActionStage::Executing);
        // Second client should be in a queued state.
        assert_eq!(state_2.stage, ActionStage::Queued);
    }

    let action_result = ActionResult {
        output_files: Vec::default(),
        output_folders: Vec::default(),
        output_file_symlinks: Vec::default(),
        output_directory_symlinks: Vec::default(),
        exit_code: 0,
        stdout_digest: DigestInfo::new([6u8; 32], 19),
        stderr_digest: DigestInfo::new([7u8; 32], 20),
        execution_metadata: ExecutionMetadata {
            worker: worker_id.to_string(),
            queued_timestamp: make_system_time(5),
            worker_start_timestamp: make_system_time(6),
            worker_completed_timestamp: make_system_time(7),
            input_fetch_start_timestamp: make_system_time(8),
            input_fetch_completed_timestamp: make_system_time(9),
            execution_start_timestamp: make_system_time(10),
            execution_completed_timestamp: make_system_time(11),
            output_upload_start_timestamp: make_system_time(12),
            output_upload_completed_timestamp: make_system_time(13),
        },
        server_logs: HashMap::default(),
        error: None,
        message: String::new(),
    };

    // Tell scheduler our first task is completed.
    scheduler
        .update_action(
            &worker_id,
            &operation_id1,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                action_result.clone(),
            )),
        )
        .await
        .unwrap();

    {
        // First action should now be completed.
        let (action_state, _maybe_origin_metadata) =
            client1_action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Completed(action_result.clone()),
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    // At this stage it should have added back any platform_properties and the next
    // task should be executing on the same worker.

    let operation_id2 = {
        // Our second client should now executing.
        let operation_id = match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(start_execute)) => {
                OperationId::from(start_execute.operation_id)
            }
            v => panic!("Expected StartAction, got : {v:?}"),
        };
        // Other tests check full data. We only care if client thinks we are Executing.
        assert_eq!(
            client2_action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
        operation_id
    };

    // Tell scheduler our second task is completed.
    scheduler
        .update_action(
            &worker_id,
            &operation_id2,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                action_result.clone(),
            )),
        )
        .await
        .unwrap();

    {
        // Our second client should be notified it completed.
        let (action_state, _maybe_origin_metadata) =
            client2_action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Completed(action_result.clone()),
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    Ok(())
}

/// This tests that actions are performed in the order they were queued.
#[nativelink_test]
async fn run_jobs_in_the_order_they_were_queued() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let mut supported_props = HashMap::new();
    supported_props.insert("prop1".to_string(), PropertyType::Minimum);
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(supported_props),
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest1 = DigestInfo::new([11u8; 32], 512);
    let action_digest2 = DigestInfo::new([99u8; 32], 512);

    // Use property to restrict the worker to a single action at a time.
    let mut properties = HashMap::new();
    properties.insert("prop1".to_string(), PlatformPropertyValue::Minimum(1));
    let action_props: HashMap<String, String> = properties
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().into_owned()))
        .collect();
    let platform_properties = PlatformProperties { properties };
    // This is queued after the next one (even though it's placed in the map
    // first), so it should execute second.
    let insert_timestamp2 = make_system_time(2);
    let mut client2_action_listener = setup_action(
        &scheduler,
        action_digest2,
        action_props.clone(),
        insert_timestamp2,
    )
    .await?;
    let insert_timestamp1 = make_system_time(1);
    let mut client1_action_listener =
        setup_action(&scheduler, action_digest1, action_props, insert_timestamp1).await?;

    // Add the worker after the queue has been set up.
    let mut rx_from_worker = setup_new_worker(&scheduler, worker_id, platform_properties).await?;

    match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(_)) => { /* Success */ }
        v => panic!("Expected StartAction, got : {v:?}"),
    }
    {
        // First client should be in an Executing state.
        assert_eq!(
            client1_action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
        // Second client should be in a queued state.
        assert_eq!(
            client2_action_listener.changed().await.unwrap().0.stage,
            ActionStage::Queued
        );
    }

    Ok(())
}

#[nativelink_test]
async fn worker_retries_on_internal_error_and_fails_test() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            max_job_retries: 1,
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    let operation_id = {
        // Other tests check full data. We only care if we got StartAction.
        let operation_id = match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(exec)) => exec.operation_id,
            v => panic!("Expected StartAction, got : {v:?}"),
        };
        // Other tests check full data. We only care if client thinks we are Executing.
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
        OperationId::from(operation_id.as_str())
    };

    drop(
        scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithError(make_err!(Code::Internal, "Some error")),
            )
            .await,
    );

    {
        // Client should get notification saying it has been queued again.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Queued,
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        assert_eq!(action_state.as_ref(), &expected_action_state);
    }

    // Now connect a new worker and it should pickup the action.
    // The retry keeps off the worker that failed it until the grace
    // passes (RFC-0017); the worker here comes back under the same id.
    MockClock::advance(AVOID_FALLBACK_AFTER + Duration::from_secs(1));
    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    {
        // Other tests check full data. We only care if we got StartAction.
        match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(_)) => { /* Success */ }
            v => panic!("Expected StartAction, got : {v:?}"),
        }
        // Other tests check full data. We only care if client thinks we are Executing.
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
    }

    let err = make_err!(Code::Internal, "Some error");
    // Send internal error from worker again.
    drop(
        scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithError(err.clone()),
            )
            .await,
    );

    {
        // Client should get notification saying it has been queued again.
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let expected_action_state = ActionState {
            // Name is a random string, so we ignore it and just make it the same.
            client_operation_id: action_state.client_operation_id.clone(),
            stage: ActionStage::Completed(ActionResult {
                output_files: Vec::default(),
                output_folders: Vec::default(),
                output_file_symlinks: Vec::default(),
                output_directory_symlinks: Vec::default(),
                exit_code: INTERNAL_ERROR_EXIT_CODE,
                stdout_digest: DigestInfo::zero_digest(),
                stderr_digest: DigestInfo::zero_digest(),
                execution_metadata: ExecutionMetadata {
                    worker: worker_id.to_string(),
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
                error: Some(err.clone()),
                message: String::new(),
            }),
            action_digest: action_state.action_digest,
            last_transition_timestamp: SystemTime::now(),
        };
        let mut received_state = action_state.as_ref().clone();
        if let ActionStage::Completed(stage) = &mut received_state.stage {
            if let Some(real_err) = &mut stage.error {
                assert!(
                    real_err
                        .to_string()
                        .contains("Job cancelled because it attempted to execute too many times"),
                    "{real_err} did not contain 'Job cancelled because it attempted to execute too many times'",
                );
                assert_eq!(
                    real_err.code,
                    Code::FailedPrecondition,
                    "the cap must use a code the client does not retry"
                );
                *real_err = err;
            }
        } else {
            panic!("Expected Completed, got : {:?}", action_state.stage);
        }
        assert_eq!(received_state, expected_action_state);
    }

    Ok(())
}

/// The error a worker reports once its store retries ran out.
fn store_unreachable() -> Error {
    make_err!(Code::Unavailable, "tcp connect error").append(STORE_UNREACHABLE_ERROR_TIP)
}

/// A worker that cannot reach its store (a CAS pod being replaced) does not
/// spend the action's `max_job_retries`; three such refusals within one
/// second used to cancel the build. It spends its own budget, sized like a
/// lost worker's, so an action whose store never comes back still ends, with
/// a code the client does not retry.
#[nativelink_test]
async fn store_unavailable_errors_spend_the_worker_loss_budget_test() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            max_job_retries: 1,
            max_worker_loss_retries: 2,
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let mut action_listener = setup_action(
        &scheduler,
        action_digest,
        HashMap::new(),
        make_system_time(1),
    )
    .await?;
    let operation_id = match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(exec)) => {
            OperationId::from(exec.operation_id.as_str())
        }
        v => panic!("Expected StartAction, got : {v:?}"),
    };
    assert_eq!(
        action_listener.changed().await.unwrap().0.stage,
        ActionStage::Executing
    );

    // Two store refusals: each requeues the action, neither is an attempt.
    for _ in 0..2 {
        drop(
            scheduler
                .update_action(
                    &worker_id,
                    &operation_id,
                    UpdateOperationType::UpdateWithError(store_unreachable()),
                )
                .await,
        );
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Queued
        );
        rx_from_worker =
            setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
        match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(_)) => {}
            v => panic!("Expected StartAction, got : {v:?}"),
        }
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
    }

    // The action's own first failure still has its whole retry budget.
    drop(
        scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithError(make_err!(Code::Internal, "Some error")),
            )
            .await,
    );
    assert_eq!(
        action_listener.changed().await.unwrap().0.stage,
        ActionStage::Queued
    );
    // The retry keeps off the worker that failed it until the grace
    // passes (RFC-0017); the worker here comes back under the same id.
    MockClock::advance(AVOID_FALLBACK_AFTER + Duration::from_secs(1));
    rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(_)) => {}
        v => panic!("Expected StartAction, got : {v:?}"),
    }
    assert_eq!(
        action_listener.changed().await.unwrap().0.stage,
        ActionStage::Executing
    );

    // The third store refusal is over the worker-loss budget.
    drop(
        scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithError(store_unreachable()),
            )
            .await,
    );
    let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
    match &action_state.stage {
        ActionStage::Completed(result) => {
            let err = result.error.as_ref().expect("the cancel carries an error");
            assert_eq!(err.code, Code::FailedPrecondition, "{err}");
            assert!(
                err.to_string().contains(
                    "could not reach its store 3 times, more than max_worker_loss_retries (2)"
                ),
                "{err}"
            );
        }
        stage => panic!("Expected Completed, got : {stage:?}"),
    }

    Ok(())
}

/// An `Unavailable` the worker did not mark as a store it could not reach (a
/// Buck2 capture helper that failed, a result the scheduler lost) is an
/// attempt like any other error, not a store loss.
#[nativelink_test]
async fn unmarked_unavailable_error_spends_max_job_retries_test() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            max_job_retries: 1,
            max_worker_loss_retries: 5,
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([98u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let mut action_listener = setup_action(
        &scheduler,
        action_digest,
        HashMap::new(),
        make_system_time(1),
    )
    .await?;
    let operation_id = match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(exec)) => {
            OperationId::from(exec.operation_id.as_str())
        }
        v => panic!("Expected StartAction, got : {v:?}"),
    };
    assert_eq!(
        action_listener.changed().await.unwrap().0.stage,
        ActionStage::Executing
    );

    drop(
        scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithError(make_err!(
                    Code::Unavailable,
                    "Buck2 file capture ended with exit status: 1"
                )),
            )
            .await,
    );
    assert_eq!(
        action_listener.changed().await.unwrap().0.stage,
        ActionStage::Queued
    );
    // The retry keeps off the worker that failed it until the grace
    // passes (RFC-0017); the worker here comes back under the same id.
    MockClock::advance(AVOID_FALLBACK_AFTER + Duration::from_secs(1));
    rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(_)) => {}
        v => panic!("Expected StartAction, got : {v:?}"),
    }
    assert_eq!(
        action_listener.changed().await.unwrap().0.stage,
        ActionStage::Executing
    );

    drop(
        scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithError(make_err!(
                    Code::Unavailable,
                    "Buck2 file capture ended with exit status: 1"
                )),
            )
            .await,
    );
    let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
    match &action_state.stage {
        ActionStage::Completed(result) => {
            let err = result.error.as_ref().expect("the cancel carries an error");
            assert!(
                err.to_string()
                    .contains("attempted to execute too many times 2 > 1"),
                "{err}"
            );
        }
        stage => panic!("Expected Completed, got : {stage:?}"),
    }

    Ok(())
}

/// Worker crash-loop regression: an action whose worker keeps disconnecting
/// (e.g. `OOMKill`) used to bypass `max_job_retries` because
/// `UpdateWithDisconnect` requeued without counting as an attempt. The build
/// would only terminate when the Bazel client's `--test_timeout` fired,
/// hiding the cluster-side root cause behind a TIMEOUT/NO STATUS surface.
/// After the fix, disconnects count as attempts and exceed the cap.
#[nativelink_test]
async fn worker_disconnect_loop_caps_at_max_worker_loss_retries_test() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            max_job_retries: 1,
            max_worker_loss_retries: 1,
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    let operation_id = {
        let operation_id = match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(exec)) => exec.operation_id,
            v => panic!("Expected StartAction, got : {v:?}"),
        };
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
        OperationId::from(operation_id.as_str())
    };

    // First loss: should requeue (worker_losses=1, not yet > max_worker_loss_retries=1).
    drop(
        scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithDisconnect(None),
            )
            .await,
    );
    {
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        assert_eq!(
            action_state.stage,
            ActionStage::Queued,
            "First disconnect should requeue, got: {:?}",
            action_state.stage,
        );
    }

    // Reattach worker so it picks up the requeued action.
    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    {
        match rx_from_worker.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(_)) => { /* Success */ }
            v => panic!("Expected StartAction, got : {v:?}"),
        }
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
    }

    // Second loss: now worker_losses=2 > max_worker_loss_retries=1, so the
    // action must transition to Completed with an error saying the worker
    // keeps being lost, not silently requeue. max_job_retries is untouched.
    drop(
        scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithDisconnect(None),
            )
            .await,
    );
    {
        let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
        let ActionStage::Completed(action_result) = &action_state.stage else {
            panic!(
                "Second disconnect should mark action Completed-with-error, got: {:?}",
                action_state.stage
            );
        };
        let err = action_result
            .error
            .as_ref()
            .expect("Completed action from disconnect cap must carry an error");
        assert!(
            err.to_string()
                .contains("was lost 2 times, more than max_worker_loss_retries (1)"),
            "Error message did not mention disconnect loop: {err}",
        );
        assert_eq!(
            err.code,
            Code::FailedPrecondition,
            "the cap must use a code the client does not retry, got {:?}",
            err.code
        );
    }

    Ok(())
}

/// `Action.timeout` from the RBE protocol must be enforced backend-side.
/// Without this, an action that hangs forever only terminates when the
/// Bazel client's `--remote_timeout` (gRPC deadline) or `--test_timeout`
/// (client-side) fires; from the operator's perspective the cluster never
/// surfaces the slow action.
#[nativelink_test]
async fn action_timeout_is_enforced_backend_side_test() -> Result<(), Error> {
    use nativelink_scheduler::awaited_action_db::AwaitedAction;
    use nativelink_scheduler::simple_scheduler_state_manager::{
        SimpleSchedulerStateManager, TimeoutCause,
    };

    // Anchor MockClock so MockInstantWrapped::now() == make_system_time(0).
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let executing_started_at = make_system_time(0);

    let action_digest = DigestInfo::new([7u8; 32], 1);
    let mut action_info = make_base_action_info(executing_started_at, action_digest);
    Arc::make_mut(&mut action_info).timeout = Duration::from_secs(2);

    let operation_id = OperationId::default();
    let mut awaited_action =
        AwaitedAction::new(operation_id.clone(), action_info, executing_started_at);
    awaited_action.worker_set_state(
        Arc::new(ActionState {
            stage: ActionStage::Executing,
            client_operation_id: operation_id,
            action_digest,
            last_transition_timestamp: executing_started_at,
        }),
        executing_started_at,
    );

    let task_change_notify = Arc::new(Notify::new());
    let state_mgr = SimpleSchedulerStateManager::new(
        /* max_job_retries */ 1,
        /* no_event_action_timeout */ Duration::from_mins(1),
        /* client_action_timeout */ Duration::from_mins(1),
        /* max_executing_timeout */ Duration::ZERO,
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        MockInstantWrapped::default,
        /* worker_registry */ None,
    );

    assert!(
        !state_mgr.should_timeout_operation(&awaited_action).await,
        "Should not time out before Action.timeout elapses",
    );

    // Past the 2s per-action deadline, but within the grace a live worker
    // has to report its own DEADLINE_EXCEEDED result.
    MockClock::advance(Duration::from_secs(5));

    assert!(
        !state_mgr.should_timeout_operation(&awaited_action).await,
        "Should not time out within the grace after Action.timeout",
    );

    // Past Action.timeout plus the grace (no_event_action_timeout).
    MockClock::advance(Duration::from_mins(1));

    assert_eq!(
        state_mgr.timeout_cause(&awaited_action).await,
        Some(TimeoutCause::ActionTimeout {
            timeout: Duration::from_secs(2),
            grace: Duration::from_mins(1),
        }),
        "Scheduler must time out an Executing action once Action.timeout plus the grace has elapsed",
    );

    Ok(())
}

#[nativelink_test]
async fn ensure_scheduler_drops_inner_spawn() -> Result<(), Error> {
    struct DropChecker {
        dropped: Arc<AtomicBool>,
    }
    impl Drop for DropChecker {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let drop_checker = Arc::new(DropChecker {
        dropped: dropped.clone(),
    });

    // Since the inner spawn owns this callback, we can use the callback to know if the
    // inner spawn was dropped because our callback would be dropped, which dropps our
    // DropChecker.
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        move || {
            // This will ensure dropping happens if this function is ever dropped.
            let _drop_checker = drop_checker.clone();
            async move {}
        },
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    assert_eq!(dropped.load(Ordering::Relaxed), false);

    drop(scheduler);
    tokio::task::yield_now().await; // The drop may happen in a different task.

    // Ensure our callback was dropped.
    assert_eq!(dropped.load(Ordering::Relaxed), true);

    Ok(())
}

/// Regression test for: <https://github.com/TraceMachina/nativelink/issues/257>.
#[nativelink_test]
async fn ensure_task_or_worker_change_notification_received_test() -> Result<(), Error> {
    let worker_id1 = WorkerId("worker1".to_string());
    let worker_id2 = WorkerId("worker2".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker1 = setup_new_worker(
        &scheduler,
        worker_id1.clone(),
        PlatformProperties::default(),
    )
    .await?;
    let mut action_listener = setup_action(
        &scheduler,
        action_digest,
        HashMap::new(),
        make_system_time(1),
    )
    .await?;

    let mut rx_from_worker2 = setup_new_worker(
        &scheduler,
        worker_id2.clone(),
        PlatformProperties::default(),
    )
    .await?;

    let operation_id = {
        // Other tests check full data. We only care if we got StartAction.
        let operation_id = match rx_from_worker1.recv().await.unwrap().update {
            Some(update_for_worker::Update::StartAction(exec)) => exec.operation_id,
            v => panic!("Expected StartAction, got : {v:?}"),
        };
        // Other tests check full data. We only care if client thinks we are Executing.
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
        OperationId::from(operation_id.as_str())
    };

    drop(
        scheduler
            .update_action(
                &worker_id1,
                &operation_id,
                UpdateOperationType::UpdateWithError(make_err!(Code::NotFound, "Some error")),
            )
            .await,
    );

    tokio::task::yield_now().await; // Allow task<->worker matcher to run.

    // Now connect a new worker and it should pickup the action.
    {
        // Other tests check full data. We only care if we got StartAction.
        rx_from_worker2
            .recv()
            .await
            .err_tip(|| "worker went away")?;
        // Other tests check full data. We only care if client thinks we are Executing.
        assert_eq!(
            action_listener.changed().await.unwrap().0.stage,
            ActionStage::Executing
        );
    }

    Ok(())
}

/// The matching task is spawned while the scheduler is still being built,
/// so a change notice already waiting can wake it before the scheduler
/// exists; it must still run its pass, not take that for shutdown. Each
/// build loses that race rarely, so the test builds many.
#[nativelink_test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_notice_waiting_at_construction_runs_a_pass() -> Result<(), Error> {
    for attempt in 0..5_000 {
        let task_change_notify = Arc::new(Notify::new());
        task_change_notify.notify_one();
        let (pass_tx, mut pass_rx) = mpsc::unbounded_channel();
        let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
            &SimpleSpec::default(),
            memory_awaited_action_db_factory(0, &task_change_notify, MockInstantWrapped::default),
            move || {
                let _ = pass_tx.send(());
                async {}
            },
            task_change_notify,
            MockInstantWrapped::default,
            None,
        );
        // The pass sends; a matching task that returned dropped the sender.
        let pass = tokio::time::timeout(Duration::from_secs(30), pass_rx.recv())
            .await
            .map_err(|_| make_err!(Code::Internal, "no pass and no exit, attempt {attempt}"))?;
        assert_eq!(
            pass,
            Some(()),
            "the matching task exited, attempt {attempt}"
        );
        drop(scheduler);
    }
    Ok(())
}

// Note: This is a regression test for:
// https://github.com/TraceMachina/nativelink/issues/1197
#[nativelink_test]
async fn client_reconnect_keeps_action_alive() -> Result<(), Error> {
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            worker_timeout_s: WORKER_TIMEOUT_S,
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let insert_timestamp = make_system_time(1);
    let action_listener = setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp)
        .await
        .unwrap();

    let client_id = action_listener
        .as_state()
        .await
        .unwrap()
        .0
        .client_operation_id
        .clone();

    // Simulate client disconnecting.
    drop(action_listener);

    let mut new_action_listener = scheduler
        .filter_operations(OperationFilter {
            client_operation_id: Some(client_id.clone()),
            ..Default::default()
        })
        .await
        .unwrap()
        .next()
        .await
        .expect("Action not found");

    // We should get one notification saying it's queued.
    assert_eq!(
        new_action_listener.changed().await.unwrap().0.stage,
        ActionStage::Queued
    );

    let changed_fut = new_action_listener.changed();
    tokio::pin!(changed_fut);

    // Now increment time and ensure the action does not get evicted.
    for _ in 0..500 {
        MockClock::advance(Duration::from_secs(2));
        // All others should be pending.
        assert_eq!(poll!(&mut changed_fut), Poll::Pending);
        tokio::task::yield_now().await;
        // Eviction happens when someone touches the internal
        // evicting map.  So we constantly ask for all queued actions.
        // Regression: https://github.com/TraceMachina/nativelink/issues/1579
        let mut stream = scheduler
            .filter_operations(OperationFilter {
                stages: OperationStageFlags::Queued,
                ..Default::default()
            })
            .await?;
        while stream.next().await.is_some() {}
    }

    Ok(())
}

#[nativelink_test]
async fn client_timesout_job_then_same_action_requested() -> Result<(), Error> {
    const CLIENT_ACTION_TIMEOUT_S: u64 = 60;
    for backend in Backend::ALL {
        let BackendScheduler { scheduler, .. } = scheduler_on(
            backend,
            &SimpleSpec {
                worker_timeout_s: WORKER_TIMEOUT_S,
                client_action_timeout_s: CLIENT_ACTION_TIMEOUT_S,
                ..Default::default()
            },
        )
        .await?;
        let action_digest = DigestInfo::new([99u8; 32], 512);

        {
            let insert_timestamp = make_system_time(1);
            let mut action_listener =
                setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

            // We should get one notification saying it's queued.
            assert_eq!(
                action_listener.changed().await?.0.stage,
                ActionStage::Queued,
                "{backend:?}"
            );

            let changed_fut = action_listener.changed();
            tokio::pin!(changed_fut);

            MockClock::advance(Duration::from_secs(2));
            scheduler.do_try_match_for_test().await?;
            assert_eq!(poll!(&mut changed_fut), Poll::Pending, "{backend:?}");
        }

        MockClock::advance(Duration::from_secs(CLIENT_ACTION_TIMEOUT_S + 1));

        {
            let insert_timestamp = make_system_time(1);
            let mut action_listener =
                setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

            // We should get one notification saying it's queued.
            assert_eq!(
                action_listener.changed().await?.0.stage,
                ActionStage::Queued,
                "{backend:?}"
            );

            let changed_fut = action_listener.changed();
            tokio::pin!(changed_fut);

            MockClock::advance(Duration::from_secs(2));
            tokio::task::yield_now().await;
            assert_eq!(poll!(&mut changed_fut), Poll::Pending, "{backend:?}");
        }
    }

    Ok(())
}

/// TRA-2340: a client that comes back through `WaitExecution` after a gap
/// longer than `client_action_timeout_s`, before anything has retired its
/// action, finds the action live, and the action stays live afterwards.
/// Before the fix, the lookup judged the stale keepalive first, so the
/// rejoining client's own request retired the action and it got nothing.
#[nativelink_test]
async fn wait_execution_rejoin_past_the_client_timeout_finds_the_action_live() -> Result<(), Error>
{
    const CLIENT_ACTION_TIMEOUT_S: u64 = 60;
    // Kept longer than every gap, so the memory backend's client mapping (an
    // evicting map on this window) outlives the client's absence and the
    // case isolates the keepalive judgement. The mapping's own expiry is a
    // separate mechanism (TRA-2341).
    const RETAIN_COMPLETED_FOR_S: u32 = 3_600;
    for backend in Backend::ALL {
        // Inside the timeout (the control), just past it, and well past it.
        for gap_s in [
            CLIENT_ACTION_TIMEOUT_S - 1,
            CLIENT_ACTION_TIMEOUT_S + 1,
            CLIENT_ACTION_TIMEOUT_S * 10,
        ] {
            let BackendScheduler { scheduler, .. } = scheduler_on(
                backend,
                &SimpleSpec {
                    worker_timeout_s: WORKER_TIMEOUT_S,
                    client_action_timeout_s: CLIENT_ACTION_TIMEOUT_S,
                    retain_completed_for_s: RETAIN_COMPLETED_FOR_S,
                    ..Default::default()
                },
            )
            .await?;
            let action_listener = setup_action(
                &scheduler,
                DigestInfo::new([98u8; 32], 512),
                HashMap::new(),
                make_system_time(1),
            )
            .await?;
            let client_id = action_listener
                .as_state()
                .await?
                .0
                .client_operation_id
                .clone();
            // The client goes away; no matching pass or listing runs in the
            // meantime, so nothing has retired the action.
            drop(action_listener);
            MockClock::advance(Duration::from_secs(gap_s));

            let Some(mut rejoined) = scheduler
                .filter_operations(OperationFilter {
                    client_operation_id: Some(client_id.clone()),
                    ..Default::default()
                })
                .await?
                .next()
                .await
            else {
                panic!("{backend:?}, gap {gap_s} s: the rejoin found nothing");
            };
            // A new listener's first change is the state it joined at.
            let stage = rejoined.changed().await?.0.stage.clone();
            assert_eq!(
                stage,
                ActionStage::Queued,
                "{backend:?}, gap {gap_s} s: the rejoining client found the action retired"
            );

            // The rejoin counts as the client being back: a matching pass
            // and a listing right after it do not retire the action.
            scheduler.do_try_match_for_test().await?;
            // Listed the way the matcher lists: highest priority first.
            let mut queued = scheduler
                .filter_operations(OperationFilter {
                    stages: OperationStageFlags::Queued,
                    order_by_priority_direction: Some(OrderDirection::Desc),
                    ..Default::default()
                })
                .await?;
            while queued.next().await.is_some() {}
            let changed = rejoined.changed();
            tokio::pin!(changed);
            assert_eq!(
                poll!(&mut changed),
                Poll::Pending,
                "{backend:?}, gap {gap_s} s: the action changed state right after the rejoin"
            );
        }
    }
    Ok(())
}

/// A `WaitExecution` rejoin while the action is still queued, and then a
/// worker: the action is assigned once, under its own operation id, and the
/// rejoined client sees it executing. Before the fix the memory backend stored
/// the rejoining client's operation id in the queued record, matching assigned
/// under that id, found nothing, still sent the action, and dispatched it
/// again on every pass.
#[nativelink_test]
async fn a_rejoin_while_queued_is_dispatched_once_under_the_operations_own_id() -> Result<(), Error>
{
    for backend in Backend::ALL {
        let BackendScheduler { scheduler, .. } = scheduler_on(
            backend,
            &SimpleSpec {
                worker_timeout_s: WORKER_TIMEOUT_S,
                ..Default::default()
            },
        )
        .await?;
        let action_listener = setup_action(
            &scheduler,
            DigestInfo::new([97u8; 32], 512),
            HashMap::new(),
            make_system_time(1),
        )
        .await?;
        let client_id = action_listener
            .as_state()
            .await?
            .0
            .client_operation_id
            .clone();

        let Some(mut rejoined) = scheduler
            .filter_operations(OperationFilter {
                client_operation_id: Some(client_id.clone()),
                ..Default::default()
            })
            .await?
            .next()
            .await
        else {
            panic!("{backend:?}: the rejoin found nothing");
        };
        assert_eq!(
            rejoined.changed().await?.0.stage,
            ActionStage::Queued,
            "{backend:?}"
        );

        let mut rx_from_worker = setup_new_worker(
            &scheduler,
            WorkerId("worker_id".to_string()),
            PlatformProperties::default(),
        )
        .await?;
        scheduler.do_try_match_for_test().await?;
        let Some(update_for_worker::Update::StartAction(start)) =
            rx_from_worker.recv().await.and_then(|msg| msg.update)
        else {
            panic!("{backend:?}: the worker was not sent the action");
        };
        assert_ne!(
            start.operation_id,
            client_id.to_string(),
            "{backend:?}: the action was assigned under the client's operation id"
        );
        assert_eq!(
            rejoined.as_state().await?.0.stage,
            ActionStage::Executing,
            "{backend:?}: the scheduler did not record the action as assigned"
        );

        // Another matching pass leaves the executing action where it is.
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        assert!(
            rx_from_worker.try_recv().is_err(),
            "{backend:?}: the action was dispatched again"
        );
        drop(action_listener);
    }
    Ok(())
}

/// RFC-0064 `action-retention-tied-to-real-listeners/05`: once the action
/// has completed, a `WaitExecution` by the client's id gets the result for
/// the retention window and nothing after it, the same on both backends.
#[nativelink_test]
async fn wait_execution_after_completion_answers_for_the_retention_window() -> Result<(), Error> {
    const RETAIN_S: u64 = 60;
    for backend in Backend::ALL {
        for (after_s, kept) in [
            (0, true),
            (RETAIN_S - 1, true),
            (RETAIN_S + 1, false),
            (RETAIN_S * 10, false),
        ] {
            MockClock::set_time(Duration::from_secs(NOW_TIME));
            let BackendScheduler { scheduler, .. } = scheduler_on(
                backend,
                &SimpleSpec {
                    retain_completed_for_s: u32::try_from(RETAIN_S).unwrap(),
                    ..Default::default()
                },
            )
            .await?;
            let worker_id = WorkerId("worker_id".to_string());
            let mut rx_from_worker =
                setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default())
                    .await?;
            let mut action_listener = setup_action(
                &scheduler,
                DigestInfo::new([97u8; 32], 512),
                HashMap::new(),
                make_system_time(1),
            )
            .await?;
            let client_id = action_listener
                .as_state()
                .await?
                .0
                .client_operation_id
                .clone();
            let Some(update_for_worker::Update::StartAction(start_execute)) =
                rx_from_worker.recv().await.unwrap().update
            else {
                panic!("{backend:?}: expected StartAction");
            };
            let result = ActionResult {
                exit_code: 3,
                ..ActionResult::default()
            };
            scheduler
                .update_action(
                    &worker_id,
                    &OperationId::from(start_execute.operation_id),
                    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                        result.clone(),
                    )),
                )
                .await?;
            while !matches!(
                action_listener.changed().await?.0.stage,
                ActionStage::Completed(_)
            ) {}
            drop(action_listener);

            MockClock::advance(Duration::from_secs(after_s));
            let found = scheduler
                .filter_operations(OperationFilter {
                    client_operation_id: Some(client_id.clone()),
                    ..Default::default()
                })
                .await?
                .next()
                .await;
            match (found, kept) {
                (Some(rejoined), true) => {
                    let stage = rejoined.as_state().await?.0.stage.clone();
                    assert_eq!(
                        stage,
                        ActionStage::Completed(result),
                        "{backend:?}, {after_s} s after completion"
                    );
                }
                (None, false) => {}
                (found, kept) => panic!(
                    "{backend:?}, {after_s} s after completion: expected kept={kept}, found={}",
                    found.is_some()
                ),
            }
        }
    }
    Ok(())
}

/// RFC-0064 `action-retention-tied-to-real-listeners/04`: the client
/// keepalive key carries the client timeout as its TTL and every refresh
/// renews it, so a keepalive never outlives the decision it informs and a
/// waiting client's never runs out.
#[nativelink_test]
async fn the_client_keepalive_key_expires_with_the_client_timeout() -> Result<(), Error> {
    for timeout_s in [30, 3_600] {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis,
            ..
        } = scheduler_on(
            Backend::FakeRedis,
            &SimpleSpec {
                client_action_timeout_s: timeout_s,
                ..Default::default()
            },
        )
        .await?;
        let fake = fake_redis.expect("the fake Redis backend");
        let mut action_listener = setup_action(
            &scheduler,
            DigestInfo::new([96u8; 32], 512),
            HashMap::new(),
            make_system_time(1),
        )
        .await?;
        let keepalive = || {
            let (key, seconds) = fake
                .expiries
                .lock()
                .unwrap()
                .iter()
                .find(|(key, _)| key.starts_with("ck_"))
                .map(|(key, seconds)| (key.clone(), *seconds))
                .expect("the client's keepalive was written");
            let left = fake.time_to_live(&key);
            (key, seconds, left)
        };

        // A waiting client refreshes its keepalive once it is ten seconds
        // old; the listener does that on its way to waiting for a change.
        let full = Duration::from_secs(timeout_s);
        for refresh in 0..2 {
            MockClock::advance(Duration::from_secs(11));
            drop(tokio::time::timeout(Duration::from_millis(200), action_listener.changed()).await);
            let (key, seconds, left) = keepalive();
            assert_eq!(
                seconds,
                i64::try_from(timeout_s).unwrap(),
                "{key}, refresh {refresh}"
            );
            assert_eq!(
                left,
                Some(full),
                "{key}: refresh {refresh} renews the whole TTL"
            );
        }
    }
    Ok(())
}

/// How many actions a listing of the queued stage returns, read as the
/// matcher reads it: no client behind it.
async fn queued_count(scheduler: &SimpleScheduler) -> Result<usize, Error> {
    let mut queued = scheduler
        .filter_operations(OperationFilter {
            stages: OperationStageFlags::Queued,
            order_by_priority_direction: Some(OrderDirection::Desc),
            ..Default::default()
        })
        .await?;
    let mut count = 0;
    while queued.next().await.is_some() {
        count += 1;
    }
    Ok(count)
}

/// Lists the queued stage with no client behind the listing, as the matcher
/// and the admin listings do, and waits briefly on each result's change: an
/// internal subscriber's `changed()` is where a keepalive could be written.
async fn read_queued_as_the_scheduler_does(scheduler: &SimpleScheduler) -> Result<(), Error> {
    let mut queued = scheduler
        .filter_operations(OperationFilter {
            stages: OperationStageFlags::Queued,
            order_by_priority_direction: Some(OrderDirection::Desc),
            ..Default::default()
        })
        .await?;
    while let Some(mut result) = queued.next().await {
        drop(tokio::time::timeout(Duration::from_millis(5), result.changed()).await);
    }
    Ok(())
}

/// A client waiting passively by `WaitExecution` keeps its queued action
/// for as long as it waits, past the client timeout; an action nobody waits
/// on is retired one timeout and one sweep after its client left.
#[nativelink_test]
async fn a_passive_wait_execution_keeps_its_action_and_an_abandoned_one_goes() -> Result<(), Error>
{
    const TIMEOUT_S: u64 = 30;
    for backend in Backend::ALL {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler { scheduler, .. } = scheduler_on(
            backend,
            &SimpleSpec {
                client_action_timeout_s: TIMEOUT_S,
                ..Default::default()
            },
        )
        .await?;
        // A is submitted and then waited on by name only, as a client does
        // after its Execute stream broke.
        let submitted = setup_action(
            &scheduler,
            DigestInfo::new([95u8; 32], 512),
            HashMap::new(),
            make_system_time(1),
        )
        .await?;
        let a_id = submitted.as_state().await?.0.client_operation_id.clone();
        drop(submitted);
        let mut a = scheduler
            .filter_operations(OperationFilter {
                client_operation_id: Some(a_id),
                ..Default::default()
            })
            .await?
            .next()
            .await
            .expect("A is found by name");
        // B is submitted and abandoned.
        drop(
            setup_action(
                &scheduler,
                DigestInfo::new([94u8; 32], 512),
                HashMap::new(),
                make_system_time(1),
            )
            .await?,
        );

        let mut b_retired_at = None;
        for second in 1..=120u64 {
            MockClock::advance(Duration::from_secs(1));
            // A's listener is polled as the server's response stream polls it.
            if let Ok(changed) = tokio::time::timeout(Duration::from_millis(20), a.changed()).await
            {
                let stage = changed?.0.stage.clone();
                assert!(
                    !stage.is_finished(),
                    "{backend:?}: A ended at {second} s: {stage:?}"
                );
            }
            scheduler.do_try_match_for_test().await?;
            scheduler.sweep_abandoned_queued_actions_for_test().await?;
            if b_retired_at.is_none() && queued_count(&scheduler).await? == 1 {
                b_retired_at = Some(second);
            }
        }
        let retired_at = b_retired_at.expect("B is retired");
        assert!(
            (TIMEOUT_S..=TIMEOUT_S + 2).contains(&retired_at),
            "{backend:?}: B retired at {retired_at} s"
        );
        assert_eq!(
            queued_count(&scheduler).await?,
            1,
            "{backend:?}: A is still queued"
        );
    }
    Ok(())
}

/// The scheduler's own readers (queued listings, matching passes, the
/// abandoned-queue sweep) never refresh a client's keepalive. An abandoned
/// action is retired at the same second however often they read it, and on
/// Redis its keepalive key is never rewritten after the client left.
#[nativelink_test]
async fn internal_readers_never_keep_an_abandoned_action_alive() -> Result<(), Error> {
    const TIMEOUT_S: u64 = 30;
    for backend in Backend::ALL {
        let mut retired_at = Vec::new();
        for reads_per_second in [0, 1, 60] {
            MockClock::set_time(Duration::from_secs(NOW_TIME));
            let BackendScheduler {
                scheduler,
                fake_redis,
                ..
            } = scheduler_on(
                backend,
                &SimpleSpec {
                    client_action_timeout_s: TIMEOUT_S,
                    ..Default::default()
                },
            )
            .await?;
            drop(
                setup_action(
                    &scheduler,
                    DigestInfo::new([93u8; 32], 512),
                    HashMap::new(),
                    make_system_time(1),
                )
                .await?,
            );
            let keepalive_key = |fake: &FakeRedisBackend<RedisSubscriptionManager>| {
                let table = fake.table.lock().unwrap();
                table
                    .iter()
                    .find(|(key, _)| key.starts_with("ck_"))
                    .map(|(key, value)| (key.clone(), format!("{value:?}")))
            };
            let written_when_client_left = fake_redis.as_ref().and_then(keepalive_key);

            let mut retired = None;
            for second in 1..=60u64 {
                MockClock::advance(Duration::from_secs(1));
                for _ in 0..reads_per_second {
                    read_queued_as_the_scheduler_does(&scheduler).await?;
                    scheduler.do_try_match_for_test().await?;
                }
                if let Some(fake) = &fake_redis {
                    let now = keepalive_key(fake);
                    assert!(
                        now.is_none() || now == written_when_client_left,
                        "{reads_per_second} reads/s at {second} s: a reader rewrote the keepalive"
                    );
                }
                scheduler.sweep_abandoned_queued_actions_for_test().await?;
                if retired.is_none() && queued_count(&scheduler).await? == 0 {
                    retired = Some(second);
                }
            }
            retired_at.push(retired.expect("the abandoned action is retired"));
        }
        assert!(
            retired_at.iter().all(|at| *at == retired_at[0]),
            "{backend:?}: retired at {retired_at:?} s for 0, 1 and 60 reads a second"
        );
        assert!(
            (TIMEOUT_S..=TIMEOUT_S + 2).contains(&retired_at[0]),
            "{backend:?}: retired at {} s",
            retired_at[0]
        );
    }
    Ok(())
}

#[nativelink_test]
async fn logs_when_no_workers_match() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let mut prop_defs = HashMap::new();
    prop_defs.insert("prop".to_string(), PropertyType::Minimum);

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            worker_match_logging_interval_s: 1,
            supported_platform_properties: Some(prop_defs),
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            0,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut required_platform_properties = HashMap::new();
    required_platform_properties.insert("prop".to_string(), "1".to_string());

    let mut worker_properties = PlatformProperties::default();
    worker_properties
        .properties
        .insert("prop".to_string(), PlatformPropertyValue::Minimum(0));

    setup_new_worker(&scheduler, worker_id.clone(), worker_properties).await?;

    setup_action(
        &scheduler,
        action_digest,
        required_platform_properties,
        make_system_time(1),
    )
    .await
    .unwrap();

    scheduler.do_try_match_for_test().await?;

    assert!(logs_contain(
        "Property mismatch on worker property prop. Minimum(0) < Minimum(1)"
    ));
    assert!(logs_contain("No connected worker can ever run this action"));

    Ok(())
}

/// Regression test: a finished operation whose client entry is dropped late
/// (e.g. evicted after the retain window) must not remove the
/// action-key entry claimed by a newer operation for the same action,
/// otherwise later requests stop deduplicating onto the live operation.
#[nativelink_test]
async fn late_client_drop_does_not_orphan_replacement_operation() -> Result<(), Error> {
    const NO_EVENT_ACTION_TIMEOUT: Duration = Duration::from_mins(1);

    let task_change_notify = Arc::new(Notify::new());
    let awaited_action_db = memory_awaited_action_db_factory(
        0, // Use the default retain_completed_for_s (60s).
        &task_change_notify,
        MockInstantWrapped::default,
    );
    let action_info = make_base_action_info(make_system_time(0), DigestInfo::new([99u8; 32], 512));

    // Client 1 creates operation A for the action key.
    let client1_id = OperationId::default();
    let subscriber1 = awaited_action_db
        .add_action(
            client1_id.clone(),
            action_info.clone(),
            NO_EVENT_ACTION_TIMEOUT,
        )
        .await?;
    let mut awaited_action_a = subscriber1.borrow().await?;
    let operation_id_a = awaited_action_a.operation_id().clone();

    // Operation A finishes, releasing its action-key entry.
    let mut completed_state = awaited_action_a.state().as_ref().clone();
    completed_state.stage = ActionStage::Completed(ActionResult::default());
    awaited_action_a.worker_set_state(Arc::new(completed_state), make_system_time(1));
    awaited_action_db
        .update_awaited_action(awaited_action_a)
        .await?;

    // Let the client 1 entry go stale past the retain window without dropping
    // the subscriber, mimicking a client that vanished without cleanup.
    MockClock::advance(Duration::from_mins(2));

    // Client 2 requests the same action; the key is free, so a new operation B
    // claims it. Inserting client 2 also evicts the stale client 1 entry,
    // queueing the ClientDroppedOperation cleanup for operation A.
    let client2_id = OperationId::default();
    let subscriber2 = awaited_action_db
        .add_action(
            client2_id.clone(),
            action_info.clone(),
            NO_EVENT_ACTION_TIMEOUT,
        )
        .await?;
    let operation_id_b = subscriber2.borrow().await?.operation_id().clone();
    assert_ne!(operation_id_a, operation_id_b);

    // Let the background event task process client 1's drop. The cleanup of
    // finished operation A must leave operation B's action-key entry alone.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }

    // Client 3 requesting the same action must join operation B instead of
    // creating a third operation.
    let client3_id = OperationId::default();
    let subscriber3 = awaited_action_db
        .add_action(client3_id.clone(), action_info, NO_EVENT_ACTION_TIMEOUT)
        .await?;
    let operation_id_c = subscriber3.borrow().await?.operation_id().clone();
    assert_eq!(operation_id_b, operation_id_c);

    assert!(!logs_contain("out of sync"));
    assert!(!logs_contain("should have had the unique_key"));

    Ok(())
}

/// Wraps a real `AwaitedActionDb`, but hides queued actions from
/// `get_range_of_actions` while `suppress_queued_searches` is set. This
/// simulates an eventually consistent backend (e.g. Redis), where a
/// (re-)queued operation may not yet be visible to the search that its own
/// change notification triggered.
#[derive(MetricsComponent)]
struct QueuedSearchSuppressingDb<A: AwaitedActionDb> {
    inner: A,
    suppress_queued_searches: Arc<AtomicBool>,
}

impl<A: AwaitedActionDb> AwaitedActionDb for QueuedSearchSuppressingDb<A> {
    type Subscriber = A::Subscriber;

    async fn get_awaited_action_by_id(
        &self,
        client_operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner
            .get_awaited_action_by_id(client_operation_id)
            .await
    }

    async fn get_all_awaited_actions(
        &self,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.inner.get_all_awaited_actions().await
    }

    async fn get_by_operation_id(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner.get_by_operation_id(operation_id).await
    }

    async fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        let items = if matches!(state, SortedAwaitedActionState::Queued)
            && self.suppress_queued_searches.load(Ordering::Acquire)
        {
            Vec::new()
        } else {
            self.inner
                .get_range_of_actions(state, start, end, desc)
                .await?
                .collect::<Vec<_>>()
                .await
        };
        Ok(futures::stream::iter(items))
    }

    async fn update_awaited_action(&self, new_awaited_action: AwaitedAction) -> Result<(), Error> {
        self.inner.update_awaited_action(new_awaited_action).await
    }

    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
        no_event_action_timeout: Duration,
    ) -> Result<Self::Subscriber, Error> {
        self.inner
            .add_action(client_operation_id, action_info, no_event_action_timeout)
            .await
    }
}

/// Common setup for the fallback match interval tests: a scheduler over a
/// `QueuedSearchSuppressingDb` with a channel that receives a message after
/// every completed matching pass.
type FallbackTestSetup = (
    Arc<SimpleScheduler>,
    Arc<Notify>,
    Arc<AtomicBool>,
    mpsc::UnboundedReceiver<()>,
);

fn make_fallback_test_scheduler(fallback_match_interval_s: i64) -> FallbackTestSetup {
    let task_change_notify = Arc::new(Notify::new());
    let suppress_queued_searches = Arc::new(AtomicBool::new(false));
    let (match_tx, match_rx) = mpsc::unbounded_channel();
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            fallback_match_interval_s,
            ..Default::default()
        },
        QueuedSearchSuppressingDb {
            inner: memory_awaited_action_db_factory(
                0,
                &task_change_notify.clone(),
                MockInstantWrapped::default,
            ),
            suppress_queued_searches: suppress_queued_searches.clone(),
        },
        move || {
            let match_tx = match_tx.clone();
            async move {
                let _ = match_tx.send(());
            }
        },
        task_change_notify.clone(),
        MockInstantWrapped::default,
        None,
    );
    (
        scheduler,
        task_change_notify,
        suppress_queued_searches,
        match_rx,
    )
}

/// Waits until no matching pass has completed for a short while, which
/// guarantees no notification permits are pending and no pass is in flight.
async fn wait_for_matching_passes_to_settle(match_rx: &mut mpsc::UnboundedReceiver<()>) {
    while tokio::time::timeout(Duration::from_millis(200), match_rx.recv())
        .await
        .is_ok()
    {}
}

// Regression test for a queued operation not being visible to the matching
// engine search that its own change notification triggered (e.g. an OOM-killed
// worker's operation being re-queued while the Redis search index is stale).
// The fallback match interval must rescue such an operation.
#[nativelink_test(start_paused = true)]
async fn fallback_match_interval_rescues_action_hidden_from_search() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let (scheduler, _task_change_notify, suppress_queued_searches, mut match_rx) =
        make_fallback_test_scheduler(1 /* fallback_match_interval_s */);
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;

    // Hide the action from the matching engine's queued searches, then add it.
    suppress_queued_searches.store(true, Ordering::Release);
    let insert_timestamp = make_system_time(1);
    let mut action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    wait_for_matching_passes_to_settle(&mut match_rx).await;

    // All notification-triggered passes ran while the action was hidden, so
    // nothing was assigned to the worker.
    assert_eq!(poll!(Box::pin(rx_from_worker.recv())), Poll::Pending);

    // Make the action visible again. No notification fires for this, so only
    // the fallback match interval can rescue the action now.
    suppress_queued_searches.store(false, Ordering::Release);

    let msg_for_worker = tokio::time::timeout(Duration::from_secs(30), rx_from_worker.recv())
        .await
        .expect("Fallback matching pass should have assigned the action")
        .unwrap();
    match msg_for_worker.update {
        Some(update_for_worker::Update::StartAction(start_execute)) => {
            assert_eq!(
                start_execute.execute_request.unwrap().action_digest,
                Some(action_digest.into())
            );
        }
        other => panic!("Expected StartAction, got: {other:?}"),
    }

    // Client should see the action executing.
    let (action_state, _maybe_origin_metadata) = action_listener.changed().await.unwrap();
    assert_eq!(action_state.stage, ActionStage::Executing);

    Ok(())
}

// With the fallback match interval disabled, the same scenario leaves the
// action stuck in the queued state until an unrelated event triggers another
// matching pass. This documents the behavior the fallback interval fixes.
#[nativelink_test(start_paused = true)]
async fn fallback_match_interval_disabled_leaves_hidden_action_queued() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let (scheduler, task_change_notify, suppress_queued_searches, mut match_rx) =
        make_fallback_test_scheduler(-1 /* fallback_match_interval_s */);
    let action_digest = DigestInfo::new([99u8; 32], 512);

    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;

    // Hide the action from the matching engine's queued searches, then add it.
    suppress_queued_searches.store(true, Ordering::Release);
    let insert_timestamp = make_system_time(1);
    let _action_listener =
        setup_action(&scheduler, action_digest, HashMap::new(), insert_timestamp).await?;

    wait_for_matching_passes_to_settle(&mut match_rx).await;
    suppress_queued_searches.store(false, Ordering::Release);

    // Without the fallback interval nothing ever rescues the action.
    assert!(
        tokio::time::timeout(Duration::from_secs(30), rx_from_worker.recv())
            .await
            .is_err(),
        "Action should stay queued with the fallback match interval disabled"
    );

    // Only an unrelated task change event triggers another matching pass.
    task_change_notify.notify_one();
    let msg_for_worker = tokio::time::timeout(Duration::from_secs(5), rx_from_worker.recv())
        .await
        .expect("Task change notification should have assigned the action")
        .unwrap();
    assert!(matches!(
        msg_for_worker.update,
        Some(update_for_worker::Update::StartAction(_))
    ));

    Ok(())
}

/// Regression test: when the worker reports an action finished but the
/// state-manager update fails because the operation was already completed
/// (e.g. the client-timeout sweep marked it `DeadlineExceeded` while the
/// worker was still executing it), the worker's platform properties must
/// still be restored. They used to leak, permanently shrinking the worker's
/// capacity until no action could match it.
#[nativelink_test]
async fn failed_final_update_does_not_leak_worker_capacity() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            // Large retain window so the stale client entry is not evicted:
            // the operation must still exist (as finished) when the worker
            // reports, since a missing operation is tolerated by the state
            // manager and would not reproduce the leak.
            100_000,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );

    // The worker has a single cpu slot, so one leaked slot is enough to make
    // it unmatchable.
    let mut rx_from_worker = setup_new_worker(
        &scheduler,
        worker_id.clone(),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(1),
        )])),
    )
    .await?;

    let platform_properties = HashMap::from([("cpu_count".to_string(), "1".to_string())]);

    // Action 1 is assigned to the worker, consuming the only slot.
    let _action1_listener = setup_action(
        &scheduler,
        DigestInfo::new([1u8; 32], 512),
        platform_properties.clone(),
        make_system_time(1),
    )
    .await?;
    let operation_id = match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(start_execute)) => start_execute.operation_id,
        v => panic!("Expected StartAction, got : {v:?}"),
    };

    // The client stops sending keepalives past client_action_timeout_s, then
    // a sweep over all operations times the executing operation out, marking
    // it Completed(DeadlineExceeded) while the worker still runs it.
    MockClock::advance(Duration::from_mins(2));
    drop(
        scheduler
            .filter_operations(OperationFilter::default())
            .await?
            .collect::<Vec<_>>()
            .await,
    );
    assert!(logs_contain(
        "Operation timed out having no more clients listening"
    ));

    // Action 2 queues: the worker's only slot is still held by action 1.
    let _action2_listener = setup_action(
        &scheduler,
        DigestInfo::new([2u8; 32], 512),
        platform_properties,
        make_system_time(2),
    )
    .await?;

    // The worker now reports action 1 finished. The state-manager update
    // fails ("already completed"), but the worker's slot must still be freed.
    let update_result = scheduler
        .update_action(
            &worker_id,
            &OperationId::from(operation_id),
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                ActionResult::default(),
            )),
        )
        .await;
    assert_eq!(
        update_result
            .expect_err("state-manager update should fail")
            .code,
        Code::Internal
    );

    // With the slot restored, action 2 must get matched to the worker.
    scheduler.do_try_match_for_test().await?;
    match rx_from_worker
        .try_recv()
        .expect("worker should have been sent action 2")
        .update
    {
        Some(update_for_worker::Update::StartAction(_)) => {}
        v => panic!("Expected StartAction for the second action, got : {v:?}"),
    }

    Ok(())
}

/// Setup shared by the kill tests: a single-slot worker running action 1,
/// which a client-timeout sweep then finishes server-side while the worker
/// still holds it. Returns the scheduler, the worker's channel and the
/// operation id the worker was given.
async fn setup_worker_holding_a_finished_operation(
    origin_event_tx: Option<mpsc::Sender<OriginEvent>>,
) -> Result<
    (
        Arc<SimpleScheduler>,
        mpsc::Receiver<UpdateForWorker>,
        OperationId,
        Box<dyn ActionStateResult>,
    ),
    Error,
> {
    let worker_id = WorkerId("worker_id".to_string());

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            ..Default::default()
        },
        memory_awaited_action_db_factory(
            // Keep the finished operation around, so its state can be
            // inspected after the worker reports.
            100_000,
            &task_change_notify.clone(),
            MockInstantWrapped::default,
        ),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        origin_event_tx,
    );

    let mut rx_from_worker = setup_new_worker(
        &scheduler,
        worker_id.clone(),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(1),
        )])),
    )
    .await?;

    let action1_listener = setup_action(
        &scheduler,
        DigestInfo::new([1u8; 32], 512),
        HashMap::from([("cpu_count".to_string(), "1".to_string())]),
        make_system_time(1),
    )
    .await?;
    let operation_id = match rx_from_worker.recv().await.unwrap().update {
        Some(update_for_worker::Update::StartAction(start_execute)) => start_execute.operation_id,
        v => panic!("Expected StartAction, got : {v:?}"),
    };

    // Still executing: nothing to kill.
    scheduler.kill_revoked_operations().await?;
    assert_eq!(
        rx_from_worker.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );

    // The client stops sending keepalives past client_action_timeout_s, then
    // a sweep over all operations times the executing operation out, marking
    // it Completed(DeadlineExceeded) while the worker still runs it.
    MockClock::advance(Duration::from_mins(2));
    drop(
        scheduler
            .filter_operations(OperationFilter::default())
            .await?
            .collect::<Vec<_>>()
            .await,
    );

    Ok((
        scheduler,
        rx_from_worker,
        OperationId::from(operation_id),
        action1_listener,
    ))
}

#[nativelink_test]
async fn revoked_operation_is_killed_once_and_its_report_frees_the_slot() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let (scheduler, mut rx_from_worker, operation_id, action1_listener) =
        setup_worker_holding_a_finished_operation(None).await?;
    assert!(logs_contain(
        "Operation timed out having no more clients listening"
    ));

    // The worker is told to kill it, exactly once.
    scheduler.kill_revoked_operations().await?;
    assert_eq!(
        rx_from_worker.try_recv().unwrap(),
        UpdateForWorker {
            update: Some(update_for_worker::Update::KillOperationRequest(
                KillOperationRequest {
                    operation_id: operation_id.to_string(),
                }
            )),
        }
    );
    scheduler.kill_revoked_operations().await?;
    assert_eq!(
        rx_from_worker.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );

    // Action 2 queues: the worker's only slot is still held by action 1
    // until the worker confirms it stopped.
    let _action2_listener = setup_action(
        &scheduler,
        DigestInfo::new([2u8; 32], 512),
        HashMap::from([("cpu_count".to_string(), "1".to_string())]),
        make_system_time(2),
    )
    .await?;
    assert_eq!(
        rx_from_worker.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );

    // The killed action reports back with the kill's error. That is not
    // forwarded to the state manager (it would be "already completed" here,
    // or a burnt retry had the operation been requeued), so it is not an
    // error, and the slot is freed.
    scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithError(make_err!(
                Code::Aborted,
                "Command was killed by scheduler"
            )),
        )
        .await?;
    let (action1_state, _) = action1_listener.as_state().await?;
    match &action1_state.stage {
        ActionStage::Completed(result) => assert_eq!(
            result.error.as_ref().map(|err| err.code),
            Some(Code::DeadlineExceeded)
        ),
        stage => panic!("Expected the client timeout result to stand, got : {stage:?}"),
    }

    scheduler.do_try_match_for_test().await?;
    match rx_from_worker
        .try_recv()
        .expect("worker should have been sent action 2")
        .update
    {
        Some(update_for_worker::Update::StartAction(_)) => {}
        v => panic!("Expected StartAction for the second action, got : {v:?}"),
    }

    Ok(())
}

#[nativelink_test]
async fn unreachable_worker_is_evicted_when_kill_cannot_be_sent() -> Result<(), Error> {
    let (scheduler, rx_from_worker, _operation_id, _action1_listener) =
        setup_worker_holding_a_finished_operation(None).await?;

    // The worker's connection is gone, so the kill cannot be delivered.
    drop(rx_from_worker);
    let err = scheduler
        .kill_revoked_operations()
        .await
        .expect_err("an undeliverable kill should evict the worker");
    assert_eq!(err.code, Code::Internal);
    assert!(logs_contain("Evicting worker from pool"));

    Ok(())
}

// An operation the worker was told to kill was already given up on: evicting
// the worker for not acknowledging the kill reports no lost attempt.
#[nativelink_test]
async fn evicting_a_worker_reports_no_attempt_for_an_operation_it_was_told_to_kill()
-> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let (origin_event_tx, mut origin_event_rx) = mpsc::channel(16);
    let (scheduler, mut rx_from_worker, _operation_id, _action1_listener) =
        setup_worker_holding_a_finished_operation(Some(origin_event_tx)).await?;
    scheduler.kill_revoked_operations().await?;
    match rx_from_worker.try_recv().unwrap().update {
        Some(update_for_worker::Update::KillOperationRequest(_)) => {}
        v => panic!("Expected KillOperationRequest, got : {v:?}"),
    }
    scheduler
        .worker_keep_alive_received(&worker_id, NOW_TIME + 61, None)
        .await?;
    drop(scheduler.remove_timedout_workers(NOW_TIME + 61).await);
    assert!(logs_contain("Evicting worker from pool"));
    while let Ok(event) = origin_event_rx.try_recv() {
        if let Some(event::Event::Response(response)) = event.event.and_then(|e| e.event) {
            assert!(
                !matches!(
                    response.event,
                    Some(response_event::Event::ActionAttemptEnded(_))
                ),
                "{response:?}"
            );
        }
    }
    Ok(())
}

// The worker can still hold an operation that ended elsewhere before the
// kill goes out; evicting it then reports no lost attempt either.
#[nativelink_test]
async fn evicting_a_worker_reports_no_attempt_for_an_operation_that_ended_elsewhere()
-> Result<(), Error> {
    let (origin_event_tx, mut origin_event_rx) = mpsc::channel(16);
    let (scheduler, _rx_from_worker, _operation_id, _action1_listener) =
        setup_worker_holding_a_finished_operation(Some(origin_event_tx)).await?;
    drop(scheduler.remove_timedout_workers(NOW_TIME + 1_000).await);
    assert!(logs_contain("Evicting worker from pool"));
    while let Ok(event) = origin_event_rx.try_recv() {
        if let Some(event::Event::Response(response)) = event.event.and_then(|e| e.event) {
            assert!(
                !matches!(
                    response.event,
                    Some(response_event::Event::ActionAttemptEnded(_))
                ),
                "{response:?}"
            );
        }
    }
    Ok(())
}

#[nativelink_test]
async fn live_worker_that_never_acknowledges_a_kill_is_evicted() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let (scheduler, mut rx_from_worker, _operation_id, _action1_listener) =
        setup_worker_holding_a_finished_operation(None).await?;

    // The kill is delivered, but the worker is wedged (nativelink#2672): it
    // keeps its keepalives up and never reports the operation.
    scheduler.kill_revoked_operations().await?;
    match rx_from_worker.try_recv().unwrap().update {
        Some(update_for_worker::Update::KillOperationRequest(_)) => {}
        v => panic!("Expected KillOperationRequest, got : {v:?}"),
    }

    // Inside the acknowledgement window the fresh keepalives shield it from
    // the ordinary worker timeout and nothing is evicted.
    scheduler
        .worker_keep_alive_received(&worker_id, NOW_TIME + 30, None)
        .await?;
    scheduler.remove_timedout_workers(NOW_TIME + 30).await?;
    assert!(!logs_contain("Evicting worker from pool"));

    // Past the window the worker is evicted despite looking alive; its
    // keepalives are exactly what would otherwise let the dead operation
    // hold the slot forever.
    scheduler
        .worker_keep_alive_received(&worker_id, NOW_TIME + 61, None)
        .await?;
    drop(scheduler.remove_timedout_workers(NOW_TIME + 61).await);
    assert!(logs_contain("did not acknowledge a kill in time"));
    assert!(logs_contain("Evicting worker from pool"));

    Ok(())
}

fn start_execute_digest(update: UpdateForWorker) -> (String, DigestInfo) {
    match update.update {
        Some(update_for_worker::Update::StartAction(start_execute)) => {
            let digest = start_execute
                .execute_request
                .and_then(|request| request.action_digest)
                .and_then(|digest| DigestInfo::try_from(digest).ok())
                .expect("StartExecute carries an action digest");
            (start_execute.operation_id, digest)
        }
        v => panic!("Expected StartAction, got : {v:?}"),
    }
}

/// A worker that frees up while the pass is past the head of the queue
/// gets the oldest waiting action, not the one the pass happens to be
/// reading. Three actions, one worker with one slot: the first takes the
/// slot; the pass reads the second, which waits; the worker finishes; the
/// pass reads the third, and the second must be the one dispatched.
#[nativelink_test]
async fn freed_capacity_mid_pass_goes_to_the_oldest_waiting_action_test() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let task_change_notify = Arc::new(Notify::new());
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        GatedQueueDb {
            inner: memory_awaited_action_db_factory(
                0,
                &task_change_notify.clone(),
                MockInstantWrapped::default,
            ),
            gate: gate.clone(),
            listing_gate: None,
        },
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );

    let (tx, mut rx_from_worker) = mpsc::channel(64);
    let worker = Worker::new(
        worker_id.clone(),
        PlatformProperties::default(),
        tx,
        NOW_TIME,
        1,
    );
    scheduler.add_worker(worker).await?;
    tokio::task::yield_now().await;
    verify_initial_connection_message(worker_id.clone(), &mut rx_from_worker).await;

    let digests = [
        DigestInfo::new([1u8; 32], 512),
        DigestInfo::new([2u8; 32], 512),
        DigestInfo::new([3u8; 32], 512),
    ];
    // The listeners stay alive so the actions keep their clients.
    let _listener_a =
        setup_action(&scheduler, digests[0], HashMap::new(), make_system_time(1)).await?;
    let _listener_b =
        setup_action(&scheduler, digests[1], HashMap::new(), make_system_time(2)).await?;
    let _listener_c =
        setup_action(&scheduler, digests[2], HashMap::new(), make_system_time(3)).await?;

    // The pass reads the first action: it takes the only slot.
    gate.add_permits(1);
    tokio::task::yield_now().await;
    let (first_operation_id, first_digest) =
        start_execute_digest(rx_from_worker.recv().await.unwrap());
    assert_eq!(first_digest, digests[0]);

    // The pass reads the second: the worker is full, so it waits.
    gate.add_permits(1);
    tokio::task::yield_now().await;
    assert!(
        poll!(Box::pin(rx_from_worker.recv())).is_pending(),
        "nothing should be dispatched while the worker is full"
    );

    // The worker finishes the first action while the pass is still running.
    let action_result = ActionResult {
        output_files: Vec::new(),
        output_folders: Vec::new(),
        output_file_symlinks: Vec::new(),
        output_directory_symlinks: Vec::new(),
        exit_code: 0,
        stdout_digest: DigestInfo::new([6u8; 32], 19),
        stderr_digest: DigestInfo::new([7u8; 32], 20),
        execution_metadata: ExecutionMetadata {
            worker: worker_id.to_string(),
            queued_timestamp: make_system_time(5),
            worker_start_timestamp: make_system_time(6),
            worker_completed_timestamp: make_system_time(7),
            input_fetch_start_timestamp: make_system_time(8),
            input_fetch_completed_timestamp: make_system_time(9),
            execution_start_timestamp: make_system_time(10),
            execution_completed_timestamp: make_system_time(11),
            output_upload_start_timestamp: make_system_time(12),
            output_upload_completed_timestamp: make_system_time(13),
        },
        server_logs: HashMap::default(),
        error: None,
        message: String::new(),
    };
    scheduler
        .update_action(
            &worker_id,
            &OperationId::from(first_operation_id),
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(action_result)),
        )
        .await?;

    // The pass reads the third action and finds room. The room goes to
    // the second action, which has waited longer.
    gate.add_permits(1);
    tokio::task::yield_now().await;
    let (_, dispatched) = start_execute_digest(rx_from_worker.recv().await.unwrap());
    assert_eq!(
        dispatched, digests[1],
        "the oldest waiting action takes the freed slot"
    );

    Ok(())
}

/// A completed result for `worker_id`, for tests that finish an action to
/// free its slot.
fn completed_result(worker_id: &WorkerId) -> ActionResult {
    ActionResult {
        output_files: Vec::new(),
        output_folders: Vec::new(),
        output_file_symlinks: Vec::new(),
        output_directory_symlinks: Vec::new(),
        exit_code: 0,
        stdout_digest: DigestInfo::new([6u8; 32], 19),
        stderr_digest: DigestInfo::new([7u8; 32], 20),
        execution_metadata: ExecutionMetadata {
            worker: worker_id.to_string(),
            queued_timestamp: make_system_time(5),
            worker_start_timestamp: make_system_time(6),
            worker_completed_timestamp: make_system_time(7),
            input_fetch_start_timestamp: make_system_time(8),
            input_fetch_completed_timestamp: make_system_time(9),
            execution_start_timestamp: make_system_time(10),
            execution_completed_timestamp: make_system_time(11),
            output_upload_start_timestamp: make_system_time(12),
            output_upload_completed_timestamp: make_system_time(13),
        },
        server_logs: HashMap::default(),
        error: None,
        message: String::new(),
    }
}

/// Parked actions are offered room in the order the queue listed them, not
/// shape by shape. Two actions fill a two-slot worker; three more of two
/// shapes park in listing order A1, B1, A2; both slots free up mid-pass;
/// A1 and B1 must take them, not A1 and A2.
#[nativelink_test]
async fn room_opening_mid_pass_keeps_the_listing_order_across_shapes() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let task_change_notify = Arc::new(Notify::new());
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            ..SimpleSpec::default()
        },
        GatedQueueDb {
            inner: memory_awaited_action_db_factory(
                0,
                &task_change_notify.clone(),
                MockInstantWrapped::default,
            ),
            gate: gate.clone(),
            listing_gate: None,
        },
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );

    let (tx, mut rx_from_worker) = mpsc::channel(64);
    let worker = Worker::new(
        worker_id.clone(),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(8),
        )])),
        tx,
        NOW_TIME,
        2,
    );
    scheduler.add_worker(worker).await?;
    tokio::task::yield_now().await;
    verify_initial_connection_message(worker_id.clone(), &mut rx_from_worker).await;

    let cpu = |n: &str| HashMap::from([("cpu_count".to_string(), n.to_string())]);
    let digests: Vec<DigestInfo> = (1..=6u8).map(|i| DigestInfo::new([i; 32], 512)).collect();
    // Listing order: two fillers, then A1 (cpu 1), B1 (cpu 2), A2 (cpu 1),
    // then one more to read after the room opens.
    let shapes = ["1", "1", "1", "2", "1", "1"];
    // The listeners stay alive so the actions keep their clients.
    let _listeners =
        futures::future::try_join_all(digests.iter().enumerate().map(|(i, digest)| {
            setup_action(
                &scheduler,
                *digest,
                cpu(shapes[i]),
                make_system_time(u64::try_from(i).unwrap() + 1),
            )
        }))
        .await?;

    // The two fillers take the two slots.
    gate.add_permits(2);
    tokio::task::yield_now().await;
    let (first_id, first) = start_execute_digest(rx_from_worker.recv().await.unwrap());
    let (second_id, second) = start_execute_digest(rx_from_worker.recv().await.unwrap());
    assert_eq!((first, second), (digests[0], digests[1]));

    // A1, B1 and A2 are read while the worker is full and park.
    gate.add_permits(3);
    tokio::task::yield_now().await;
    assert!(poll!(Box::pin(rx_from_worker.recv())).is_pending());

    // Both fillers finish while the pass is still running.
    for id in [first_id, second_id] {
        scheduler
            .update_action(
                &worker_id,
                &OperationId::from(id),
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    completed_result(&worker_id),
                )),
            )
            .await?;
    }

    // The pass reads the sixth action and sees the room. It goes to A1 then
    // B1, the two oldest parked, whatever their shapes.
    gate.add_permits(1);
    tokio::task::yield_now().await;
    let (_, third) = start_execute_digest(rx_from_worker.recv().await.unwrap());
    let (_, fourth) = start_execute_digest(rx_from_worker.recv().await.unwrap());
    assert_eq!(
        (third, fourth),
        (digests[2], digests[3]),
        "room goes to the parked actions in listing order, across shapes"
    );
    assert!(
        poll!(Box::pin(rx_from_worker.recv())).is_pending(),
        "the worker is full again"
    );
    Ok(())
}

/// A keepalive reporting more free memory is room opening, the same as an
/// action finishing: with the live memory veto on, the older action parked
/// for lack of reported memory takes it, not the newer one the pass reads
/// next.
#[nativelink_test]
async fn a_higher_memory_report_mid_pass_goes_to_the_oldest_waiting_action() -> Result<(), Error> {
    let worker_id = WorkerId("worker_id".to_string());
    let task_change_notify = Arc::new(Notify::new());
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let listing_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "memory_kb".to_string(),
                PropertyType::Minimum,
            )])),
            live_memory_veto: Some("memory_kb".to_string()),
            ..SimpleSpec::default()
        },
        GatedQueueDb {
            inner: memory_awaited_action_db_factory(
                0,
                &task_change_notify.clone(),
                MockInstantWrapped::default,
            ),
            gate: gate.clone(),
            listing_gate: Some(listing_gate.clone()),
        },
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );

    let (tx, mut rx_from_worker) = mpsc::channel(64);
    let worker = Worker::new(
        worker_id.clone(),
        PlatformProperties::new(HashMap::from([(
            "memory_kb".to_string(),
            PlatformPropertyValue::Minimum(100_000),
        )])),
        tx,
        NOW_TIME,
        1,
    );
    scheduler.add_worker(worker).await?;
    tokio::task::yield_now().await;
    verify_initial_connection_message(worker_id.clone(), &mut rx_from_worker).await;
    // The worker says it has almost nothing free.
    scheduler
        .worker_keep_alive_received(
            &worker_id,
            NOW_TIME + 1,
            Some(WorkerLoad {
                free_memory_kb: 1_000,
            }),
        )
        .await?;

    let memory = HashMap::from([("memory_kb".to_string(), "2000".to_string())]);
    let digests = [
        DigestInfo::new([1u8; 32], 512),
        DigestInfo::new([2u8; 32], 512),
    ];
    let _listener_a =
        setup_action(&scheduler, digests[0], memory.clone(), make_system_time(1)).await?;
    let _listener_b = setup_action(&scheduler, digests[1], memory, make_system_time(2)).await?;

    // Both are queued before the pass lists the queue, so one pass reads
    // both. It reads the older action first: vetoed for memory, it parks.
    listing_gate.add_permits(1);
    gate.add_permits(1);
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(poll!(Box::pin(rx_from_worker.recv())).is_pending());

    // The resident process exits and the next keepalive says so.
    scheduler
        .worker_keep_alive_received(
            &worker_id,
            NOW_TIME + 2,
            Some(WorkerLoad {
                free_memory_kb: 50_000,
            }),
        )
        .await?;

    // The pass reads the newer action and finds room; the room is the
    // older action's.
    gate.add_permits(1);
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    let (_, dispatched) = start_execute_digest(rx_from_worker.recv().await.unwrap());
    assert_eq!(
        dispatched, digests[0],
        "the oldest waiting action takes the room a memory report opened"
    );
    Ok(())
}

/// How the insert times of a burst of actions are spread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Spread {
    /// Every action carries the same timestamp.
    Identical,
    NanosApart,
    MillisApart,
    /// Evenly over 999 ms.
    OverASecond,
}

impl Spread {
    const ALL: [Self; 4] = [
        Self::Identical,
        Self::NanosApart,
        Self::MillisApart,
        Self::OverASecond,
    ];

    /// Nanoseconds after the burst's first insert for action `index` of
    /// `count`.
    fn offset_nanos(self, index: usize, count: usize) -> u64 {
        let index = index as u64;
        match self {
            Self::Identical => 0,
            Self::NanosApart => index,
            Self::MillisApart => index * 1_000_000,
            Self::OverASecond => index * 999_000_000 / (count.max(2) as u64 - 1),
        }
    }
}

/// What opens room on the worker while a matching pass is under way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Room {
    /// The running action finishes and frees the worker's only slot.
    SlotFreed,
    /// A keepalive reports more free memory, with the live memory veto on.
    MoreMemoryReported,
}

/// The digest of action `index` of a burst: distinct, so nothing coalesces.
fn burst_digest(index: usize) -> DigestInfo {
    let mut hash = [0xb5u8; 32];
    hash[..8].copy_from_slice(&(index as u64).to_be_bytes());
    DigestInfo::new(hash, 512)
}

/// The next action the worker is told to start: its operation id and its
/// place in the burst.
async fn next_dispatch(
    rx_from_worker: &mut mpsc::Receiver<UpdateForWorker>,
    index_of: &HashMap<DigestInfo, usize>,
    case: &str,
) -> (String, usize) {
    let update = tokio::time::timeout(Duration::from_mins(1), rx_from_worker.recv())
        .await
        .unwrap_or_else(|_| panic!("{case}: nothing was dispatched within a minute"))
        .expect("the worker's stream stays open");
    let (operation_id, digest) = start_execute_digest(update);
    (operation_id, index_of[&digest])
}

/// `count` actions of one priority, queued before the pass lists them, on
/// one worker with one slot. The pass reads `read_before_room` of them, room
/// opens, and the pass reads on. The room must go to the oldest action
/// waiting, not to the one the pass reads next; and so must the slot each
/// time it frees after that.
async fn check_room_opening_mid_pass(
    backend: Backend,
    count: usize,
    spread: Spread,
    read_before_room: usize,
    room: Room,
) -> Result<(), Error> {
    let case = format!(
        "{backend:?}, {count} actions, {spread:?}, room after {read_before_room} read, {room:?}"
    );
    let worker_id = WorkerId("worker_id".to_string());
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let listing_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let spec = match room {
        Room::SlotFreed => SimpleSpec::default(),
        Room::MoreMemoryReported => SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "memory_kb".to_string(),
                PropertyType::Minimum,
            )])),
            live_memory_veto: Some("memory_kb".to_string()),
            ..SimpleSpec::default()
        },
    };
    // Operation ids count up with the burst, so equal timestamps have a
    // known order: the queue lists equal sort keys highest id first.
    let next_id = Arc::new(AtomicU64::new(0));
    let built = gated_scheduler_on(
        backend,
        &spec,
        gate.clone(),
        Some(listing_gate.clone()),
        move || OperationId::from(format!("op-{:06}", next_id.fetch_add(1, Ordering::AcqRel))),
    )
    .await?;
    let scheduler = &built.scheduler;

    let (worker_properties, action_properties) = match room {
        Room::SlotFreed => (PlatformProperties::default(), HashMap::new()),
        Room::MoreMemoryReported => (
            PlatformProperties::new(HashMap::from([(
                "memory_kb".to_string(),
                PlatformPropertyValue::Minimum(100_000),
            )])),
            HashMap::from([("memory_kb".to_string(), "2000".to_string())]),
        ),
    };
    let (tx, mut rx_from_worker) = mpsc::channel(64);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            worker_properties,
            tx,
            NOW_TIME,
            1,
        ))
        .await?;
    tokio::task::yield_now().await;
    verify_initial_connection_message(worker_id.clone(), &mut rx_from_worker).await;
    if room == Room::MoreMemoryReported {
        // The worker says it has almost nothing free.
        scheduler
            .worker_keep_alive_received(
                &worker_id,
                NOW_TIME + 1,
                Some(WorkerLoad {
                    free_memory_kb: 1_000,
                }),
            )
            .await?;
    }

    // The listeners stay alive so the actions keep their clients.
    let mut listeners = Vec::with_capacity(count);
    let mut index_of = HashMap::with_capacity(count);
    let mut insert_times = Vec::with_capacity(count);
    for index in 0..count {
        let digest = burst_digest(index);
        index_of.insert(digest, index);
        let inserted = SystemTime::UNIX_EPOCH
            + Duration::from_secs(NOW_TIME)
            + Duration::from_nanos(spread.offset_nanos(index, count));
        insert_times.push(inserted);
        let mut action_info = make_base_action_info(inserted, digest);
        let action = Arc::make_mut(&mut action_info);
        action.platform_properties.clone_from(&action_properties);
        // Uncacheable, so the store backend does not spend its 20 ms
        // duplicate check on each of them.
        if let ActionUniqueQualifier::Cacheable(key) = &action.unique_qualifier {
            action.unique_qualifier = ActionUniqueQualifier::Uncacheable(key.clone());
        }
        listeners.push(
            scheduler
                .add_action(OperationId::default(), action_info)
                .await?,
        );
    }
    let mut oldest_first: Vec<usize> = (0..count).collect();
    // SystemTime has 100 ns precision on Windows, so distinct offsets can tie.
    // Order by the timestamps actually submitted, with the same id tie-breaker.
    oldest_first.sort_by_key(|&index| (insert_times[index], core::cmp::Reverse(index)));
    let finish = async |operation_id: String| {
        scheduler
            .update_action(
                &worker_id,
                &OperationId::from(operation_id),
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    completed_result(&worker_id),
                )),
            )
            .await
    };

    if let Some(fake_redis) = &built.fake_redis {
        fake_redis.reset_command_counts();
    }
    // One pass lists the whole queue and reads `read_before_room` of it.
    listing_gate.add_permits(1);
    let mut waiting = oldest_first.as_slice();
    let running = if room == Room::SlotFreed {
        // The first action read takes the slot; the rest read so far wait.
        gate.add_permits(1);
        let (operation_id, index) = next_dispatch(&mut rx_from_worker, &index_of, &case).await;
        assert_eq!(
            index, waiting[0],
            "{case}: the oldest action takes the slot"
        );
        waiting = &waiting[1..];
        gate.add_permits(read_before_room - 1);
        Some(operation_id)
    } else {
        gate.add_permits(read_before_room);
        None
    };
    tokio::time::timeout(Duration::from_mins(1), async {
        while gate.available_permits() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{case}: the pass did not read {read_before_room} actions"));
    assert!(
        poll!(Box::pin(rx_from_worker.recv())).is_pending(),
        "{case}: nothing is dispatched while the worker has no room"
    );

    if let Some(fake_redis) = &built.fake_redis {
        // Keepalive reads can run ahead by one bounded page. Assignment
        // uses the listed record without reading it again. A pass that
        // reread the whole queue per dispatch would be far over this.
        const KEEPALIVE_PAGE_SIZE: u64 = 128;
        let counts = fake_redis.command_counts();
        let count_of = |command: &str| counts.get(command).copied().unwrap_or_default();
        assert_eq!(count_of("FT.AGGREGATE"), 1, "{case}: one listing a pass");
        assert!(
            count_of("HMGET") <= read_before_room as u64 + KEEPALIVE_PAGE_SIZE,
            "{case}: {} record reads for {read_before_room} actions read",
            count_of("HMGET")
        );
    }
    match running {
        Some(operation_id) => finish(operation_id).await?,
        None => {
            scheduler
                .worker_keep_alive_received(
                    &worker_id,
                    NOW_TIME + 2,
                    Some(WorkerLoad {
                        free_memory_kb: 50_000,
                    }),
                )
                .await?;
        }
    }
    // The rest of this pass, and every pass after it, reads freely.
    gate.add_permits(1 << 40);
    listing_gate.add_permits(1 << 40);

    for &oldest_waiting in waiting.iter().take(3) {
        let (operation_id, index) = next_dispatch(&mut rx_from_worker, &index_of, &case).await;
        assert_eq!(
            index, oldest_waiting,
            "{case}: room goes to the oldest waiting action, in operation {operation_id}"
        );
        finish(operation_id).await?;
    }
    drop(listeners);
    Ok(())
}

/// Where in a pass over `count` actions room opens: after the first read,
/// half way, one before the end and at the end.
fn positions_in_a_pass(count: usize) -> Vec<usize> {
    let mut positions = vec![1, count / 2, count - 1, count];
    positions.retain(|&position| position >= 1);
    positions.dedup();
    positions
}

/// A burst of equal-priority actions is served oldest first even when room
/// opens in the middle of the pass that is reading it, on both backends:
/// the room goes to the oldest action waiting, not to the one under the
/// pass's cursor. Equal timestamps go in the order the queue lists them.
#[nativelink_test]
async fn room_opening_mid_pass_serves_a_burst_oldest_first() -> Result<(), Error> {
    for backend in Backend::ALL {
        for count in [1, 2, 16] {
            for spread in Spread::ALL {
                for read_before_room in positions_in_a_pass(count) {
                    for room in [Room::SlotFreed, Room::MoreMemoryReported] {
                        check_room_opening_mid_pass(backend, count, spread, read_before_room, room)
                            .await?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// The same at the size the order was first seen to break: 1,000 actions
/// queued inside a second, and 2,000. Every combination runs on the memory
/// backend at 1,000 and one of each spread and position at 2,000. On the
/// fake Redis a burst of 1,000 takes seconds to queue, so it runs the one
/// row: a millisecond apart, the slot freed half way through the pass.
#[nativelink_test]
async fn room_opening_mid_pass_serves_a_thousand_actions_oldest_first() -> Result<(), Error> {
    let rooms = [Room::SlotFreed, Room::MoreMemoryReported];
    for spread in Spread::ALL {
        for read_before_room in positions_in_a_pass(1000) {
            for room in rooms {
                check_room_opening_mid_pass(Backend::Memory, 1000, spread, read_before_room, room)
                    .await?;
            }
        }
    }
    for (nth, (spread, read_before_room)) in Spread::ALL
        .into_iter()
        .zip(positions_in_a_pass(2000))
        .enumerate()
    {
        check_room_opening_mid_pass(
            Backend::Memory,
            2000,
            spread,
            read_before_room,
            rooms[nth % 2],
        )
        .await?;
    }
    check_room_opening_mid_pass(
        Backend::FakeRedis,
        1000,
        Spread::MillisApart,
        500,
        Room::SlotFreed,
    )
    .await
}

/// Yields until the fake Redis has seen no command for a while, so the
/// commands counted next are the ones the step under test causes, not the
/// tail of the work before it.
async fn until_redis_is_quiet(fake_redis: &FakeRedisBackend<RedisSubscriptionManager>) {
    let mut seen = fake_redis.commands_total();
    let mut quiet = 0;
    for _ in 0..100_000 {
        tokio::task::yield_now().await;
        let now = fake_redis.commands_total();
        if now == seen {
            quiet += 1;
            if quiet == 256 {
                return;
            }
        } else {
            seen = now;
            quiet = 0;
        }
    }
    panic!("the fake Redis never went quiet");
}

/// What one keepalive costs: the Redis commands it causes and the messages
/// it sends the worker, for a worker holding `in_flight` operations. With
/// `report` it is a keepalive of today's shape, with the worker's load and
/// the operations it runs; without, an older worker's, with neither.
async fn one_keepalive(in_flight: usize, report: bool) -> Result<(u64, usize), Error> {
    let BackendScheduler {
        scheduler,
        fake_redis,
        ..
    } = scheduler_on(
        Backend::FakeRedis,
        &SimpleSpec {
            worker_timeout_s: WORKER_TIMEOUT_S,
            ..SimpleSpec::default()
        },
    )
    .await?;
    let fake_redis = fake_redis.expect("the fake Redis backend has a server");
    let worker_id = WorkerId("worker_id".to_string());
    let (tx, mut rx_from_worker) = mpsc::channel(in_flight + 16);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::default(),
            tx,
            NOW_TIME,
            0,
        ))
        .await?;
    tokio::task::yield_now().await;
    verify_initial_connection_message(worker_id.clone(), &mut rx_from_worker).await;

    // The listeners stay alive so the actions keep their clients.
    let mut listeners = Vec::with_capacity(in_flight);
    for index in 0..in_flight {
        let mut action_info = make_base_action_info(make_system_time(1), burst_digest(index));
        let action = Arc::make_mut(&mut action_info);
        // Uncacheable, so the store backend does not spend its 20 ms
        // duplicate check on each of them.
        if let ActionUniqueQualifier::Cacheable(key) = &action.unique_qualifier {
            action.unique_qualifier = ActionUniqueQualifier::Uncacheable(key.clone());
        }
        listeners.push(
            scheduler
                .add_action(OperationId::default(), action_info)
                .await?,
        );
    }
    let mut running = Vec::with_capacity(in_flight);
    while running.len() < in_flight {
        let update = tokio::time::timeout(Duration::from_mins(1), rx_from_worker.recv())
            .await
            .unwrap_or_else(|_| panic!("{in_flight} in flight: only {} dispatched", running.len()))
            .expect("the worker's stream stays open");
        let (operation_id, _) = start_execute_digest(update);
        let operation_id = OperationId::from(operation_id);
        scheduler
            .worker_dispatch_accepted(&worker_id, &operation_id)
            .await?;
        running.push(operation_id);
    }
    until_redis_is_quiet(&fake_redis).await;

    fake_redis.reset_command_counts();
    let load = report.then_some(WorkerLoad {
        free_memory_kb: 1_000_000,
    });
    scheduler
        .worker_keep_alive_received(&worker_id, NOW_TIME + 1, load)
        .await?;
    if report {
        scheduler
            .worker_running_operations_reported(&worker_id, running)
            .await?;
    }
    until_redis_is_quiet(&fake_redis).await;
    // The total counts from the start; the counts by command are the ones a
    // reset clears.
    let commands: u64 = fake_redis.command_counts().values().sum();
    let mut messages = 0;
    while rx_from_worker.try_recv().is_ok() {
        messages += 1;
    }

    // Whatever its shape, the keepalive keeps the worker alive: a timeout
    // sweep just short of the worker timeout leaves it in the pool, so a
    // keepalive after it still finds it.
    drop(
        scheduler
            .remove_timedout_workers(NOW_TIME + WORKER_TIMEOUT_S)
            .await,
    );
    scheduler
        .worker_keep_alive_received(&worker_id, NOW_TIME + WORKER_TIMEOUT_S, None)
        .await
        .unwrap_or_else(|err| {
            panic!("{in_flight} in flight, report {report}: the worker was evicted: {err:?}")
        });
    drop(listeners);
    Ok((commands, messages))
}

/// One keepalive costs the store the same however many operations the
/// worker holds: the operations it reports running need no write, so a
/// worker with hundreds in flight does not make its own keepalive slow
/// enough to time it out. It sends the worker at most one message, and an
/// older worker's keepalive, with no load and no report, keeps it alive
/// all the same.
#[nativelink_test]
async fn a_keepalive_costs_the_same_however_many_operations_the_worker_holds() -> Result<(), Error>
{
    // A keepalive can start a matching pass, which lists the queue; that is
    // the whole of its store work.
    const MOST_COMMANDS: u64 = 4;
    for report in [true, false] {
        let mut costs = Vec::new();
        for in_flight in [0, 1, 100, 500] {
            let (commands, messages) = one_keepalive(in_flight, report).await?;
            assert!(
                messages <= 1,
                "{in_flight} in flight, report {report}: {messages} messages to the worker"
            );
            costs.push((in_flight, commands));
        }
        assert!(
            costs.iter().all(|&(_, commands)| commands <= MOST_COMMANDS),
            "report {report}: Redis commands for one keepalive by operations held: {costs:?}"
        );
    }
    Ok(())
}

/// A peer wins exactly one assignment against a real awaited-action DB.
#[derive(MetricsComponent)]
struct AssignmentRaceDb<A: AwaitedActionDb> {
    inner: A,
    contended_digest: DigestInfo,
    lose_assignment: AtomicBool,
}

impl<A: AwaitedActionDb> AwaitedActionDb for AssignmentRaceDb<A> {
    type Subscriber = A::Subscriber;

    async fn get_awaited_action_by_id(
        &self,
        client_operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner
            .get_awaited_action_by_id(client_operation_id)
            .await
    }

    async fn get_all_awaited_actions(
        &self,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.inner.get_all_awaited_actions().await
    }

    async fn get_by_operation_id(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner.get_by_operation_id(operation_id).await
    }

    async fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.inner
            .get_range_of_actions(state, start, end, desc)
            .await
    }

    async fn update_awaited_action(&self, mut action: AwaitedAction) -> Result<(), Error> {
        if action.state().stage == ActionStage::Executing
            && action.action_info().digest() == self.contended_digest
            && self.lose_assignment.swap(false, Ordering::AcqRel)
        {
            // A peer commits the assignment before this scheduler's CAS.
            action.set_worker_id(
                Some(WorkerId("peer-worker".to_string())),
                make_system_time(0),
            );
            self.inner.update_awaited_action(action).await?;
            return Err(make_err!(
                Code::Aborted,
                "Another scheduler won the assignment"
            ));
        }
        self.inner.update_awaited_action(action).await
    }

    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
        no_event_action_timeout: Duration,
    ) -> Result<Self::Subscriber, Error> {
        self.inner
            .add_action(client_operation_id, action_info, no_event_action_timeout)
            .await
    }
}

async fn check_lost_assignment_skips_only_the_action(park_first: bool) -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let notify = Arc::new(Notify::new());
    let listing_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let digests = [
        DigestInfo::new([201; 32], 512),
        DigestInfo::new([202; 32], 512),
        DigestInfo::new([203; 32], 512),
    ];
    let (pass_tx, mut pass_rx) = mpsc::unbounded_channel();
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            executing_sweep_interval_s: -1,
            fallback_match_interval_s: -1,
            worker_match_logging_interval_s: if park_first { -1 } else { 1 },
            ..Default::default()
        },
        GatedQueueDb {
            inner: AssignmentRaceDb {
                inner: memory_awaited_action_db_factory(0, &notify, MockInstantWrapped::default),
                contended_digest: digests[0],
                lose_assignment: AtomicBool::new(true),
            },
            gate: gate.clone(),
            listing_gate: Some(listing_gate.clone()),
        },
        move || {
            let pass_tx = pass_tx.clone();
            async move {
                pass_tx.send(()).unwrap();
            }
        },
        notify,
        MockInstantWrapped::default,
        None,
    );
    let mut worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("local-worker".to_string()),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(10),
        )])),
    )
    .await?;
    let _blocker = if park_first {
        Some(
            setup_action(
                &scheduler,
                DigestInfo::new([200; 32], 512),
                HashMap::from([("cpu_count".to_string(), "10".to_string())]),
                make_system_time(0) - Duration::from_secs(1),
            )
            .await?,
        )
    } else {
        None
    };
    let mut listeners = Vec::new();
    for (i, digest) in digests.into_iter().enumerate() {
        listeners.push(
            setup_action(
                &scheduler,
                digest,
                HashMap::from([(
                    "cpu_count".to_string(),
                    if i == 2 { "2" } else { "1" }.to_string(),
                )]),
                make_system_time(i as u64),
            )
            .await?,
        );
    }
    listing_gate.add_permits(1);
    if park_first {
        gate.add_permits(1);
        let (operation_id, _) = start_execute_digest(worker_rx.recv().await.unwrap());
        // The two actions sharing a shape park behind the full worker.
        gate.add_permits(2);
        tokio::task::yield_now().await;
        assert_eq!(worker_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        let worker_id = WorkerId("local-worker".to_string());
        scheduler
            .update_action(
                &worker_id,
                &OperationId::from(operation_id),
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    completed_result(&worker_id),
                )),
            )
            .await?;
        // Reading the last action triggers a replay of the parked pair.
        gate.add_permits(1);
    } else {
        gate.add_permits(3);
    }
    tokio::time::timeout(Duration::from_secs(5), pass_rx.recv())
        .await
        .unwrap()
        .unwrap();
    // The first action belongs to the peer. Both remaining actions run
    // in this pass, including the one with the same property shape.
    assert_eq!(
        start_execute_digest(worker_rx.try_recv().unwrap()).1,
        digests[1]
    );
    assert_eq!(
        start_execute_digest(worker_rx.try_recv().unwrap()).1,
        digests[2]
    );
    assert_eq!(worker_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    assert_eq!(
        listeners[1].as_state().await?.0.stage,
        ActionStage::Executing
    );
    Ok(())
}

#[nativelink_test]
async fn lost_assignment_skips_only_the_lost_action() -> Result<(), Error> {
    check_lost_assignment_skips_only_the_action(false).await?;
    // The listing gate allows only one query per pass; enabling diagnostics
    // must not issue another queue or executing listing before it finishes.
    assert!(logs_contain("Oldest actions in the matching pass"));
    Ok(())
}

#[nativelink_test]
async fn lost_parked_assignment_skips_only_the_lost_action() -> Result<(), Error> {
    check_lost_assignment_skips_only_the_action(true).await
}

/// Shared test DB wrapper that simulates peer CAS race losses on selected
/// action digests and optionally signals/gates completions deterministically.
#[derive(MetricsComponent)]
struct ContendedRaceDb<A: AwaitedActionDb> {
    inner: A,
    contended_digests: HashSet<DigestInfo>,
    lost_race_gate: Option<Arc<tokio::sync::Semaphore>>,
    lost_race_notify: Option<Arc<tokio::sync::Semaphore>>,
    win_gate: Option<Arc<tokio::sync::Semaphore>>,
}

impl<A: AwaitedActionDb> AwaitedActionDb for ContendedRaceDb<A> {
    type Subscriber = A::Subscriber;

    async fn get_awaited_action_by_id(
        &self,
        client_operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner
            .get_awaited_action_by_id(client_operation_id)
            .await
    }

    async fn get_all_awaited_actions(
        &self,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.inner.get_all_awaited_actions().await
    }

    async fn get_by_operation_id(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner.get_by_operation_id(operation_id).await
    }

    async fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.inner
            .get_range_of_actions(state, start, end, desc)
            .await
    }

    async fn update_awaited_action(&self, mut action: AwaitedAction) -> Result<(), Error> {
        if action.state().stage == ActionStage::Executing {
            if self
                .contended_digests
                .contains(&action.action_info().digest())
            {
                if let Some(gate) = &self.lost_race_gate {
                    gate.acquire().await.unwrap().forget();
                }
                action.set_worker_id(
                    Some(WorkerId("peer-worker".to_string())),
                    make_system_time(0),
                );
                self.inner.update_awaited_action(action).await?;
                if let Some(notify) = &self.lost_race_notify {
                    notify.add_permits(1);
                }
                return Err(make_err!(
                    Code::Aborted,
                    "Another scheduler won the assignment"
                ));
            }
            if let Some(win_gate) = &self.win_gate {
                win_gate.acquire().await.unwrap().forget();
            }
        }
        self.inner.update_awaited_action(action).await
    }

    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
        no_event_action_timeout: Duration,
    ) -> Result<Self::Subscriber, Error> {
        self.inner
            .add_action(client_operation_id, action_info, no_event_action_timeout)
            .await
    }
}

#[nativelink_test]
async fn consecutive_lost_assignments_back_off_contended_shape() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let notify = Arc::new(Notify::new());
    let listing_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let lost_race_notify = Arc::new(tokio::sync::Semaphore::new(0));
    let digests = [
        DigestInfo::new([211; 32], 512),
        DigestInfo::new([212; 32], 512),
        DigestInfo::new([213; 32], 512),
        DigestInfo::new([214; 32], 512),
    ];
    let (pass_tx, mut pass_rx) = mpsc::unbounded_channel();
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            executing_sweep_interval_s: -1,
            fallback_match_interval_s: -1,
            worker_match_logging_interval_s: -1,
            ..Default::default()
        },
        GatedQueueDb {
            inner: ContendedRaceDb {
                inner: memory_awaited_action_db_factory(0, &notify, MockInstantWrapped::default),
                contended_digests: HashSet::from([digests[0], digests[1]]),
                lost_race_gate: None,
                lost_race_notify: Some(lost_race_notify.clone()),
                win_gate: None,
            },
            gate: gate.clone(),
            listing_gate: Some(listing_gate.clone()),
        },
        move || {
            let pass_tx = pass_tx.clone();
            async move {
                pass_tx.send(()).unwrap();
            }
        },
        notify,
        MockInstantWrapped::default,
        None,
    );
    let mut worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("local-worker".to_string()),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(10),
        )])),
    )
    .await?;
    let mut listeners = Vec::new();
    for (i, digest) in digests.into_iter().enumerate() {
        listeners.push(
            setup_action(
                &scheduler,
                digest,
                HashMap::from([(
                    "cpu_count".to_string(),
                    if i == 3 { "2" } else { "1" }.to_string(),
                )]),
                make_system_time(i as u64),
            )
            .await?,
        );
    }
    listing_gate.add_permits(1);
    // Release the first two actions and wait deterministically until both lose
    // their CAS race and mark cpu_count=1 contended before reading the third.
    gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(5), lost_race_notify.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(5), pass_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // The third action shares the contended shape and is skipped for this pass;
    // the fourth action has a different shape and still dispatches normally.
    assert_eq!(
        start_execute_digest(worker_rx.try_recv().unwrap()).1,
        digests[3]
    );
    assert_eq!(worker_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    assert_eq!(listeners[2].as_state().await?.0.stage, ActionStage::Queued);
    assert_eq!(
        listeners[3].as_state().await?.0.stage,
        ActionStage::Executing
    );
    Ok(())
}

#[nativelink_test]
async fn contended_shape_probes_after_stride_and_recovers_on_sent() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let notify = Arc::new(Notify::new());
    let listing_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let lost_race_notify = Arc::new(tokio::sync::Semaphore::new(0));
    let digests: Vec<DigestInfo> = (0u8..20)
        .map(|i| DigestInfo::new([220 + i; 32], 512))
        .collect();
    let (pass_tx, mut pass_rx) = mpsc::unbounded_channel();
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            executing_sweep_interval_s: -1,
            fallback_match_interval_s: -1,
            worker_match_logging_interval_s: -1,
            ..Default::default()
        },
        GatedQueueDb {
            inner: ContendedRaceDb {
                inner: memory_awaited_action_db_factory(0, &notify, MockInstantWrapped::default),
                contended_digests: HashSet::from([digests[0], digests[1]]),
                lost_race_gate: None,
                lost_race_notify: Some(lost_race_notify.clone()),
                win_gate: None,
            },
            gate: gate.clone(),
            listing_gate: Some(listing_gate.clone()),
        },
        move || {
            let pass_tx = pass_tx.clone();
            async move {
                pass_tx.send(()).unwrap();
            }
        },
        notify,
        MockInstantWrapped::default,
        None,
    );
    let mut worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("local-worker".to_string()),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(20),
        )])),
    )
    .await?;
    let mut listeners = Vec::new();
    for (i, &digest) in digests.iter().enumerate() {
        listeners.push(
            setup_action(
                &scheduler,
                digest,
                HashMap::from([("cpu_count".to_string(), "1".to_string())]),
                make_system_time(i as u64),
            )
            .await?,
        );
    }

    listing_gate.add_permits(1);
    // First two actions lose their CAS race and activate the initial skip
    // stride (16 actions) for cpu_count=1.
    gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(5), lost_race_notify.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();

    // Release actions 2..=18: 2..=17 (16 actions) are skipped, and action 18
    // is dispatched as the probe.
    gate.add_permits(17);
    let probe_exec = tokio::time::timeout(Duration::from_secs(5), worker_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(start_execute_digest(probe_exec).1, digests[18]);

    // Yield briefly so the pass processes `Dispatch::Sent` for the probe and
    // clears contention before reading action 19.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), pass_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Action 19 must dispatch immediately instead of being skipped by the
    // pre-armed next stride, while actions 2..=17 remain queued.
    let recovered_exec = tokio::time::timeout(Duration::from_secs(5), worker_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(start_execute_digest(recovered_exec).1, digests[19]);
    assert_eq!(worker_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    for listener in &listeners[2..18] {
        assert_eq!(listener.as_state().await?.0.stage, ActionStage::Queued);
    }
    assert_eq!(
        listeners[18].as_state().await?.0.stage,
        ActionStage::Executing
    );
    assert_eq!(
        listeners[19].as_state().await?.0.stage,
        ActionStage::Executing
    );
    Ok(())
}

#[nativelink_test]
async fn do_try_match_with_outcome_reports_zero_dispatch_vs_mixed_contended_pass()
-> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let notify = Arc::new(Notify::new());
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let lost_race_notify = Arc::new(tokio::sync::Semaphore::new(0));
    let digests = [
        DigestInfo::new([241; 32], 512),
        DigestInfo::new([242; 32], 512),
        DigestInfo::new([243; 32], 512),
        DigestInfo::new([244; 32], 512),
        DigestInfo::new([245; 32], 512),
        DigestInfo::new([246; 32], 512),
    ];
    let (bg_started_tx, mut bg_started_rx) = mpsc::unbounded_channel();
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            executing_sweep_interval_s: -1,
            fallback_match_interval_s: -1,
            worker_match_logging_interval_s: -1,
            ..Default::default()
        },
        GatedQueueDb {
            inner: ContendedRaceDb {
                inner: memory_awaited_action_db_factory(0, &notify, MockInstantWrapped::default),
                contended_digests: HashSet::from([digests[0], digests[1], digests[3], digests[4]]),
                lost_race_gate: None,
                lost_race_notify: Some(lost_race_notify.clone()),
                win_gate: None,
            },
            gate: gate.clone(),
            listing_gate: None,
        },
        move || {
            let bg_started_tx = bg_started_tx.clone();
            async move {
                let _ = bg_started_tx.send(());
                // Park the background loop after the initial empty pass so
                // this test drives `do_try_match_with_outcome_for_test` directly.
                std::future::pending::<()>().await;
            }
        },
        notify,
        MockInstantWrapped::default,
        None,
    );
    let mut worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("local-worker".to_string()),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(10),
        )])),
    )
    .await?;
    // Wait for the background task's initial empty pass to park.
    tokio::time::timeout(Duration::from_secs(5), bg_started_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Pass 1 (zero-dispatch contended): 3 actions of cpu_count=1; first two
    // lose race, third (digests[2]) is skipped -> returns Ok(true).
    let mut listeners = Vec::new();
    for (i, &digest) in digests[..3].iter().enumerate() {
        listeners.push(
            setup_action(
                &scheduler,
                digest,
                HashMap::from([("cpu_count".to_string(), "1".to_string())]),
                make_system_time(i as u64 + 10),
            )
            .await?,
        );
    }
    let pass1 = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.do_try_match_with_outcome_for_test().await }
    });
    gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(5), lost_race_notify.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    gate.add_permits(1);
    let contended_without_dispatch = tokio::time::timeout(Duration::from_secs(5), pass1)
        .await
        .unwrap()
        .unwrap()?;
    assert!(contended_without_dispatch);
    assert_eq!(worker_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));

    // Pass 2 (mixed contended): enqueue two earlier-timestamped contended
    // cpu_count=1 actions (digests[3], digests[4]) ahead of digests[2] plus
    // a cpu_count=2 action (digests[5]). cpu_count=1 loses 2 races and skips
    // digests[2], while cpu_count=2 dispatches -> returns Ok(false).
    for (i, &digest) in digests[3..5].iter().enumerate() {
        listeners.push(
            setup_action(
                &scheduler,
                digest,
                HashMap::from([("cpu_count".to_string(), "1".to_string())]),
                make_system_time(i as u64),
            )
            .await?,
        );
    }
    listeners.push(
        setup_action(
            &scheduler,
            digests[5],
            HashMap::from([("cpu_count".to_string(), "2".to_string())]),
            make_system_time(20),
        )
        .await?,
    );
    let pass2 = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.do_try_match_with_outcome_for_test().await }
    });
    gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(5), lost_race_notify.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    gate.add_permits(2);
    let contended_without_dispatch = tokio::time::timeout(Duration::from_secs(5), pass2)
        .await
        .unwrap()
        .unwrap()?;
    assert!(!contended_without_dispatch);
    assert_eq!(
        start_execute_digest(worker_rx.try_recv().unwrap()).1,
        digests[5]
    );
    assert_eq!(listeners[2].as_state().await?.0.stage, ActionStage::Queued);
    assert_eq!(
        listeners[5].as_state().await?.0.stage,
        ActionStage::Executing
    );
    Ok(())
}

#[nativelink_test]
async fn sent_dispatch_clears_contended_shape_after_out_of_order_lost_races() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let notify = Arc::new(Notify::new());
    let listing_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let lost_race_notify = Arc::new(tokio::sync::Semaphore::new(0));
    let win_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let digests = [
        DigestInfo::new([215; 32], 512),
        DigestInfo::new([216; 32], 512),
        DigestInfo::new([217; 32], 512),
        DigestInfo::new([218; 32], 512),
    ];
    let (pass_tx, mut pass_rx) = mpsc::unbounded_channel();
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            executing_sweep_interval_s: -1,
            fallback_match_interval_s: -1,
            worker_match_logging_interval_s: -1,
            ..Default::default()
        },
        GatedQueueDb {
            inner: ContendedRaceDb {
                inner: memory_awaited_action_db_factory(0, &notify, MockInstantWrapped::default),
                contended_digests: HashSet::from([digests[1], digests[2]]),
                lost_race_gate: None,
                lost_race_notify: Some(lost_race_notify.clone()),
                win_gate: Some(win_gate.clone()),
            },
            gate: gate.clone(),
            listing_gate: Some(listing_gate.clone()),
        },
        move || {
            let pass_tx = pass_tx.clone();
            async move {
                pass_tx.send(()).unwrap();
            }
        },
        notify,
        MockInstantWrapped::default,
        None,
    );
    let mut worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("local-worker".to_string()),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(10),
        )])),
    )
    .await?;
    let mut listeners = Vec::new();
    for (i, digest) in digests.into_iter().enumerate() {
        listeners.push(
            setup_action(
                &scheduler,
                digest,
                HashMap::from([("cpu_count".to_string(), "1".to_string())]),
                make_system_time(i as u64),
            )
            .await?,
        );
    }

    listing_gate.add_permits(1);
    // Release digests[0] (winning, held on win_gate) together with digests[1]
    // and digests[2] (both losing races ahead of digests[0]).
    gate.add_permits(3);
    tokio::time::timeout(Duration::from_secs(5), lost_race_notify.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    // Now let digests[0] complete as Sent; this must clear the contended flag
    // so digests[3] of the same shape still dispatches in the same pass.
    win_gate.add_permits(2);
    assert_eq!(
        start_execute_digest(
            tokio::time::timeout(Duration::from_secs(5), worker_rx.recv())
                .await
                .unwrap()
                .unwrap()
        )
        .1,
        digests[0]
    );
    tokio::task::yield_now().await;
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), pass_rx.recv())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        start_execute_digest(worker_rx.try_recv().unwrap()).1,
        digests[3]
    );
    assert_eq!(
        listeners[3].as_state().await?.0.stage,
        ActionStage::Executing
    );
    Ok(())
}

#[nativelink_test]
async fn contended_pass_cleans_expired_cooldown_for_gone_action() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let notify = Arc::new(Notify::new());
    let contended_digests = [
        DigestInfo::new([221; 32], 512),
        DigestInfo::new([222; 32], 512),
        DigestInfo::new([223; 32], 512),
    ];
    let db = ContendedRaceDb {
        inner: memory_awaited_action_db_factory(100_000, &notify, MockInstantWrapped::default),
        contended_digests: HashSet::from([contended_digests[0], contended_digests[1]]),
        lost_race_gate: None,
        lost_race_notify: None,
        win_gate: None,
    };
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            reservation_hold: Some(nativelink_config::schedulers::ReservationHoldSpec {
                hold_after_s: 10,
                max_hold_s: 20,
                max_held_workers: 1,
            }),
            client_action_timeout_s: 100_000,
            executing_sweep_interval_s: -1,
            fallback_match_interval_s: -1,
            worker_match_logging_interval_s: -1,
            ..Default::default()
        },
        db,
        || async move {},
        notify,
        MockInstantWrapped::default,
        None,
    );
    let mut worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("local-worker".to_string()),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(10),
        )])),
    )
    .await?;

    // Occupy 8 of 10 CPUs across two running actions so a 10-CPU action needs
    // an idle worker and acquires a reservation hold once it has waited 10s.
    let _blocker1 = setup_action(
        &scheduler,
        DigestInfo::new([219; 32], 512),
        HashMap::from([("cpu_count".to_string(), "4".to_string())]),
        make_system_time(0),
    )
    .await?;
    let _blocker2 = setup_action(
        &scheduler,
        DigestInfo::new([220; 32], 512),
        HashMap::from([("cpu_count".to_string(), "4".to_string())]),
        make_system_time(1),
    )
    .await?;
    scheduler.do_try_match_for_test().await?;
    let (blocker1_op, _) = start_execute_digest(worker_rx.try_recv().unwrap());
    let (blocker2_op, _) = start_execute_digest(worker_rx.try_recv().unwrap());

    let large_listener = setup_action(
        &scheduler,
        DigestInfo::new([224; 32], 512),
        HashMap::from([("cpu_count".to_string(), "10".to_string())]),
        make_system_time(2),
    )
    .await?;
    MockClock::advance(Duration::from_secs(15));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(scheduler.held_workers_for_test().await.len(), 1);

    // Expire the hold so only its cooldown entry remains.
    MockClock::advance(Duration::from_secs(21));
    scheduler.do_try_match_for_test().await?;
    assert!(scheduler.held_workers_for_test().await.is_empty());
    assert_eq!(scheduler.hold_cooldown_count_for_test().await, 1);

    // Complete blockers, let the large action dispatch and finish so it leaves
    // the queue while its expired cooldown entry is still present.
    let worker_id = WorkerId("local-worker".to_string());
    for op in [blocker1_op, blocker2_op] {
        scheduler
            .update_action(
                &worker_id,
                &OperationId::from(op),
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    completed_result(&worker_id),
                )),
            )
            .await?;
    }
    scheduler.do_try_match_for_test().await?;
    let (large_op, _) = start_execute_digest(worker_rx.try_recv().unwrap());
    scheduler
        .update_action(
            &worker_id,
            &OperationId::from(large_op),
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(completed_result(
                &worker_id,
            ))),
        )
        .await?;
    drop(large_listener);
    assert_eq!(scheduler.hold_cooldown_count_for_test().await, 1);

    // Enqueue a contended shape in the next pass; the gone large action's
    // expired cooldown must still be pruned because listing_complete is true.
    let mut contended_listeners = Vec::new();
    for (i, digest) in contended_digests.into_iter().enumerate() {
        contended_listeners.push(
            setup_action(
                &scheduler,
                digest,
                HashMap::from([("cpu_count".to_string(), "1".to_string())]),
                make_system_time(100 + i as u64),
            )
            .await?,
        );
    }
    scheduler.do_try_match_for_test().await?;
    assert_eq!(contended_listeners.len(), 3);
    assert_eq!(scheduler.hold_cooldown_count_for_test().await, 0);
    Ok(())
}

#[nativelink_test]
async fn locally_held_action_is_not_skipped_when_same_shape_is_contended() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let notify = Arc::new(Notify::new());
    let notify_for_test = notify.clone();
    let listing_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let lost_race_notify = Arc::new(tokio::sync::Semaphore::new(0));
    let contended_digests = [
        DigestInfo::new([225; 32], 512),
        DigestInfo::new([226; 32], 512),
    ];
    let held_digest = DigestInfo::new([227; 32], 512);
    let (pass_tx, mut pass_rx) = mpsc::unbounded_channel();
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            reservation_hold: Some(nativelink_config::schedulers::ReservationHoldSpec {
                hold_after_s: 10,
                max_hold_s: 30,
                max_held_workers: 1,
            }),
            client_action_timeout_s: 100_000,
            executing_sweep_interval_s: -1,
            fallback_match_interval_s: -1,
            worker_match_logging_interval_s: -1,
            ..Default::default()
        },
        GatedQueueDb {
            inner: ContendedRaceDb {
                inner: memory_awaited_action_db_factory(
                    100_000,
                    &notify,
                    MockInstantWrapped::default,
                ),
                contended_digests: HashSet::from(contended_digests),
                lost_race_gate: None,
                lost_race_notify: Some(lost_race_notify.clone()),
                win_gate: None,
            },
            gate: gate.clone(),
            listing_gate: Some(listing_gate.clone()),
        },
        move || {
            let pass_tx = pass_tx.clone();
            async move {
                pass_tx.send(()).unwrap();
            }
        },
        notify,
        MockInstantWrapped::default,
        None,
    );
    let mut worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("local-worker".to_string()),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(10),
        )])),
    )
    .await?;

    // Occupy 8 of 10 CPUs across two running actions so one finishing does not
    // free enough room for a 10-CPU action, triggering a reservation hold.
    let _blocker1 = setup_action(
        &scheduler,
        DigestInfo::new([228; 32], 512),
        HashMap::from([("cpu_count".to_string(), "4".to_string())]),
        make_system_time(0),
    )
    .await?;
    let _blocker2 = setup_action(
        &scheduler,
        DigestInfo::new([229; 32], 512),
        HashMap::from([("cpu_count".to_string(), "4".to_string())]),
        make_system_time(1),
    )
    .await?;
    listing_gate.add_permits(1);
    gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(5), pass_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (blocker1_op, _) = start_execute_digest(worker_rx.try_recv().unwrap());
    let (blocker2_op, _) = start_execute_digest(worker_rx.try_recv().unwrap());

    let held_listener = setup_action(
        &scheduler,
        held_digest,
        HashMap::from([("cpu_count".to_string(), "10".to_string())]),
        make_system_time(10),
    )
    .await?;
    // held_digest has insert_timestamp = NOW_TIME + 10s, so advance 25s to
    // exceed hold_after_s (10s). Drain any pass that entered do_try_match_inner
    // before the clock advanced, then run a fresh pass that reads the new clock.
    MockClock::advance(Duration::from_secs(25));
    listing_gate.add_permits(1);
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), pass_rx.recv())
        .await
        .unwrap()
        .unwrap();
    if scheduler.held_workers_for_test().await.is_empty() {
        notify_for_test.notify_one();
        listing_gate.add_permits(1);
        gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), pass_rx.recv())
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(scheduler.held_workers_for_test().await.len(), 1);

    // Enqueue two earlier-timestamp 10-CPU actions, connect an unheld 10-CPU
    // worker so both lose CAS races against it, and free the blockers on
    // `local-worker`. Because `listing_gate` has 0 permits, the background
    // matcher cannot run until all setup is complete.
    let mut contended_listeners = Vec::new();
    for (i, digest) in contended_digests.into_iter().enumerate() {
        contended_listeners.push(
            setup_action(
                &scheduler,
                digest,
                HashMap::from([("cpu_count".to_string(), "10".to_string())]),
                make_system_time(1 + i as u64),
            )
            .await?,
        );
    }
    assert_eq!(contended_listeners.len(), 2);
    let mut other_worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("other-worker".to_string()),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(20),
        )])),
    )
    .await?;
    let worker_id = WorkerId("local-worker".to_string());
    for op in [blocker1_op, blocker2_op] {
        scheduler
            .update_action(
                &worker_id,
                &OperationId::from(op),
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    completed_result(&worker_id),
                )),
            )
            .await?;
    }

    // Release the two earlier 10-CPU actions and wait until both lose their
    // CAS race (marking cpu_count=10 contended), then release `held_digest`.
    listing_gate.add_permits(1);
    for _ in 0..2 {
        gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), lost_race_notify.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), pass_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Even though cpu_count=10 is contended, `held_digest` owns an active
    // local hold and must still dispatch instead of being skipped.
    let dispatched = worker_rx
        .try_recv()
        .or_else(|_| other_worker_rx.try_recv())
        .unwrap();
    assert_eq!(start_execute_digest(dispatched).1, held_digest);
    assert_eq!(
        held_listener.as_state().await?.0.stage,
        ActionStage::Executing
    );
    Ok(())
}

#[nativelink_test]
async fn parked_contended_shape_backs_off_after_consecutive_lost_races() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let notify = Arc::new(Notify::new());
    let listing_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let lost_race_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let lost_race_notify = Arc::new(tokio::sync::Semaphore::new(0));
    let digests = [
        DigestInfo::new([231; 32], 512),
        DigestInfo::new([232; 32], 512),
        DigestInfo::new([233; 32], 512),
        DigestInfo::new([234; 32], 512),
    ];
    let (pass_tx, mut pass_rx) = mpsc::unbounded_channel();
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            executing_sweep_interval_s: -1,
            fallback_match_interval_s: -1,
            worker_match_logging_interval_s: -1,
            ..Default::default()
        },
        GatedQueueDb {
            inner: ContendedRaceDb {
                inner: memory_awaited_action_db_factory(0, &notify, MockInstantWrapped::default),
                contended_digests: HashSet::from([digests[0], digests[1]]),
                lost_race_gate: Some(lost_race_gate.clone()),
                lost_race_notify: Some(lost_race_notify.clone()),
                win_gate: None,
            },
            gate: gate.clone(),
            listing_gate: Some(listing_gate.clone()),
        },
        move || {
            let pass_tx = pass_tx.clone();
            async move {
                pass_tx.send(()).unwrap();
            }
        },
        notify,
        MockInstantWrapped::default,
        None,
    );
    // Worker has 6 CPUs: _blocker uses 4, digests[0] and digests[1] reserve
    // the remaining 2 while gated in-flight so digests[2] parks due to full
    // capacity. Once digests[0] and digests[1] lose their CAS races, 2 CPUs
    // are free (enough for digests[2]), yet place_parked skips digests[2]
    // solely because cpu_count=1 is contended and dispatches digests[3].
    let mut worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("local-worker".to_string()),
        PlatformProperties::new(HashMap::from([(
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(6),
        )])),
    )
    .await?;
    let _blocker = setup_action(
        &scheduler,
        DigestInfo::new([230; 32], 512),
        HashMap::from([("cpu_count".to_string(), "4".to_string())]),
        make_system_time(0),
    )
    .await?;
    let mut listeners = Vec::new();
    for (i, digest) in digests.into_iter().enumerate() {
        listeners.push(
            setup_action(
                &scheduler,
                digest,
                HashMap::from([(
                    "cpu_count".to_string(),
                    if i == 3 { "2" } else { "1" }.to_string(),
                )]),
                make_system_time(1 + i as u64),
            )
            .await?,
        );
    }

    listing_gate.add_permits(1);
    // Dispatch _blocker (4 CPUs), then digests[0..2] (2 CPUs reserved in-flight)
    // and digests[2] (parks because 6/6 CPUs are reserved).
    gate.add_permits(4);
    let _blocker_exec = start_execute_digest(
        tokio::time::timeout(Duration::from_secs(5), worker_rx.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(worker_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));

    // Release both in-flight races so they lose, freeing 2 CPUs and marking
    // cpu_count=1 contended.
    lost_race_gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(5), lost_race_notify.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    // Release digests[3] (cpu_count=2): triggers place_parked with 2 free CPUs.
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), pass_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // digests[2] stays parked/queued despite 2 free CPUs; only digests[3] runs.
    assert_eq!(
        start_execute_digest(worker_rx.try_recv().unwrap()).1,
        digests[3]
    );
    assert_eq!(worker_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    assert_eq!(listeners[2].as_state().await?.0.stage, ActionStage::Queued);
    assert_eq!(
        listeners[3].as_state().await?.0.stage,
        ActionStage::Executing
    );
    Ok(())
}

/// Drives `future` while the mock clock moves forward in 100 ms steps, for
/// at most `mock_limit` of mock time; `None` if it has not finished by then.
/// Each step also gives it up to 10 ms of real time, for the work the mock
/// clock does not move, such as a round trip to the fake Redis: one yield a
/// step would run a minute of mock time in about a millisecond, and a slow
/// machine could run out of steps before the reply came.
async fn on_the_mock_clock<F: Future>(future: F, mock_limit: Duration) -> Option<F::Output> {
    const STEP: Duration = Duration::from_millis(100);
    const REAL_TIME_A_STEP: Duration = Duration::from_millis(10);
    tokio::pin!(future);
    let mut waited = Duration::ZERO;
    loop {
        if let Ok(output) = tokio::time::timeout(REAL_TIME_A_STEP, &mut future).await {
            return Some(output);
        }
        if waited >= mock_limit {
            return None;
        }
        MockClock::advance(STEP);
        waited += STEP;
    }
}

/// A change notice goes out after the write it announces has landed, so a
/// notice Redis refuses must not undo the write: with every notice refused,
/// the action still reaches a worker, found by the matcher's fallback pass,
/// and its result still reaches the client, on the client's next poll.
#[nativelink_test]
async fn a_refused_change_notice_loses_neither_the_dispatch_nor_the_result() -> Result<(), Error> {
    // Production's defaults, with the fallback pass every second rather than
    // five to keep the test short.
    let spec = SimpleSpec {
        fallback_match_interval_s: 1,
        ..SimpleSpec::from_config_defaults()
    };
    for backend in Backend::ALL {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis,
            ..
        } = scheduler_on(backend, &spec).await?;
        if let Some(fake_redis) = &fake_redis {
            fake_redis.fail_commands("PUBLISH", None, Fault::Error("refused".into()), None);
        }
        let worker_id = WorkerId("worker_id".to_string());
        let (tx, mut rx_from_worker) = mpsc::channel(16);
        scheduler
            .add_worker(Worker::new(
                worker_id.clone(),
                PlatformProperties::default(),
                tx,
                NOW_TIME,
                1,
            ))
            .await?;
        tokio::task::yield_now().await;
        verify_initial_connection_message(worker_id.clone(), &mut rx_from_worker).await;
        let mut listener = setup_action(
            &scheduler,
            DigestInfo::new([1u8; 32], 512),
            HashMap::new(),
            make_system_time(1),
        )
        .await?;

        let update = tokio::time::timeout(Duration::from_secs(10), rx_from_worker.recv())
            .await
            .unwrap_or_else(|_| panic!("{backend:?}: the action was never sent to the worker"))
            .expect("the worker's stream stays open");
        let (operation_id, _) = start_execute_digest(update);
        scheduler
            .update_action(
                &worker_id,
                &OperationId::from(operation_id),
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    completed_result(&worker_id),
                )),
            )
            .await?;

        // The client polls on the mock clock; move it until the result is
        // read, a minute at most.
        let completed = async {
            loop {
                let (state, _) = listener.changed().await?;
                if matches!(state.stage, ActionStage::Completed(_)) {
                    return Ok::<_, Error>(());
                }
            }
        };
        on_the_mock_clock(completed, Duration::from_mins(1))
            .await
            .unwrap_or_else(|| panic!("{backend:?}: the client never read the result"))?;
    }
    Ok(())
}

/// How the record an Execute client listens on goes bad on Redis.
#[derive(Clone, Copy, Debug)]
enum RecordFault {
    /// Every read of it is refused.
    ReadRefused,
    /// It is evicted.
    Evicted,
}

/// A client whose operation's record can no longer be read is told so with
/// an error, so it can resubmit, rather than left waiting on a stream that
/// will never move. Queued or executing, on its next poll.
#[nativelink_test]
async fn a_record_that_cannot_be_read_ends_the_client_stream_with_an_error() -> Result<(), Error> {
    for fault in [RecordFault::ReadRefused, RecordFault::Evicted] {
        for executing in [false, true] {
            let case = format!("{fault:?}, executing {executing}");
            MockClock::set_time(Duration::from_secs(NOW_TIME));
            let BackendScheduler {
                scheduler,
                fake_redis,
                ..
            } = scheduler_on(Backend::FakeRedis, &SimpleSpec::default()).await?;
            let fake_redis = fake_redis.expect("the fake Redis backend has a server");
            let worker_id = WorkerId("worker_id".to_string());
            let (tx, mut rx_from_worker) = mpsc::channel(16);
            if executing {
                scheduler
                    .add_worker(Worker::new(
                        worker_id.clone(),
                        PlatformProperties::default(),
                        tx,
                        NOW_TIME,
                        1,
                    ))
                    .await?;
                tokio::task::yield_now().await;
                verify_initial_connection_message(worker_id.clone(), &mut rx_from_worker).await;
            }
            let mut listener = setup_action(
                &scheduler,
                DigestInfo::new([1u8; 32], 512),
                HashMap::new(),
                make_system_time(1),
            )
            .await?;
            let expected = if executing {
                ActionStage::Executing
            } else {
                ActionStage::Queued
            };
            loop {
                let (state, _) = tokio::time::timeout(Duration::from_secs(10), listener.changed())
                    .await
                    .unwrap_or_else(|_| panic!("{case}: the client never saw {expected:?}"))?;
                if state.stage == expected {
                    break;
                }
            }

            match fault {
                RecordFault::ReadRefused => fake_redis.fail_commands(
                    "HMGET",
                    Some("aa_"),
                    Fault::Error("refused".into()),
                    None,
                ),
                RecordFault::Evicted => {
                    fake_redis.evict_prefix("aa_");
                }
            }

            // The client polls on the mock clock; give it a minute.
            match on_the_mock_clock(listener.changed(), Duration::from_mins(1)).await {
                None => panic!("{case}: the client's stream stayed silent for a minute"),
                Some(Ok((state, _))) => {
                    panic!(
                        "{case}: the client was told {:?}, not an error",
                        state.stage
                    )
                }
                Some(Err(_)) => {}
            }
        }
    }
    Ok(())
}

/// A worker leaving or reconnecting between matching (CAS assignment) and
/// notifying the worker must requeue the action cleanly without failing the
/// matching pass or counting the action as dispatched.
#[nativelink_test]
async fn worker_leaving_between_match_and_send_requeues_without_failing_pass() -> Result<(), Error>
{
    #[derive(MetricsComponent)]
    struct AssignPauseDb<A: AwaitedActionDb> {
        inner: A,
        allowed_task_id: Option<tokio::task::Id>,
        pause_once: AtomicBool,
        assigned_tx: mpsc::UnboundedSender<()>,
        resume: Arc<tokio::sync::Semaphore>,
    }

    impl<A: AwaitedActionDb> AwaitedActionDb for AssignPauseDb<A> {
        type Subscriber = A::Subscriber;

        async fn get_awaited_action_by_id(
            &self,
            client_operation_id: &OperationId,
        ) -> Result<Option<Self::Subscriber>, Error> {
            self.inner
                .get_awaited_action_by_id(client_operation_id)
                .await
        }

        async fn get_all_awaited_actions(
            &self,
        ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
            self.inner.get_all_awaited_actions().await
        }

        async fn get_by_operation_id(
            &self,
            operation_id: &OperationId,
        ) -> Result<Option<Self::Subscriber>, Error> {
            self.inner.get_by_operation_id(operation_id).await
        }

        async fn get_range_of_actions(
            &self,
            state: SortedAwaitedActionState,
            start: Bound<SortedAwaitedAction>,
            end: Bound<SortedAwaitedAction>,
            desc: bool,
        ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
            if tokio::task::try_id() != self.allowed_task_id {
                core::future::pending::<()>().await;
            }
            self.inner
                .get_range_of_actions(state, start, end, desc)
                .await
        }

        async fn update_awaited_action(
            &self,
            new_awaited_action: AwaitedAction,
        ) -> Result<(), Error> {
            let is_assign = new_awaited_action.state().stage == ActionStage::Executing;
            let res = self.inner.update_awaited_action(new_awaited_action).await;
            if res.is_ok()
                && is_assign
                && self
                    .pause_once
                    .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let _ = self.assigned_tx.send(());
                self.resume.acquire().await.unwrap().forget();
            }
            res
        }

        async fn add_action(
            &self,
            client_operation_id: OperationId,
            action_info: Arc<ActionInfo>,
            no_event_action_timeout: Duration,
        ) -> Result<Self::Subscriber, Error> {
            self.inner
                .add_action(client_operation_id, action_info, no_event_action_timeout)
                .await
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Departure {
        RemoveWorker,
        ReconnectWorker,
        CloseChannelOnly,
    }

    for departure in [
        Departure::RemoveWorker,
        Departure::ReconnectWorker,
        Departure::CloseChannelOnly,
    ] {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let task_change_notify = Arc::new(Notify::new());
        let (assigned_tx, mut assigned_rx) = mpsc::unbounded_channel();
        let resume = Arc::new(tokio::sync::Semaphore::new(0));
        let db = AssignPauseDb {
            inner: memory_awaited_action_db_factory(
                0,
                &task_change_notify,
                MockInstantWrapped::default,
            ),
            allowed_task_id: tokio::task::try_id(),
            pause_once: AtomicBool::new(true),
            assigned_tx,
            resume: resume.clone(),
        };
        let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
            &SimpleSpec {
                fallback_match_interval_s: -1,
                executing_sweep_interval_s: -1,
                ..SimpleSpec::default()
            },
            db,
            || async move {},
            task_change_notify,
            MockInstantWrapped::default,
            None,
        );

        let worker_id = WorkerId("leaving-worker".to_string());
        let mut rx_initial = Some(
            setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?,
        );
        let listener = setup_action(
            &scheduler,
            DigestInfo::new([41u8; 32], 512),
            HashMap::new(),
            make_system_time(1),
        )
        .await?;

        let match_pass = scheduler.do_try_match_for_test();
        let remove_mid_dispatch = async {
            assigned_rx.recv().await.expect("assignment reached store");
            let replacement_rx = match departure {
                Departure::RemoveWorker => {
                    worker_scheduler.remove_worker(&worker_id).await?;
                    None
                }
                Departure::ReconnectWorker => {
                    worker_scheduler.remove_worker(&worker_id).await?;
                    Some(
                        setup_new_worker(
                            &scheduler,
                            worker_id.clone(),
                            PlatformProperties::default(),
                        )
                        .await?,
                    )
                }
                Departure::CloseChannelOnly => {
                    // Drop the worker's receiver without calling remove_worker
                    // first so `worker_notify_run_action` hits the common
                    // "Worker Disconnected" send path.
                    drop(rx_initial.take());
                    None
                }
            };
            resume.add_permits(1);
            Ok::<_, Error>(replacement_rx)
        };
        let ((), _replacement_rx) = futures::try_join!(match_pass, remove_mid_dispatch)?;

        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Queued,
            "departure={departure:?}: action must be requeued cleanly when worker connection leaves"
        );
        assert_eq!(
            scheduler.actions_dispatched_for_test(),
            0,
            "departure={departure:?}: unsent dispatch must not be counted"
        );
        if let Some(mut rx) = rx_initial {
            while let Ok(msg) = rx.try_recv() {
                assert!(
                    !matches!(msg.update, Some(update_for_worker::Update::StartAction(_))),
                    "departure={departure:?}: departed worker must not receive StartAction, got {msg:?}"
                );
            }
        }
    }
    Ok(())
}

/// On the memory scheduler, a client dropping its listener mid-pass removes
/// the operation from the map before `try_assign_to` writes. The pass must
/// skip that vanished action rather than failing with `Code::Internal`, and
/// still dispatch other queued actions in the same pass.
#[nativelink_test]
async fn memory_scheduler_client_disconnect_mid_pass_skips_action_without_error()
-> Result<(), Error> {
    #[derive(MetricsComponent)]
    struct PreAssignPauseDb<A: AwaitedActionDb> {
        inner: Arc<A>,
        allowed_task_id: Option<tokio::task::Id>,
        pause_once: AtomicBool,
        before_assign_tx: mpsc::UnboundedSender<()>,
        resume: Arc<tokio::sync::Semaphore>,
    }

    impl<A: AwaitedActionDb> AwaitedActionDb for PreAssignPauseDb<A> {
        type Subscriber = A::Subscriber;

        async fn get_awaited_action_by_id(
            &self,
            client_operation_id: &OperationId,
        ) -> Result<Option<Self::Subscriber>, Error> {
            self.inner
                .get_awaited_action_by_id(client_operation_id)
                .await
        }

        async fn get_all_awaited_actions(
            &self,
        ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
            self.inner.get_all_awaited_actions().await
        }

        async fn get_by_operation_id(
            &self,
            operation_id: &OperationId,
        ) -> Result<Option<Self::Subscriber>, Error> {
            self.inner.get_by_operation_id(operation_id).await
        }

        async fn get_range_of_actions(
            &self,
            state: SortedAwaitedActionState,
            start: Bound<SortedAwaitedAction>,
            end: Bound<SortedAwaitedAction>,
            desc: bool,
        ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
            if tokio::task::try_id() != self.allowed_task_id {
                core::future::pending::<()>().await;
            }
            self.inner
                .get_range_of_actions(state, start, end, desc)
                .await
        }

        async fn update_awaited_action(
            &self,
            new_awaited_action: AwaitedAction,
        ) -> Result<(), Error> {
            if new_awaited_action.state().stage == ActionStage::Executing
                && self
                    .pause_once
                    .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let _ = self.before_assign_tx.send(());
                self.resume.acquire().await.unwrap().forget();
            }
            self.inner.update_awaited_action(new_awaited_action).await
        }

        async fn add_action(
            &self,
            client_operation_id: OperationId,
            action_info: Arc<ActionInfo>,
            no_event_action_timeout: Duration,
        ) -> Result<Self::Subscriber, Error> {
            self.inner
                .add_action(client_operation_id, action_info, no_event_action_timeout)
                .await
        }
    }

    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let task_change_notify = Arc::new(Notify::new());
    let (before_assign_tx, mut before_assign_rx) = mpsc::unbounded_channel();
    let resume = Arc::new(tokio::sync::Semaphore::new(0));
    let db_inner = Arc::new(memory_awaited_action_db_factory(
        0,
        &task_change_notify,
        MockInstantWrapped::default,
    ));
    let db = PreAssignPauseDb {
        inner: db_inner.clone(),
        allowed_task_id: tokio::task::try_id(),
        pause_once: AtomicBool::new(true),
        before_assign_tx,
        resume: resume.clone(),
    };
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            fallback_match_interval_s: -1,
            executing_sweep_interval_s: -1,
            client_action_timeout_s: 3600,
            ..SimpleSpec::default()
        },
        db,
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );

    let mut worker_rx = setup_new_worker(
        &scheduler,
        WorkerId("worker-1".to_string()),
        PlatformProperties::default(),
    )
    .await?;
    let first_digest = DigestInfo::new([51u8; 32], 512);
    let second_digest = DigestInfo::new([52u8; 32], 512);
    let first_listener = setup_action(
        &scheduler,
        first_digest,
        HashMap::new(),
        make_system_time(1),
    )
    .await?;
    let first_client_op_id = first_listener
        .as_state()
        .await?
        .0
        .client_operation_id
        .clone();
    let first_op_id = db_inner
        .get_awaited_action_by_id(&first_client_op_id)
        .await?
        .expect("first action must exist by client id")
        .borrow()
        .await?
        .operation_id()
        .clone();
    let _second_listener = setup_action(
        &scheduler,
        second_digest,
        HashMap::new(),
        make_system_time(2),
    )
    .await?;

    let match_pass = scheduler.do_try_match_for_test();
    let drop_client_mid_pass = async {
        before_assign_rx
            .recv()
            .await
            .expect("pass reached first assignment");
        // Dropping the client and advancing past the default 60s retention
        // window removes the queued operation from MemoryAwaitedActionDb before
        // `try_assign_to` runs `update_awaited_action`.
        drop(first_listener);
        MockClock::advance(Duration::from_secs(65));
        // Trigger EvictingMap eviction and wait for the drop event to clear the map.
        let _evict_trigger = setup_action(
            &scheduler,
            DigestInfo::new([53u8; 32], 512),
            HashMap::new(),
            make_system_time(3),
        )
        .await?;
        for _ in 0..50 {
            if db_inner.get_by_operation_id(&first_op_id).await?.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            db_inner.get_by_operation_id(&first_op_id).await?.is_none(),
            "first operation must be removed from MemoryAwaitedActionDb before resuming assignment"
        );
        resume.add_permits(1);
        Ok::<(), Error>(())
    };
    futures::try_join!(match_pass, drop_client_mid_pass)?;

    let mut dispatched = Vec::new();
    while let Ok(msg) = worker_rx.try_recv() {
        dispatched.push(start_execute_digest(msg).1);
    }
    assert!(
        dispatched.contains(&second_digest),
        "second action must still be dispatched in the same pass, got {dispatched:?}"
    );
    assert!(
        !dispatched.contains(&first_digest),
        "vanished first action must not be dispatched"
    );
    Ok(())
}

/// A subscriber that hears of no change: its `changed` never returns, as
/// when the wait that took a change notice was dropped before it read the
/// record. Reads work.
struct Deaf<S>(S);

impl<S: AwaitedActionSubscriber> AwaitedActionSubscriber for Deaf<S> {
    fn changed(&mut self) -> impl Future<Output = Result<AwaitedAction, Error>> + Send {
        std::future::pending()
    }

    fn borrow(&self) -> impl Future<Output = Result<AwaitedAction, Error>> + Send {
        self.0.borrow()
    }
}

/// Hands out `Deaf` subscribers over a real db.
#[derive(MetricsComponent)]
struct DeafDb<A: AwaitedActionDb> {
    inner: A,
}

impl<A: AwaitedActionDb> AwaitedActionDb for DeafDb<A> {
    type Subscriber = Deaf<A::Subscriber>;

    async fn get_awaited_action_by_id(
        &self,
        client_operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        Ok(self
            .inner
            .get_awaited_action_by_id(client_operation_id)
            .await?
            .map(Deaf))
    }

    async fn get_all_awaited_actions(
        &self,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        Ok(self
            .inner
            .get_all_awaited_actions()
            .await?
            .map(|item| item.map(Deaf)))
    }

    async fn get_by_operation_id(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        Ok(self
            .inner
            .get_by_operation_id(operation_id)
            .await?
            .map(Deaf))
    }

    async fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        Ok(self
            .inner
            .get_range_of_actions(state, start, end, desc)
            .await?
            .map(|item| item.map(Deaf)))
    }

    async fn update_awaited_action(&self, new_awaited_action: AwaitedAction) -> Result<(), Error> {
        self.inner.update_awaited_action(new_awaited_action).await
    }

    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
        no_event_action_timeout: Duration,
    ) -> Result<Self::Subscriber, Error> {
        Ok(Deaf(
            self.inner
                .add_action(client_operation_id, action_info, no_event_action_timeout)
                .await?,
        ))
    }
}

/// A client's wait for a change is raced against the worker timeout, and
/// the race drops the wait, with any change notice it had taken but not
/// yet read. A client that so missed the notice of its result is told of it
/// at the next timeout check, not left waiting until the finished record
/// expires.
#[nativelink_test]
async fn a_client_that_missed_the_notice_of_its_result_is_answered_at_the_next_check()
-> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            worker_timeout_s: 5,
            ..SimpleSpec::default()
        },
        DeafDb {
            inner: memory_awaited_action_db_factory(
                0,
                &task_change_notify.clone(),
                MockInstantWrapped::default,
            ),
        },
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let worker_id = WorkerId("worker_id".to_string());
    let mut rx_from_worker =
        setup_new_worker(&scheduler, worker_id.clone(), PlatformProperties::default()).await?;
    let mut listener = setup_action(
        &scheduler,
        DigestInfo::new([0x7d; 32], 512),
        HashMap::new(),
        make_system_time(1),
    )
    .await?;
    let update = tokio::time::timeout(Duration::from_secs(10), rx_from_worker.recv())
        .await
        .expect("the action was sent to the worker")
        .expect("the worker's stream stays open");
    let (operation_id, _) = start_execute_digest(update);
    scheduler
        .update_action(
            &worker_id,
            &OperationId::from(operation_id),
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(completed_result(
                &worker_id,
            ))),
        )
        .await?;

    let completed = async {
        loop {
            let (state, _) = listener.changed().await?;
            if matches!(state.stage, ActionStage::Completed(_)) {
                return Ok::<_, Error>(());
            }
        }
    };
    on_the_mock_clock(completed, Duration::from_mins(1))
        .await
        .expect("the client was never told of its result")?;
    Ok(())
}
