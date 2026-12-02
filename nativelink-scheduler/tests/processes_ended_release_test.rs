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

//! A worker that shows an action's processes have all ended gets the
//! action's memory and CPU back while its outputs upload, when the
//! scheduler places by the live memory veto. Its disk and its slot come
//! back with the result, and nothing comes back twice, whichever way the
//! action leaves.

use core::time::Duration;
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
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, OperationFilter, OrderDirection, UpdateOperationType,
};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use pretty_assertions::assert_eq;
use tokio::sync::mpsc;
use utils::scheduler_utils::{Backend, BackendScheduler, make_base_action_info, scheduler_on};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
/// Memory, CPU and disk, in that order everywhere below.
const NAMES: [&str; 3] = ["memory_kb", "cpu_count", "disk_kb"];
const WORKER: [u64; 3] = [1_000, 2, 1_000];
const ACTION: [u64; 3] = [600, 1, 100];

struct Bed {
    on: BackendScheduler,
    rx: mpsc::Receiver<UpdateForWorker>,
    worker_id: WorkerId,
    /// Held so the clients stay attached.
    clients: Vec<Box<dyn ActionStateResult>>,
}

impl Bed {
    async fn new(backend: Backend) -> Result<Self, Error> {
        Self::with_veto(backend, true).await
    }

    async fn with_veto(backend: Backend, live_memory_veto: bool) -> Result<Self, Error> {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let on = scheduler_on(
            backend,
            &SimpleSpec {
                supported_platform_properties: Some(
                    NAMES
                        .iter()
                        .map(|name| ((*name).to_string(), PropertyType::Minimum))
                        .collect(),
                ),
                // No keepalive reports a load, so it never vetoes here.
                live_memory_veto: live_memory_veto.then(|| NAMES[0].to_string()),
                // A record the scheduler ended stays for the worker's late
                // result to find.
                retain_completed_for_s: 100_000,
                ..SimpleSpec::default()
            },
        )
        .await?;
        let worker_id = WorkerId("worker".to_string());
        let (tx, rx) = mpsc::channel(16);
        on.scheduler
            .add_worker(Worker::new(
                worker_id.clone(),
                PlatformProperties::new(
                    NAMES
                        .iter()
                        .zip(WORKER)
                        .map(|(name, value)| {
                            ((*name).to_string(), PlatformPropertyValue::Minimum(value))
                        })
                        .collect(),
                ),
                tx,
                NOW_TIME,
                4,
            ))
            .await?;
        Ok(Self {
            on,
            rx,
            worker_id,
            clients: Vec::new(),
        })
    }

    fn scheduler(&self) -> &SimpleScheduler {
        &self.on.scheduler
    }

    /// Queues an action reserving `ACTION` and returns its operation once
    /// it is sent to the worker.
    async fn dispatch(&mut self, seed: u8) -> Result<OperationId, Error> {
        let base = make_base_action_info(UNIX_EPOCH, DigestInfo::new([seed; 32], 512));
        let client = self
            .on
            .scheduler
            .add_action(
                OperationId::default(),
                Arc::new(ActionInfo {
                    platform_properties: NAMES
                        .iter()
                        .zip(ACTION)
                        .map(|(name, value)| ((*name).to_string(), value.to_string()))
                        .collect(),
                    ..(*base).clone()
                }),
            )
            .await?;
        self.clients.push(client);
        self.on.scheduler.do_try_match_for_test().await?;
        loop {
            let update = tokio::time::timeout(Duration::from_secs(10), self.rx.recv())
                .await
                .map_err(|_| make_err!(Code::DeadlineExceeded, "nothing was sent"))?
                .expect("the worker's stream stays open");
            if let Some(update_for_worker::Update::StartAction(start)) = update.update {
                return Ok(OperationId::from(start.operation_id));
            }
        }
    }

    async fn accept(&self, operation_id: &OperationId) -> Result<(), Error> {
        self.on
            .worker_scheduler
            .worker_dispatch_accepted(&self.worker_id, operation_id)
            .await
    }

    /// The worker's `ExecuteComplete`, with `processes_ended` or without.
    async fn ended(&self, operation_id: &OperationId, processes_ended: bool) -> Result<(), Error> {
        self.on
            .scheduler
            .update_action(
                &self.worker_id,
                operation_id,
                UpdateOperationType::ExecutionComplete { processes_ended },
            )
            .await
    }

    async fn result(&self, operation_id: &OperationId) -> Result<(), Error> {
        self.on
            .scheduler
            .update_action(
                &self.worker_id,
                operation_id,
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    ActionResult::default(),
                )),
            )
            .await
    }

    /// What the worker's ledger has free, and how many actions it holds.
    async fn free(&self) -> ([u64; 3], u32) {
        let mut workers = self.on.worker_scheduler.worker_snapshot().await;
        assert_eq!(workers.len(), 1);
        let worker = workers.remove(0);
        let free = NAMES.map(|name| {
            worker.available_platform_properties[name]
                .parse()
                .expect("a number")
        });
        (free, worker.running_actions)
    }
}

