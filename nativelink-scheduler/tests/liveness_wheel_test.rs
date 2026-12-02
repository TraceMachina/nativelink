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

//! The timer wheel's deadlines, on both backends: each comes due when its
//! rule says, whether or not a scan or a waiting client looks.

use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::liveness::Due;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::{ADOPTION_WINDOW, Worker, WorkerIdChosenBy};
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::leadership::Role;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, OperationFilter,
};
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::{Notify, mpsc};
use utils::scheduler_utils::{Backend, BackendScheduler, make_base_action_info, scheduler_on};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
const WORKER_TIMEOUT_S: u64 = 10;
const CLIENT_TIMEOUT_S: u64 = 60;
const STUCK: Duration = Duration::from_secs(10);

/// No scan runs on its own and no record ages out of the client map: only
/// the wheel, fired by hand, judges.
fn spec() -> SimpleSpec {
    SimpleSpec {
        worker_timeout_s: WORKER_TIMEOUT_S,
        client_action_timeout_s: CLIENT_TIMEOUT_S,
        retain_completed_for_s: 100_000,
        executing_sweep_interval_s: -1,
        fallback_match_interval_s: -1,
        ..SimpleSpec::default()
    }
}

fn now_s() -> u64 {
    MockClock::time().as_secs()
}

async fn add_worker(
    scheduler: &SimpleScheduler,
    name: &str,
) -> Result<(WorkerId, mpsc::Receiver<UpdateForWorker>), Error> {
    let worker_id = WorkerId(name.to_string());
    let (tx, mut rx) = mpsc::channel(16);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::default(),
            tx,
            now_s(),
            2,
        ))
        .await?;
    assert!(matches!(
        rx.recv().await.and_then(|update| update.update),
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    Ok((worker_id, rx))
}

/// What the worker has been sent since it was last asked: the operations
/// it was told to start, and those it was told to kill.
fn sent(rx: &mut mpsc::Receiver<UpdateForWorker>) -> (Vec<String>, Vec<String>) {
    let (mut started, mut killed) = (Vec::new(), Vec::new());
    while let Ok(update) = rx.try_recv() {
        match update.update {
            Some(update_for_worker::Update::StartAction(start)) => {
                started.push(start.operation_id);
            }
            Some(update_for_worker::Update::KillOperationRequest(kill)) => {
                killed.push(kill.operation_id);
            }
            _ => {}
        }
    }
    (started, killed)
}

/// An action whose client never polls it, so no keepalive refreshes its
/// lease.
async fn unwatched_action(
    scheduler: &SimpleScheduler,
) -> Result<Box<dyn ActionStateResult>, Error> {
    scheduler
        .add_action(
            OperationId::default(),
            make_base_action_info(
                UNIX_EPOCH + MockClock::time(),
                DigestInfo::new([7u8; 32], 512),
            ),
        )
        .await
}

/// Lets `seconds` pass second by second, the workers heartbeating, the
/// tasks given their turns, and the wheel firing what came due.
async fn pass(
    scheduler: &SimpleScheduler,
    workers: &[&WorkerId],
    seconds: u64,
) -> Result<(), Error> {
    for _ in 0..seconds {
        MockClock::advance(Duration::from_secs(1));
        for worker_id in workers {
            scheduler
                .worker_keep_alive_received(worker_id, now_s(), None)
                .await?;
        }
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        scheduler.fire_liveness_for_test().await;
    }
    Ok(())
}

fn deadline_exceeded(stage: &ActionStage) -> bool {
    matches!(
        stage,
        ActionStage::Completed(result)
            if result.error.as_ref().is_some_and(|err| err.code == Code::DeadlineExceeded)
    )
}

/// A queued action no client has polled for the client timeout is retired
/// at its lease, by the wheel alone, and never dispatched.
#[nativelink_test]
async fn an_abandoned_queued_action_is_retired_at_its_lease() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let listener = unwatched_action(&scheduler).await?;

        pass(&scheduler, &[], CLIENT_TIMEOUT_S - 1).await?;
        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Queued,
            "{case}: inside its lease"
        );
        pass(&scheduler, &[], 2).await?;
        let stage = listener.as_state().await?.0.stage.clone();
        assert!(deadline_exceeded(&stage), "{case}: retired, got {stage:?}");
    }
    Ok(())
}

