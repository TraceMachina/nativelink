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
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_lock::Mutex as AsyncMutex;
use async_trait::async_trait;
use bytes::Bytes;
use nativelink_config::cas_server::WorkerApiConfig;
use nativelink_config::schedulers::{MemoryEscalationSpec, PropertyType, WorkerAllocationStrategy};
use nativelink_error::{Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::build::bazel::remote::execution::v2::{
    ActionResult as ProtoActionResult, ExecuteResponse, ExecutedActionMetadata, LogFile,
    OutputDirectory, OutputFile, OutputSymlink,
};
use nativelink_proto::build::bazel::remote::execution::v2::platform::Property;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_scheduler::Update;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    execute_declined, execute_result, update_for_worker, ConnectionResult, ConnectWorkerRequest, ExecuteAccepted, ExecuteComplete, ExecuteDeclined, ExecuteResult, ExecuteResultAccepted, GoingAwayRequest, KeepAliveRequest, KillOperationRequest, OperationMemory, RunningOperations, UpdateForScheduler, WorkerLoad
};
use nativelink_proto::google::rpc::Status as ProtoStatus;
use nativelink_scheduler::api_worker_scheduler::ApiWorkerScheduler;
use nativelink_scheduler::match_outcome::MatchOutcome;
use nativelink_scheduler::platform_property_manager::PlatformPropertyManager;
use nativelink_scheduler::worker::{ActionInfoWithProps, channel_capacity};
use nativelink_scheduler::worker_scheduler::{WorkerScheduler, WorkerSummary};
use nativelink_service::worker_api_server::{ConnectWorkerStream, NowFn, WorkerApiServer};
use nativelink_util::action_messages::{ActionInfo, ActionResult, ActionStage, ActionUniqueKey, ActionUniqueQualifier, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::leadership::{Leadership, Role};
use nativelink_util::operation_state_manager::{UpdateOperationType, WorkerStateManager};
use nativelink_util::origin_event::OriginMetadata;
use nativelink_util::platform_properties::PlatformProperties;
use pretty_assertions::assert_eq;
use tokio::join;
use tokio::sync::{Notify, mpsc};
use tokio_stream::StreamExt;
use nativelink_scheduler::worker_registry::WorkerRegistry;

const BASE_NOW_S: u64 = 10;
const BASE_WORKER_TIMEOUT_S: u64 = 100;

#[derive(Debug)]
enum WorkerStateManagerCalls {
    UpdateOperation((OperationId, WorkerId, UpdateOperationType)),
}

#[derive(Debug)]
enum WorkerStateManagerReturns {
    UpdateOperation(Result<(), Error>),
}

#[derive(MetricsComponent)]
struct MockWorkerStateManager {
    rx_call: Arc<AsyncMutex<mpsc::UnboundedReceiver<WorkerStateManagerCalls>>>,
    tx_call: mpsc::UnboundedSender<WorkerStateManagerCalls>,
    rx_resp: Arc<AsyncMutex<mpsc::UnboundedReceiver<WorkerStateManagerReturns>>>,
    tx_resp: mpsc::UnboundedSender<WorkerStateManagerReturns>,
    /// Operations the state manager no longer has executing on any worker.
    revoked: Mutex<HashSet<OperationId>>,
    /// Operations a reconnecting worker is told are still its own.
    executing: Mutex<HashMap<OperationId, Arc<ActionInfo>>>,
}

impl MockWorkerStateManager {
    pub(crate) fn new() -> Self {
        let (tx_call, rx_call) = mpsc::unbounded_channel();
        let (tx_resp, rx_resp) = mpsc::unbounded_channel();
        Self {
            rx_call: Arc::new(AsyncMutex::new(rx_call)),
            tx_call,
            rx_resp: Arc::new(AsyncMutex::new(rx_resp)),
            tx_resp,
            revoked: Mutex::new(HashSet::new()),
            executing: Mutex::new(HashMap::new()),
        }
    }

    /// From now on the operation is executing on whichever worker asks.
    pub(crate) fn executing(&self, operation_id: &OperationId, action: Arc<ActionInfo>) {
        self.executing
            .lock()
            .unwrap()
            .insert(operation_id.clone(), action);
    }

    /// From now on the operation is not executing on any worker.
    pub(crate) fn revoke(&self, operation_id: &OperationId) {
        self.revoked.lock().unwrap().insert(operation_id.clone());
    }

    pub(crate) async fn expect_update_operation(
        &self,
        result: Result<(), Error>,
    ) -> (OperationId, WorkerId, UpdateOperationType) {
        let mut rx_call_lock = self.rx_call.lock().await;
        let recv = rx_call_lock.recv();
        let WorkerStateManagerCalls::UpdateOperation(req) =
            recv.await.expect("Could not receive msg in mpsc");
        self.tx_resp
            .send(WorkerStateManagerReturns::UpdateOperation(result))
            .expect("Could not send request to mpsc");
        req
    }
}

#[async_trait]
impl WorkerStateManager for MockWorkerStateManager {
    async fn update_operation(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        self.tx_call
            .send(WorkerStateManagerCalls::UpdateOperation((
                operation_id.clone(),
                worker_id.clone(),
                update,
            )))
            .expect("Could not send request to mpsc");
        let mut rx_resp_lock = self.rx_resp.lock().await;
        match rx_resp_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            WorkerStateManagerReturns::UpdateOperation(result) => result,
        }
    }

    async fn is_executing_on_worker(
        &self,
        operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        Ok(!self.revoked.lock().unwrap().contains(operation_id))
    }

    async fn executing_action(
        &self,
        operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<Option<(Arc<ActionInfo>, Option<OriginMetadata>, Option<String>)>, Error> {
        Ok(self
            .executing
            .lock()
            .unwrap()
            .get(operation_id)
            .cloned()
            .map(|action| (action, None, None)))
    }
}

struct TestContext {
    scheduler: Arc<ApiWorkerScheduler>,
    state_manager: Arc<MockWorkerStateManager>,
    _worker_api_server: WorkerApiServer,
    connection_worker_stream: ConnectWorkerStream,
    worker_id: WorkerId,
    worker_stream: mpsc::Sender<Update>,
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "`setup_api_server` requires a method that returns a `Result`"
)]
const fn static_now_fn() -> Result<Duration, Error> {
    Ok(Duration::from_secs(BASE_NOW_S))
}

async fn setup_api_server(worker_timeout: u64, now_fn: NowFn) -> Result<TestContext, Error> {
    setup_api_server_with_task_limit(worker_timeout, now_fn, 0).await
}

async fn setup_api_server_with_task_limit(
    worker_timeout: u64,
    now_fn: NowFn,
    max_worker_tasks: u64,
) -> Result<TestContext, Error> {
    setup_api_server_with(worker_timeout, now_fn, max_worker_tasks, 0).await
}

async fn setup_api_server_with(
    worker_timeout: u64,
    now_fn: NowFn,
    max_worker_tasks: u64,
    dispatch_ack_timeout_s: u64,
) -> Result<TestContext, Error> {
    setup_api_server_full(
        worker_timeout,
        now_fn,
        max_worker_tasks,
        dispatch_ack_timeout_s,
        None,
    )
    .await
}

/// With `memory`, the scheduler escalates memory (`memory_kb`, doubling)
/// and vetoes on it, and the worker advertises that many KiB of
/// `memory_kb`.
async fn setup_api_server_full(
    worker_timeout: u64,
    now_fn: NowFn,
    max_worker_tasks: u64,
    dispatch_ack_timeout_s: u64,
    memory: Option<u64>,
) -> Result<TestContext, Error> {
    const SCHEDULER_NAME: &str = "DUMMY_SCHEDULE_NAME";

    const UUID_SIZE: usize = 36;

    let platform_property_manager = Arc::new(PlatformPropertyManager::new(
        memory
            .map(|_| HashMap::from([("memory_kb".to_string(), PropertyType::Minimum)]))
            .unwrap_or_default(),
    ));
    let memory_escalation = memory.map(|_| MemoryEscalationSpec {
        property: "memory_kb".to_string(),
        percent: 200,
        max_kb: 0,
        ladder_kb: Vec::new(),
        cpu_property: "cpu_count".to_string(),
        max_steps: 0,
        escalate_after_worker_losses: 2,
    });
    let tasks_or_worker_change_notify = Arc::new(Notify::new());
    let state_manager = Arc::new(MockWorkerStateManager::new());
    let worker_registry = Arc::new(WorkerRegistry::new());
    let scheduler = ApiWorkerScheduler::new(
        state_manager.clone(),
        platform_property_manager,
        WorkerAllocationStrategy::default(),
        memory.map(|_| "memory_kb".to_string()),
        None,
        memory_escalation,
        None,
        None, // worker_outcome_tripwire
        tasks_or_worker_change_notify,
        worker_timeout,
        60, // unacknowledged_kill_timeout_s
        dispatch_ack_timeout_s,
        worker_registry,
        None,
        None, // resource_sketch
    );

    let mut schedulers: HashMap<String, Arc<dyn WorkerScheduler>> = HashMap::new();
    schedulers.insert(SCHEDULER_NAME.to_string(), scheduler.clone());
    let worker_api_server = WorkerApiServer::new_with_now_fn(
        &WorkerApiConfig {
            scheduler: SCHEDULER_NAME.to_string(),
            disable_kill_revoked_operations: false,
            kill_revoked_operations_interval_s: 0,
        },
        &schedulers,
        now_fn,
        [1u8; 6],
    )
    .err_tip(|| "Error creating WorkerApiServer")?;

    let connect_worker_request = ConnectWorkerRequest {
        max_inflight_tasks: max_worker_tasks,
        properties: memory
            .map(|memory_kb| {
                vec![Property {
                    name: "memory_kb".to_string(),
                    value: memory_kb.to_string(),
                }]
            })
            .unwrap_or_default(),
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel(1);
    tx.send(Update::ConnectWorkerRequest(connect_worker_request))
        .await
        .unwrap();
    let update_stream = Box::pin(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|update| {
            let update = Ok(UpdateForScheduler {
                update: Some(update),
            });
            (update, rx)
        })
    }));
    let mut connection_worker_stream = worker_api_server
        .inner_connect_worker_for_testing(update_stream)
        .await?
        .into_inner();

    let maybe_first_message = connection_worker_stream.next().await;
    assert!(
        maybe_first_message.is_some(),
        "Expected first message from stream"
    );
    let first_update = maybe_first_message
        .unwrap()
        .err_tip(|| "Expected success result")?
        .update
        .err_tip(|| "Expected update field to be populated")?;
    let worker_id = match first_update {
        update_for_worker::Update::ConnectionResult(connection_result) => {
            connection_result.worker_id
        }
        other => unreachable!("Expected ConnectionResult, got {:?}", other),
    };

    assert_eq!(
        worker_id.len(),
        UUID_SIZE,
        "Worker ID should be 36 characters"
    );

    Ok(TestContext {
        scheduler,
        state_manager,
        _worker_api_server: worker_api_server,
        connection_worker_stream,
        worker_id: worker_id.into(),
        worker_stream: tx,
    })
}

