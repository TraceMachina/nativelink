// Copyright 2026 Trace Machina, Inc. All rights reserved.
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

//! What a worker measured an action using travels with its result on the
//! worker's stream. The worker API hands it to the object the scheduler
//! gave it for workers, which is not the scheduler the clients talk to, and
//! that object is the one that must publish it.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nativelink_config::cas_server::WorkerApiConfig;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::ExecuteResponse;
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    OriginEvent, event, response_event,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_scheduler::Update;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, ConnectWorkerRequest, ExecuteResult, UpdateForScheduler, execute_result,
    update_for_worker,
};
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_service::worker_api_server::{ConnectWorkerStream, WorkerApiServer};
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionUniqueKey, ActionUniqueQualifier, OperationId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::operation_state_manager::ClientStateManager;
use tokio::sync::{Notify, mpsc};
use tokio_stream::StreamExt;

const PEAK_MEMORY_KB: u64 = 1024;

#[expect(
    clippy::unnecessary_wraps,
    reason = "the worker API takes a clock that can fail"
)]
fn now() -> Result<Duration, Error> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default())
}

async fn next_update(stream: &mut ConnectWorkerStream) -> update_for_worker::Update {
    tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .expect("the scheduler has something for the worker")
        .expect("the worker's stream stays open")
        .expect("the update is not an error")
        .update
        .expect("the update is set")
}

fn resource_usage(event: OriginEvent) -> Option<ActionResourceUsage> {
    let event::Event::Response(response) = event.event?.event? else {
        return None;
    };
    match response.event? {
        response_event::Event::ActionResourceUsage(usage) => Some(usage),
        _ => None,
    }
}

#[nativelink_test]
async fn a_workers_resource_usage_report_is_published_as_an_origin_event()
-> Result<(), Box<dyn core::error::Error>> {
    for reported in [
        None,
        Some(ActionResourceUsage {
            peak_memory_kb: PEAK_MEMORY_KB,
            sampled: true,
            ..Default::default()
        }),
    ] {
        let task_change_notify = Arc::new(Notify::new());
        let (origin_event_tx, mut origin_event_rx) = mpsc::channel(16);
        let (scheduler, _) = SimpleScheduler::new_with_callback(
            &SimpleSpec::default(),
            memory_awaited_action_db_factory(0, &task_change_notify, SystemTime::now),
            || async move {},
            task_change_notify,
            SystemTime::now,
            Some(origin_event_tx),
        );
        // The worker API holds the scheduler itself, as the server does.
        let workers: Arc<dyn WorkerScheduler> = scheduler.clone();
        let server = WorkerApiServer::new_with_now_fn(
            &WorkerApiConfig {
                scheduler: "main".to_string(),
                disable_kill_revoked_operations: true,
                kill_revoked_operations_interval_s: 0,
            },
            &HashMap::from([("main".to_string(), workers)]),
            Box::new(now),
            [1u8; 6],
        )?;

        let (worker_tx, worker_rx) = mpsc::channel(4);
        worker_tx
            .send(Update::ConnectWorkerRequest(ConnectWorkerRequest::default()))
            .await?;
        let updates = Box::pin(futures::stream::unfold(worker_rx, |mut rx| async move {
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
            .inner_connect_worker_for_testing(updates)
            .await?
            .into_inner();
        let update_for_worker::Update::ConnectionResult(connected) = next_update(&mut stream).await
        else {
            panic!("the first message names the worker");
        };

        let mut listener = scheduler
            .add_action(
                OperationId::default(),
                Arc::new(ActionInfo {
                    command_digest: DigestInfo::new([0u8; 32], 0),
                    input_root_digest: DigestInfo::new([0u8; 32], 0),
                    timeout: Duration::MAX,
                    platform_properties: HashMap::new(),
                    priority: 0,
                    load_timestamp: UNIX_EPOCH,
                    insert_timestamp: UNIX_EPOCH,
                    unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
                        execution_scope: None,
                        instance_name: "main".to_string(),
                        digest_function: DigestHasherFunc::Sha256,
                        digest: DigestInfo::new([7u8; 32], 123),
                    }),
                }),
            )
            .await?;
        let operation_id = loop {
            if let update_for_worker::Update::StartAction(start) = next_update(&mut stream).await {
                break start.operation_id;
            }
        };

        let response: ExecuteResponse = ActionStage::Completed(ActionResult::default()).into();
        worker_tx
            .send(Update::ExecuteResult(ExecuteResult {
                instance_name: "main".to_string(),
                operation_id: operation_id.clone(),
                resource_usage: reported.clone(),
                result: Some(execute_result::Result::ExecuteResponse(response)),
            }))
            .await?;
        // The report is handled before the result it came with, so once the
        // client has the result, the event is out or is never coming.
        let finished = async {
            loop {
                let (state, _) = listener.changed().await?;
                if state.stage.is_finished() {
                    return Ok::<_, Error>(());
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), finished)
            .await
            .expect("the worker's result reaches the client")?;

        let mut published = Vec::new();
        while let Ok(event) = origin_event_rx.try_recv() {
            published.extend(resource_usage(event));
        }
        if reported.is_none() {
            assert!(published.is_empty(), "nothing reported: {published:?}");
        } else {
            assert_eq!(published.len(), 1, "{published:?}");
            assert_eq!(published[0].peak_memory_kb, PEAK_MEMORY_KB);
            assert_eq!(published[0].operation_id, operation_id);
            assert_eq!(published[0].worker_id, connected.worker_id);
        }
    }
    Ok(())
}
