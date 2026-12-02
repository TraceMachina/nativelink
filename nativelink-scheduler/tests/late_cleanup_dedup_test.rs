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

//! Once an action has finished, a newer run of the same action takes over
//! as the one later requests join. The finished run's leftovers are cleared
//! whenever its last client is forgotten, which can be long after; clearing
//! them must not take that place back from the newer run, or the next
//! request starts a third run beside it.
//!
//! On the store backend the finished run is listed beside the newer one
//! until it expires, so a request arriving in that time must pick the newer
//! one. Runs are named in the order they start, so the fake Redis, which
//! lists by name, puts the finished run first, as a real server listing the
//! oldest write first does.

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::StreamExt;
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
    ActionStateResult, ClientStateManager, OperationFilter, OperationStageFlags, OrderDirection,
    UpdateOperationType,
};
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::{Semaphore, mpsc};
use utils::scheduler_utils::{
    Backend, BackendScheduler, gated_scheduler_on, make_base_action_info,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
const CLIENT_TIMEOUT_S: u64 = 60;
/// How long a client's entry is kept after it was last heard from.
const RETAIN_S: u32 = 300;
const THE_ACTION: DigestInfo = DigestInfo::new([3u8; 32], 512);

/// How the first run ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ends {
    /// The worker reports a result.
    Completed,
    /// Its client stops listening and the scheduler ends it.
    ClientTimedOut,
}

/// When the first run's last client is forgotten. The store backend keeps
/// the finished run as long as the memory backend keeps its client, so on
/// the store backend only `AfterAnotherClientJoinsIt` has a request arrive
/// while the finished run is still listed; the other two check there only
/// that the newer run stays the one to join once the finished one is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Forgotten {
    BeforeTheSecondRun,
    AfterTheSecondRunStarts,
    AfterAnotherClientJoinsIt,
}

async fn execute(
    scheduler: &SimpleScheduler,
    digest: DigestInfo,
) -> Result<Box<dyn ActionStateResult>, Error> {
    scheduler
        .add_action(
            OperationId::default(),
            make_base_action_info(UNIX_EPOCH, digest),
        )
        .await
}

fn started_run(update: UpdateForWorker) -> Option<OperationId> {
    let Some(update_for_worker::Update::StartAction(start)) = update.update else {
        return None;
    };
    let digest = start
        .execute_request
        .and_then(|request| request.action_digest)
        .and_then(|digest| DigestInfo::try_from(digest).ok());
    (digest == Some(THE_ACTION)).then(|| OperationId::from(start.operation_id))
}

/// The run of the action the worker is told to start next.
async fn next_run(case: &str, rx: &mut mpsc::Receiver<UpdateForWorker>) -> OperationId {
    loop {
        let update = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{case}: no run of the action was started"))
            .expect("the worker's stream stays open");
        if let Some(run) = started_run(update) {
            return run;
        }
    }
}

/// How many runs of the action are queued or executing.
async fn live_runs(scheduler: &SimpleScheduler) -> Result<usize, Error> {
    let mut live = 0;
    for stages in [OperationStageFlags::Queued, OperationStageFlags::Executing] {
        let mut listed = scheduler
            .filter_operations(OperationFilter {
                stages,
                order_by_priority_direction: Some(OrderDirection::Desc),
                ..Default::default()
            })
            .await?;
        while let Some(operation) = listed.next().await {
            if operation.as_state().await?.0.action_digest == THE_ACTION {
                live += 1;
            }
        }
    }
    Ok(live)
}

/// The clock moves past the retention time while `listening` clients are
/// polled as the server polls them, and a new client's arrival then makes
/// the scheduler forget the clients it has not heard from.
async fn forget_the_silent(
    scheduler: &SimpleScheduler,
    listening: &mut [Box<dyn ActionStateResult>],
    seed: u8,
) -> Result<(), Error> {
    for _ in 0..=u64::from(RETAIN_S) / 5 {
        MockClock::advance(Duration::from_secs(5));
        for listener in listening.iter_mut() {
            drop(tokio::time::timeout(Duration::ZERO, listener.changed()).await);
        }
        tokio::task::yield_now().await;
        scheduler.fire_liveness_for_test().await;
    }
    drop(execute(scheduler, DigestInfo::new([seed; 32], 1)).await?);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    Ok(())
}