#[nativelink_test]
pub async fn connect_worker_adds_worker_to_scheduler_test()
-> Result<(), Box<dyn core::error::Error>> {
    let test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;

    let worker_exists = test_context
        .scheduler
        .contains_worker_for_test(&test_context.worker_id)
        .await;
    assert!(worker_exists, "Expected worker to exist in worker map");

    Ok(())
}

#[nativelink_test]
pub async fn server_times_out_workers_test() -> Result<(), Box<dyn core::error::Error>> {
    let test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;

    let mut now_timestamp = BASE_NOW_S;
    {
        // Now change time to 1 second before timeout and ensure the worker is still in the pool.
        now_timestamp += BASE_WORKER_TIMEOUT_S - 1;
        test_context
            .scheduler
            .remove_timedout_workers(now_timestamp)
            .await?;
        let worker_exists = test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await;
        assert!(worker_exists, "Expected worker to exist in worker map");
    }
    {
        // Now add 1 second and our worker should have been evicted due to timeout.
        now_timestamp += 1;
        test_context
            .scheduler
            .remove_timedout_workers(now_timestamp)
            .await?;
        let worker_exists = test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await;
        assert!(!worker_exists, "Expected worker to not exist in map");
    }

    Ok(())
}

/// The worker's word that an action's processes all ended reaches the
/// scheduler: an `ExecuteComplete` that says so gives the action's memory
/// back while its outputs upload, and one that does not, as an older
/// worker sends, gives nothing back.
#[nativelink_test]
pub async fn execute_complete_passes_processes_ended_test()
-> Result<(), Box<dyn core::error::Error>> {
    let test_context = setup_api_server_full(
        BASE_WORKER_TIMEOUT_S,
        Box::new(static_now_fn),
        0,
        0,
        Some(10_000),
    )
    .await?;
    let action_info = Arc::new(ActionInfo {
        platform_properties: HashMap::from([("memory_kb".to_string(), "1000".to_string())]),
        ..(*uncacheable_action(7)).clone()
    });
    let platform_properties = test_context
        .scheduler
        .get_platform_property_manager()
        .make_platform_properties(action_info.platform_properties.clone())?;
    let operation_id = OperationId::default();
    test_context
        .scheduler
        .worker_notify_run_action(
            test_context.worker_id.clone(),
            operation_id.clone(),
            ActionInfoWithProps {
                inner: action_info,
                platform_properties,
                origin_metadata: OriginMetadata::default(),
                scheduler_start_execute_event_id: None,
            },
            BASE_NOW_S,
        )
        .await?;
    let send = |update| {
        let worker_stream = test_context.worker_stream.clone();
        async move {
            worker_stream
                .send(update)
                .await
                .map_err(|e| make_err!(tonic::Code::Internal, "Error sending update {e}"))
        }
    };
    send(Update::ExecuteAccepted(ExecuteAccepted {
        operation_id: operation_id.to_string(),
    }))
    .await?;
    send(Update::ExecuteComplete(ExecuteComplete {
        operation_id: operation_id.to_string(),
        processes_ended: None,
    }))
    .await?;
    // Updates are taken in order; the keepalive's report shows the
    // completion before it was taken in.
    send(Update::KeepAliveRequest(KeepAliveRequest {
        load: Some(WorkerLoad {
            free_memory_kb: 4_321,
            free_disk_kb: None,
            upload_backlog_bytes: Some(1 << 30),
        }),
        running_operations: None,
    }))
    .await?;
    let summary = summary_after_report(&test_context, 4_321).await;
    assert_eq!(summary.available_platform_properties["memory_kb"], "9000");

    send(Update::ExecuteComplete(ExecuteComplete {
        operation_id: operation_id.to_string(),
        processes_ended: Some(()),
    }))
    .await?;
    let worker_id = test_context.worker_id.to_string();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let released = test_context
                .scheduler
                .worker_snapshot()
                .await
                .into_iter()
                .any(|summary| {
                    summary.id == worker_id
                        && summary.available_platform_properties["memory_kb"] == "10000"
                });
            if released {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| make_err!(tonic::Code::Internal, "the memory never came back"))?;
    Ok(())
}

/// A result from the worker is proof of life. Before this, only a keepalive
/// refreshed the liveness timestamp, so a worker that spent the window
/// finishing actions was evicted with all of them requeued.
#[nativelink_test]
pub async fn server_does_not_timeout_if_execute_complete_test()
-> Result<(), Box<dyn core::error::Error>> {
    let now_timestamp = Arc::new(Mutex::new(BASE_NOW_S));
    let now_timestamp_clone = now_timestamp.clone();
    let add_and_return_timestamp = move |add_amount: u64| -> u64 {
        let mut locked_now_timestamp = now_timestamp.lock().unwrap();
        *locked_now_timestamp += add_amount;
        *locked_now_timestamp
    };

    let test_context = setup_api_server(
        BASE_WORKER_TIMEOUT_S,
        Box::new(move || Ok(Duration::from_secs(*now_timestamp_clone.lock().unwrap()))),
    )
    .await?;

    // Give the worker an action so it has something to report on.
    let action_digest = DigestInfo::new([7u8; 32], 123);
    let action_info = Arc::new(ActionInfo {
        command_digest: DigestInfo::new([0u8; 32], 0),
        input_root_digest: DigestInfo::new([0u8; 32], 0),
        timeout: Duration::MAX,
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: make_system_time(0),
        insert_timestamp: make_system_time(0),
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: "instance_name".to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    });
    let operation_id = OperationId::default();
    let platform_properties = test_context
        .scheduler
        .get_platform_property_manager()
        .make_platform_properties(action_info.platform_properties.clone())?;
    test_context
        .scheduler
        .worker_notify_run_action(
            test_context.worker_id.clone(),
            operation_id.clone(),
            ActionInfoWithProps {
                inner: action_info,
                platform_properties,
                origin_metadata: OriginMetadata::default(),
                scheduler_start_execute_event_id: None,
            },
            BASE_NOW_S,
        )
        .await
        .unwrap();

    // One second before the timeout, with no keepalive sent, the worker
    // reports that the action's process has exited. `ExecuteResult` goes
    // through the same `touch_liveness` first.
    let _ = add_and_return_timestamp(BASE_WORKER_TIMEOUT_S - 1);
    test_context
        .worker_stream
        .send(Update::ExecuteComplete(ExecuteComplete {
            operation_id: operation_id.to_string(),
            processes_ended: None,
        }))
        .await
        .map_err(|e| make_err!(tonic::Code::Internal, "Error sending completion {e}"))?;
    tokio::time::sleep(Duration::from_millis(10)).await;

    // Past the original deadline the worker must still be in the pool,
    // because the result refreshed its liveness.
    // An eviction here would fail the running action through the state
    // manager and then wait for the mock's reply, so race the sweep
    // against that call to turn a regression into a failure instead of
    // a hang.
    let timestamp = add_and_return_timestamp(2);
    tokio::select! {
        sweep_result = test_context.scheduler.remove_timedout_workers(timestamp) => sweep_result?,
        _ = test_context.state_manager.expect_update_operation(Ok(())) => {
            panic!("worker was evicted although it had just reported a result");
        }
    }
    assert!(
        test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await,
        "worker was evicted although it had just reported a result"
    );

    // And it is still evicted once it goes quiet for a full window. The
    // eviction hands the running action back to the queue as a lost worker
    // through the state manager, so that call has to be serviced alongside
    // it.
    let timestamp = add_and_return_timestamp(BASE_WORKER_TIMEOUT_S);
    let (remove_result, (evicted_operation_id, evicted_worker_id, evicted_update)) = join!(
        test_context.scheduler.remove_timedout_workers(timestamp),
        test_context.state_manager.expect_update_operation(Ok(())),
    );
    remove_result?;
    assert_eq!(evicted_operation_id, operation_id);
    assert_eq!(evicted_worker_id, test_context.worker_id);
    assert!(
        matches!(evicted_update, UpdateOperationType::UpdateWithDisconnect(_)),
        "expected the running action to be requeued as a lost worker, got {evicted_update:?}"
    );
    assert!(
        !test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await,
        "worker should be evicted after a silent window"
    );
    Ok(())
}

#[nativelink_test]
pub async fn stream_end_requeues_running_actions_as_disconnect_test()
-> Result<(), Box<dyn core::error::Error>> {
    let test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;

    let action_digest = DigestInfo::new([8u8; 32], 123);
    let action_info = Arc::new(ActionInfo {
        command_digest: DigestInfo::new([0u8; 32], 0),
        input_root_digest: DigestInfo::new([0u8; 32], 0),
        timeout: Duration::MAX,
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: make_system_time(0),
        insert_timestamp: make_system_time(0),
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: "instance_name".to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    });
    let operation_id = OperationId::default();
    let platform_properties = test_context
        .scheduler
        .get_platform_property_manager()
        .make_platform_properties(action_info.platform_properties.clone())?;
    test_context
        .scheduler
        .worker_notify_run_action(
            test_context.worker_id.clone(),
            operation_id.clone(),
            ActionInfoWithProps {
                inner: action_info,
                platform_properties,
                origin_metadata: OriginMetadata::default(),
                scheduler_start_execute_event_id: None,
            },
            BASE_NOW_S,
        )
        .await
        .unwrap();

    // The worker dies: its update stream ends with no GoingAway. The action
    // it held must come back as a disconnect, which is what the retry cap
    // reports as a dying worker rather than a failing job.
    drop(test_context.worker_stream);
    let (evicted_operation_id, evicted_worker_id, evicted_update) = test_context
        .state_manager
        .expect_update_operation(Ok(()))
        .await;
    assert_eq!(evicted_operation_id, operation_id);
    assert_eq!(evicted_worker_id, test_context.worker_id);
    assert_eq!(
        evicted_update,
        UpdateOperationType::UpdateWithDisconnect(None)
    );
    assert!(
        !test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await,
        "worker should be gone once its stream ended"
    );
    Ok(())
}

