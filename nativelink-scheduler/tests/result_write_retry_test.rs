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

//! A worker reports a result once. A store that does not take the write for
//! a reason that passes is asked again, a bounded number of times; a store
//! that keeps refusing fails the update and leaves the action executing.

use core::time::Duration;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{ClientStateManager, UpdateOperationType};
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::mpsc;
use utils::scheduler_utils::{
    Backend, BackendScheduler, DbScript, Write, make_base_action_info, scripted_scheduler_on,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
/// How many times the scheduler writes one update before it gives up.
const BUDGET: usize = 5;
/// The codes a store answers with when the write may land if asked again.
const PASSING: [Code; 5] = [
    Code::Aborted,
    Code::Unavailable,
    Code::DeadlineExceeded,
    Code::ResourceExhausted,
    Code::Unknown,
];

/// One action executing on one worker; the store then refuses the result
/// `refusals` times with `code`. Returns what the worker's report came to
/// and how many times the result was written.
async fn report_a_result(
    backend: Backend,
    code: Code,
    refusals: usize,
) -> Result<(Result<(), Error>, usize, ActionStage), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let script = Arc::new(DbScript::default());
    let BackendScheduler {
        scheduler,
        fake_redis: _fake_redis,
        ..
    } = scripted_scheduler_on(backend, &SimpleSpec::default(), script.clone()).await?;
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
    let listener = scheduler
        .add_action(
            OperationId::default(),
            make_base_action_info(UNIX_EPOCH, DigestInfo::new([3u8; 32], 512)),
        )
        .await?;
    let operation_id = loop {
        let update = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the action reaches the worker")
            .expect("the worker's stream stays open");
        if let Some(update_for_worker::Update::StartAction(start)) = update.update {
            break OperationId::from(start.operation_id);
        }
    };

    script.fail_writes(
        Write::Finished,
        (0..refusals).map(|_| make_err!(code, "the store did not take the write")),
    );
    let reported = scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                ActionResult::default(),
            )),
        )
        .await;
    let stage = listener.as_state().await?.0.stage.clone();
    Ok((reported, script.writes(Write::Finished).len(), stage))
}

async fn check(backend: Backend, code: Code, refusals: usize) -> Result<(), Error> {
    let case = format!("{backend:?}, {code:?} x {refusals}");
    let (reported, writes, stage) = report_a_result(backend, code, refusals).await?;
    if refusals < BUDGET {
        reported.unwrap_or_else(|err| panic!("{case}: the result was dropped: {err:?}"));
        assert_eq!(writes, refusals + 1, "{case}: writes");
        assert_eq!(
            stage,
            ActionStage::Completed(ActionResult::default()),
            "{case}"
        );
    } else {
        let err = reported.expect_err(&case);
        assert_eq!(err.code, code, "{case}: {err:?}");
        assert_eq!(writes, BUDGET, "{case}: writes");
        assert_eq!(stage, ActionStage::Executing, "{case}");
    }
    Ok(())
}

#[nativelink_test(start_paused = true)]
async fn a_result_write_is_retried_within_a_budget_for_every_passing_error() -> Result<(), Error> {
    for code in PASSING {
        for refusals in [0, 1, BUDGET - 1, BUDGET, BUDGET + 1] {
            check(Backend::Memory, code, refusals).await?;
        }
    }
    Ok(())
}

/// The fake Redis answers over a socket, which a paused clock would run
/// ahead of, so the waits between writes are real here: one refusal and a
/// spent budget for each code.
#[nativelink_test]
async fn a_result_write_is_retried_within_a_budget_on_the_store_backend() -> Result<(), Error> {
    for code in PASSING {
        for refusals in [1, BUDGET] {
            check(Backend::FakeRedis, code, refusals).await?;
        }
    }
    Ok(())
}

/// An internal error is the scheduler's own, not the store's weather.
#[nativelink_test]
async fn a_result_write_that_fails_internally_is_not_retried() -> Result<(), Error> {
    for backend in Backend::ALL {
        let (reported, writes, stage) = report_a_result(backend, Code::Internal, 1).await?;
        assert_eq!(reported.unwrap_err().code, Code::Internal, "{backend:?}");
        assert_eq!(writes, 1, "{backend:?}: writes");
        assert_eq!(stage, ActionStage::Executing, "{backend:?}");
    }
    Ok(())
}
