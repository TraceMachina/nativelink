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

//! A matching pass that fails has left work undone, and nothing else may
//! happen to start another: the scheduler runs it again shortly, on its
//! own, until one succeeds.

use core::time::Duration;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{ActionStateResult, ClientStateManager};
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::mpsc;
use utils::scheduler_utils::{
    Backend, BackendScheduler, DbScript, Write, make_base_action_info, scripted_scheduler_on,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;

/// Where a pass fails.
#[derive(Clone, Copy, Debug)]
enum Fails {
    /// The queue cannot be read.
    Listing,
    /// The assignment cannot be written.
    Assignment,
}

struct Fixture {
    listener: Box<dyn ActionStateResult>,
    worker_rx: mpsc::Receiver<UpdateForWorker>,
    _scheduler: BackendScheduler,
}

/// One idle worker, then one action whose own arrival is the only thing
/// that starts a pass; `arm` sets the faults before it arrives.
async fn one_action_one_worker(
    backend: Backend,
    fallback_match_interval_s: i64,
    arm: impl FnOnce(&DbScript),
) -> Result<Fixture, Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let script = Arc::new(DbScript::default());
    let spec = SimpleSpec {
        fallback_match_interval_s,
        ..SimpleSpec::default()
    };
    let scheduler = scripted_scheduler_on(backend, &spec, script.clone()).await?;
    let (tx, mut worker_rx) = mpsc::channel(16);
    scheduler
        .scheduler
        .add_worker(Worker::new(
            WorkerId("worker".to_string()),
            PlatformProperties::default(),
            tx,
            NOW_TIME,
            1,
        ))
        .await?;
    assert!(matches!(
        worker_rx.recv().await.and_then(|update| update.update),
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    arm(&script);
    let listener = scheduler
        .scheduler
        .add_action(
            OperationId::default(),
            make_base_action_info(UNIX_EPOCH, DigestInfo::new([9u8; 32], 512)),
        )
        .await?;
    Ok(Fixture {
        listener,
        worker_rx,
        _scheduler: scheduler,
    })
}

fn arm(script: &DbScript, fails: Fails, failures: usize) {
    let errors = (0..failures).map(|_| make_err!(Code::Internal, "the store failed"));
    match fails {
        Fails::Listing => script.fail_queued_listings(errors),
        Fails::Assignment => script.fail_writes(Write::Executing, errors),
    }
}

fn is_start(update: Option<UpdateForWorker>) -> bool {
    matches!(
        update.and_then(|update| update.update),
        Some(update_for_worker::Update::StartAction(_))
    )
}

#[nativelink_test(start_paused = true)]
async fn a_failed_pass_is_run_again_until_the_action_is_dispatched() -> Result<(), Error> {
    for fails in [Fails::Listing, Fails::Assignment] {
        // Two at least: the worker's arrival and the action's can each start
        // a pass, so one failure may be followed by a pass anyway.
        for failures in [2, 50] {
            // Off, where nothing else would run a pass again, and on.
            for fallback_match_interval_s in [-1, 5] {
                let case = format!("{fails:?} x {failures}, fallback {fallback_match_interval_s}");
                let mut fixture =
                    one_action_one_worker(Backend::Memory, fallback_match_interval_s, |script| {
                        arm(script, fails, failures);
                    })
                    .await?;
                let update = tokio::time::timeout(Duration::from_mins(1), fixture.worker_rx.recv())
                    .await
                    .unwrap_or_else(|_| panic!("{case}: the action was left in the queue"));
                assert!(is_start(update), "{case}");
                assert_eq!(
                    fixture.listener.as_state().await?.0.stage,
                    ActionStage::Executing,
                    "{case}"
                );
            }
        }
    }
    Ok(())
}

/// The fake Redis answers over a socket, which a paused clock would run
/// ahead of, so the waits after the two failures are real here. Only the
/// assignment: on this backend every write that lands sends a change notice
/// that starts a pass, and a refused assignment is the failure that sends
/// none.
#[nativelink_test]
async fn a_failed_pass_is_run_again_on_the_store_backend() -> Result<(), Error> {
    let mut fixture = one_action_one_worker(Backend::Journaled, -1, |script| {
        arm(script, Fails::Assignment, 2);
    })
    .await?;
    let update = tokio::time::timeout(Duration::from_secs(10), fixture.worker_rx.recv())
        .await
        .expect("the action was left in the queue");
    assert!(is_start(update));
    Ok(())
}
