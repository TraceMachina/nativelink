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

//! A version conflict means the record changed in memory between the read
//! and the write: it is read again at once, with no pause, so a worker's
//! result never sleeps under the worker lock.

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
use tokio::time::Instant;
use utils::scheduler_utils::{
    Backend, BackendScheduler, DbScript, Write, make_base_action_info, scripted_scheduler_on,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
/// One fewer than the retry budget: the last write lands.
const CONFLICTS: usize = 4;
/// What four pauses of the old backoff added up to at the least.
const FOUR_PAUSES: Duration = Duration::from_millis(150);

/// How long a worker's result took to be accepted after `CONFLICTS`
/// version conflicts, on the tokio clock.
async fn result_after_conflicts(backend: Backend) -> Result<Duration, Error> {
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
        let update = rx.recv().await.expect("the worker's stream stays open");
        if let Some(update_for_worker::Update::StartAction(start)) = update.update {
            break OperationId::from(start.operation_id);
        }
    };
    script.fail_writes(
        Write::Finished,
        (0..CONFLICTS).map(|_| make_err!(Code::Aborted, "the record changed")),
    );
    let started = Instant::now();
    scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                ActionResult::default(),
            )),
        )
        .await?;
    let took = started.elapsed();
    assert_eq!(script.writes(Write::Finished).len(), CONFLICTS + 1);
    assert_eq!(
        listener.as_state().await?.0.stage,
        ActionStage::Completed(ActionResult::default())
    );
    Ok(took)
}

/// On a paused clock any pause shows as time passed.
#[nativelink_test(start_paused = true)]
async fn a_version_conflict_is_retried_at_once() -> Result<(), Error> {
    let took = result_after_conflicts(Backend::Memory).await?;
    assert_eq!(took, Duration::ZERO, "the retries paused");
    Ok(())
}

/// The fake Redis answers over a socket, which a paused clock would run
/// ahead of, so this one is measured on the real clock, against what the
/// pauses alone took before.
#[nativelink_test]
async fn a_version_conflict_is_retried_at_once_on_the_journal() -> Result<(), Error> {
    let took = result_after_conflicts(Backend::Journaled).await?;
    assert!(took < FOUR_PAUSES, "the retries paused: {took:?}");
    Ok(())
}