/// Memory and CPU come back at the `ExecuteComplete` that says the
/// processes ended, and the next action that needs that memory is sent at
/// once. Disk comes back with the result, and memory and CPU not again.
#[nativelink_test]
async fn processes_ended_releases_memory_and_cpu_not_disk() -> Result<(), Error> {
    for backend in Backend::ALL {
        let mut bed = Bed::new(backend).await?;
        let first = bed.dispatch(1).await?;
        bed.accept(&first).await?;
        assert_eq!(bed.free().await, ([400, 1, 900], 1), "{backend:?}");

        bed.ended(&first, true).await?;
        assert_eq!(bed.free().await, ([1_000, 2, 900], 1), "{backend:?}");

        // 600 KiB fits only beside an action that gave its memory back.
        let second = bed.dispatch(2).await?;
        bed.accept(&second).await?;
        assert_eq!(bed.free().await, ([400, 1, 800], 2), "{backend:?}");

        bed.result(&first).await?;
        assert_eq!(bed.free().await, ([400, 1, 900], 1), "{backend:?}");
        bed.result(&second).await?;
        assert_eq!(bed.free().await, (WORKER, 0), "{backend:?}");
    }
    Ok(())
}

/// How the released action leaves the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leaves {
    Succeeds,
    /// The worker reports an error of its own, as it answers a kill; the
    /// action is queued again.
    WorkerErrors,
    /// The scheduler had already ended the operation when the result
    /// arrives, so the result is refused.
    ResultRefused,
    /// The worker sends the dispatch back.
    Declined,
}

/// However a released action leaves, the worker ends with all it started
/// with: what came back early does not come back again.
#[nativelink_test]
async fn a_released_action_is_restored_once_on_every_path() -> Result<(), Error> {
    for backend in Backend::ALL {
        for leaves in [
            Leaves::Succeeds,
            Leaves::WorkerErrors,
            Leaves::ResultRefused,
            Leaves::Declined,
        ] {
            let case = format!("{backend:?}, {leaves:?}");
            let mut bed = Bed::new(backend).await?;
            let first = bed.dispatch(1).await?;
            bed.accept(&first).await?;
            bed.ended(&first, true).await?;
            match leaves {
                Leaves::Succeeds => bed.result(&first).await?,
                Leaves::WorkerErrors => {
                    bed.scheduler()
                        .update_action(
                            &bed.worker_id,
                            &first,
                            UpdateOperationType::UpdateWithError(make_err!(
                                Code::Aborted,
                                "the worker stopped it"
                            )),
                        )
                        .await?;
                }
                Leaves::ResultRefused => {
                    // The clients stop listening and a listing ends their
                    // operations while the worker still runs them.
                    MockClock::advance(Duration::from_mins(2));
                    drop(
                        bed.scheduler()
                            .filter_operations(OperationFilter {
                                order_by_priority_direction: Some(OrderDirection::Desc),
                                ..Default::default()
                            })
                            .await?
                            .collect::<Vec<_>>()
                            .await,
                    );
                    assert!(bed.result(&first).await.is_err(), "{case}");
                }
                Leaves::Declined => {
                    bed.on
                        .worker_scheduler
                        .worker_dispatch_declined(
                            &bed.worker_id,
                            0,
                            &first,
                            "busy".to_string(),
                            None,
                        )
                        .await?;
                }
            }
            assert_eq!(bed.free().await, (WORKER, 0), "{case}");
        }
    }
    Ok(())
}

/// Nothing comes back early from an `ExecuteComplete` that does not say the
/// processes ended (an older worker, or an action without a cgroup leaf),
/// nor from one that arrives before the worker acknowledged the dispatch
/// (an earlier attempt's), nor a second time, nor for an operation the
/// worker does not hold.
#[nativelink_test]
async fn only_the_first_processes_ended_of_the_running_attempt_releases() -> Result<(), Error> {
    for backend in Backend::ALL {
        let mut bed = Bed::new(backend).await?;
        let first = bed.dispatch(1).await?;
        let held = ([400, 1, 900], 1);

        bed.ended(&first, true).await?;
        assert_eq!(
            bed.free().await,
            held,
            "{backend:?}: before the acknowledgement"
        );

        bed.accept(&first).await?;
        bed.ended(&first, false).await?;
        assert_eq!(bed.free().await, held, "{backend:?}: an older worker");

        bed.ended(&first, true).await?;
        bed.ended(&first, true).await?;
        assert_eq!(
            bed.free().await,
            ([1_000, 2, 900], 1),
            "{backend:?}: released once"
        );

        let elsewhere = OperationId::from("not-on-this-worker".to_string());
        assert!(bed.ended(&elsewhere, true).await.is_err(), "{backend:?}");
        assert_eq!(bed.free().await, ([1_000, 2, 900], 1), "{backend:?}");
    }
    Ok(())
}

/// Without the live memory veto placement trusts the ledger alone, which
/// does not see the upload's own memory on the worker: nothing comes back
/// before the result, as before.
#[nativelink_test]
async fn without_the_live_memory_veto_nothing_comes_back_early() -> Result<(), Error> {
    for backend in Backend::ALL {
        let mut bed = Bed::with_veto(backend, false).await?;
        let first = bed.dispatch(1).await?;
        bed.accept(&first).await?;
        bed.ended(&first, true).await?;
        assert_eq!(bed.free().await, ([400, 1, 900], 1), "{backend:?}");
        bed.result(&first).await?;
        assert_eq!(bed.free().await, (WORKER, 0), "{backend:?}");
    }
    Ok(())
}
