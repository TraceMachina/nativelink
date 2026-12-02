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

//! A client that asks for its operation by name while the action is still
//! queued (`WaitExecution` after a broken stream, `GetOperation`,
//! `WaitOperation`) is recorded as present. Recording that must leave the
//! action as dispatchable as it was: sent to a worker once, under the
//! operation's own name, with its result reaching the client.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker;
use nativelink_scheduler::awaited_action_db::{AwaitedActionDb, AwaitedActionSubscriber};
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::operation_state_manager::{
    ClientStateManager, OperationFilter, UpdateOperationType,
};
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::{Notify, mpsc};
use utils::scheduler_utils::{Backend, BackendScheduler, make_base_action_info, scheduler_on};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;

#[nativelink_test]
async fn a_queued_action_asked_for_by_name_is_dispatched_once_and_completes() -> Result<(), Error> {
    for backend in Backend::ALL {
        // Not asked for at all (the control), once, and as a client polling.
        for lookups in [0, 1, 3] {
            let case = format!("{backend:?}, {lookups} lookups");
            MockClock::set_time(Duration::from_secs(NOW_TIME));
            let BackendScheduler {
                scheduler,
                fake_redis: _fake_redis,
                ..
            } = scheduler_on(backend, &SimpleSpec::default()).await?;
            let client_name = OperationId::default();
            let mut listener = scheduler
                .add_action(
                    client_name.clone(),
                    make_base_action_info(UNIX_EPOCH, DigestInfo::new([4u8; 32], 512)),
                )
                .await?;
            for _ in 0..lookups {
                listener = scheduler
                    .filter_operations(OperationFilter {
                        client_operation_id: Some(client_name.clone()),
                        ..Default::default()
                    })
                    .await?
                    .next()
                    .await
                    .unwrap_or_else(|| panic!("{case}: the client's name finds no operation"));
                assert_eq!(
                    listener.changed().await?.0.stage,
                    ActionStage::Queued,
                    "{case}"
                );
            }

            let worker_id = WorkerId("worker".to_string());
            let (tx, mut rx) = mpsc::channel(16);
            scheduler
                .add_worker(Worker::new(
                    worker_id.clone(),
                    PlatformProperties::default(),
                    tx,
                    NOW_TIME,
                    // Room for the action twice over, were it sent twice.
                    2,
                ))
                .await?;
            let mut starts = Vec::new();
            while starts.is_empty() {
                let update = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                    .await
                    .unwrap_or_else(|_| panic!("{case}: the action never reached the worker"))
                    .expect("the worker's stream stays open");
                if let Some(update_for_worker::Update::StartAction(start)) = update.update {
                    starts.push(OperationId::from(start.operation_id));
                }
            }
            assert_ne!(
                starts[0], client_name,
                "{case}: dispatched under the client's name, not the operation's"
            );
            scheduler
                .update_action(
                    &worker_id,
                    &starts[0],
                    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                        ActionResult::default(),
                    )),
                )
                .await?;
            let completed = async {
                loop {
                    let (state, _) = listener.changed().await?;
                    if state.stage.is_finished() {
                        return Ok::<_, Error>(state);
                    }
                }
            };
            let state = tokio::time::timeout(Duration::from_secs(10), completed)
                .await
                .unwrap_or_else(|_| panic!("{case}: the client never got its result"))?;
            assert_eq!(
                state.stage,
                ActionStage::Completed(ActionResult::default()),
                "{case}"
            );
            assert_eq!(state.client_operation_id, client_name, "{case}");

            // A finished action is not in the queue for another pass to send.
            scheduler.do_try_match_for_test().await?;
            assert_eq!(
                rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty),
                "{case}: the action was sent to the worker again"
            );
        }
    }
    Ok(())
}