/// A test's matching pass fires what the wheel has due first, as the
/// wheel's task would have by then, so every suite's passes run it.
#[nativelink_test]
async fn a_test_pass_fires_the_wheel_first() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker").await?;
        let (listener, operation_id) = dispatched(&scheduler, &mut rx).await?;
        // Executing, so only the wheel judges its client lease.
        MockClock::advance(Duration::from_secs(CLIENT_TIMEOUT_S + 1));
        scheduler
            .worker_keep_alive_received(&worker_id, now_s(), None)
            .await?;
        scheduler.do_try_match_for_test().await?;
        let stage = listener.as_state().await?.0.stage.clone();
        assert!(deadline_exceeded(&stage), "{case}: retired, got {stage:?}");
        assert_eq!(sent(&mut rx), (vec![], vec![operation_id]), "{case}");
    }
    Ok(())
}

/// An executing action whose client has gone is retired at its lease and
/// its worker told to stop it.
#[nativelink_test]
async fn an_abandoned_executing_action_is_stopped_at_its_lease() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker").await?;
        let listener = unwatched_action(&scheduler).await?;
        scheduler.do_try_match_for_test().await?;
        let started = tokio::time::timeout(STUCK, rx.recv())
            .await
            .expect("the action reached the worker")
            .and_then(|update| update.update);
        let Some(update_for_worker::Update::StartAction(start)) = started else {
            panic!("{case}: expected a StartAction, got {started:?}");
        };

        pass(&scheduler, &[&worker_id], CLIENT_TIMEOUT_S + 1).await?;
        let stage = listener.as_state().await?.0.stage.clone();
        assert!(deadline_exceeded(&stage), "{case}: retired, got {stage:?}");
        assert_eq!(
            sent(&mut rx),
            (vec![], vec![start.operation_id]),
            "{case}: its worker told to stop it"
        );
    }
    Ok(())
}

/// A client that keeps polling keeps its action, however long it waits.
#[nativelink_test]
async fn a_listening_client_is_never_retired() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let mut listener = unwatched_action(&scheduler).await?;
        let (stage_tx, mut stage_rx) = mpsc::unbounded_channel();
        let client = tokio::spawn(async move {
            while let Ok((state, _)) = listener.changed().await {
                drop(stage_tx.send(state.stage.clone()));
            }
        });

        pass(&scheduler, &[], 3 * CLIENT_TIMEOUT_S).await?;
        client.abort();
        while let Ok(stage) = stage_rx.try_recv() {
            assert!(
                !deadline_exceeded(&stage),
                "{case}: retired while listened to"
            );
        }
    }
    Ok(())
}

/// The abandoned sweep counts a lease it retires as the wheel's miss only
/// when the wheel holds no current turn for it.
#[nativelink_test]
async fn the_abandoned_sweep_counts_only_what_the_wheel_missed() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let wheel = scheduler.liveness_for_test().clone();
        let _listener = unwatched_action(&scheduler).await?;
        // The wheel loses its turn for the lease.
        wheel.clear();

        MockClock::advance(Duration::from_secs(CLIENT_TIMEOUT_S + 3));
        assert_eq!(
            scheduler.sweep_abandoned_queued_actions_for_test().await?,
            1
        );
        assert_eq!(wheel.backstops(), 1, "{case}: the wheel had lost it");
    }
    Ok(())
}

