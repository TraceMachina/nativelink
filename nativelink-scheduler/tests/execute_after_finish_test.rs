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

//! A finished action is out of the scheduler's way: it is neither queued
//! nor executing, and an Execute of the same action afterwards is a new run
//! with a result of its own, not a late join of the finished one.

use core::time::Duration;
use std::time::UNIX_EPOCH;

use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_error::{Code, Error, make_err};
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
use tokio::sync::mpsc;
use utils::scheduler_utils::{Backend, BackendScheduler, make_base_action_info, scheduler_on};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
/// How long a finished action's result is kept for a client to fetch.
const RETAIN_S: u32 = 60;

async fn next_start(case: &str, rx: &mut mpsc::Receiver<UpdateForWorker>) -> OperationId {
    loop {
        let update = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{case}: the action never reached the worker"))
            .expect("the worker's stream stays open");
        if let Some(update_for_worker::Update::StartAction(start)) = update.update {
            return OperationId::from(start.operation_id);
        }
    }
}

async fn finished_with(case: &str, listener: &mut Box<dyn ActionStateResult>) -> ActionResult {
    let finished = async {
        loop {
            let (state, _) = listener.changed().await.unwrap();
            if let ActionStage::Completed(result) = &state.stage {
                return result.clone();
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), finished)
        .await
        .unwrap_or_else(|_| panic!("{case}: the client never got a result"))
}

async fn listed(scheduler: &SimpleScheduler, stages: OperationStageFlags) -> Result<usize, Error> {
    Ok(scheduler
        .filter_operations(OperationFilter {
            stages,
            order_by_priority_direction: Some(OrderDirection::Desc),
            ..Default::default()
        })
        .await?
        .count()
        .await)
}

#[nativelink_test]
async fn an_execute_after_an_action_finished_is_a_new_run() -> Result<(), Error> {
    let endings = [
        ActionResult::default(),
        ActionResult {
            exit_code: 1,
            ..ActionResult::default()
        },
        ActionResult {
            error: Some(make_err!(Code::Internal, "the worker could not run it")),
            ..ActionResult::default()
        },
    ];
    for backend in Backend::ALL {
        for (ending, first_result) in endings.iter().enumerate() {
            // At once, and either side of the end of the retention window.
            for after_s in [0, RETAIN_S - 1, RETAIN_S, RETAIN_S + 1] {
                let case = format!("{backend:?}, ending {ending}, again after {after_s} s");
                MockClock::set_time(Duration::from_secs(NOW_TIME));
                let BackendScheduler {
                    scheduler,
                    fake_redis: _fake_redis,
                    ..
                } = scheduler_on(
                    backend,
                    &SimpleSpec {
                        retain_completed_for_s: RETAIN_S,
                        ..SimpleSpec::default()
                    },
                )
                .await?;
                let worker_id = WorkerId("worker".to_string());
                let (tx, mut rx) = mpsc::channel(16);
                scheduler
                    .add_worker(Worker::new(
                        worker_id.clone(),
                        PlatformProperties::default(),
                        tx,
                        NOW_TIME,
                        2,
                    ))
                    .await?;
                let action_info =
                    make_base_action_info(UNIX_EPOCH, DigestInfo::new([8u8; 32], 512));

                let mut first = scheduler
                    .add_action(OperationId::default(), action_info.clone())
                    .await?;
                let first_run = next_start(&case, &mut rx).await;
                scheduler
                    .update_action(
                        &worker_id,
                        &first_run,
                        UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                            first_result.clone(),
                        )),
                    )
                    .await?;
                assert_eq!(
                    finished_with(&case, &mut first).await,
                    *first_result,
                    "{case}"
                );
                assert_eq!(
                    listed(&scheduler, OperationStageFlags::Queued).await?,
                    0,
                    "{case}: still queued"
                );
                assert_eq!(
                    listed(&scheduler, OperationStageFlags::Executing).await?,
                    0,
                    "{case}: still executing"
                );

                MockClock::advance(Duration::from_secs(u64::from(after_s)));
                let mut second = scheduler
                    .add_action(OperationId::default(), action_info)
                    .await?;
                let second_run = next_start(&case, &mut rx).await;
                assert_ne!(second_run, first_run, "{case}");
                let second_result = ActionResult {
                    exit_code: 42,
                    ..ActionResult::default()
                };
                scheduler
                    .update_action(
                        &worker_id,
                        &second_run,
                        UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                            second_result.clone(),
                        )),
                    )
                    .await?;
                assert_eq!(
                    finished_with(&case, &mut second).await,
                    second_result,
                    "{case}"
                );
            }
        }
    }
    Ok(())
}
