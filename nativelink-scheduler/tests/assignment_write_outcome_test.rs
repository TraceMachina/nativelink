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

//! The write that assigns an action to a worker can land in the store and
//! still fail at the scheduler, as when its reply times out. The record
//! then names a worker that was never told to run the action, and nothing
//! sends it there until the executing sweep gives it up as a lost result.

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
use nativelink_redis_tester::Fault;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::simple_scheduler_state_manager::SimpleSchedulerStateManager;
use nativelink_scheduler::store_awaited_action_db::StoreAwaitedActionDb;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, MatchingEngineStateManager, OperationFilter,
    OperationStageFlags, OrderDirection, UpdateOperationType,
};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use tokio::sync::{Notify, mpsc};
use utils::scheduler_utils::{
    Backend, BackendScheduler, DbScript, Write, fake_redis_store, make_base_action_info,
    scheduler_on, scripted_scheduler_on,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
/// Real time a step may take before the test calls it stuck.
const STUCK: Duration = Duration::from_secs(10);

/// Nothing but the dispatch itself may move the action: no periodic pass
/// and no sweep of executing actions.
fn spec() -> SimpleSpec {
    SimpleSpec {
        fallback_match_interval_s: -1,
        executing_sweep_interval_s: -1,
        ..SimpleSpec::default()
    }
}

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

async fn add_action(scheduler: &SimpleScheduler) -> Result<Box<dyn ActionStateResult>, Error> {
    add_action_of(scheduler, 7).await
}

async fn add_action_of(
    scheduler: &SimpleScheduler,
    digest_byte: u8,
) -> Result<Box<dyn ActionStateResult>, Error> {
    scheduler
        .add_action(
            OperationId::default(),
            make_base_action_info(UNIX_EPOCH, DigestInfo::new([digest_byte; 32], 512)),
        )
        .await
}

/// Workers and actions name a pool, so one pass can place an action on
/// each of two workers.
fn pool_spec() -> SimpleSpec {
    SimpleSpec {
        supported_platform_properties: Some(HashMap::from([(
            "pool".to_string(),
            PropertyType::Exact,
        )])),
        ..spec()
    }
}

async fn add_pool_worker(
    scheduler: &SimpleScheduler,
    name: &str,
    pool: &str,
) -> Result<(WorkerId, mpsc::Receiver<UpdateForWorker>), Error> {
    let worker_id = WorkerId(name.to_string());
    let (tx, mut rx) = mpsc::channel(16);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::new(HashMap::from([(
                "pool".to_string(),
                PlatformPropertyValue::Exact(pool.to_string()),
            )])),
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

/// An action for `pool`, queued `queued_s` after the epoch, so a later one
/// is read after it.
async fn add_pool_action(
    scheduler: &SimpleScheduler,
    digest_byte: u8,
    pool: &str,
    queued_s: u64,
) -> Result<Box<dyn ActionStateResult>, Error> {
    let mut action_info = make_base_action_info(
        UNIX_EPOCH + Duration::from_secs(queued_s),
        DigestInfo::new([digest_byte; 32], 512),
    );
    Arc::make_mut(&mut action_info).platform_properties =
        HashMap::from([("pool".to_string(), pool.to_string())]);
    scheduler
        .add_action(OperationId::default(), action_info)
        .await
}

/// The operation the worker is next told to run.
async fn next_start(case: &str, rx: &mut mpsc::Receiver<UpdateForWorker>) -> OperationId {
    let update = tokio::time::timeout(STUCK, rx.recv())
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

/// The worker runs the action to the end, the client sees it, and the
/// worker was told to run it once.
async fn runs_once(
    case: &str,
    scheduler: &SimpleScheduler,
    worker_id: &WorkerId,
    rx: &mut mpsc::Receiver<UpdateForWorker>,
    listener: &mut Box<dyn ActionStateResult>,
) -> Result<(), Error> {
    let operation_id = next_start(case, rx).await;
    scheduler
        .update_action(
            worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                ActionResult::default(),
            )),
        )
        .await?;
    let done = async {
        while !listener.as_state().await?.0.stage.is_finished() {
            listener.changed().await?;
        }
        Ok::<(), Error>(())
    };
    tokio::time::timeout(STUCK, done)
        .await
        .unwrap_or_else(|_| panic!("{case}: the client never saw a result"))?;
    assert_eq!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty),
        "{case}: the worker was told to run it once"
    );
    Ok(())
}

/// The assignment lands and its reply is lost. The update's next read
/// finds the record naming this worker, which is that write's own doing,
/// and the worker is told to run the action.
#[nativelink_test]
async fn an_assignment_whose_reply_is_lost_after_it_landed_is_sent() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let script = Arc::new(DbScript::default());
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scripted_scheduler_on(backend, &spec(), script.clone()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler).await?;
        script.fail_writes_after_landing(
            Write::Executing,
            [make_err!(Code::DeadlineExceeded, "reply lost")],
        );
        let mut listener = add_action(&scheduler).await?;
        runs_once(&case, &scheduler, &worker_id, &mut rx, &mut listener).await?;
        assert_eq!(
            script.writes(Write::Queued).len(),
            0,
            "{case}: never requeued"
        );
    }
    Ok(())
}