/// A queued action whose client has been silent for all but the last
/// keepalive interval of its lease (every client of a build gone at once)
/// is not sent to a worker, where the lease would kill it within seconds;
/// the action behind it, whose client listens, is. It stays queued, and is
/// sent once its client comes back.
#[nativelink_test]
async fn a_pass_holds_back_an_action_at_its_leases_end() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let silent = unwatched_action(&scheduler).await?;
        let silent_id = silent.as_state().await?.0.client_operation_id.clone();
        MockClock::advance(Duration::from_secs(CLIENT_TIMEOUT_S - 5));
        let live = scheduler
            .add_action(
                OperationId::default(),
                make_base_action_info(
                    UNIX_EPOCH + MockClock::time(),
                    DigestInfo::new([8u8; 32], 512),
                ),
            )
            .await?;

        let (_worker_id, mut rx) = add_worker(&scheduler, "worker").await?;
        scheduler.do_try_match_for_test().await?;
        assert_eq!(
            silent.as_state().await?.0.stage,
            ActionStage::Queued,
            "{case}: held back, not retired"
        );
        assert_eq!(
            live.as_state().await?.0.stage,
            ActionStage::Executing,
            "{case}: the live one is sent"
        );
        assert_eq!(sent(&mut rx).0.len(), 1, "{case}: only the live one");

        // Its client asks for it by name, as after a broken stream.
        drop(
            scheduler
                .filter_operations(OperationFilter {
                    client_operation_id: Some(silent_id),
                    ..Default::default()
                })
                .await?
                .next()
                .await
                .expect("found by name"),
        );
        scheduler.do_try_match_for_test().await?;
        assert_eq!(
            silent.as_state().await?.0.stage,
            ActionStage::Executing,
            "{case}: sent once its client is back"
        );
        assert_eq!(sent(&mut rx).0.len(), 1, "{case}");
    }
    Ok(())
}

/// Dispatches an unwatched action to `worker`; returns its listener and
/// operation id.
async fn dispatched(
    scheduler: &SimpleScheduler,
    rx: &mut mpsc::Receiver<UpdateForWorker>,
) -> Result<(Box<dyn ActionStateResult>, String), Error> {
    let listener = unwatched_action(scheduler).await?;
    scheduler.do_try_match_for_test().await?;
    let started = tokio::time::timeout(STUCK, rx.recv())
        .await
        .expect("the action reached the worker")
        .and_then(|update| update.update);
    let Some(update_for_worker::Update::StartAction(start)) = started else {
        panic!("expected a StartAction, got {started:?}");
    };
    Ok((listener, start.operation_id))
}

/// Whether the worker has been told it is removed since last asked.
fn told_to_disconnect(rx: &mut mpsc::Receiver<UpdateForWorker>) -> bool {
    let mut told = false;
    while let Ok(update) = rx.try_recv() {
        told |= matches!(
            update.update,
            Some(update_for_worker::Update::Disconnect(()))
        );
    }
    told
}

/// A worker that keeps heartbeating keeps its work; once silent for the
/// worker timeout it is timed out by the wheel, with no scan running, and
/// what it ran is queued again.
#[nativelink_test]
async fn a_silent_worker_is_timed_out_by_the_wheel() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker").await?;
        let (listener, _) = dispatched(&scheduler, &mut rx).await?;
        pass(&scheduler, &[&worker_id], 3 * WORKER_TIMEOUT_S).await?;
        assert!(!told_to_disconnect(&mut rx), "{case}: heartbeating");
        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Executing,
            "{case}: its action stays"
        );

        pass(&scheduler, &[], WORKER_TIMEOUT_S + 1).await?;
        assert!(told_to_disconnect(&mut rx), "{case}: timed out");
        assert_ne!(
            listener.as_state().await?.0.stage,
            ActionStage::Executing,
            "{case}: its action left it"
        );
    }
    Ok(())
}