/// RFC-0018 on the wire: a keepalive reports the action's peak above its
/// reservation, the worker's stream then ends with no result (a pod
/// OOM-killed whole), and the loss reaching the state manager carries the
/// next reservation, marked as sampled.
#[nativelink_test]
pub async fn keepalive_peak_turns_a_lost_worker_into_an_escalation_test()
-> Result<(), Box<dyn core::error::Error>> {
    let test_context = setup_api_server_full(
        BASE_WORKER_TIMEOUT_S,
        Box::new(static_now_fn),
        0,
        0,
        Some(1_000_000),
    )
    .await?;
    let action_info = Arc::new(ActionInfo {
        platform_properties: HashMap::from([("memory_kb".to_string(), "1000".to_string())]),
        ..(*uncacheable_action(7)).clone()
    });
    let platform_properties = test_context
        .scheduler
        .get_platform_property_manager()
        .make_platform_properties(action_info.platform_properties.clone())?;
    let operation_id = OperationId::default();
    test_context
        .scheduler
        .worker_notify_run_action(
            test_context.worker_id.clone(),
            operation_id.clone(),
            ActionInfoWithProps {
                inner: action_info,
                platform_properties,
                origin_metadata: OriginMetadata::default(),
                scheduler_start_execute_event_id: None,
            },
            BASE_NOW_S,
        )
        .await?;

    test_context
        .worker_stream
        .send(Update::KeepAliveRequest(KeepAliveRequest {
            load: Some(WorkerLoad {
                free_memory_kb: 4_321,
                free_disk_kb: None,
                upload_backlog_bytes: None,
            }),
            running_operations: Some(RunningOperations {
                operation_ids: vec![operation_id.to_string()],
                memory: vec![OperationMemory {
                    operation_id: operation_id.to_string(),
                    peak_memory_kb: 1_500,
                }],
                uploading: Vec::new(),
            }),
        }))
        .await
        .map_err(|e| make_err!(tonic::Code::Internal, "Error sending keepalive {e}"))?;
    // The keepalive is handled on another task; its load report is the
    // sign the memory report beside it was taken in too.
    summary_after_report(&test_context, 4_321).await;

    drop(test_context.worker_stream);
    let (evicted_operation_id, _, evicted_update) = test_context
        .state_manager
        .expect_update_operation(Ok(()))
        .await;
    assert_eq!(evicted_operation_id, operation_id);
    let UpdateOperationType::UpdateWithDisconnect(Some(loss)) = evicted_update else {
        panic!("expected a loss carrying an escalation, got {evicted_update:?}");
    };
    assert!(
        loss.sampled_over,
        "the reported peak was over the reservation"
    );
    assert_eq!(loss.escalation.property, "memory_kb");
    assert_eq!(loss.escalation.value, 3_000, "twice the reported peak");
    Ok(())
}

#[nativelink_test]
pub async fn going_away_with_drain_stops_dispatch_and_keeps_the_worker_until_the_stream_ends()
-> Result<(), Box<dyn core::error::Error>> {
    let test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;
    test_context
        .worker_stream
        .send(Update::GoingAwayRequest(GoingAwayRequest { drain: true }))
        .await
        .map_err(|e| make_err!(tonic::Code::Internal, "Error sending going away {e}"))?;
    tokio::time::sleep(Duration::from_millis(10)).await;

    assert!(
        test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await,
        "a draining worker stays in the pool while its stream is open"
    );
    let outcome = test_context
        .scheduler
        .find_worker_for_action(
            &PlatformProperties::new(HashMap::new()),
            false,
            make_system_time(BASE_NOW_S),
            None,
        )
        .await;
    assert!(
        !matches!(outcome, MatchOutcome::Matched(_)),
        "a draining worker must not be offered work: {outcome:?}"
    );

    drop(test_context.worker_stream);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(
        !test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await,
        "the drained worker leaves the pool when its stream closes"
    );
    Ok(())
}

#[nativelink_test]
pub async fn server_does_not_timeout_if_keep_alive_test() -> Result<(), Box<dyn core::error::Error>>
{
    let now_timestamp = Arc::new(Mutex::new(BASE_NOW_S));
    let now_timestamp_clone = now_timestamp.clone();
    let add_and_return_timestamp = move |add_amount: u64| -> u64 {
        let mut locked_now_timestamp = now_timestamp.lock().unwrap();
        *locked_now_timestamp += add_amount;
        *locked_now_timestamp
    };

    let test_context = setup_api_server(
        BASE_WORKER_TIMEOUT_S,
        Box::new(move || Ok(Duration::from_secs(*now_timestamp_clone.lock().unwrap()))),
    )
    .await?;
    {
        // Now change time to 1 second before timeout and ensure the worker is still in the pool.
        let timestamp = add_and_return_timestamp(BASE_WORKER_TIMEOUT_S - 1);
        test_context
            .scheduler
            .remove_timedout_workers(timestamp)
            .await?;
        let worker_exists = test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await;
        assert!(worker_exists, "Expected worker to exist in worker map");
    }
    {
        // Now send keep alive.
        test_context
            .worker_stream
            .send(Update::KeepAliveRequest(KeepAliveRequest::default()))
            .await
            .map_err(|e| make_err!(tonic::Code::Internal, "Error sending keep alive {e}"))?;
        // Wait for a moment to allow it to be processed.
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    {
        // Now add 1 second and our worker should still exist in our map.
        let timestamp = add_and_return_timestamp(1);
        test_context
            .scheduler
            .remove_timedout_workers(timestamp)
            .await?;
        let worker_exists = test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await;
        assert!(worker_exists, "Expected worker to exist in map");
    }

    Ok(())
}

#[nativelink_test]
pub async fn worker_receives_keep_alive_request_test() -> Result<(), Box<dyn core::error::Error>> {
    let mut test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;

    // Send keep alive to client.
    test_context
        .scheduler
        .send_keep_alive_to_worker_for_test(&test_context.worker_id)
        .await
        .err_tip(|| "Could not send keep alive to worker")?;

    {
        // Read stream and ensure it was a keep alive message.
        let maybe_message = test_context.connection_worker_stream.next().await;
        assert!(
            maybe_message.is_some(),
            "Expected next message in stream to exist"
        );
        let update_message = maybe_message
            .unwrap()
            .err_tip(|| "Expected success result")?
            .update
            .err_tip(|| "Expected update field to be populated")?;
        assert_eq!(
            update_message,
            update_for_worker::Update::KeepAlive(()),
            "Expected KeepAlive message"
        );
    }

    Ok(())
}

#[nativelink_test]
pub async fn going_away_removes_worker_test() -> Result<(), Box<dyn core::error::Error>> {
    let test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;

    let worker_exists = test_context
        .scheduler
        .contains_worker_for_test(&test_context.worker_id)
        .await;
    assert!(worker_exists, "Expected worker to exist in worker map");

    test_context
        .scheduler
        .remove_worker(&test_context.worker_id)
        .await
        .unwrap();

    let worker_exists = test_context
        .scheduler
        .contains_worker_for_test(&test_context.worker_id)
        .await;
    assert!(
        !worker_exists,
        "Expected worker to be removed from worker map"
    );

    Ok(())
}

fn make_system_time(time: u64) -> SystemTime {
    UNIX_EPOCH.checked_add(Duration::from_secs(time)).unwrap()
}

#[nativelink_test]
pub async fn execution_response_success_test() -> Result<(), Box<dyn core::error::Error>> {
    let mut test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;

    let action_digest = DigestInfo::new([7u8; 32], 123);
    let instance_name = "instance_name".to_string();

    let unique_qualifier = ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
        execution_scope: None,
        instance_name: instance_name.clone(),
        digest_function: DigestHasherFunc::Sha256,
        digest: action_digest,
    });
    let action_info = Arc::new(ActionInfo {
        command_digest: DigestInfo::new([0u8; 32], 0),
        input_root_digest: DigestInfo::new([0u8; 32], 0),
        timeout: Duration::MAX,
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: make_system_time(0),
        insert_timestamp: make_system_time(0),
        unique_qualifier,
    });
    let expected_operation_id = OperationId::default();

    let platform_properties = test_context
        .scheduler
        .get_platform_property_manager()
        .make_platform_properties(action_info.platform_properties.clone())
        .err_tip(|| "Failed to make platform properties in SimpleScheduler::do_try_match")?;

    test_context
        .scheduler
        .worker_notify_run_action(
            test_context.worker_id.clone(),
            expected_operation_id.clone(),
            ActionInfoWithProps {
                inner: action_info,
                platform_properties,
                origin_metadata: OriginMetadata::default(),
                scheduler_start_execute_event_id: None,
            },
            BASE_NOW_S,
        )
        .await
        .unwrap();

    let mut server_logs = HashMap::new();
    server_logs.insert(
        "log_name".to_string(),
        LogFile {
            digest: Some(DigestInfo::new([9u8; 32], 124).into()),
            human_readable: false, // We only support non-human readable.
        },
    );
    let execute_response = ExecuteResponse {
        result: Some(ProtoActionResult {
            output_files: vec![OutputFile {
                path: "some path1".to_string(),
                digest: Some(DigestInfo::new([8u8; 32], 124).into()),
                is_executable: true,
                contents: Bytes::default(), // We don't implement this.
                node_properties: None,
            }],
            output_file_symlinks: vec![OutputSymlink {
                path: "some path3".to_string(),
                target: "some target3".to_string(),
                node_properties: None,
            }],
            output_symlinks: vec![OutputSymlink {
                path: "some path3".to_string(),
                target: "some target3".to_string(),
                node_properties: None,
            }],
            output_directories: vec![OutputDirectory {
                path: "some path4".to_string(),
                tree_digest: Some(DigestInfo::new([12u8; 32], 124).into()),
                is_topologically_sorted: false,
                root_directory_digest: None,
            }],
            output_directory_symlinks: Vec::default(), // Bazel deprecated this.
            exit_code: 5,
            stdout_raw: Bytes::default(), // We don't implement this.
            stdout_digest: Some(DigestInfo::new([10u8; 32], 124).into()),
            stderr_raw: Bytes::default(), // We don't implement this.
            stderr_digest: Some(DigestInfo::new([11u8; 32], 124).into()),
            execution_metadata: Some(ExecutedActionMetadata {
                worker: test_context.worker_id.to_string(),
                queued_timestamp: Some(make_system_time(1).into()),
                worker_start_timestamp: Some(make_system_time(2).into()),
                worker_completed_timestamp: Some(make_system_time(3).into()),
                input_fetch_start_timestamp: Some(make_system_time(4).into()),
                input_fetch_completed_timestamp: Some(make_system_time(5).into()),
                execution_start_timestamp: Some(make_system_time(6).into()),
                execution_completed_timestamp: Some(make_system_time(7).into()),
                output_upload_start_timestamp: Some(make_system_time(8).into()),
                output_upload_completed_timestamp: Some(make_system_time(9).into()),
                virtual_execution_duration: Some(prost_types::Duration {
                    seconds: 1,
                    nanos: 0,
                }),
                auxiliary_metadata: vec![],
            }),
        }),
        cached_result: false,
        status: Some(ProtoStatus {
            code: 9,
            message: "foo".to_string(),
            details: Vec::default(),
        }),
        server_logs,
        message: "TODO(palfrey) We should put a reference something like bb_browser".to_string(),
    };
    let result = ExecuteResult {
        instance_name,
        operation_id: expected_operation_id.to_string(),
        result: Some(execute_result::Result::ExecuteResponse(
            execute_response.clone(),
        )),
        resource_usage: None,
    };

    let update_for_worker = test_context
        .connection_worker_stream
        .next()
        .await
        .expect("Worker stream ended early")?
        .update
        .expect("Expected update field to be populated");
    let update_for_worker::Update::StartAction(start_execute) = update_for_worker else {
        panic!("Expected StartAction message");
    };
    assert_eq!(result.operation_id, start_execute.operation_id);

    {
        // Ensure our state manager got the same result as the server.
        let (execution_response_result, (operation_id, worker_id, client_given_update)) = join!(
            test_context
                .worker_stream
                .send(Update::ExecuteResult(result.clone())),
            test_context.state_manager.expect_update_operation(Ok(())),
        );
        execution_response_result?;

        assert_eq!(operation_id, expected_operation_id);
        assert_eq!(worker_id, test_context.worker_id);
        assert_eq!(
            client_given_update,
            UpdateOperationType::UpdateWithActionStage(execute_response.clone().try_into()?)
        );
        let UpdateOperationType::UpdateWithActionStage(client_given_state) = client_given_update
        else {
            unreachable!()
        };
        assert_eq!(execute_response, client_given_state.into());
    }
    Ok(())
}