async fn check(backend: Backend, ends: Ends, forgotten: Forgotten) -> Result<(), Error> {
    let case = format!("{backend:?}, {ends:?}, {forgotten:?}");
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let BackendScheduler {
        scheduler,
        fake_redis: _fake_redis,
        ..
    } = gated_scheduler_on(
        backend,
        &SimpleSpec {
            client_action_timeout_s: CLIENT_TIMEOUT_S,
            retain_completed_for_s: RETAIN_S,
            // The worker reports nothing while the clock moves.
            worker_timeout_s: 100_000,
            ..SimpleSpec::default()
        },
        // Nothing is held back.
        Arc::new(Semaphore::new(Semaphore::MAX_PERMITS)),
        None,
        {
            let started = AtomicUsize::new(0);
            move || OperationId::from(format!("run-{:03}", started.fetch_add(1, Ordering::SeqCst)))
        },
    )
    .await?;
    let worker_id = WorkerId("worker".to_string());
    let (tx, mut rx) = mpsc::channel(64);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::default(),
            tx,
            NOW_TIME,
            0,
        ))
        .await?;

    let first_client = execute(&scheduler, THE_ACTION).await?;
    let first_run = next_run(&case, &mut rx).await;
    match ends {
        Ends::Completed => {
            scheduler
                .update_action(
                    &worker_id,
                    &first_run,
                    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                        ActionResult::default(),
                    )),
                )
                .await?;
            drop(first_client);
        }
        Ends::ClientTimedOut => {
            drop(first_client);
            MockClock::advance(Duration::from_secs(CLIENT_TIMEOUT_S + 1));
            // A listing is what finds the action abandoned.
            let executing = scheduler
                .filter_operations(OperationFilter {
                    stages: OperationStageFlags::Executing,
                    order_by_priority_direction: Some(OrderDirection::Desc),
                    ..Default::default()
                })
                .await?
                .count()
                .await;
            assert_eq!(executing, 0, "{case}: the abandoned run still executing");
        }
    }

    let mut second_run_clients = Vec::new();
    if forgotten == Forgotten::BeforeTheSecondRun {
        forget_the_silent(&scheduler, &mut second_run_clients, 101).await?;
    }
    second_run_clients.push(execute(&scheduler, THE_ACTION).await?);
    let second_run = next_run(&case, &mut rx).await;
    assert_ne!(second_run, first_run, "{case}");
    if forgotten == Forgotten::AfterTheSecondRunStarts {
        forget_the_silent(&scheduler, &mut second_run_clients, 102).await?;
    }
    second_run_clients.push(execute(&scheduler, THE_ACTION).await?);
    if forgotten == Forgotten::AfterAnotherClientJoinsIt {
        forget_the_silent(&scheduler, &mut second_run_clients, 103).await?;
    }
    second_run_clients.push(execute(&scheduler, THE_ACTION).await?);
    // The later requests joined the second run: it is the one run alive,
    // and a pass finds nothing more to start.
    assert_eq!(
        live_runs(&scheduler).await?,
        1,
        "{case}: runs of the action"
    );
    scheduler.do_try_match_for_test().await?;
    while let Ok(update) = rx.try_recv() {
        assert_eq!(started_run(update), None, "{case}: a third run was started");
    }

    // Every later client is on the second run and gets its result.
    let result = ActionResult {
        exit_code: 9,
        ..ActionResult::default()
    };
    scheduler
        .update_action(
            &worker_id,
            &second_run,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result.clone())),
        )
        .await?;
    for client in &mut second_run_clients {
        let finished = async {
            loop {
                let (state, _) = client.changed().await.unwrap();
                if state.stage.is_finished() {
                    return state;
                }
            }
        };
        let state = tokio::time::timeout(Duration::from_secs(10), finished)
            .await
            .unwrap_or_else(|_| panic!("{case}: a client of the second run got no result"));
        assert_eq!(
            state.stage,
            ActionStage::Completed(result.clone()),
            "{case}"
        );
    }
    Ok(())
}

#[nativelink_test]
async fn forgetting_a_finished_runs_client_late_leaves_the_newer_run_in_place() -> Result<(), Error>
{
    for backend in Backend::ALL {
        for ends in [Ends::Completed, Ends::ClientTimedOut] {
            for forgotten in [
                Forgotten::BeforeTheSecondRun,
                Forgotten::AfterTheSecondRunStarts,
                Forgotten::AfterAnotherClientJoinsIt,
            ] {
                check(backend, ends, forgotten).await?;
            }
        }
    }
    Ok(())
}