/// A kill sent to a worker does not move that worker's lease: a worker that
/// goes silent after the kill is timed out at its lease, not at the kill's
/// answer.
#[nativelink_test]
async fn a_kill_does_not_move_the_lease() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker").await?;
        let (_listener, operation_id) = dispatched(&scheduler, &mut rx).await?;
        // Its client gone, the action is stopped on the worker.
        pass(&scheduler, &[&worker_id], CLIENT_TIMEOUT_S + 1).await?;
        assert_eq!(sent(&mut rx), (vec![], vec![operation_id]), "{case}");

        pass(&scheduler, &[], WORKER_TIMEOUT_S + 1).await?;
        assert!(
            told_to_disconnect(&mut rx),
            "{case}: timed out at its lease"
        );
    }
    Ok(())
}

/// A worker that keeps heartbeating but never answers a kill is removed
/// once the kill has gone unanswered, by the wheel.
#[nativelink_test]
async fn an_unanswered_kill_removes_the_worker() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let spec = SimpleSpec {
            unacknowledged_kill_timeout_s: 30,
            ..spec()
        };
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker").await?;
        let (_listener, operation_id) = dispatched(&scheduler, &mut rx).await?;
        pass(&scheduler, &[&worker_id], CLIENT_TIMEOUT_S + 1).await?;
        assert_eq!(sent(&mut rx), (vec![], vec![operation_id]), "{case}");

        // The kill counts from the worker's last message, up to a second
        // before it was sent.
        pass(&scheduler, &[&worker_id], 28).await?;
        assert!(
            !told_to_disconnect(&mut rx),
            "{case}: within the answer's time"
        );
        // Silent for less than its lease: what removes it is the kill.
        pass(&scheduler, &[], 4).await?;
        assert!(
            told_to_disconnect(&mut rx),
            "{case}: removed for the unanswered kill"
        );
    }
    Ok(())
}

/// A worker that keeps its actions, as it connects.
async fn add_keeper(
    scheduler: &SimpleScheduler,
    name: &str,
) -> Result<(WorkerId, mpsc::Receiver<UpdateForWorker>), Error> {
    let worker_id = WorkerId(name.to_string());
    let (tx, mut rx) = mpsc::channel(16);
    let mut worker = Worker::new(
        worker_id.clone(),
        PlatformProperties::default(),
        tx,
        now_s(),
        2,
    );
    worker.id_chosen_by = WorkerIdChosenBy::Worker;
    worker.running_on_connect = Some(Vec::new());
    scheduler.add_worker(worker).await?;
    assert!(matches!(
        rx.recv().await.and_then(|update| update.update),
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    Ok((worker_id, rx))
}

/// A held worker's overdue action is left to the hold, and its ceiling is
/// judged again when the hold ends, not every second until then.
#[nativelink_test]
async fn a_held_workers_overdue_ceiling_waits_for_the_holds_end() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let spec = SimpleSpec {
            client_action_timeout_s: 100_000,
            max_action_executing_timeout_s: 5,
            ..spec()
        };
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec).await?;
        let (worker_id, mut rx) = add_keeper(&scheduler, "keeper").await?;
        let (listener, operation_id) = dispatched(&scheduler, &mut rx).await?;
        scheduler.worker_disconnected(&worker_id, 0).await?;

        pass(&scheduler, &[], 10).await?;
        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Executing,
            "{case}: held"
        );
        let hold_end = scheduler
            .worker_registry_for_test()
            .hold_end(&worker_id, UNIX_EPOCH + MockClock::time());
        assert!(hold_end.is_some(), "{case}: not held");
        assert_eq!(
            scheduler
                .liveness_for_test()
                .deadline(&Due::Ceiling(OperationId::from(operation_id.as_str()))),
            hold_end,
            "{case}: the ceiling is not armed at the hold's end"
        );
    }
    Ok(())
}