/// A finished result still lands when the scheduler's wall clock has
/// stepped backwards (NTP, VM time sync) since the worker's last
/// message. The liveness refresh used to fail on the older timestamp and
/// abort `inner_execution_response`, discarding a result the worker had
/// already uploaded and stranding the operation in `Executing`.
#[nativelink_test]
pub async fn execution_response_lands_when_clock_steps_backwards_test()
-> Result<(), Box<dyn core::error::Error>> {
    let now_timestamp = Arc::new(Mutex::new(BASE_NOW_S));
    let now_timestamp_clone = now_timestamp.clone();
    let test_context = setup_api_server(
        BASE_WORKER_TIMEOUT_S,
        Box::new(move || Ok(Duration::from_secs(*now_timestamp_clone.lock().unwrap()))),
    )
    .await?;
    let operation_id = dispatch(&test_context, 7).await?;

    // The worker's liveness was last refreshed at `BASE_NOW_S`; the
    // scheduler's clock steps back before the result arrives.
    *now_timestamp.lock().unwrap() = BASE_NOW_S - 2;

    let result = ExecuteResult {
        instance_name: "instance_name".to_string(),
        operation_id: operation_id.to_string(),
        result: Some(execute_result::Result::InternalError(ProtoStatus {
            code: 13,
            message: "worker hit an internal error".to_string(),
            details: Vec::default(),
        })),
        resource_usage: None,
    };
    let (sent, (updated_operation_id, updated_worker_id, update)) = join!(
        test_context
            .worker_stream
            .send(Update::ExecuteResult(result)),
        test_context.state_manager.expect_update_operation(Ok(())),
    );
    sent.map_err(|e| make_err!(tonic::Code::Internal, "Error sending result {e}"))?;
    assert_eq!(updated_operation_id, operation_id);
    assert_eq!(updated_worker_id, test_context.worker_id);
    assert!(
        matches!(update, UpdateOperationType::UpdateWithError(_)),
        "{update:?}"
    );
    assert!(
        test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await,
        "a backwards clock step must not cost the worker its registration"
    );
    Ok(())
}

/// The liveness refresh being best-effort must not widen what an evicted
/// worker can do: its late `ExecuteResult` is refused by the ownership
/// check in `ApiWorkerScheduler::update_action` and never reaches the
/// state manager. The refresh failure is swallowed; the write is not.
#[nativelink_test]
pub async fn evicted_worker_late_result_never_reaches_state_manager_test()
-> Result<(), Box<dyn core::error::Error>> {
    let test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;
    let operation_id = dispatch(&test_context, 11).await?;

    // Evict the worker while it holds the operation. The eviction itself
    // reports the disconnect to the state manager; consume that call so
    // anything received afterwards is attributable to the stale result.
    let (eviction_call, _) = join!(
        async {
            test_context
                .scheduler
                .remove_worker(&test_context.worker_id)
                .await
                .expect("remove_worker succeeds");
        },
        test_context.state_manager.expect_update_operation(Ok(())),
    );
    let () = eviction_call;
    assert!(
        !test_context
            .scheduler
            .contains_worker_for_test(&test_context.worker_id)
            .await,
        "the worker must be gone after eviction"
    );

    // The evicted worker's connection task is still draining its stream
    // and delivers a late result for the operation it no longer owns.
    test_context
        .worker_stream
        .send(Update::ExecuteResult(ExecuteResult {
            instance_name: "instance_name".to_string(),
            operation_id: operation_id.to_string(),
            result: Some(execute_result::Result::InternalError(ProtoStatus {
                code: 13,
                message: "stale result from an evicted worker".to_string(),
                details: Vec::default(),
            })),
            resource_usage: None,
        }))
        .await
        .map_err(|e| make_err!(tonic::Code::Internal, "Error sending result {e}"))?;

    // Give the connection task every chance to process the message, then
    // prove the state manager was never called: the stale write is fenced
    // out, it does not merely lose a race.
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    let no_update = tokio::time::timeout(
        Duration::from_millis(100),
        test_context.state_manager.expect_update_operation(Ok(())),
    )
    .await;
    assert!(
        no_update.is_err(),
        "an evicted worker's late result must never reach the state manager, got {no_update:?}"
    );
    Ok(())
}

#[nativelink_test]
pub async fn workers_only_allow_max_tasks() -> Result<(), Box<dyn core::error::Error>> {
    let test_context =
        setup_api_server_with_task_limit(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn), 1).await?;

    let selected_worker = test_context
        .scheduler
        .find_worker_for_action(
            &PlatformProperties::new(HashMap::new()),
            true,
            make_system_time(BASE_NOW_S),
            None,
        )
        .await;
    assert_eq!(
        selected_worker,
        MatchOutcome::Matched(test_context.worker_id.clone()),
        "Expected worker to permit tasks to begin with"
    );

    let action_digest = DigestInfo::new([7u8; 32], 123);
    let instance_name = "instance_name".to_string();

    let unique_qualifier = ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
        execution_scope: None,
        instance_name: instance_name.clone(),
        digest_function: DigestHasherFunc::Sha256,
        digest: action_digest,
    });

    let action_info = Arc::new(ActionInfo {
        command_digest: DigestInfo::new([0u8; 32], 0),
        input_root_digest: DigestInfo::new([0u8; 32], 0),
        timeout: Duration::MAX,
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: make_system_time(0),
        insert_timestamp: make_system_time(0),
        unique_qualifier,
    });

    let platform_properties = test_context
        .scheduler
        .get_platform_property_manager()
        .make_platform_properties(action_info.platform_properties.clone())
        .err_tip(|| "Failed to make platform properties in SimpleScheduler::do_try_match")?;

    let expected_operation_id = OperationId::default();

    test_context
        .scheduler
        .worker_notify_run_action(
            test_context.worker_id.clone(),
            expected_operation_id,
            ActionInfoWithProps {
                inner: action_info,
                platform_properties,
                origin_metadata: OriginMetadata::default(),
                scheduler_start_execute_event_id: None,
            },
            BASE_NOW_S,
        )
        .await
        .unwrap();

    let selected_worker = test_context
        .scheduler
        .find_worker_for_action(
            &PlatformProperties::new(HashMap::new()),
            true,
            make_system_time(BASE_NOW_S),
            None,
        )
        .await;
    assert_eq!(
        selected_worker,
        MatchOutcome::WaitingForCapacity,
        "Expected not to be able to give worker a second task"
    );

    assert!(logs_contain("All workers are fully allocated"));

    Ok(())
}

/// An acknowledgement is recorded before the liveness refresh it carries,
/// because that refresh runs the unacknowledged sweep: one arriving right
/// at the timeout must confirm the dispatch, not be requeued by it.
#[nativelink_test]
pub async fn acknowledgement_is_recorded_before_the_sweep_it_carries_test()
-> Result<(), Box<dyn core::error::Error>> {
    const ACK_TIMEOUT_S: u64 = 5;
    let now_timestamp = Arc::new(Mutex::new(BASE_NOW_S));
    let now_timestamp_clone = now_timestamp.clone();
    let test_context = setup_api_server_with(
        BASE_WORKER_TIMEOUT_S,
        Box::new(move || Ok(Duration::from_secs(*now_timestamp_clone.lock().unwrap()))),
        0,
        ACK_TIMEOUT_S,
    )
    .await?;

    let action_digest = DigestInfo::new([8u8; 32], 123);
    let action_info = Arc::new(ActionInfo {
        command_digest: DigestInfo::new([0u8; 32], 0),
        input_root_digest: DigestInfo::new([0u8; 32], 0),
        timeout: Duration::MAX,
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: make_system_time(0),
        insert_timestamp: make_system_time(0),
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: "instance_name".to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    });
    let operation_id = OperationId::default();
    let platform_properties = test_context
        .scheduler
        .get_platform_property_manager()
        .make_platform_properties(action_info.platform_properties.clone())?;
    test_context
        .scheduler
        .worker_notify_run_action(
            test_context.worker_id.clone(),
            operation_id.clone(),
            ActionInfoWithProps {
                inner: action_info,
                platform_properties,
                origin_metadata: OriginMetadata::default(),
                scheduler_start_execute_event_id: None,
            },
            BASE_NOW_S,
        )
        .await
        .unwrap();

    // The acknowledgement arrives past the timeout, with no message from
    // the worker in between.
    *now_timestamp.lock().unwrap() += ACK_TIMEOUT_S + 1;
    test_context
        .worker_stream
        .send(Update::ExecuteAccepted(ExecuteAccepted {
            operation_id: operation_id.to_string(),
        }))
        .await
        .map_err(|e| make_err!(tonic::Code::Internal, "Error sending acceptance {e}"))?;

    // A requeue would go through the state manager; nothing may.
    tokio::select! {
        () = tokio::time::sleep(Duration::from_millis(50)) => {}
        _ = test_context.state_manager.expect_update_operation(Ok(())) => {
            panic!("the acknowledgement was requeued by the sweep it arrived with");
        }
    }
    assert!(
        test_context
            .scheduler
            .running_action_info(&test_context.worker_id, &operation_id)
            .await
            .is_some(),
        "the acknowledged dispatch stays on the worker"
    );
    Ok(())
}