/// The assignment lands, its reply is lost, and the record cannot be read
/// back. The action goes back to the queue untried, and the next pass
/// sends it to the worker.
#[nativelink_test]
async fn an_assignment_whose_outcome_stays_unknown_is_queued_again_untried() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let script = Arc::new(DbScript::default());
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scripted_scheduler_on(backend, &spec(), script.clone()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler).await?;
        let gate = script.park_next(Write::Executing);
        script.fail_writes_after_landing(
            Write::Executing,
            [make_err!(Code::DeadlineExceeded, "reply lost")],
        );
        let mut listener = add_action(&scheduler).await?;
        tokio::time::timeout(STUCK, script.parked())
            .await
            .unwrap_or_else(|_| panic!("{case}: the action was never assigned"));
        script.fail_record_reads([make_err!(Code::Unavailable, "store unreachable")]);
        gate.add_permits(1);

        runs_once(&case, &scheduler, &worker_id, &mut rx, &mut listener).await?;
        let requeues = script.writes(Write::Queued);
        assert_eq!(requeues.len(), 1, "{case}: requeued once");
        assert_eq!(requeues[0].attempts, 0, "{case}: nothing ran");
    }
    Ok(())
}

/// The assignment fails without landing while another scheduler assigns
/// the action to a worker of the same id, as when the worker reconnected
/// there. The record names the worker but does not carry this write's
/// stamp, so this scheduler sends nothing and requeues nothing. A later
/// action on another worker, placed by the same pass or a later one, shows
/// that the first was decided.
#[nativelink_test]
async fn another_schedulers_assignment_to_the_same_worker_id_is_not_taken_for_this_one()
-> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let script = Arc::new(DbScript::default());
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scripted_scheduler_on(backend, &pool_spec(), script.clone()).await?;
        let (worker_id, mut rx) = add_pool_worker(&scheduler, "worker", "a").await?;
        let (_, mut witness_rx) = add_pool_worker(&scheduler, "witness", "b").await?;
        script.lose_next_write_to(
            Write::Executing,
            worker_id,
            make_err!(Code::Unavailable, "reply lost"),
        );
        let _listener = add_pool_action(&scheduler, 7, "a", 0).await?;
        let _witness = add_pool_action(&scheduler, 8, "b", 1).await?;
        next_start(&case, &mut witness_rx).await;
        assert_eq!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "{case}: nothing sent"
        );
        assert_eq!(
            script.writes(Write::Queued).len(),
            0,
            "{case}: nothing requeued"
        );
    }
    Ok(())
}

/// The undo reads the record back and moves it only while it is one of
/// this call's own writes. Here the assignment's write did not land and the
/// read after it failed: the record still names no worker, so the undo
/// leaves it queued, and a later pass sends it to the worker.
#[nativelink_test]
async fn the_undo_leaves_a_record_that_names_no_worker() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let script = Arc::new(DbScript::default());
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scripted_scheduler_on(backend, &spec(), script.clone()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler).await?;
        script.fail_writes(
            Write::Executing,
            [make_err!(Code::Unavailable, "reply lost")],
        );
        script.fail_reads_after(
            Write::Executing,
            [make_err!(Code::Unavailable, "store unreachable")],
        );
        let mut listener = add_action(&scheduler).await?;
        runs_once(&case, &scheduler, &worker_id, &mut rx, &mut listener).await?;
        assert_eq!(
            script.writes(Write::Queued).len(),
            0,
            "{case}: nothing requeued"
        );
    }
    Ok(())
}

/// As above, but another scheduler's assignment to another worker lands
/// in place of this one's write: the undo leaves that worker its action.
/// A later action on another worker, placed by the same pass, shows the
/// first was decided.
#[nativelink_test]
async fn the_undo_leaves_a_record_that_names_another_worker() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let script = Arc::new(DbScript::default());
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scripted_scheduler_on(backend, &pool_spec(), script.clone()).await?;
        let (_, mut rx) = add_pool_worker(&scheduler, "worker", "a").await?;
        let (_, mut witness_rx) = add_pool_worker(&scheduler, "witness", "b").await?;
        script.lose_next_write_to(
            Write::Executing,
            WorkerId("elsewhere".to_string()),
            make_err!(Code::Unavailable, "reply lost"),
        );
        script.fail_reads_after(
            Write::Executing,
            [make_err!(Code::Unavailable, "store unreachable")],
        );
        let _listener = add_pool_action(&scheduler, 7, "a", 0).await?;
        let _witness = add_pool_action(&scheduler, 8, "b", 1).await?;
        next_start(&case, &mut witness_rx).await;
        assert_eq!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "{case}: nothing sent"
        );
        assert_eq!(
            script.writes(Write::Queued).len(),
            0,
            "{case}: nothing requeued"
        );
    }
    Ok(())
}