/// A worker that keeps its actions and loses its connection is held; when
/// the hold ends without a reconnect, the wheel queues its work again.
#[nativelink_test]
async fn a_hold_ends_on_the_wheel() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        // Its client waits longer than the hold.
        let spec = SimpleSpec {
            client_action_timeout_s: 100_000,
            ..spec()
        };
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec).await?;
        let (worker_id, mut rx) = add_keeper(&scheduler, "keeper").await?;
        let (listener, _) = dispatched(&scheduler, &mut rx).await?;
        scheduler.worker_disconnected(&worker_id, 0).await?;

        let hold = 2 * WORKER_TIMEOUT_S + ADOPTION_WINDOW.as_secs();
        pass(&scheduler, &[], hold - 2).await?;
        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Executing,
            "{case}: held"
        );
        pass(&scheduler, &[], 3).await?;
        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Queued,
            "{case}: queued again when the hold ended"
        );
    }
    Ok(())
}

/// A worker as it connects: named by itself, as every worker that
/// acknowledges dispatches is, or by the scheduler, as an older one is.
async fn add_worker_named_by(
    scheduler: &SimpleScheduler,
    name: &str,
    chosen_by: WorkerIdChosenBy,
) -> Result<(WorkerId, mpsc::Receiver<UpdateForWorker>), Error> {
    let worker_id = WorkerId(name.to_string());
    let (tx, mut rx) = mpsc::channel(16);
    let mut worker = Worker::new(
        worker_id.clone(),
        PlatformProperties::default(),
        tx,
        now_s(),
        2,
    );
    worker.id_chosen_by = chosen_by;
    scheduler.add_worker(worker).await?;
    assert!(matches!(
        rx.recv().await.and_then(|update| update.update),
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    Ok((worker_id, rx))
}

async fn is_paused(scheduler: &SimpleScheduler, worker_id: &WorkerId) -> bool {
    scheduler
        .worker_snapshot()
        .await
        .iter()
        .any(|worker| worker.id == worker_id.to_string() && worker.is_paused)
}

/// With no window configured, a dispatch to a worker that named itself and
/// never acknowledged it goes back to the queue untried once the worker's
/// messages have passed the worker timeout and a minute, and the worker is
/// left in the pool, not paused.
#[nativelink_test]
async fn a_self_named_worker_gets_the_derived_window_and_is_not_paused() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let spec = SimpleSpec {
            client_action_timeout_s: 100_000,
            ..spec()
        };
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec).await?;
        let (worker_id, mut rx) =
            add_worker_named_by(&scheduler, "named", WorkerIdChosenBy::Worker).await?;
        let (_listener, operation_id) = dispatched(&scheduler, &mut rx).await?;
        let window = WORKER_TIMEOUT_S + 60;

        pass(&scheduler, &[&worker_id], window - 1).await?;
        assert_eq!(sent(&mut rx), (vec![], vec![]), "{case}: inside the window");
        pass(&scheduler, &[&worker_id], 1).await?;
        scheduler.do_try_match_for_test().await?;
        // Queued again untried and, the worker not paused, offered to it
        // once more: on journaled state, once the pass's batch has landed.
        let resent = tokio::time::timeout(STUCK, async {
            while let Some(update) = rx.recv().await {
                if let Some(update_for_worker::Update::StartAction(start)) = update.update {
                    return Some(start.operation_id);
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        assert_eq!(resent, Some(operation_id), "{case}: sent again");
        assert!(
            !is_paused(&scheduler, &worker_id).await,
            "{case}: not paused"
        );
    }
    Ok(())
}

/// A worker whose acknowledgements are lost but whose keepalives list the
/// dispatch as running has accepted it: it is never sent again, here or
/// elsewhere.
#[nativelink_test]
async fn a_dispatch_the_keepalives_report_is_acknowledged() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let spec = SimpleSpec {
            client_action_timeout_s: 100_000,
            ..spec()
        };
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec).await?;
        let (worker_id, mut rx) =
            add_worker_named_by(&scheduler, "named", WorkerIdChosenBy::Worker).await?;
        let (listener, operation_id) = dispatched(&scheduler, &mut rx).await?;

        for _ in 0..2 * (WORKER_TIMEOUT_S + 60) {
            pass(&scheduler, &[&worker_id], 1).await?;
            scheduler
                .worker_running_operations_reported(
                    &worker_id,
                    0,
                    vec![OperationId::from(operation_id.as_str())],
                )
                .await?;
        }
        scheduler.do_try_match_for_test().await?;
        assert_eq!(sent(&mut rx), (vec![], vec![]), "{case}: never sent again");
        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Executing,
            "{case}: still its"
        );
    }
    Ok(())
}