fn uncacheable_action(seed: u8) -> Arc<ActionInfo> {
    Arc::new(ActionInfo {
        command_digest: DigestInfo::new([0u8; 32], 0),
        input_root_digest: DigestInfo::new([0u8; 32], 0),
        timeout: Duration::MAX,
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: make_system_time(0),
        insert_timestamp: make_system_time(0),
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: "instance_name".to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: DigestInfo::new([seed; 32], 123),
        }),
    })
}

/// Sends the action to the test worker as the matcher would, dated now.
async fn dispatch(test_context: &TestContext, seed: u8) -> Result<OperationId, Error> {
    let action_info = uncacheable_action(seed);
    let platform_properties = test_context
        .scheduler
        .get_platform_property_manager()
        .make_platform_properties(action_info.platform_properties.clone())?;
    let operation_id = OperationId::default();
    test_context
        .scheduler
        .worker_notify_run_action(
            test_context.worker_id.clone(),
            operation_id.clone(),
            ActionInfoWithProps {
                inner: action_info,
                platform_properties,
                origin_metadata: OriginMetadata::default(),
                scheduler_start_execute_event_id: None,
            },
            BASE_NOW_S,
        )
        .await?;
    Ok(operation_id)
}

/// The test worker's summary once the scheduler has taken in a keepalive
/// reporting `free_kb`: the worker's messages are handled on another task,
/// so the report is the sign that everything sent before it has been too.
async fn summary_after_report(test_context: &TestContext, free_kb: u64) -> WorkerSummary {
    let worker_id = test_context.worker_id.to_string();
    for _ in 0..500 {
        if let Some(summary) = test_context
            .scheduler
            .worker_snapshot()
            .await
            .into_iter()
            .find(|summary| summary.id == worker_id && summary.free_memory_kb == Some(free_kb))
        {
            return summary;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("the keepalive reporting {free_kb} KiB was never taken in");
}

/// A decline pauses the worker. The liveness refresh the decline carries
/// must not lift that pause, or the next matching pass hands the worker
/// the same action straight back; only a keepalive reporting enough room
/// resumes it. The worker holds another action, so the room can come.
#[nativelink_test]
pub async fn a_decline_keeps_the_worker_paused_until_a_keepalive_test()
-> Result<(), Box<dyn core::error::Error>> {
    let test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;
    let _resident = dispatch(&test_context, 8).await?;
    let operation_id = dispatch(&test_context, 9).await?;

    // The decline sends the action back through the state manager.
    let decline = test_context
        .worker_stream
        .send(Update::ExecuteDeclined(ExecuteDeclined {
            operation_id: operation_id.to_string(),
            reason: execute_declined::Reason::Load as i32,
            detail: String::new(),
            needed_kb: 4_000,
            free_kb: 1_000,
        }));
    let (sent, (requeued_id, _, update)) = join!(
        decline,
        test_context.state_manager.expect_update_operation(Ok(()))
    );
    sent.map_err(|e| make_err!(tonic::Code::Internal, "Error sending decline {e}"))?;
    assert_eq!(requeued_id, operation_id);
    assert!(
        matches!(update, UpdateOperationType::UpdateWithDecline(_)),
        "{update:?}"
    );

    // A keepalive without the room asked for leaves the pause in place.
    test_context
        .worker_stream
        .send(Update::KeepAliveRequest(KeepAliveRequest {
            load: Some(WorkerLoad {
                free_memory_kb: 1_000,
                free_disk_kb: None,
                upload_backlog_bytes: None,
            }),
            running_operations: None,
        }))
        .await
        .map_err(|e| make_err!(tonic::Code::Internal, "Error sending keepalive {e}"))?;
    let summary = summary_after_report(&test_context, 1_000).await;
    assert!(
        summary.is_paused,
        "the decline's own refresh lifted the pause"
    );

    // One with the room lifts it.
    test_context
        .worker_stream
        .send(Update::KeepAliveRequest(KeepAliveRequest {
            load: Some(WorkerLoad {
                free_memory_kb: 5_000,
                free_disk_kb: None,
                upload_backlog_bytes: None,
            }),
            running_operations: None,
        }))
        .await
        .map_err(|e| make_err!(tonic::Code::Internal, "Error sending keepalive {e}"))?;
    let summary = summary_after_report(&test_context, 5_000).await;
    assert!(
        !summary.is_paused,
        "a keepalive with the room resumes the worker"
    );
    Ok(())
}

/// A kill that does not fit the worker's channel is a worker that is
/// behind, not one that is gone: it keeps its place and its actions, and
/// the next sweep sends the kill once the worker has read its backlog.
#[nativelink_test]
pub async fn a_full_channel_defers_the_kill_instead_of_evicting_test()
-> Result<(), Box<dyn core::error::Error>> {
    let mut test_context =
        setup_api_server_with_task_limit(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn), 1).await?;
    // Dispatches the worker never reads fill its channel to the brim.
    let capacity = channel_capacity(1);
    let mut operation_ids = Vec::new();
    for seed in 0..capacity {
        operation_ids.push(dispatch(&test_context, u8::try_from(seed).unwrap()).await?);
    }
    let revoked = operation_ids[0].clone();
    test_context.state_manager.revoke(&revoked);

    // The kill has nowhere to go; the worker is neither evicted nor
    // stripped of the operation.
    test_context.scheduler.kill_revoked_operations().await?;
    assert!(
        test_context
            .scheduler
            .running_action_info(&test_context.worker_id, &revoked)
            .await
            .is_some(),
        "a full channel evicted the worker"
    );

    // The worker reads one message; the next sweep gets the kill through.
    let first = test_context
        .connection_worker_stream
        .next()
        .await
        .unwrap()?;
    assert!(matches!(
        first.update,
        Some(update_for_worker::Update::StartAction(_))
    ));
    test_context.scheduler.kill_revoked_operations().await?;
    let mut deferred_kill = None;
    for _ in 0..capacity {
        let msg = test_context
            .connection_worker_stream
            .next()
            .await
            .unwrap()?;
        if let Some(update_for_worker::Update::KillOperationRequest(kill)) = msg.update {
            deferred_kill = Some(kill.operation_id);
            break;
        }
    }
    assert_eq!(
        deferred_kill,
        Some(revoked.to_string()),
        "the deferred kill was never sent"
    );
    Ok(())
}

/// A message the scheduler is slow to process must not stop it reading the
/// worker's stream: the keepalives behind it still come off the wire (here,
/// a one-slot channel the test could not fill otherwise), and are taken in,
/// in order, once the slow one is done. Reading inline, the stream's
/// flow-control window filled behind a slow result and the worker's
/// keepalives never left it, so this scheduler evicted a worker that was
/// only waiting for it.
#[nativelink_test]
pub async fn a_slow_result_does_not_stop_the_stream_reads_test()
-> Result<(), Box<dyn core::error::Error>> {
    let mut test_context = setup_api_server(BASE_WORKER_TIMEOUT_S, Box::new(static_now_fn)).await?;
    let operation_id = dispatch(&test_context, 1).await?;
    let update_for_worker = test_context
        .connection_worker_stream
        .next()
        .await
        .expect("Worker stream ended early")?
        .update
        .expect("Expected update field to be populated");
    let update_for_worker::Update::StartAction(start_execute) = update_for_worker else {
        panic!("Expected StartAction message");
    };
    assert_eq!(operation_id.to_string(), start_execute.operation_id);

    // The result's store write is not answered yet: processing it blocks.
    test_context
        .worker_stream
        .send(Update::ExecuteResult(ExecuteResult {
            instance_name: "instance_name".to_string(),
            operation_id: operation_id.to_string(),
            result: Some(execute_result::Result::InternalError(
                make_err!(tonic::Code::Internal, "the action failed").into(),
            )),
            resource_usage: None,
        }))
        .await?;

    // The keepalives behind it are still read off the stream.
    for free_memory_kb in 1..=8u64 {
        tokio::time::timeout(
            Duration::from_secs(5),
            test_context
                .worker_stream
                .send(Update::KeepAliveRequest(KeepAliveRequest {
                    load: Some(WorkerLoad {
                        free_memory_kb,
                        free_disk_kb: None,
                        upload_backlog_bytes: None,
                    }),
                    running_operations: None,
                })),
        )
        .await
        .map_err(|_| {
            make_err!(
                tonic::Code::DeadlineExceeded,
                "the stream read stalled behind the result"
            )
        })??;
    }

    // Once the result is through, the keepalives are taken in after it.
    let (operation_id_seen, worker_id, _) = test_context
        .state_manager
        .expect_update_operation(Ok(()))
        .await;
    assert_eq!(operation_id_seen, operation_id);
    assert_eq!(worker_id, test_context.worker_id);
    summary_after_report(&test_context, 8).await;
    Ok(())
}

fn plain_scheduler(
    worker_timeout: u64,
) -> (
    Arc<ApiWorkerScheduler>,
    HashMap<String, Arc<dyn WorkerScheduler>>,
    WorkerApiConfig,
) {
    const SCHEDULER_NAME: &str = "PLAIN_SCHEDULER";
    let scheduler = ApiWorkerScheduler::new(
        Arc::new(MockWorkerStateManager::new()),
        Arc::new(PlatformPropertyManager::new(HashMap::new())),
        WorkerAllocationStrategy::default(),
        None,
        None,
        None,
        None,
        None, // worker_outcome_tripwire
        Arc::new(Notify::new()),
        worker_timeout,
        60,
        0,
        Arc::new(WorkerRegistry::new()),
        None,
        None,
    );
    let mut schedulers: HashMap<String, Arc<dyn WorkerScheduler>> = HashMap::new();
    schedulers.insert(SCHEDULER_NAME.to_string(), scheduler.clone());
    let config = WorkerApiConfig {
        scheduler: SCHEDULER_NAME.to_string(),
        disable_kill_revoked_operations: true,
        kill_revoked_operations_interval_s: 0,
    };
    (scheduler, schedulers, config)
}

/// Connects a worker with `prefix` and returns the id the scheduler gave it.
async fn connect_with_prefix(
    server: &WorkerApiServer,
    prefix: &str,
) -> Result<(WorkerId, ConnectWorkerStream, mpsc::Sender<Update>), Error> {
    connect_as(
        server,
        ConnectWorkerRequest {
            worker_id_prefix: prefix.to_string(),
            ..Default::default()
        },
    )
    .await
}

/// Connects a worker with `request` and returns the id the scheduler gave
/// it, its stream, and the sender that ends the connection when dropped.
async fn connect_as(
    server: &WorkerApiServer,
    request: ConnectWorkerRequest,
) -> Result<(WorkerId, ConnectWorkerStream, mpsc::Sender<Update>), Error> {
    let (result, stream, tx) = connect_and_read_result(server, request).await?;
    Ok((result.worker_id.into(), stream, tx))
}

/// `connect_as`, returning everything the scheduler told the worker first.
async fn connect_and_read_result(
    server: &WorkerApiServer,
    request: ConnectWorkerRequest,
) -> Result<(ConnectionResult, ConnectWorkerStream, mpsc::Sender<Update>), Error> {
    let (tx, rx) = mpsc::channel(1);
    tx.send(Update::ConnectWorkerRequest(request))
        .await
        .unwrap();
    let update_stream = Box::pin(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|update| {
            (
                Ok(UpdateForScheduler {
                    update: Some(update),
                }),
                rx,
            )
        })
    }));
    let mut stream = server
        .inner_connect_worker_for_testing(update_stream)
        .await?
        .into_inner();
    let first = stream
        .next()
        .await
        .err_tip(|| "Expected a first message")?
        .err_tip(|| "Expected success")?
        .update;
    let Some(update_for_worker::Update::ConnectionResult(result)) = first else {
        return Err(make_err!(
            nativelink_error::Code::Internal,
            "Expected ConnectionResult, got {first:?}"
        ));
    };
    Ok((result, stream, tx))
}

