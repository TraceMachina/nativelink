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

//! The scheduler records an action as executing on a worker before it tells
//! the worker to run it. A worker that goes in between never held the
//! action, so nothing that cleans up after a lost worker sees it.

use core::time::Duration;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, UpdateOperationType,
};
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::mpsc;
use utils::scheduler_utils::{
    Backend, BackendScheduler, DbScript, Write, make_base_action_info, scripted_scheduler_on,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
const WORKER_TIMEOUT_S: u64 = 5;
/// Real time a step may take before the test calls it stuck.
const STUCK: Duration = Duration::from_secs(10);

/// How the chosen worker leaves.
#[derive(Clone, Copy, Debug)]
enum Leaves {
    Removed,
    StreamEnded,
    TimedOut,
}

async fn add_worker(
    scheduler: &SimpleScheduler,
    name: &str,
    timestamp: u64,
) -> Result<(WorkerId, mpsc::Receiver<UpdateForWorker>), Error> {
    let worker_id = WorkerId(name.to_string());
    let (tx, mut rx) = mpsc::channel(16);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::default(),
            tx,
            timestamp,
            1,
        ))
        .await?;
    assert!(matches!(
        rx.recv().await.and_then(|update| update.update),
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    Ok((worker_id, rx))
}

/// The operation the worker is next told to run.
async fn next_start(case: &str, rx: &mut mpsc::Receiver<UpdateForWorker>) -> OperationId {
    let update = tokio::time::timeout(STUCK, rx.recv())
        .await
        .unwrap_or_else(|_| panic!("{case}: the action never reached a worker"))
        .expect("the worker's stream stays open");
    match update.update {
        Some(update_for_worker::Update::StartAction(start)) => {
            OperationId::from(start.operation_id)
        }
        other => panic!("{case}: expected a StartAction, got {other:?}"),
    }
}

async fn stage_becomes(
    case: &str,
    listener: &mut Box<dyn ActionStateResult>,
    wanted: &ActionStage,
) {
    let reached = async {
        while listener.as_state().await.unwrap().0.stage != *wanted {
            listener.changed().await.unwrap();
        }
    };
    tokio::time::timeout(STUCK, reached)
        .await
        .unwrap_or_else(|_| panic!("{case}: the client never saw {wanted:?}"));
}

#[nativelink_test]
async fn an_action_assigned_to_a_worker_that_then_goes_is_queued_again_untried() -> Result<(), Error>
{
    let spec = SimpleSpec {
        worker_timeout_s: WORKER_TIMEOUT_S,
        // Nothing but the dispatch itself may move the action: no periodic
        // pass and no sweep of executing actions.
        fallback_match_interval_s: -1,
        executing_sweep_interval_s: -1,
        ..SimpleSpec::default()
    };
    for backend in Backend::ALL {
        for leaves in [Leaves::Removed, Leaves::StreamEnded, Leaves::TimedOut] {
            for another_worker in [false, true] {
                let case = format!("{backend:?}, {leaves:?}, another worker {another_worker}");
                MockClock::set_time(Duration::from_secs(NOW_TIME));
                let script = Arc::new(DbScript::default());
                let BackendScheduler {
                    scheduler,
                    fake_redis: _fake_redis,
                    ..
                } = scripted_scheduler_on(backend, &spec, script.clone()).await?;
                let (first, mut first_rx) = add_worker(&scheduler, "first", NOW_TIME).await?;

                // The pass stops with the assignment written and the worker
                // not yet told.
                let gate = script.park_next(Write::Executing);
                let mut listener = scheduler
                    .add_action(
                        OperationId::default(),
                        make_base_action_info(UNIX_EPOCH, DigestInfo::new([7u8; 32], 512)),
                    )
                    .await?;
                tokio::time::timeout(STUCK, script.parked())
                    .await
                    .unwrap_or_else(|_| panic!("{case}: the action was never assigned"));
                stage_becomes(&case, &mut listener, &ActionStage::Executing).await;

                let mut now = NOW_TIME;
                if matches!(leaves, Leaves::TimedOut) {
                    now += WORKER_TIMEOUT_S + 1;
                    MockClock::advance(Duration::from_secs(WORKER_TIMEOUT_S + 1));
                }
                let mut second = if another_worker {
                    Some(add_worker(&scheduler, "second", now).await?)
                } else {
                    None
                };
                match leaves {
                    Leaves::Removed => scheduler.remove_worker(&first).await?,
                    Leaves::StreamEnded => scheduler.worker_disconnected(&first, 0).await?,
                    Leaves::TimedOut => scheduler.remove_timedout_workers(now).await?,
                }
                assert!(
                    matches!(
                        first_rx.recv().await.and_then(|update| update.update),
                        Some(update_for_worker::Update::Disconnect(()))
                    ),
                    "{case}: the first worker was told nothing but to disconnect"
                );
                gate.add_permits(1);

                if second.is_none() {
                    stage_becomes(&case, &mut listener, &ActionStage::Queued).await;
                    second = Some(add_worker(&scheduler, "second", now).await?);
                }
                let (second, mut second_rx) = second.unwrap();
                let operation_id = next_start(&case, &mut second_rx).await;

                // Nothing ran, so the action has spent none of its attempts.
                let requeues = script.writes(Write::Queued);
                assert_eq!(requeues.len(), 1, "{case}: requeued once");
                assert_eq!(requeues[0].attempts, 0, "{case}");
                assert!(requeues[0].worker_losses <= 1, "{case}");

                scheduler
                    .update_action(
                        &second,
                        &operation_id,
                        UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                            ActionResult::default(),
                        )),
                    )
                    .await?;
                stage_becomes(
                    &case,
                    &mut listener,
                    &ActionStage::Completed(ActionResult::default()),
                )
                .await;
                scheduler.do_try_match_for_test().await?;
                assert_eq!(
                    second_rx.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty),
                    "{case}: the action was sent to the second worker once"
                );
            }
        }
    }
    Ok(())
}
