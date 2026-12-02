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

//! However an action leaves a worker, the worker gets back what the action
//! held: its slot and its share of the worker's properties. A full worker
//! that loses one action is offered the next at once, without waiting for
//! its next keepalive, unless it sent the action back itself.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::{WorkerScheduler, WorkerSummary};
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, OperationFilter, OrderDirection, UpdateOperationType,
};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use tokio::sync::mpsc;
use utils::scheduler_utils::{Backend, BackendScheduler, make_base_action_info, scheduler_on};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
const WORKER_CPUS: u64 = 2;

/// How the first action leaves the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leaves {
    Succeeds,
    ExitsNonZero,
    /// The worker reports an error of its own; the action is queued again.
    WorkerErrors,
    /// The scheduler had already ended the operation when the worker's
    /// result arrives, so the result is refused.
    ResultRefused,
    /// The worker sends the dispatch back.
    Declined,
}

async fn add_action(
    scheduler: &SimpleScheduler,
    seed: u8,
) -> Result<Box<dyn ActionStateResult>, Error> {
    let base = make_base_action_info(UNIX_EPOCH, DigestInfo::new([seed; 32], 512));
    scheduler
        .add_action(
            OperationId::default(),
            Arc::new(ActionInfo {
                platform_properties: HashMap::from([("cpu_count".to_string(), "1".to_string())]),
                ..(*base).clone()
            }),
        )
        .await
}

async fn next_start(case: &str, rx: &mut mpsc::Receiver<UpdateForWorker>) -> OperationId {
    loop {
        let update = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{case}: nothing was sent to the worker"))
            .expect("the worker's stream stays open");
        if let Some(update_for_worker::Update::StartAction(start)) = update.update {
            return OperationId::from(start.operation_id);
        }
    }
}

async fn the_worker(workers: &dyn WorkerScheduler) -> WorkerSummary {
    let mut workers = workers.worker_snapshot().await;
    assert_eq!(workers.len(), 1);
    workers.remove(0)
}

fn assert_holds(case: &str, worker: &WorkerSummary, actions: u64) {
    assert_eq!(u64::from(worker.running_actions), actions, "{case}");
    assert_eq!(
        worker.available_platform_properties["cpu_count"],
        (WORKER_CPUS - actions).to_string(),
        "{case}: with {actions} running"
    );
}

async fn check(backend: Backend, leaves: Leaves, max_inflight_tasks: u64) -> Result<(), Error> {
    let case = format!("{backend:?}, {leaves:?}, max in flight {max_inflight_tasks}");
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let BackendScheduler {
        scheduler,
        worker_scheduler,
        fake_redis: _fake_redis,
        ..
    } = scheduler_on(
        backend,
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            // A record the scheduler ended stays for the worker's late
            // result to find.
            retain_completed_for_s: 100_000,
            // The worker sends no keepalive while the clock moves.
            worker_timeout_s: 100_000,
            ..SimpleSpec::default()
        },
    )
    .await?;
    let worker_id = WorkerId("worker".to_string());
    let (tx, mut rx) = mpsc::channel(16);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::new(HashMap::from([(
                "cpu_count".to_string(),
                PlatformPropertyValue::Minimum(WORKER_CPUS),
            )])),
            tx,
            NOW_TIME,
            max_inflight_tasks,
        ))
        .await?;
    // What fills the worker: its slots, or its CPUs when slots are unlimited.
    let full = if max_inflight_tasks == 0 {
        WORKER_CPUS
    } else {
        max_inflight_tasks.min(WORKER_CPUS)
    };

    let mut listeners = Vec::new();
    let mut running = Vec::new();
    for seed in 0..full {
        listeners.push(add_action(&scheduler, u8::try_from(seed).unwrap()).await?);
        running.push(next_start(&case, &mut rx).await);
    }
    assert_holds(&case, &the_worker(worker_scheduler.as_ref()).await, full);

    if leaves == Leaves::ResultRefused {
        // The clients stop listening and a listing ends their operations
        // while the worker still runs them.
        MockClock::advance(Duration::from_mins(2));
        drop(
            scheduler
                .filter_operations(OperationFilter {
                    order_by_priority_direction: Some(OrderDirection::Desc),
                    ..Default::default()
                })
                .await?
                .collect::<Vec<_>>()
                .await,
        );
    }
    // One more action than the worker has room for. Operations whose
    // clients left are stopped on the worker, which still holds them.
    listeners.push(add_action(&scheduler, 100).await?);
    scheduler.do_try_match_for_test().await?;
    let sent: Vec<_> = core::iter::from_fn(|| rx.try_recv().ok())
        .filter(|update| {
            !matches!(
                update.update,
                Some(update_for_worker::Update::KillOperationRequest(_))
            )
        })
        .collect();
    assert_eq!(sent, vec![], "{case}: the worker is full");

    let first = &running[0];
    match leaves {
        Leaves::Succeeds | Leaves::ExitsNonZero | Leaves::ResultRefused => {
            let reported = scheduler
                .update_action(
                    &worker_id,
                    first,
                    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                        ActionResult {
                            exit_code: i32::from(leaves == Leaves::ExitsNonZero),
                            ..ActionResult::default()
                        },
                    )),
                )
                .await;
            assert_eq!(
                reported.is_err(),
                leaves == Leaves::ResultRefused,
                "{case}: {reported:?}"
            );
        }
        Leaves::WorkerErrors => {
            scheduler
                .update_action(
                    &worker_id,
                    first,
                    UpdateOperationType::UpdateWithError(make_err!(
                        Code::Internal,
                        "the worker could not run it"
                    )),
                )
                .await?;
        }
        Leaves::Declined => {
            worker_scheduler
                .worker_dispatch_declined(&worker_id, 0, first, "busy".to_string(), None)
                .await?;
            // A worker that sent work back is offered nothing until it says
            // it is ready; meanwhile it holds one action fewer.
            scheduler.do_try_match_for_test().await?;
            assert_eq!(
                rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty),
                "{case}: offered work while paused"
            );
            let worker = the_worker(worker_scheduler.as_ref()).await;
            assert!(worker.is_paused, "{case}");
            assert_holds(&case, &worker, full - 1);
            worker_scheduler
                .worker_keep_alive_received(&worker_id, NOW_TIME, None)
                .await?;
        }
    }

    // The room goes to an action that was waiting, with no keepalive, and
    // the worker is then exactly full again.
    next_start(&case, &mut rx).await;
    let worker = the_worker(worker_scheduler.as_ref()).await;
    assert!(!worker.is_paused, "{case}");
    assert_holds(&case, &worker, full);
    // The clients listened throughout.
    drop(listeners);
    Ok(())
}

#[nativelink_test]
async fn a_worker_gets_back_what_an_action_held_however_the_action_leaves() -> Result<(), Error> {
    for backend in Backend::ALL {
        for leaves in [
            Leaves::Succeeds,
            Leaves::ExitsNonZero,
            Leaves::WorkerErrors,
            Leaves::ResultRefused,
            Leaves::Declined,
        ] {
            // Unlimited slots, where the CPUs are what fills it; one; two.
            for max_inflight_tasks in [0, 1, 2] {
                check(backend, leaves, max_inflight_tasks).await?;
            }
        }
    }
    Ok(())
}