#[nativelink_test]
async fn worker_ids_come_from_the_worker_id_fn() -> Result<(), Box<dyn core::error::Error>> {
    let (_scheduler, schedulers, config) = plain_scheduler(BASE_WORKER_TIMEOUT_S);
    let next = Arc::new(Mutex::new(0));
    let server =
        WorkerApiServer::new_with_now_fn(&config, &schedulers, Box::new(static_now_fn), [1u8; 6])?
            .with_worker_id_fn(Box::new(move || {
                let mut next = next.lock().unwrap();
                *next += 1;
                format!("w{next}")
            }));
    let (first, _first_stream, _first_tx) = connect_with_prefix(&server, "pool-").await?;
    let (second, _second_stream, _second_tx) = connect_with_prefix(&server, "pool-").await?;
    assert_eq!(first, WorkerId::from("pool-w1".to_string()));
    assert_eq!(second, WorkerId::from("pool-w2".to_string()));
    Ok(())
}

/// The eviction timer reads the clock it is given, not the wall clock: a
/// worker seen at 10 s is gone the first tick after the clock reads past
/// its timeout.
#[nativelink_test(start_paused = true)]
async fn spawned_timers_evict_on_the_injected_clock() -> Result<(), Box<dyn core::error::Error>> {
    let (scheduler, schedulers, config) = plain_scheduler(BASE_WORKER_TIMEOUT_S);
    let server =
        WorkerApiServer::new_with_now_fn(&config, &schedulers, Box::new(static_now_fn), [1u8; 6])?;
    let (worker_id, _stream, _tx) = connect_with_prefix(&server, "").await?;
    assert!(scheduler.contains_worker_for_test(&worker_id).await);

    // Before the timers run, nothing evicts.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(scheduler.contains_worker_for_test(&worker_id).await);

    let late: NowFn = Box::new(|| Ok(Duration::from_secs(BASE_NOW_S + BASE_WORKER_TIMEOUT_S + 1)));
    WorkerApiServer::spawn_timers(&config, &schedulers, &Arc::new(late));
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(!scheduler.contains_worker_for_test(&worker_id).await);
    Ok(())
}

/// The timers act only while the scheduler leads: once it stands down,
/// they evict no worker, however late the clock they are given reads.
#[nativelink_test(start_paused = true)]
async fn spawned_timers_evict_nothing_once_the_scheduler_stops_leading()
-> Result<(), Box<dyn core::error::Error>> {
    let (scheduler, schedulers, config) = plain_scheduler(BASE_WORKER_TIMEOUT_S);
    let leadership = Leadership::shared();
    assert!(leadership.extend(
        &Arc::from("pod-a/1 1 10.0.0.5:9090"),
        leadership.gate(),
        tokio::time::Instant::now() + Duration::from_mins(1)
    ));
    leadership.set_role(Role::Leader);
    scheduler.set_leadership(leadership.clone());
    let server =
        WorkerApiServer::new_with_now_fn(&config, &schedulers, Box::new(static_now_fn), [1u8; 6])?;
    let (worker_id, _stream, _tx) = connect_with_prefix(&server, "").await?;

    leadership.set_role(Role::Starting);
    let late: NowFn = Box::new(|| Ok(Duration::from_secs(BASE_NOW_S + BASE_WORKER_TIMEOUT_S + 1)));
    WorkerApiServer::spawn_timers(&config, &schedulers, &Arc::new(late));
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(scheduler.contains_worker_for_test(&worker_id).await);
    Ok(())
}

/// Once the scheduler's gate has closed, the worker's stream yields
/// nothing more and ends: a scheduler that may have been replaced must not
/// tell a worker anything.
#[nativelink_test(start_paused = true)]
async fn a_stream_yields_nothing_once_the_gate_has_closed()
-> Result<(), Box<dyn core::error::Error>> {
    let (scheduler, schedulers, config) = plain_scheduler(BASE_WORKER_TIMEOUT_S);
    let leadership = Leadership::shared();
    assert!(leadership.extend(
        &Arc::from("pod-a/1 1 10.0.0.5:9090"),
        leadership.gate(),
        tokio::time::Instant::now() + Duration::from_secs(5)
    ));
    leadership.set_role(Role::Leader);
    scheduler.set_leadership(leadership);
    let server =
        WorkerApiServer::new_with_now_fn(&config, &schedulers, Box::new(static_now_fn), [1u8; 6])?;
    let named = ConnectWorkerRequest {
        worker_id_prefix: "pool-".to_string(),
        worker_id: "pool-0193a1f2".to_string(),
        ..Default::default()
    };
    let (_worker_id, mut stream, _tx) = connect_as(&server, named).await?;

    tokio::time::sleep(Duration::from_secs(6)).await;
    scheduler
        .send_keepalives(BASE_NOW_S + BASE_WORKER_TIMEOUT_S)
        .await;
    let next = stream.next().await;
    assert!(next.is_none(), "yielded past the gate: {next:?}");
    Ok(())
}

/// With the timers running, a worker that names itself is sent a keepalive
/// at least every third of the worker timeout, on a timer of its own.
#[nativelink_test(start_paused = true)]
async fn spawned_timers_send_a_named_worker_keepalives() -> Result<(), Box<dyn core::error::Error>>
{
    let (_scheduler, schedulers, config) = plain_scheduler(BASE_WORKER_TIMEOUT_S);
    let server =
        WorkerApiServer::new_with_now_fn(&config, &schedulers, Box::new(static_now_fn), [1u8; 6])?;
    let named = ConnectWorkerRequest {
        worker_id_prefix: "pool-".to_string(),
        worker_id: "pool-0193a1f2".to_string(),
        ..Default::default()
    };
    let (_worker_id, mut stream, _tx) = connect_as(&server, named).await?;
    let start = tokio::time::Instant::now();
    let now: NowFn = Box::new(move || Ok(Duration::from_secs(BASE_NOW_S) + start.elapsed()));
    WorkerApiServer::spawn_timers(&config, &schedulers, &Arc::new(now));

    let every = Duration::from_secs(BASE_WORKER_TIMEOUT_S / 3);
    let mut heard_at = vec![Duration::ZERO];
    while heard_at.len() < 3 {
        let update = stream
            .next()
            .await
            .err_tip(|| "The stream ended")?
            .err_tip(|| "Expected success")?
            .update;
        if matches!(update, Some(update_for_worker::Update::KeepAlive(()))) {
            heard_at.push(start.elapsed());
        }
    }
    for pair in heard_at.windows(2) {
        assert!(
            pair[1].saturating_sub(pair[0]) <= every + Duration::from_secs(1),
            "{heard_at:?}"
        );
    }
    Ok(())
}

/// A worker that names itself is registered under that name, and keeps it
/// on every connection; one that does not is named from its prefix.
#[nativelink_test]
async fn a_worker_that_names_itself_is_registered_under_its_name()
-> Result<(), Box<dyn core::error::Error>> {
    let (scheduler, schedulers, config) = plain_scheduler(BASE_WORKER_TIMEOUT_S);
    let server =
        WorkerApiServer::new_with_now_fn(&config, &schedulers, Box::new(static_now_fn), [1u8; 6])?;
    let named = ConnectWorkerRequest {
        worker_id_prefix: "pool-".to_string(),
        worker_id: "pool-0193a1f2".to_string(),
        ..Default::default()
    };
    let (worker_id, _stream, _tx) = connect_as(&server, named).await?;
    assert_eq!(worker_id, WorkerId::from("pool-0193a1f2".to_string()));
    assert!(scheduler.contains_worker_for_test(&worker_id).await);

    let (unnamed, _unnamed_stream, _unnamed_tx) = connect_with_prefix(&server, "pool-").await?;
    assert!(unnamed.0.starts_with("pool-") && unnamed.0.len() > "pool-".len());
    Ok(())
}