/// The same through the Redis store: the reply is an error, or the
/// connection drops, after the script that assigns the action ran. A drop
/// makes the store reconnect and run the script again, which then meets
/// the version its first run wrote.
#[nativelink_test]
async fn an_assignment_whose_redis_reply_is_lost_is_sent() -> Result<(), Error> {
    for fault in [
        Fault::AppliedThenError("reply lost".to_string()),
        Fault::AppliedThenDropped,
    ] {
        let case = format!("{fault:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis,
            ..
        } = scheduler_on(Backend::FakeRedis, &spec()).await?;
        let fake_redis = fake_redis.expect("a fake Redis");
        // Queued with no worker to take it, so the next write of its record
        // is the assignment.
        let mut listener = add_action(&scheduler).await?;
        fake_redis.fail_commands("EVALSHA", Some("aa_"), fault, Some(1));
        let (worker_id, mut rx) = add_worker(&scheduler).await?;
        runs_once(&case, &scheduler, &worker_id, &mut rx, &mut listener).await?;
    }
    Ok(())
}

/// Adding an action: the write of its record lands and the connection
/// drops, and the store's rerun meets the version it wrote. The client's
/// Execute still succeeds, on the action it wrote, which runs once.
#[nativelink_test]
async fn an_action_whose_first_write_reply_is_dropped_is_added() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let BackendScheduler {
        scheduler,
        fake_redis,
        ..
    } = scheduler_on(Backend::FakeRedis, &spec()).await?;
    let fake_redis = fake_redis.expect("a fake Redis");
    fake_redis.fail_commands("EVALSHA", Some("aa_"), Fault::AppliedThenDropped, Some(1));
    let mut listener = add_action(&scheduler).await?;
    let (worker_id, mut rx) = add_worker(&scheduler).await?;
    runs_once("added", &scheduler, &worker_id, &mut rx, &mut listener).await
}

/// The abandoned-queue sweep retires two actions whose clients left. The
/// first write lands and the connection drops: that action is passed over
/// as a conflict would be, retired all the same, and the sweep goes on to
/// the other.
#[nativelink_test]
async fn the_abandoned_queue_sweep_goes_on_past_a_write_whose_outcome_is_unknown()
-> Result<(), Error> {
    const TIMEOUT_S: u64 = 30;
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let BackendScheduler {
        scheduler,
        fake_redis,
        ..
    } = scheduler_on(
        Backend::FakeRedis,
        &SimpleSpec {
            client_action_timeout_s: TIMEOUT_S,
            ..spec()
        },
    )
    .await?;
    let fake_redis = fake_redis.expect("a fake Redis");
    drop(add_action_of(&scheduler, 7).await?);
    drop(add_action_of(&scheduler, 8).await?);
    MockClock::advance(Duration::from_secs(TIMEOUT_S + 2));
    fake_redis.fail_commands("EVALSHA", Some("aa_"), Fault::AppliedThenDropped, Some(1));
    scheduler.sweep_abandoned_queued_actions_for_test().await?;
    let queued = scheduler
        .filter_operations(OperationFilter {
            stages: OperationStageFlags::Queued,
            order_by_priority_direction: Some(OrderDirection::Desc),
            ..Default::default()
        })
        .await?
        .count()
        .await;
    assert_eq!(queued, 0, "both retired");
    Ok(())
}

/// Failing a queued action no worker can run: the write lands and the
/// connection drops, and the store's rerun meets the version it wrote. The
/// action is read back failed instead of the call failing.
#[nativelink_test]
async fn failing_a_queued_action_whose_write_outcome_is_unknown_reads_it_back() -> Result<(), Error>
{
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let (store, fake_redis) = fake_redis_store().await?;
    let db = StoreAwaitedActionDb::new(
        store,
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationId::default,
        60,
        100_000,
        false,
    )
    .await?;
    let manager = SimpleSchedulerStateManager::new(
        3,
        Duration::from_mins(1),
        Duration::from_secs(100_000),
        Duration::from_hours(1),
        db,
        MockInstantWrapped::default,
        None,
    );
    let listener = manager
        .add_action(
            OperationId::default(),
            make_base_action_info(UNIX_EPOCH, DigestInfo::new([7u8; 32], 512)),
        )
        .await?;
    let queued = MatchingEngineStateManager::filter_operations(
        manager.as_ref(),
        OperationFilter {
            stages: OperationStageFlags::Queued,
            order_by_priority_direction: Some(OrderDirection::Desc),
            ..Default::default()
        },
    )
    .await?
    .next()
    .await
    .expect("the action is queued");
    let operation_id = queued.as_state().await?.0.client_operation_id.clone();
    fake_redis.fail_commands("EVALSHA", Some("aa_"), Fault::AppliedThenDropped, Some(1));
    manager
        .fail_queued_operation(
            &operation_id,
            make_err!(Code::FailedPrecondition, "no worker can run it"),
        )
        .await?;
    let stage = listener.as_state().await?.0.stage.clone();
    let ActionStage::Completed(result) = &stage else {
        panic!("not failed: {stage:?}");
    };
    assert_eq!(
        result.error.as_ref().map(|err| err.code),
        Some(Code::FailedPrecondition)
    );
    Ok(())
}