/// A worker the scheduler named, an older one that never acknowledges, has
/// no window unless one is configured.
#[nativelink_test]
async fn an_older_worker_gets_no_acknowledgement_window() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let spec = SimpleSpec {
            client_action_timeout_s: 100_000,
            ..spec()
        };
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec).await?;
        let (worker_id, mut rx) =
            add_worker_named_by(&scheduler, "older", WorkerIdChosenBy::Scheduler).await?;
        let (listener, _) = dispatched(&scheduler, &mut rx).await?;

        pass(&scheduler, &[&worker_id], 2 * (WORKER_TIMEOUT_S + 60)).await?;
        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Executing,
            "{case}: never acknowledged, still its"
        );
    }
    Ok(())
}

/// A process that does not lead neither fires a due key nor spins on it:
/// its liveness task waits to lead, and fires the key once it does.
#[nativelink_test(start_paused = true)]
async fn a_standby_waits_to_lead_and_does_not_spin_on_a_due_key() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let clock_reads = Arc::new(AtomicU64::new(0));
    let now_fn = {
        let clock_reads = clock_reads.clone();
        move || {
            clock_reads.fetch_add(1, Ordering::Relaxed);
            MockInstantWrapped::default()
        }
    };
    let task_change_notify = Arc::new(Notify::new());
    let db = memory_awaited_action_db_factory(0, &task_change_notify, now_fn.clone());
    // Fires on its own, as production does.
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_now_fn(
        &spec(),
        db,
        || async move {},
        task_change_notify,
        now_fn,
        None,
        None,
    );
    scheduler.leadership().set_role(Role::Standby);
    let wheel = scheduler.liveness_for_test().clone();
    let key = Due::Ceiling(OperationId::from("op"));
    wheel.arm(key.clone(), UNIX_EPOCH + MockClock::time());
    let before = clock_reads.load(Ordering::Relaxed);
    for _ in 0..100 {
        tokio::time::advance(Duration::from_millis(10)).await;
    }
    let reads = clock_reads.load(Ordering::Relaxed) - before;
    assert!(reads < 5, "the task spun: {reads} clock reads");
    assert!(wheel.deadline(&key).is_some(), "fired while standing by");

    scheduler.leadership().set_role(Role::Leader);
    for _ in 0..10 {
        tokio::time::advance(Duration::from_millis(10)).await;
    }
    assert!(wheel.is_empty(), "not fired once leading");
    Ok(())
}

/// The liveness task starts while the scheduler is still being built, and a
/// lone leader's reaches its first look at the scheduler at once; it must
/// wait for the scheduler, not take its absence for shutdown. Not every
/// build loses that race, so the test builds many.
#[nativelink_test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lone_leader_built_while_its_liveness_task_runs_still_fires() -> Result<(), Error> {
    for attempt in 0..5_000 {
        let task_change_notify = Arc::new(Notify::new());
        // Fires on its own, as production does.
        let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_now_fn(
            &spec(),
            memory_awaited_action_db_factory(0, &task_change_notify, MockInstantWrapped::default),
            || async move {},
            task_change_notify,
            MockInstantWrapped::default,
            None,
            None,
        );
        let wheel = scheduler.liveness_for_test().clone();
        // Due on every thread's mock clock.
        wheel.arm(Due::Ceiling(OperationId::from("op")), UNIX_EPOCH);
        tokio::time::timeout(Duration::from_secs(30), async {
            while !wheel.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| {
            make_err!(
                Code::Internal,
                "the liveness task exited, attempt {attempt}"
            )
        })?;
        drop(scheduler);
    }
    Ok(())
}