/// The scheduler fails an action no worker can run under the same name it
/// dispatches under: asked for by name while it waits, the action is still
/// failed when its time is up, not left queued for good.
#[nativelink_test]
async fn a_queued_action_asked_for_by_name_is_still_failed_as_unsatisfiable() -> Result<(), Error> {
    const TIMEOUT_S: u64 = 60;
    for backend in Backend::ALL {
        // Not asked for (the control), and asked for once.
        for lookups in [0, 1] {
            let case = format!("{backend:?}, {lookups} lookups");
            MockClock::set_time(Duration::from_secs(NOW_TIME));
            let BackendScheduler {
                scheduler,
                fake_redis: _fake_redis,
                ..
            } = scheduler_on(
                backend,
                &SimpleSpec {
                    supported_platform_properties: Some(HashMap::from([(
                        "gpu_count".to_string(),
                        PropertyType::Minimum,
                    )])),
                    unsatisfiable_action_timeout_s: TIMEOUT_S,
                    // The clock moves while nothing polls the client.
                    client_action_timeout_s: 1_000_000,
                    ..SimpleSpec::default()
                },
            )
            .await?;
            // The one worker has no GPU.
            let (tx, _worker_rx) = mpsc::channel(16);
            scheduler
                .add_worker(Worker::new(
                    WorkerId("worker".to_string()),
                    PlatformProperties::default(),
                    tx,
                    NOW_TIME,
                    1,
                ))
                .await?;
            // No other scheduler has workers, and that has been known for
            // long enough to be relied on.
            scheduler.set_peer_schedulers_for_test(Vec::new()).await;
            MockClock::advance(Duration::from_secs(TIMEOUT_S));
            scheduler.set_peer_schedulers_for_test(Vec::new()).await;

            let client_name = OperationId::default();
            let base = make_base_action_info(
                UNIX_EPOCH + MockClock::time(),
                DigestInfo::new([6u8; 32], 512),
            );
            let mut listener = scheduler
                .add_action(
                    client_name.clone(),
                    Arc::new(ActionInfo {
                        platform_properties: HashMap::from([(
                            "gpu_count".to_string(),
                            "1".to_string(),
                        )]),
                        ..(*base).clone()
                    }),
                )
                .await?;
            for _ in 0..lookups {
                listener = scheduler
                    .filter_operations(OperationFilter {
                        client_operation_id: Some(client_name.clone()),
                        ..Default::default()
                    })
                    .await?
                    .next()
                    .await
                    .unwrap_or_else(|| panic!("{case}: the client's name finds no operation"));
            }

            // A pass finds that no worker can run it; a timeout later the
            // next one fails it.
            scheduler.do_try_match_for_test().await?;
            assert_eq!(
                listener.as_state().await?.0.stage,
                ActionStage::Queued,
                "{case}"
            );
            MockClock::advance(Duration::from_secs(TIMEOUT_S));
            scheduler.set_peer_schedulers_for_test(Vec::new()).await;
            scheduler.do_try_match_for_test().await?;
            let ActionStage::Completed(result) = listener.as_state().await?.0.stage.clone() else {
                panic!("{case}: the action was left queued past its time");
            };
            assert_eq!(
                result.error.map(|err| err.code),
                Some(Code::FailedPrecondition),
                "{case}"
            );
        }
    }
    Ok(())
}

/// The store backend has always written a record under the operation's own
/// name whatever name the copy handed to it carried; the memory backend
/// keeps to the same.
#[nativelink_test]
async fn a_record_written_back_as_a_client_reads_it_keeps_its_own_name() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let db =
        memory_awaited_action_db_factory(0, &Arc::new(Notify::new()), MockInstantWrapped::default);
    let client_name = OperationId::default();
    let client = db
        .add_action(
            client_name.clone(),
            make_base_action_info(UNIX_EPOCH, DigestInfo::new([4u8; 32], 512)),
            Duration::from_mins(1),
        )
        .await?;
    let as_the_client_reads_it = client.borrow().await?;
    let operation_id = as_the_client_reads_it.operation_id().clone();
    assert_eq!(
        as_the_client_reads_it.state().client_operation_id,
        client_name
    );

    db.update_awaited_action(as_the_client_reads_it).await?;

    let stored = db
        .get_by_operation_id(&operation_id)
        .await?
        .expect("the record is there")
        .borrow()
        .await?;
    assert_eq!(stored.state().client_operation_id, operation_id);
    // The client still reads it under its own name.
    assert_eq!(
        client.borrow().await?.state().client_operation_id,
        client_name
    );
    Ok(())
}
