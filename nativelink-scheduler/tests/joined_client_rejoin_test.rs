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

//! A client whose Execute joined an action another client had already
//! submitted holds a name of its own. When its stream breaks it waits again
//! by that name, and must find the operation it joined.

use core::time::Duration;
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
    ActionStateResult, ClientStateManager, OperationFilter, UpdateOperationType,
};
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::mpsc;
use utils::scheduler_utils::{Backend, BackendScheduler, make_base_action_info, scheduler_on};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
/// The client timeout the scheduler defaults to.
const CLIENT_TIMEOUT_S: u64 = 60;
/// How far the clock moves between two polls of the clients' streams.
const STEP_S: u64 = 5;

async fn add_worker(
    scheduler: &SimpleScheduler,
) -> Result<(WorkerId, mpsc::Receiver<UpdateForWorker>), Error> {
    let worker_id = WorkerId("worker".to_string());
    let (tx, mut rx) = mpsc::channel(16);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::default(),
            tx,
            NOW_TIME,
            1,
        ))
        .await?;
    assert!(matches!(
        rx.recv().await.and_then(|update| update.update),
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    Ok((worker_id, rx))
}

async fn next_start(case: &str, rx: &mut mpsc::Receiver<UpdateForWorker>) -> OperationId {
    let update = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("{case}: the action never reached the worker"))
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
    tokio::time::timeout(Duration::from_secs(10), reached)
        .await
        .unwrap_or_else(|_| panic!("{case}: the client never saw {wanted:?}"));
}

async fn check(
    backend: Backend,
    executing: bool,
    names: [OperationId; 2],
    elapsed_s: u64,
) -> Result<(), Error> {
    let case = format!(
        "{backend:?}, executing {executing}, {elapsed_s} s, second client {}",
        names[1]
    );
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let BackendScheduler {
        scheduler,
        fake_redis: _fake_redis,
        ..
    } = scheduler_on(
        backend,
        &SimpleSpec {
            // The worker reports nothing while the clock moves.
            worker_timeout_s: 100_000,
            ..SimpleSpec::default()
        },
    )
    .await?;
    let mut worker = if executing {
        Some(add_worker(&scheduler).await?)
    } else {
        None
    };
    let [first_name, second_name] = names;
    let action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::new([5u8; 32], 512));
    let mut first = scheduler
        .add_action(first_name, action_info.clone())
        .await?;
    let mut second = scheduler
        .add_action(second_name.clone(), action_info)
        .await?;
    let stage = if executing {
        ActionStage::Executing
    } else {
        ActionStage::Queued
    };
    let mut operation_id = None;
    if let Some((_, rx)) = &mut worker {
        operation_id = Some(next_start(&case, rx).await);
        stage_becomes(&case, &mut first, &stage).await;
    }

    // Both clients' streams are polled as the server polls them, which is
    // what tells the scheduler the clients are still there.
    for _ in 0..elapsed_s / STEP_S {
        MockClock::advance(Duration::from_secs(STEP_S));
        // One poll of each is what sends its keepalive.
        drop(
            tokio::time::timeout(
                Duration::ZERO,
                futures::future::join(first.changed(), second.changed()),
            )
            .await,
        );
        assert_eq!(first.as_state().await?.0.stage, stage, "{case}");
    }

    // The second client's stream breaks, and it waits again by its own name.
    drop(second);
    let mut rejoined = scheduler
        .filter_operations(OperationFilter {
            client_operation_id: Some(second_name.clone()),
            ..Default::default()
        })
        .await?
        .next()
        .await
        .unwrap_or_else(|| panic!("{case}: the second client's name finds no operation"));
    let (found, _) = rejoined.changed().await?;
    assert_eq!(found.stage, stage, "{case}");
    assert_eq!(found.client_operation_id, second_name, "{case}");

    let (worker_id, mut rx) = match worker {
        Some(worker) => worker,
        None => add_worker(&scheduler).await?,
    };
    let operation_id = match operation_id {
        Some(operation_id) => operation_id,
        None => next_start(&case, &mut rx).await,
    };
    let result = ActionResult {
        exit_code: 7,
        ..ActionResult::default()
    };
    scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result.clone())),
        )
        .await?;
    // One execution, and each client is given its result.
    let completed = ActionStage::Completed(result);
    stage_becomes(&case, &mut first, &completed).await;
    stage_becomes(&case, &mut rejoined, &completed).await;
    scheduler.do_try_match_for_test().await?;
    assert_eq!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty),
        "{case}: the action ran once"
    );
    Ok(())
}

#[nativelink_test]
async fn a_client_that_joined_an_action_finds_it_again_by_its_own_name() -> Result<(), Error> {
    for backend in Backend::ALL {
        for executing in [false, true] {
            // Straight away, one keepalive on, a second short of the client
            // timeout, and two timeouts and more on.
            for elapsed_s in [0, 10, CLIENT_TIMEOUT_S - 1, 2 * CLIENT_TIMEOUT_S + 10] {
                check(
                    backend,
                    executing,
                    [OperationId::default(), OperationId::default()],
                    elapsed_s,
                )
                .await?;
            }
            // A name that is not a UUID, as a forwarding scheduler hands out.
            check(
                backend,
                executing,
                [
                    OperationId::from("main/first-client"),
                    OperationId::from("main/second-client"),
                ],
                0,
            )
            .await?;
        }
    }
    Ok(())
}
