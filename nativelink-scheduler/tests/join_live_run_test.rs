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

//! A finished run of an action is kept for a while so its clients can fetch
//! the result. A request for the same action in that time starts a new run,
//! and a further request joins that new run: it must not start a third
//! because the finished one is still there to be found.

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
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{ClientStateManager, UpdateOperationType};
use nativelink_util::platform_properties::PlatformProperties;
use parking_lot::Mutex;
use tokio::sync::{Semaphore, mpsc};
use utils::scheduler_utils::{
    Backend, BackendScheduler, gated_scheduler_on, make_base_action_info,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;

async fn next_run(case: &str, rx: &mut mpsc::Receiver<UpdateForWorker>) -> OperationId {
    loop {
        let update = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{case}: no run was started"))
            .expect("the worker's stream stays open");
        if let Some(update_for_worker::Update::StartAction(start)) = update.update {
            return OperationId::from(start.operation_id);
        }
    }
}

#[nativelink_test]
async fn a_request_joins_the_run_still_going_not_the_finished_one_still_kept() -> Result<(), Error>
{
    for backend in Backend::ALL {
        // The runs are named so a listing by name puts the finished one
        // first, and then last.
        for names in [["z-first", "a-second"], ["a-first", "z-second"]] {
            let case = format!("{backend:?}, runs named {names:?}");
            MockClock::set_time(Duration::from_secs(NOW_TIME));
            let unused = Arc::new(Mutex::new(vec![names[0], names[1], "third"]));
            let handed_out = unused.clone();
            let BackendScheduler {
                scheduler,
                fake_redis: _fake_redis,
                ..
            } = gated_scheduler_on(
                backend,
                &SimpleSpec::default(),
                // Nothing is held back.
                Arc::new(Semaphore::new(Semaphore::MAX_PERMITS)),
                None,
                move || OperationId::from(handed_out.lock().remove(0)),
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
                    0,
                ))
                .await?;
            let action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::new([4u8; 32], 512));

            let _first_client = scheduler
                .add_action(OperationId::default(), action_info.clone())
                .await?;
            let first_run = next_run(&case, &mut rx).await;
            scheduler
                .update_action(
                    &worker_id,
                    &first_run,
                    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                        ActionResult::default(),
                    )),
                )
                .await?;

            let mut clients = vec![
                scheduler
                    .add_action(OperationId::default(), action_info.clone())
                    .await?,
            ];
            let second_run = next_run(&case, &mut rx).await;
            assert_ne!(second_run, first_run, "{case}");
            clients.push(
                scheduler
                    .add_action(OperationId::default(), action_info)
                    .await?,
            );
            assert_eq!(
                *unused.lock(),
                vec!["third"],
                "{case}: the later request started a run of its own"
            );

            let result = ActionResult {
                exit_code: 9,
                ..ActionResult::default()
            };
            scheduler
                .update_action(
                    &worker_id,
                    &second_run,
                    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                        result.clone(),
                    )),
                )
                .await?;
            for client in &mut clients {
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
        }
    }
    Ok(())
}

/// The lookup of an action's runs reads all of them: the run still going is
/// found behind however many finished runs are still kept.
#[nativelink_test]
async fn a_request_joins_the_run_still_going_behind_ten_finished_ones() -> Result<(), Error> {
    const FINISHED: usize = 10;
    for backend in Backend::ALL {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        // Named so a listing by name puts every finished run first.
        let mut names: Vec<String> = (0..FINISHED).map(|run| format!("a-{run:02}")).collect();
        names.extend(["z-live".to_string(), "extra".to_string()]);
        let unused = Arc::new(Mutex::new(names));
        let handed_out = unused.clone();
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = gated_scheduler_on(
            backend,
            &SimpleSpec::default(),
            Arc::new(Semaphore::new(Semaphore::MAX_PERMITS)),
            None,
            move || OperationId::from(handed_out.lock().remove(0)),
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
                0,
            ))
            .await?;
        let action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::new([5u8; 32], 512));
        let case = format!("{backend:?}");

        let mut clients = Vec::new();
        for _ in 0..FINISHED {
            clients.push(
                scheduler
                    .add_action(OperationId::default(), action_info.clone())
                    .await?,
            );
            let run = next_run(&case, &mut rx).await;
            scheduler
                .update_action(
                    &worker_id,
                    &run,
                    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                        ActionResult::default(),
                    )),
                )
                .await?;
        }
        clients.push(
            scheduler
                .add_action(OperationId::default(), action_info.clone())
                .await?,
        );
        assert_eq!(
            next_run(&case, &mut rx).await,
            OperationId::from("z-live"),
            "{case}"
        );
        clients.push(
            scheduler
                .add_action(OperationId::default(), action_info)
                .await?,
        );
        assert_eq!(
            *unused.lock(),
            vec!["extra".to_string()],
            "{case}: the later request started a run of its own"
        );
        // The clients listened throughout.
        drop(clients);
    }
    Ok(())
}