/// A chosen id goes into logs and store keys, so one with spaces or
/// control characters, or longer than 256 bytes, is refused.
#[nativelink_test]
async fn a_worker_id_that_is_too_long_or_not_printable_is_refused()
-> Result<(), Box<dyn core::error::Error>> {
    let (_scheduler, schedulers, config) = plain_scheduler(BASE_WORKER_TIMEOUT_S);
    let server =
        WorkerApiServer::new_with_now_fn(&config, &schedulers, Box::new(static_now_fn), [1u8; 6])?;
    for bad in ["two words", "tab\there", "x".repeat(257).as_str()] {
        let result = connect_as(
            &server,
            ConnectWorkerRequest {
                worker_id: bad.to_string(),
                ..Default::default()
            },
        )
        .await;
        let err = result
            .err()
            .unwrap_or_else(|| panic!("{bad:?} was accepted"));
        assert_eq!(err.code, nativelink_error::Code::InvalidArgument, "{bad:?}");
    }
    let longest = "x".repeat(256);
    let (_worker_id, _stream, _tx) = connect_as(
        &server,
        ConnectWorkerRequest {
            worker_id: longest,
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

/// A server over a scheduler whose state manager the test answers.
fn answered_server() -> Result<
    (
        Arc<ApiWorkerScheduler>,
        Arc<MockWorkerStateManager>,
        WorkerApiServer,
    ),
    Error,
> {
    let state_manager = Arc::new(MockWorkerStateManager::new());
    let scheduler = ApiWorkerScheduler::new(
        state_manager.clone(),
        Arc::new(PlatformPropertyManager::new(HashMap::new())),
        WorkerAllocationStrategy::default(),
        None,
        None,
        None,
        None,
        None, // worker_outcome_tripwire
        Arc::new(Notify::new()),
        BASE_WORKER_TIMEOUT_S,
        60,
        0,
        Arc::new(WorkerRegistry::new()),
        None,
        None,
    );
    let mut schedulers: HashMap<String, Arc<dyn WorkerScheduler>> = HashMap::new();
    schedulers.insert("PLAIN_SCHEDULER".to_string(), scheduler.clone());
    let config = WorkerApiConfig {
        scheduler: "PLAIN_SCHEDULER".to_string(),
        disable_kill_revoked_operations: true,
        kill_revoked_operations_interval_s: 0,
    };
    let server =
        WorkerApiServer::new_with_now_fn(&config, &schedulers, Box::new(static_now_fn), [1u8; 6])?;
    Ok((scheduler, state_manager, server))
}

/// Dispatches an action to the worker and reads it off the worker's stream.
async fn run_on(
    scheduler: &ApiWorkerScheduler,
    worker_id: &WorkerId,
    stream: &mut ConnectWorkerStream,
    seed: u8,
) -> Result<OperationId, Error> {
    let operation_id = OperationId::default();
    scheduler
        .worker_notify_run_action(
            worker_id.clone(),
            operation_id.clone(),
            ActionInfoWithProps {
                inner: uncacheable_action(seed),
                platform_properties: PlatformProperties::default(),
                origin_metadata: OriginMetadata::default(),
                scheduler_start_execute_event_id: None,
            },
            BASE_NOW_S,
        )
        .await?;
    stream.next().await.expect("the action is dispatched")?;
    Ok(operation_id)
}

/// A worker that keeps its id can reconnect before the scheduler has seen
/// its earlier stream end. The earlier connection is ended, its action
/// requeued as its disconnect would have, and when that stream's end is
/// finally seen it leaves the new connection alone.
#[nativelink_test]
async fn the_end_of_an_earlier_connection_leaves_the_worker_that_reconnected()
-> Result<(), Box<dyn core::error::Error>> {
    let (scheduler, state_manager, server) = answered_server()?;
    let request = ConnectWorkerRequest {
        worker_id: "pool-0193a1f2".to_string(),
        ..Default::default()
    };
    let (worker_id, mut first_stream, first_tx) = connect_as(&server, request.clone()).await?;

    // The first connection is running an action.
    let operation_id = run_on(&scheduler, &worker_id, &mut first_stream, 1).await?;

    // The worker reconnects; the first connection's action is requeued.
    let reconnect = connect_as(&server, request);
    let requeue = state_manager.expect_update_operation(Ok(()));
    let (reconnected, (requeued, requeued_by, update)) = futures::join!(reconnect, requeue);
    let (reconnected, _second_stream, _second_tx) = reconnected?;
    assert_eq!(reconnected, worker_id);
    assert_eq!((requeued, requeued_by), (operation_id, worker_id.clone()));
    assert!(
        matches!(update, UpdateOperationType::UpdateWithDisconnect(_)),
        "{update:?}"
    );

    // Only now is the first stream's end seen; the worker stays.
    drop(first_tx);
    for _ in 0..1_000 {
        if logs_contain("An earlier connection of a reconnected worker ended")
            || !scheduler.contains_worker_for_test(&worker_id).await
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        scheduler.contains_worker_for_test(&worker_id).await,
        "the end of the earlier connection removed the worker that reconnected"
    );
    assert!(logs_contain(
        "An earlier connection of a reconnected worker ended"
    ));
    Ok(())
}

/// The result the worker sends for `operation_id`.
fn result_for(operation_id: &OperationId) -> Update {
    Update::ExecuteResult(ExecuteResult {
        instance_name: "main".to_string(),
        operation_id: operation_id.to_string(),
        result: Some(execute_result::Result::ExecuteResponse(
            ActionStage::Completed(ActionResult::default()).into(),
        )),
        resource_usage: None,
    })
}

/// The next message on the worker's stream, if one comes within a moment.
async fn next_message(stream: &mut ConnectWorkerStream) -> Option<update_for_worker::Update> {
    tokio::time::timeout(Duration::from_millis(200), stream.next())
        .await
        .ok()
        .flatten()
        .and_then(Result::ok)
        .and_then(|update| update.update)
}

fn accepted(operation_id: &OperationId) -> update_for_worker::Update {
    update_for_worker::Update::ExecuteResultAccepted(ExecuteResultAccepted {
        operation_id: operation_id.to_string(),
    })
}

/// A worker that named itself is told once its result is applied, and told
/// again when it sends the same result a second time, with no second update
/// to the operation: the worker can forget a result only the scheduler has.
#[nativelink_test]
async fn a_worker_that_names_itself_is_told_its_result_is_settled()
-> Result<(), Box<dyn core::error::Error>> {
    let (scheduler, state_manager, server) = answered_server()?;
    let (worker_id, mut stream, tx) = connect_as(
        &server,
        ConnectWorkerRequest {
            worker_id: "pool-0193a1f2".to_string(),
            ..Default::default()
        },
    )
    .await?;
    let operation_id = run_on(&scheduler, &worker_id, &mut stream, 1).await?;

    let (sent, (updated, _, _)) = join!(
        tx.send(result_for(&operation_id)),
        state_manager.expect_update_operation(Ok(())),
    );
    sent?;
    assert_eq!(updated, operation_id);
    assert_eq!(
        next_message(&mut stream).await,
        Some(accepted(&operation_id))
    );

    // Sent again, as after a reconnect: acknowledged, not applied again (a
    // second update would wait on the state manager and the stream would
    // stay silent).
    tx.send(result_for(&operation_id)).await?;
    assert_eq!(
        next_message(&mut stream).await,
        Some(accepted(&operation_id))
    );
    Ok(())
}

/// A result the store refused is held and written later; the worker keeps
/// its copy until then, so it is not told the result is settled.
#[nativelink_test]
async fn a_result_the_store_refused_is_not_acknowledged() -> Result<(), Box<dyn core::error::Error>>
{
    let (scheduler, state_manager, server) = answered_server()?;
    let (worker_id, mut stream, tx) = connect_as(
        &server,
        ConnectWorkerRequest {
            worker_id: "pool-0193a1f2".to_string(),
            ..Default::default()
        },
    )
    .await?;
    let operation_id = run_on(&scheduler, &worker_id, &mut stream, 1).await?;

    let (sent, _) = join!(
        tx.send(result_for(&operation_id)),
        state_manager.expect_update_operation(Err(make_err!(
            nativelink_error::Code::Unavailable,
            "the store refused the write"
        ))),
    );
    sent?;
    assert_eq!(next_message(&mut stream).await, None);
    Ok(())
}

/// A worker that does not name itself does not know the acknowledgement,
/// and would fail on it: it is never sent one.
#[nativelink_test]
async fn a_worker_that_does_not_name_itself_is_not_sent_acknowledgements()
-> Result<(), Box<dyn core::error::Error>> {
    let (scheduler, state_manager, server) = answered_server()?;
    let (worker_id, mut stream, tx) = connect_with_prefix(&server, "pool-").await?;
    let operation_id = run_on(&scheduler, &worker_id, &mut stream, 1).await?;

    let (sent, _) = join!(
        tx.send(result_for(&operation_id)),
        state_manager.expect_update_operation(Ok(())),
    );
    sent?;
    assert_eq!(next_message(&mut stream).await, None);
    Ok(())
}

/// What became of a worker that tried to connect: registered and holding
/// its stream, or refused.
type Connected = Result<(WorkerId, ConnectWorkerStream, mpsc::Sender<Update>), Error>;

/// A scheduler that is shutting down takes no new worker. A worker that
/// connects while or after it shuts down is either refused as unavailable,
/// so it looks for a scheduler that is staying, or was in time to be
/// registered and is then told to disconnect with the rest; none is left
/// registered with a scheduler that will send it nothing.
#[nativelink_test]
async fn a_worker_connecting_as_the_scheduler_shuts_down_is_refused_or_disconnected()
-> Result<(), Box<dyn core::error::Error>> {
    use nativelink_util::shutdown_guard::ShutdownGuard;

    async fn settled(scheduler: &ApiWorkerScheduler, connected: Connected, case: &str) {
        match connected {
            Ok((worker_id, mut stream, _tx)) => {
                assert_eq!(
                    next_message(&mut stream).await,
                    Some(update_for_worker::Update::Disconnect(())),
                    "{case}: a worker registered in time is told to disconnect"
                );
                assert!(
                    !scheduler.contains_worker_for_test(&worker_id).await,
                    "{case}: no worker stays registered"
                );
            }
            Err(err) => assert_eq!(
                err.code,
                nativelink_error::Code::Unavailable,
                "{case}: {err:?}"
            ),
        }
    }

    for registered in [0, 1, 8] {
        for racing in [1, 2, 64] {
            for connect_first in [true, false] {
                let case = format!(
                    "{registered} registered, {racing} connecting, connect polled first {connect_first}"
                );
                let (scheduler, schedulers, config) = plain_scheduler(BASE_WORKER_TIMEOUT_S);
                let server = WorkerApiServer::new_with_now_fn(
                    &config,
                    &schedulers,
                    Box::new(static_now_fn),
                    [1u8; 6],
                )?;
                let mut before = Vec::new();
                for _ in 0..registered {
                    before.push(connect_with_prefix(&server, "before").await);
                }

                let connects = futures::future::join_all(
                    (0..racing).map(|_| connect_with_prefix(&server, "racing")),
                );
                let shutdown = scheduler.shutdown(ShutdownGuard::default());
                let raced = if connect_first {
                    join!(connects, shutdown).0
                } else {
                    join!(shutdown, connects).1
                };

                for connected in before.into_iter().chain(raced) {
                    settled(&scheduler, connected, &case).await;
                }
                // Once shutdown has returned there is no race left.
                let late = connect_with_prefix(&server, "late").await;
                assert_eq!(
                    late.err().map(|err| err.code),
                    Some(nativelink_error::Code::Unavailable),
                    "{case}: a connect after shutdown"
                );
            }
        }
    }
    Ok(())
}

/// A worker that names itself and reports what it runs, as it connects
/// still running `running`.
fn keeper_request(running: &[&OperationId]) -> ConnectWorkerRequest {
    ConnectWorkerRequest {
        worker_id: "pool-0193a1f2".to_string(),
        running_operations: Some(RunningOperations {
            operation_ids: running.iter().map(ToString::to_string).collect(),
            memory: Vec::new(),
            uploading: Vec::new(),
        }),
        ..Default::default()
    }
}

/// The scheduler says it adopts only to a worker it can adopt: one that
/// keeps its id and reports what it runs. Any other is told nothing new,
/// and its operations requeue with its connection as before.
#[nativelink_test]
async fn only_a_worker_that_names_itself_and_reports_is_told_it_is_adopted()
-> Result<(), Box<dyn core::error::Error>> {
    let (_scheduler, _state_manager, server) = answered_server()?;

    let (told, _stream, _tx) = connect_and_read_result(&server, keeper_request(&[])).await?;
    assert!(told.adopts);
    assert_eq!(told.adoption_window_s, 60);

    let named_only = ConnectWorkerRequest {
        worker_id: "pool-0193a1f3".to_string(),
        ..Default::default()
    };
    let (told, _stream, _tx) = connect_and_read_result(&server, named_only).await?;
    assert!(
        !told.adopts,
        "a worker that reports nothing stops its actions"
    );
    assert_eq!(told.adoption_window_s, 0);

    let reports_only = ConnectWorkerRequest {
        worker_id: String::new(),
        ..keeper_request(&[])
    };
    let (told, _stream, _tx) = connect_and_read_result(&server, reports_only).await?;
    assert!(
        !told.adopts,
        "a worker given a new id cannot be given back its work"
    );
    assert_eq!(told.adoption_window_s, 0);
    Ok(())
}

/// The worker's stream is cut while it runs an action, and it reconnects
/// still running it. Nothing is requeued in between; on the new connection
/// it is told to stop nothing and sent nothing again, and the result it
/// then sends is applied and acknowledged.
#[nativelink_test]
async fn a_cut_stream_reconnects_and_the_operation_it_kept_completes()
-> Result<(), Box<dyn core::error::Error>> {
    let (scheduler, state_manager, server) = answered_server()?;
    let (worker_id, mut stream, tx) = connect_as(&server, keeper_request(&[])).await?;
    let operation_id = run_on(&scheduler, &worker_id, &mut stream, 1).await?;
    state_manager.executing(&operation_id, uncacheable_action(1));

    drop(tx);
    // A requeue waits here on the state manager's answer with the scheduler
    // held, so it shows as the worker never leaving the pool.
    let left_the_pool = tokio::time::timeout(Duration::from_secs(10), async {
        while scheduler.contains_worker_for_test(&worker_id).await {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        left_the_pool.is_ok(),
        "the lost connection requeued what the worker runs"
    );

    let (told, mut stream, tx) =
        connect_and_read_result(&server, keeper_request(&[&operation_id])).await?;
    assert!(told.adopts);
    assert_eq!(next_message(&mut stream).await, None);

    // The first update the state manager sees is the result: had the lost
    // connection requeued the operation, that update would come first.
    let (sent, (updated, updated_by, update)) = join!(
        tx.send(result_for(&operation_id)),
        state_manager.expect_update_operation(Ok(())),
    );
    sent?;
    assert_eq!((updated, updated_by), (operation_id.clone(), worker_id));
    assert!(
        matches!(update, UpdateOperationType::UpdateWithActionStage(_)),
        "{update:?}"
    );
    assert_eq!(
        next_message(&mut stream).await,
        Some(accepted(&operation_id))
    );
    Ok(())
}

/// A worker that reconnects running an operation that is no longer its own
/// (requeued past the window, or unknown to a scheduler that lost its
/// state) is told to stop it.
#[nativelink_test]
async fn a_reconnecting_worker_is_told_to_stop_what_is_no_longer_its_own()
-> Result<(), Box<dyn core::error::Error>> {
    let (_scheduler, _state_manager, server) = answered_server()?;
    let stale = OperationId::from("requeued-while-away".to_string());
    let (told, mut stream, _tx) =
        connect_and_read_result(&server, keeper_request(&[&stale])).await?;
    assert!(told.adopts);
    assert_eq!(
        next_message(&mut stream).await,
        Some(update_for_worker::Update::KillOperationRequest(
            KillOperationRequest {
                operation_id: stale.to_string(),
            }
        ))
    );
    Ok(())
}

/// A worker that runs an action on its first connection, then reconnects
/// reporting it while the first is still open, and is adopted on the
/// second. What the first still carries was sent before the reconnect.
struct Reconnected {
    scheduler: Arc<ApiWorkerScheduler>,
    state_manager: Arc<MockWorkerStateManager>,
    _server: WorkerApiServer,
    worker_id: WorkerId,
    operation_id: OperationId,
    _first_stream: ConnectWorkerStream,
    first_tx: mpsc::Sender<Update>,
    second_stream: ConnectWorkerStream,
    second_tx: mpsc::Sender<Update>,
}

async fn reconnected() -> Result<Reconnected, Box<dyn core::error::Error>> {
    let (scheduler, state_manager, server) = answered_server()?;
    let (worker_id, mut first_stream, first_tx) = connect_as(&server, keeper_request(&[])).await?;
    let operation_id = run_on(&scheduler, &worker_id, &mut first_stream, 1).await?;
    state_manager.executing(&operation_id, uncacheable_action(1));
    let (told, second_stream, second_tx) =
        connect_and_read_result(&server, keeper_request(&[&operation_id])).await?;
    assert!(told.adopts);
    assert!(
        scheduler
            .running_action_info(&worker_id, &operation_id)
            .await
            .is_some(),
        "the second connection adopted the operation"
    );
    Ok(Reconnected {
        scheduler,
        state_manager,
        _server: server,
        worker_id,
        operation_id,
        _first_stream: first_stream,
        first_tx,
        second_stream,
        second_tx,
    })
}

impl Reconnected {
    /// Waits for `line` to be logged, as `logged` reads the test's log,
    /// then checks the operation was not requeued and still runs on the
    /// worker.
    async fn ignored(&self, logged: impl Fn(&str) -> bool, line: &str, what: &str) {
        for _ in 0..1_000 {
            if logged(line) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            tokio::time::timeout(
                Duration::from_millis(200),
                self.state_manager.expect_update_operation(Ok(())),
            )
            .await
            .is_err(),
            "{what} from the replaced connection requeued the operation"
        );
        assert!(logged(line), "{what} was not ignored");
        assert!(
            self.scheduler
                .running_action_info(&self.worker_id, &self.operation_id)
                .await
                .is_some(),
            "{what} took the operation off the worker"
        );
    }
}

/// A decline the first connection delivers after the reconnect is for a
/// dispatch the worker has since taken again: it requeues nothing.
#[nativelink_test]
async fn a_decline_from_a_replaced_connection_requeues_nothing()
-> Result<(), Box<dyn core::error::Error>> {
    let r = reconnected().await?;
    r.first_tx
        .send(Update::ExecuteDeclined(ExecuteDeclined {
            operation_id: r.operation_id.to_string(),
            reason: execute_declined::Reason::AtCapacity as i32,
            detail: String::new(),
            needed_kb: 0,
            free_kb: 0,
        }))
        .await?;
    r.ignored(
        logs_contain,
        "Ignoring a decline from a replaced connection",
        "a decline",
    )
    .await;
    Ok(())
}

/// A `GoingAway` the first connection delivers after the reconnect neither
/// removes the worker, requeueing what it runs, nor drains it.
#[nativelink_test]
async fn a_going_away_from_a_replaced_connection_removes_and_drains_nothing()
-> Result<(), Box<dyn core::error::Error>> {
    let r = reconnected().await?;
    r.first_tx
        .send(Update::GoingAwayRequest(GoingAwayRequest { drain: true }))
        .await?;
    r.ignored(
        logs_contain,
        "Ignoring a drain from a replaced connection",
        "a drain",
    )
    .await;
    r.first_tx
        .send(Update::GoingAwayRequest(GoingAwayRequest { drain: false }))
        .await?;
    r.ignored(
        logs_contain,
        "Ignoring a going away from a replaced connection",
        "a going away",
    )
    .await;
    assert!(r.scheduler.contains_worker_for_test(&r.worker_id).await);
    let summary = r
        .scheduler
        .worker_snapshot()
        .await
        .into_iter()
        .find(|summary| summary.id == r.worker_id.0)
        .expect("the worker is listed");
    assert!(!summary.is_draining, "the drain reached the new connection");
    Ok(())
}

/// A result is the worker's answer whichever connection carries it: one the
/// first connection delivers after the reconnect is applied, once. The same
/// result sent again on the second is acknowledged, not applied again.
#[nativelink_test]
async fn a_result_from_a_replaced_connection_is_applied_once()
-> Result<(), Box<dyn core::error::Error>> {
    let mut r = reconnected().await?;
    let (sent, (updated, updated_by, update)) = join!(
        r.first_tx.send(result_for(&r.operation_id)),
        r.state_manager.expect_update_operation(Ok(())),
    );
    sent?;
    assert_eq!(
        (updated, updated_by),
        (r.operation_id.clone(), r.worker_id.clone())
    );
    assert!(
        matches!(update, UpdateOperationType::UpdateWithActionStage(_)),
        "{update:?}"
    );
    assert_eq!(
        next_message(&mut r.second_stream).await,
        Some(accepted(&r.operation_id))
    );

    // A second update would wait on the state manager and leave the stream
    // silent.
    r.second_tx.send(result_for(&r.operation_id)).await?;
    assert_eq!(
        next_message(&mut r.second_stream).await,
        Some(accepted(&r.operation_id))
    );
    Ok(())
}
