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

//! A worker that keeps its actions running when it loses its connection is
//! held rather than evicted: its operations stay executing while it may
//! reconnect, and the scheduler it reconnects to goes on with the ones it
//! still runs. The tests play the worker: they say what it reports.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{PropertyType, SimpleSpec, WorkerAllocationStrategy};
use nativelink_config::stores::EvictionPolicy;
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    OriginEvent, RequestEvent, ResponseEvent, event, request_event, response_event,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionAttemptEnded, ConnectionResult, UpdateForWorker, update_for_worker,
};
use nativelink_redis_tester::FakeRedisBackend;
use nativelink_scheduler::api_worker_scheduler::ApiWorkerScheduler;
use nativelink_scheduler::journal::{JournalSink, Replayed, SnapshotSource};
use nativelink_scheduler::leader_lease::{LeaderLease, LeaseTiming};
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_scheduler::platform_property_manager::PlatformPropertyManager;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::{
    ADOPTION_WINDOW, ActionInfoWithProps, Worker, WorkerIdChosenBy,
};
use nativelink_scheduler::worker_registry::{WorkerLiveness, WorkerRegistry};
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::redis_store::RedisSubscriptionManager;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::leadership::{Leadership, Role, is_not_leader, not_leader};
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, OperationFilter, UpdateOperationType, WorkerStateManager,
};
use nativelink_util::origin_event::OriginMetadata;
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::store_trait::LeaseAnswer;
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use tokio::sync::{Notify, Semaphore, mpsc};
use utils::scheduler_utils::{
    Backend, BackendScheduler, make_base_action_info, on_the_mock_clock, scheduler_on,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
const WORKER_TIMEOUT_S: u64 = 10;
const WORKER_TIMEOUT: Duration = Duration::from_secs(WORKER_TIMEOUT_S);
/// How long the scheduler holds what a worker ran when its connection was
/// lost: the window it told the worker, and two worker timeouts, one for
/// the worker to notice the silence and one for the keepalive it may have
/// sent last.
const HELD_FOR_S: u64 = ADOPTION_WINDOW.as_secs() + 2 * WORKER_TIMEOUT_S;
const WORKER: &str = "pool-0-0193a1f2";

fn spec() -> SimpleSpec {
    SimpleSpec {
        worker_timeout_s: WORKER_TIMEOUT_S,
        // The clock moves past the window; the clients, which do not poll
        // here, are not what is being tested.
        client_action_timeout_s: 1_000_000,
        retain_completed_for_s: 1_000_000,
        ..Default::default()
    }
}

fn worker_id() -> WorkerId {
    WorkerId(WORKER.to_string())
}

fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn operation(name: &str) -> OperationId {
    OperationId::from(name.to_string())
}

type FromScheduler = mpsc::Receiver<UpdateForWorker>;

/// A worker as it connects at `now`, taking two actions at a time.
fn worker_named(name: &str, now: u64) -> (Worker, FromScheduler) {
    let (tx, rx) = mpsc::channel(64);
    let worker = Worker::new(
        WorkerId(name.to_string()),
        PlatformProperties::default(),
        tx,
        now,
        2,
    );
    (worker, rx)
}

/// The worker under test as it connects on `connection`: it named itself,
/// keeps its actions running when its connection is lost, and still runs
/// `running`.
fn keeper(connection: u64, running: &[OperationId], now: u64) -> (Worker, FromScheduler) {
    let (mut worker, rx) = worker_named(WORKER, now);
    worker.id_chosen_by = WorkerIdChosenBy::Worker;
    worker.connection = connection;
    worker.running_on_connect = Some(running.to_vec());
    (worker, rx)
}

/// Connects `worker` and returns what the scheduler told it first.
async fn connect(
    scheduler: &SimpleScheduler,
    worker: Worker,
    rx: &mut FromScheduler,
) -> Result<ConnectionResult, Error> {
    scheduler.add_worker(worker).await?;
    match rx.try_recv().ok().and_then(|message| message.update) {
        Some(update_for_worker::Update::ConnectionResult(result)) => Ok(result),
        other => panic!("expected a ConnectionResult first, got {other:?}"),
    }
}

/// Queues an action unlike any other for client `seed` and returns the
/// client's listener, which keeps the client attached.
async fn submit(
    scheduler: &SimpleScheduler,
    seed: u8,
) -> Result<Box<dyn ActionStateResult>, Error> {
    scheduler
        .add_action(
            operation(&format!("client-{seed}")),
            make_base_action_info(
                UNIX_EPOCH + MockClock::time(),
                DigestInfo::new([seed; 32], 512),
            ),
        )
        .await
}

/// What is waiting on a worker's connection right now.
fn sent(rx: &mut FromScheduler) -> Vec<update_for_worker::Update> {
    let mut updates = Vec::new();
    while let Ok(message) = rx.try_recv() {
        updates.extend(message.update);
    }
    updates
}

fn killed(updates: &[update_for_worker::Update]) -> Vec<OperationId> {
    let mut killed: Vec<OperationId> = updates
        .iter()
        .filter_map(|update| match update {
            update_for_worker::Update::KillOperationRequest(kill) => {
                Some(OperationId::from(kill.operation_id.clone()))
            }
            _ => None,
        })
        .collect();
    killed.sort_by_key(ToString::to_string);
    killed
}

/// Runs a matching pass and waits for `count` operations to be sent down
/// `rx`, in the order of their ids. The scheduler's own matching task runs
/// beside the pass, so a dispatch can land a moment after it.
async fn dispatched(
    scheduler: &SimpleScheduler,
    rx: &mut FromScheduler,
    count: usize,
) -> Result<Vec<OperationId>, Error> {
    scheduler.do_try_match_for_test().await?;
    let mut operations = Vec::new();
    while operations.len() < count {
        let message = on_the_mock_clock(rx.recv(), Duration::from_secs(10))
            .await
            .ok_or_else(|| make_err!(Code::DeadlineExceeded, "expected {count} dispatches"))?
            .err_tip(|| "the worker's connection closed")?;
        match message.update {
            Some(update_for_worker::Update::StartAction(start)) => {
                operations.push(OperationId::from(start.operation_id));
            }
            other => panic!("expected a StartAction, got {other:?}"),
        }
    }
    operations.sort_by_key(ToString::to_string);
    Ok(operations)
}

/// Runs a matching pass and returns the next thing sent down `rx` within a
/// second of mock time: for when nothing should be.
async fn sent_after_a_pass(
    scheduler: &SimpleScheduler,
    rx: &mut FromScheduler,
) -> Result<Option<update_for_worker::Update>, Error> {
    scheduler.do_try_match_for_test().await?;
    Ok(on_the_mock_clock(rx.recv(), Duration::from_secs(1))
        .await
        .flatten()
        .and_then(|message| message.update))
}

/// The stage of an operation, as `scheduler` reads it from its state.
async fn stage(
    scheduler: &SimpleScheduler,
    operation_id: &OperationId,
) -> Result<ActionStage, Error> {
    let found = scheduler
        .filter_operations(OperationFilter {
            operation_id: Some(operation_id.clone()),
            ..Default::default()
        })
        .await?
        .next()
        .await
        .err_tip(|| format!("no operation {operation_id}"))?;
    Ok(found.as_state().await?.0.stage.clone())
}

/// How many of `operations` are in a stage `matches` accepts.
async fn count(
    scheduler: &SimpleScheduler,
    operations: &[OperationId],
    matches: fn(&ActionStage) -> bool,
) -> Result<usize, Error> {
    let mut found = 0;
    for operation_id in operations {
        if matches(&stage(scheduler, operation_id).await?) {
            found += 1;
        }
    }
    Ok(found)
}

const fn is_executing(stage: &ActionStage) -> bool {
    matches!(stage, ActionStage::Executing)
}

const fn is_queued(stage: &ActionStage) -> bool {
    matches!(stage, ActionStage::Queued)
}

const fn is_completed(stage: &ActionStage) -> bool {
    matches!(stage, ActionStage::Completed(_))
}

async fn send_result(scheduler: &SimpleScheduler, operation_id: &OperationId) -> Result<(), Error> {
    scheduler
        .update_action(
            &worker_id(),
            operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                ActionResult::default(),
            )),
        )
        .await
}

/// A scheduler on `backend` with the worker under test connected on
/// connection 1 and running the actions of clients 1 and 2.
struct Running {
    scheduler: Arc<SimpleScheduler>,
    /// Kept so the fake Redis the journal is on outlives the scheduler.
    _fake_redis: Option<FakeRedisBackend<RedisSubscriptionManager>>,
    /// The worker's first connection.
    rx: FromScheduler,
    operations: Vec<OperationId>,
    /// Held so the clients stay attached.
    clients: Vec<Box<dyn ActionStateResult>>,
}

async fn running_two(backend: Backend) -> Result<Running, Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let BackendScheduler {
        scheduler,
        fake_redis,
        ..
    } = scheduler_on(backend, &spec()).await?;
    let (worker, mut rx) = keeper(1, &[], NOW_TIME);
    let told = connect(&scheduler, worker, &mut rx).await?;
    assert!(told.adopts, "{backend:?}: a worker that reports is adopted");
    assert_eq!(told.adoption_window_s, ADOPTION_WINDOW.as_secs());
    let clients = vec![submit(&scheduler, 1).await?, submit(&scheduler, 2).await?];
    let operations = dispatched(&scheduler, &mut rx, 2).await?;
    Ok(Running {
        scheduler,
        _fake_redis: fake_redis,
        rx,
        operations,
        clients,
    })
}

/// Its connection lost, the worker's operations stay executing and go to
/// nobody else. It reconnects still running both: both are its own again,
/// charged to it, nothing is sent to it a second time or stopped, and a
/// result it then sends completes its action.
#[nativelink_test]
async fn a_reconnect_inside_the_window_keeps_every_operation_it_reports() -> Result<(), Error> {
    for backend in Backend::ALL {
        let Running {
            scheduler,
            mut rx,
            operations,
            clients: _clients,
            ..
        } = running_two(backend).await?;

        scheduler.worker_disconnected(&worker_id(), 1).await?;
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            2,
            "{backend:?}: a lost connection requeued what the worker runs"
        );
        let (other, mut other_rx) = worker_named("other", NOW_TIME);
        connect(&scheduler, other, &mut other_rx).await?;
        assert_eq!(
            sent_after_a_pass(&scheduler, &mut other_rx).await?,
            None,
            "{backend:?}: a held operation went to another worker"
        );
        assert!(
            !sent(&mut rx).contains(&update_for_worker::Update::Disconnect(())),
            "{backend:?}: a disconnect would have the worker stop its actions"
        );

        MockClock::advance(Duration::from_secs(30));
        scheduler
            .worker_keep_alive_received(&WorkerId("other".to_string()), NOW_TIME + 30, None)
            .await?;
        let (worker, mut rx) = keeper(2, &operations, NOW_TIME + 30);
        assert!(connect(&scheduler, worker, &mut rx).await?.adopts);
        assert_eq!(
            sent_after_a_pass(&scheduler, &mut rx).await?,
            None,
            "{backend:?}: nothing to stop and nothing to send again"
        );
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            2,
            "{backend:?}"
        );

        // The worker takes two at a time and holds two: a third goes elsewhere.
        let _third = submit(&scheduler, 3).await?;
        assert_eq!(dispatched(&scheduler, &mut other_rx, 1).await?.len(), 1);
        assert_eq!(
            sent(&mut rx),
            vec![],
            "{backend:?}: the adopted operations are not on the worker's ledger"
        );

        send_result(&scheduler, &operations[0]).await?;
        assert_eq!(
            count(&scheduler, &operations, is_completed).await?,
            1,
            "{backend:?}: the result of an adopted operation was not taken"
        );
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            1,
            "{backend:?}"
        );
    }
    Ok(())
}

/// The worker reconnects still running one of its two operations: that one
/// goes on, and the other is requeued then and there, not at the end of the
/// window. The worker has room for it and is given it back.
#[nativelink_test]
async fn a_reconnect_with_some_of_its_operations_requeues_the_rest_at_once() -> Result<(), Error> {
    for backend in Backend::ALL {
        let Running {
            scheduler,
            operations,
            clients: _clients,
            ..
        } = running_two(backend).await?;
        scheduler.worker_disconnected(&worker_id(), 1).await?;

        let (worker, mut rx) = keeper(2, &operations[..1], NOW_TIME + 1);
        connect(&scheduler, worker, &mut rx).await?;
        assert_eq!(
            dispatched(&scheduler, &mut rx, 1).await?,
            vec![operations[1].clone()],
            "{backend:?}: the operation the worker no longer runs was not requeued"
        );
        assert_eq!(
            sent(&mut rx),
            vec![],
            "{backend:?}: the operation it kept was sent again or stopped"
        );
        send_result(&scheduler, &operations[0]).await?;
        send_result(&scheduler, &operations[1]).await?;
        assert_eq!(
            count(&scheduler, &operations, is_completed).await?,
            2,
            "{backend:?}"
        );
    }
    Ok(())
}

/// The worker reconnects running nothing, as one that stopped its actions
/// when the connection went would: everything it held is requeued at once.
#[nativelink_test]
async fn a_reconnect_with_none_of_its_operations_requeues_them_all_at_once() -> Result<(), Error> {
    for backend in Backend::ALL {
        let Running {
            scheduler,
            operations,
            clients: _clients,
            ..
        } = running_two(backend).await?;
        scheduler.worker_disconnected(&worker_id(), 1).await?;

        let (worker, mut rx) = keeper(2, &[], NOW_TIME + 1);
        connect(&scheduler, worker, &mut rx).await?;
        assert_eq!(
            dispatched(&scheduler, &mut rx, 2).await?,
            operations,
            "{backend:?}"
        );
    }
    Ok(())
}

/// A leader that lost its lease cannot requeue what a reconnecting worker
/// no longer runs: the store refuses the change, and the reconnect fails
/// with the refusal, so the worker goes to the leader that can, rather
/// than staying on one that took nothing back.
#[nativelink_test]
async fn a_reconnect_to_a_deposed_leader_fails_with_its_refusal() -> Result<(), Error> {
    let Running {
        scheduler,
        _fake_redis: fake_redis,
        clients: _clients,
        ..
    } = running_two(Backend::Journaled).await?;
    scheduler.worker_disconnected(&worker_id(), 1).await?;
    fake_redis
        .as_ref()
        .expect("the journal's store")
        .set_string("sl_", "pod-b/1 2 10.0.0.6:9090");

    let (worker, _rx) = keeper(2, &[], NOW_TIME + 1);
    let err = scheduler
        .add_worker(worker)
        .await
        .expect_err("the reconnect was taken");
    assert!(is_not_leader(&err), "{err:?}");
    Ok(())
}

/// The worker has until the window it was told, and a worker timeout more,
/// to reconnect. Until then it counts as alive, so nothing times its
/// operations out; then they are requeued and it is forgotten. When it
/// does come back, still running them, it is told to stop them: they are
/// another worker's now. So is one this scheduler never heard of, as after
/// a restart that lost its state.
#[nativelink_test]
async fn past_the_window_the_operations_are_requeued_and_a_late_reconnect_is_told_to_stop()
-> Result<(), Error> {
    for backend in Backend::ALL {
        let Running {
            scheduler,
            operations,
            clients: _clients,
            ..
        } = running_two(backend).await?;
        scheduler.worker_disconnected(&worker_id(), 1).await?;

        let last_second = NOW_TIME + HELD_FOR_S - 1;
        MockClock::set_time(Duration::from_secs(last_second));
        scheduler.remove_timedout_workers(last_second).await?;
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            2,
            "{backend:?}"
        );
        let registry = scheduler.worker_registry_for_test();
        assert_eq!(
            registry
                .fleet_liveness(&worker_id(), WORKER_TIMEOUT, at(last_second))
                .await,
            WorkerLiveness::Alive,
            "{backend:?}: a held worker's operations would be timed out"
        );

        let over = last_second + 1;
        MockClock::set_time(Duration::from_secs(over));
        scheduler.remove_timedout_workers(over).await?;
        assert_eq!(
            count(&scheduler, &operations, is_queued).await?,
            2,
            "{backend:?}: the operations of a worker that never came back still wait"
        );
        assert_ne!(
            registry
                .check_liveness(&worker_id(), WORKER_TIMEOUT, at(over))
                .await,
            Some(WorkerLiveness::Alive),
            "{backend:?}"
        );

        let (other, mut other_rx) = worker_named("other", over);
        connect(&scheduler, other, &mut other_rx).await?;
        assert_eq!(
            dispatched(&scheduler, &mut other_rx, 2).await?,
            operations,
            "{backend:?}"
        );

        let unknown = operation("from-before-a-restart");
        let mut reported = operations.clone();
        reported.push(unknown);
        let (worker, mut rx) = keeper(2, &reported, over);
        connect(&scheduler, worker, &mut rx).await?;
        reported.sort_by_key(ToString::to_string);
        assert_eq!(killed(&sent(&mut rx)), reported, "{backend:?}");
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            2,
            "{backend:?}: the late reconnect took back what another worker runs"
        );
        assert_eq!(
            send_result(&scheduler, &operations[0])
                .await
                .unwrap_err()
                .code,
            Code::FailedPrecondition,
            "{backend:?}: a result for an operation that is another worker's"
        );
    }
    Ok(())
}

/// A worker that keeps its actions and goes silent, its stream still open,
/// is held at its timeout as for a lost stream: it was told it has the
/// window, and may still be running what it holds. Its stream is closed
/// with no word that would have it stop, and what it ran is requeued only
/// once the hold ends.
#[nativelink_test]
async fn a_worker_that_keeps_its_actions_and_times_out_is_held() -> Result<(), Error> {
    for backend in Backend::ALL {
        let Running {
            scheduler,
            mut rx,
            operations,
            clients: _clients,
            ..
        } = running_two(backend).await?;
        let timed_out = NOW_TIME + WORKER_TIMEOUT_S + 1;
        MockClock::set_time(Duration::from_secs(timed_out));
        scheduler.remove_timedout_workers(timed_out).await?;
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            2,
            "{backend:?}: a silent worker's operations were requeued at its timeout"
        );
        assert!(
            !sent(&mut rx).contains(&update_for_worker::Update::Disconnect(())),
            "{backend:?}: told to disconnect, which would have it stop"
        );
        assert!(rx.is_closed(), "{backend:?}: its stream was left open");
        assert_eq!(
            scheduler
                .worker_registry_for_test()
                .check_liveness(&worker_id(), WORKER_TIMEOUT, at(timed_out))
                .await,
            Some(WorkerLiveness::Alive),
            "{backend:?}: the executing sweep would time out what it holds"
        );

        let over = NOW_TIME + HELD_FOR_S;
        MockClock::set_time(Duration::from_secs(over));
        scheduler.remove_timedout_workers(over).await?;
        assert_eq!(
            count(&scheduler, &operations, is_queued).await?,
            2,
            "{backend:?}"
        );
    }
    Ok(())
}

/// A client waiting on an action of a worker that keeps its actions checks
/// it at the worker's timeout, the moment the worker's hold begins. The
/// action is left to the hold, not queued again beside the copy the silent
/// worker may still be running; the hold requeues it when it ends.
#[nativelink_test]
async fn a_waiting_client_leaves_a_silent_workers_action_to_its_hold() -> Result<(), Error> {
    for backend in Backend::ALL {
        let Running {
            scheduler,
            operations,
            mut clients,
            ..
        } = running_two(backend).await?;
        let mut client = clients.remove(0);
        let waiting = tokio::spawn(async move {
            loop {
                if client.changed().await.is_err() {
                    return;
                }
            }
        });
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }

        let timed_out = NOW_TIME + WORKER_TIMEOUT_S + 1;
        MockClock::set_time(Duration::from_secs(timed_out));
        for _ in 0..2_000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            2,
            "{backend:?}: a waiting client queued a silent worker's action again before its hold"
        );
        scheduler.remove_timedout_workers(timed_out).await?;
        let over = NOW_TIME + HELD_FOR_S;
        MockClock::set_time(Duration::from_secs(over));
        scheduler.remove_timedout_workers(over).await?;
        assert_eq!(
            count(&scheduler, &operations, is_queued).await?,
            2,
            "{backend:?}"
        );
        waiting.abort();
    }
    Ok(())
}

/// A worker that names itself is told to take a worker timeout of silence
/// for a lost connection, and is sent a keepalive at least every third of
/// that, so a connection that works never looks silent to it. A worker that
/// did not name itself is told nothing and sent none.
#[nativelink_test]
async fn a_named_worker_is_told_its_silence_timeout_and_kept_alive() -> Result<(), Error> {
    for backend in Backend::ALL {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler { scheduler, .. } = scheduler_on(backend, &spec()).await?;
        let (worker, mut named) = keeper(1, &[], NOW_TIME);
        assert_eq!(
            connect(&scheduler, worker, &mut named)
                .await?
                .silence_timeout_s,
            WORKER_TIMEOUT_S,
            "{backend:?}"
        );
        let (unnamed, mut unnamed_rx) = worker_named("unnamed", NOW_TIME);
        assert_eq!(
            connect(&scheduler, unnamed, &mut unnamed_rx)
                .await?
                .silence_timeout_s,
            0,
            "{backend:?}"
        );

        let mut heard_at = vec![NOW_TIME];
        for now in NOW_TIME..=NOW_TIME + 3 * WORKER_TIMEOUT_S {
            MockClock::set_time(Duration::from_secs(now));
            for worker_id in [worker_id(), WorkerId("unnamed".to_string())] {
                scheduler
                    .worker_keep_alive_received(&worker_id, now, None)
                    .await?;
            }
            scheduler.remove_timedout_workers(now).await?;
            scheduler.send_keepalives(now).await;
            if sent(&mut named).contains(&update_for_worker::Update::KeepAlive(())) {
                heard_at.push(now);
            }
        }
        let longest = heard_at.windows(2).map(|pair| pair[1] - pair[0]).max();
        assert!(
            longest.is_some_and(|longest| longest <= WORKER_TIMEOUT_S / 3),
            "{backend:?}: keepalives at {heard_at:?}"
        );
        assert_eq!(sent(&mut unnamed_rx), vec![], "{backend:?}");
    }
    Ok(())
}

/// A store that takes long to answer holds the scheduler lock across its
/// writes. A keepalive does not wait for it: the worker would take its
/// working connection for lost.
#[nativelink_test]
async fn a_keepalive_does_not_wait_for_a_slow_store() -> Result<(), Error> {
    let store = Arc::new(StalledStore {
        stall: AtomicBool::new(false),
        writing: Notify::new(),
        answer: Semaphore::new(0),
    });
    let scheduler = api_scheduler(store.clone());
    let held = operation("held");
    let (worker, mut rx) = keeper(1, &[], NOW_TIME);
    scheduler.add_worker(worker).await?;
    scheduler
        .worker_notify_run_action(worker_id(), held.clone(), plain_action(), NOW_TIME)
        .await?;
    sent(&mut rx);

    store.stall.store(true, Ordering::Release);
    let finishing = tokio::spawn({
        let scheduler = scheduler.clone();
        async move {
            scheduler
                .update_action(
                    &worker_id(),
                    &held,
                    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                        ActionResult::default(),
                    )),
                )
                .await
        }
    });
    store.writing.notified().await;
    let sent_while_stalled = on_the_mock_clock(
        scheduler.send_keepalives(NOW_TIME + WORKER_TIMEOUT_S),
        Duration::from_secs(1),
    )
    .await;
    store.answer.add_permits(1);
    finishing
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))??;
    assert!(
        sent_while_stalled.is_some(),
        "the keepalive waited for the store"
    );
    assert!(sent(&mut rx).contains(&update_for_worker::Update::KeepAlive(())));
    Ok(())
}

/// Answers every write once `answer` has a permit, while `stall` is set.
#[derive(MetricsComponent)]
struct StalledStore {
    stall: AtomicBool,
    writing: Notify,
    answer: Semaphore,
}

#[async_trait]
impl WorkerStateManager for StalledStore {
    async fn update_operation(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
        _update: UpdateOperationType,
    ) -> Result<(), Error> {
        if self.stall.load(Ordering::Acquire) {
            self.writing.notify_one();
            self.answer.acquire().await.expect("never closed").forget();
        }
        Ok(())
    }

    async fn is_executing_on_worker(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        Ok(true)
    }
}

/// The split arithmetic. The scheduler last hears from the worker at `h`,
/// and the link goes silent in both directions at `p`, under a worker
/// timeout later (the worker's keepalives are closer together than that, or
/// the scheduler would time it out). The worker last heard a keepalive from
/// here no later than `p`, so it takes the silence for a lost connection by
/// `p + T_w` and stops what it kept by `p + T_w + W`. The scheduler holds
/// until `h + 2 T_w + W`, which is later: a worker timeout counted from `h`
/// covers the gap up to `p`.
#[nativelink_test]
async fn a_worker_cut_off_silently_stops_before_its_hold_ends() -> Result<(), Error> {
    let window = ADOPTION_WINDOW.as_secs();
    for backend in Backend::ALL {
        let Running {
            scheduler,
            operations,
            clients: _clients,
            ..
        } = running_two(backend).await?;
        let heard = NOW_TIME + 3;
        MockClock::set_time(Duration::from_secs(heard));
        scheduler
            .worker_keep_alive_received(&worker_id(), heard, None)
            .await?;
        let split = heard + WORKER_TIMEOUT_S - 1;
        let stopped_by = split + WORKER_TIMEOUT_S + window;

        // The scheduler times the silent worker out, and holds it.
        for now in [heard + WORKER_TIMEOUT_S + 1, stopped_by] {
            MockClock::set_time(Duration::from_secs(now));
            scheduler.remove_timedout_workers(now).await?;
            assert_eq!(
                count(&scheduler, &operations, is_executing).await?,
                2,
                "{backend:?}: requeued at {now} while the worker may still run them"
            );
        }
        let held_until = heard + 2 * WORKER_TIMEOUT_S + window;
        assert!(held_until > stopped_by);
        MockClock::set_time(Duration::from_secs(held_until));
        scheduler.remove_timedout_workers(held_until).await?;
        assert_eq!(
            count(&scheduler, &operations, is_queued).await?,
            2,
            "{backend:?}"
        );
    }
    Ok(())
}

/// The worker reconnects before the scheduler has seen its first stream
/// end. The second connection takes over what the first held; the first is
/// closed without a word, and its end, seen later, changes nothing.
#[nativelink_test]
async fn a_second_connection_takes_over_while_the_first_is_live() -> Result<(), Error> {
    for backend in Backend::ALL {
        let Running {
            scheduler,
            rx: mut first,
            operations,
            clients: _clients,
            ..
        } = running_two(backend).await?;

        let (worker, mut second) = keeper(2, &operations, NOW_TIME + 1);
        connect(&scheduler, worker, &mut second).await?;
        assert_eq!(sent(&mut second), vec![], "{backend:?}");
        assert_eq!(
            first.recv().await,
            None,
            "{backend:?}: the first connection closes, told nothing"
        );
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            2,
            "{backend:?}"
        );

        scheduler.worker_disconnected(&worker_id(), 1).await?;
        send_result(&scheduler, &operations[0]).await?;
        send_result(&scheduler, &operations[1]).await?;
        assert_eq!(
            count(&scheduler, &operations, is_completed).await?,
            2,
            "{backend:?}: the first connection's end took the worker's operations"
        );
    }
    Ok(())
}

/// A worker that does not say it keeps its actions stops them with its
/// connection, named or not: it is told nothing is adopted, and its loss
/// requeues what it ran at once, as before.
#[nativelink_test]
async fn a_worker_that_stops_its_actions_with_its_connection_is_requeued_at_once()
-> Result<(), Error> {
    for backend in Backend::ALL {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler { scheduler, .. } = scheduler_on(backend, &spec()).await?;
        let (mut worker, mut rx) = worker_named(WORKER, NOW_TIME);
        worker.id_chosen_by = WorkerIdChosenBy::Worker;
        worker.connection = 1;
        let told = connect(&scheduler, worker, &mut rx).await?;
        assert!(!told.adopts, "{backend:?}");
        assert_eq!(told.adoption_window_s, 0, "{backend:?}");

        let _client = submit(&scheduler, 1).await?;
        let operations = dispatched(&scheduler, &mut rx, 1).await?;
        scheduler.worker_disconnected(&worker_id(), 1).await?;
        assert_eq!(
            count(&scheduler, &operations, is_queued).await?,
            1,
            "{backend:?}"
        );
    }
    Ok(())
}

/// A dispatch can find the worker's connection gone before its end is
/// seen. That is the same loss, and the worker is held the same way: what
/// it runs stays executing, and the action that could not be sent goes
/// back to the queue.
#[nativelink_test]
async fn a_dispatch_that_finds_the_connection_gone_holds_the_worker_too() -> Result<(), Error> {
    for backend in Backend::ALL {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler { scheduler, .. } = scheduler_on(backend, &spec()).await?;
        let (worker, mut rx) = keeper(1, &[], NOW_TIME);
        connect(&scheduler, worker, &mut rx).await?;
        let _running = submit(&scheduler, 1).await?;
        let operations = dispatched(&scheduler, &mut rx, 1).await?;

        drop(rx);
        let unsent = submit(&scheduler, 2).await?;
        // The pass that tries the send fails with it.
        drop(scheduler.do_try_match_for_test().await);
        on_the_mock_clock(
            async {
                while !scheduler.worker_snapshot().await.is_empty() {
                    tokio::task::yield_now().await;
                }
            },
            Duration::from_secs(10),
        )
        .await
        .err_tip(|| "the dispatch was never tried")?;
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            1,
            "{backend:?}: a failed send requeued what the worker runs"
        );
        assert!(
            is_queued(&unsent.as_state().await?.0.stage),
            "{backend:?}: the action that could not be sent is not back in the queue"
        );

        // The end of the stream follows, then the worker.
        scheduler.worker_disconnected(&worker_id(), 1).await?;
        let (worker, mut rx) = keeper(2, &operations, NOW_TIME + 1);
        connect(&scheduler, worker, &mut rx).await?;
        assert_eq!(killed(&sent(&mut rx)), vec![], "{backend:?}");
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            1,
            "{backend:?}"
        );
    }
    Ok(())
}

const MEMORY: &str = "memory_kb";

fn memory(kb: u64) -> PlatformProperties {
    PlatformProperties::new(HashMap::from([(
        MEMORY.to_string(),
        PlatformPropertyValue::Minimum(kb),
    )]))
}

/// The worker under test offering `kb` KiB of memory.
fn keeper_with_memory(
    connection: u64,
    running: &[OperationId],
    now: u64,
    kb: u64,
) -> (Worker, FromScheduler) {
    let (mut worker, rx) = keeper(connection, running, now);
    worker.platform_properties = memory(kb);
    worker.total_platform_properties = memory(kb);
    (worker, rx)
}

/// Queues an action for client `seed` that reserves `kb` KiB of memory.
async fn submit_needing(
    scheduler: &SimpleScheduler,
    seed: u8,
    kb: u64,
) -> Result<Box<dyn ActionStateResult>, Error> {
    let mut action = make_base_action_info(
        UNIX_EPOCH + MockClock::time(),
        DigestInfo::new([seed; 32], 512),
    );
    Arc::make_mut(&mut action)
        .platform_properties
        .insert(MEMORY.to_string(), kb.to_string());
    scheduler
        .add_action(operation(&format!("client-{seed}")), action)
        .await
}

/// A scheduler on `backend` that reserves memory, with the worker under
/// test offering 1,000 KiB and running one action that reserved 400, then
/// losing its connection.
async fn detached_holding_400(
    backend: Backend,
) -> Result<
    (
        Arc<SimpleScheduler>,
        Vec<OperationId>,
        Box<dyn ActionStateResult>,
    ),
    Error,
> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let spec = SimpleSpec {
        supported_platform_properties: Some(HashMap::from([(
            MEMORY.to_string(),
            PropertyType::Minimum,
        )])),
        // Never vetoes here, since no keepalive reports a load; it lets an
        // uploading operation be adopted without its memory.
        live_memory_veto: Some(MEMORY.to_string()),
        ..spec()
    };
    let BackendScheduler { scheduler, .. } = scheduler_on(backend, &spec).await?;
    let (worker, mut rx) = keeper_with_memory(1, &[], NOW_TIME, 1_000);
    connect(&scheduler, worker, &mut rx).await?;
    let client = submit_needing(&scheduler, 9, 400).await?;
    let operations = dispatched(&scheduler, &mut rx, 1).await?;
    scheduler.worker_disconnected(&worker_id(), 1).await?;
    Ok((scheduler, operations, client))
}

/// The worker comes back offering less than the operation it still runs was
/// given: there is no room to charge it. The operation is not kept on a
/// ledger it does not fit; the worker is told to stop it and it is
/// requeued.
#[nativelink_test]
async fn an_operation_that_no_longer_fits_the_worker_is_stopped_and_requeued() -> Result<(), Error>
{
    for backend in Backend::ALL {
        let (scheduler, operations, _client) = detached_holding_400(backend).await?;
        let (worker, mut rx) = keeper_with_memory(2, &operations, NOW_TIME + 1, 300);
        connect(&scheduler, worker, &mut rx).await?;
        assert_eq!(killed(&sent(&mut rx)), operations, "{backend:?}");
        assert_eq!(
            count(&scheduler, &operations, is_queued).await?,
            1,
            "{backend:?}: an operation the worker was told to stop still counts as running on it"
        );
    }
    Ok(())
}

/// An operation the worker reports twice is charged to it once: the room
/// left beside it still takes an action of 500 KiB.
#[nativelink_test]
async fn an_operation_reported_twice_is_charged_once() -> Result<(), Error> {
    for backend in Backend::ALL {
        let (scheduler, operations, _client) = detached_holding_400(backend).await?;
        let twice = [operations[0].clone(), operations[0].clone()];
        let (worker, mut rx) = keeper_with_memory(2, &twice, NOW_TIME + 1, 1_000);
        connect(&scheduler, worker, &mut rx).await?;
        assert_eq!(sent(&mut rx), vec![], "{backend:?}");
        let _second = submit_needing(&scheduler, 10, 500).await?;
        assert_eq!(
            dispatched(&scheduler, &mut rx, 1).await?.len(),
            1,
            "{backend:?}"
        );
    }
    Ok(())
}

/// An adopted operation is charged to the worker's ledger: beside the 400
/// KiB it holds, an action of 700 KiB does not fit the worker's 1,000.
#[nativelink_test]
async fn an_adopted_operation_is_charged_to_the_worker() -> Result<(), Error> {
    for backend in Backend::ALL {
        let (scheduler, operations, _client) = detached_holding_400(backend).await?;
        let (worker, mut rx) = keeper_with_memory(2, &operations, NOW_TIME + 1, 1_000);
        connect(&scheduler, worker, &mut rx).await?;
        let _too_big = submit_needing(&scheduler, 10, 700).await?;
        assert_eq!(
            sent_after_a_pass(&scheduler, &mut rx).await?,
            None,
            "{backend:?}: the adopted operation was not charged"
        );
    }
    Ok(())
}

/// An operation the worker reports uploading, its processes ended, is
/// adopted without its memory: beside its 400 KiB an action of 700 fits the
/// worker's 1,000. Its result then gives back only what it held, so an
/// action of 400 still does not fit beside the 700.
#[nativelink_test]
async fn an_uploading_operation_is_adopted_without_its_memory() -> Result<(), Error> {
    for backend in Backend::ALL {
        let (scheduler, operations, _client) = detached_holding_400(backend).await?;
        let (mut worker, mut rx) = keeper_with_memory(2, &operations, NOW_TIME + 1, 1_000);
        worker.uploading_on_connect.clone_from(&operations);
        connect(&scheduler, worker, &mut rx).await?;
        let _fits = submit_needing(&scheduler, 10, 700).await?;
        assert_eq!(
            dispatched(&scheduler, &mut rx, 1).await?.len(),
            1,
            "{backend:?}: the uploading operation was charged its memory"
        );
        send_result(&scheduler, &operations[0]).await?;
        let _too_big = submit_needing(&scheduler, 11, 400).await?;
        assert_eq!(
            sent_after_a_pass(&scheduler, &mut rx).await?,
            None,
            "{backend:?}: the result gave back memory it no longer held"
        );
    }
    Ok(())
}

/// A dispatch the worker never acknowledged before its connection was lost
/// counts as acknowledged once it reconnects still running it: the
/// acknowledgement sweep must not take back an operation the worker runs.
#[nativelink_test]
async fn an_adopted_dispatch_counts_as_acknowledged() -> Result<(), Error> {
    let spec = SimpleSpec {
        dispatch_ack_timeout_s: 5,
        ..spec()
    };
    for backend in Backend::ALL {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler { scheduler, .. } = scheduler_on(backend, &spec).await?;
        let (worker, mut rx) = keeper(1, &[], NOW_TIME);
        connect(&scheduler, worker, &mut rx).await?;
        let _client = submit(&scheduler, 1).await?;
        let operations = dispatched(&scheduler, &mut rx, 1).await?;
        scheduler.worker_disconnected(&worker_id(), 1).await?;
        let (worker, mut rx) = keeper(2, &operations, NOW_TIME + 1);
        connect(&scheduler, worker, &mut rx).await?;

        let later = NOW_TIME + 10;
        MockClock::set_time(Duration::from_secs(later));
        scheduler
            .worker_keep_alive_received(&worker_id(), later, None)
            .await?;
        assert_eq!(
            count(&scheduler, &operations, is_executing).await?,
            1,
            "{backend:?}: the acknowledgement sweep took back an adopted operation"
        );
    }
    Ok(())
}

/// A scheduler whose state dies with it has nothing to hand on: shutting
/// down requeues and tells the worker to disconnect, as before.
#[nativelink_test]
async fn a_scheduler_that_shares_no_state_requeues_on_shutdown_as_before() -> Result<(), Error> {
    let Running {
        scheduler,
        mut rx,
        operations,
        clients: _clients,
        ..
    } = running_two(Backend::Memory).await?;
    scheduler.shutdown(ShutdownGuard::default()).await;
    assert_eq!(count(&scheduler, &operations, is_queued).await?, 2);
    assert!(sent(&mut rx).contains(&update_for_worker::Update::Disconnect(())));
    Ok(())
}

/// After this process took the lease, a reconnecting worker: what this
/// scheduler holds for it goes through its own hold; what the worker
/// reports is adopted; the rest of what the store has executing on the
/// worker, given it by the leader before, is requeued as it reconnects.
/// One listing serves the reconnects of the next few seconds.
#[nativelink_test]
async fn a_reconnect_requeues_what_another_connection_was_given() -> Result<(), Error> {
    let store = Arc::new(ListedStore::default());
    let registry = Arc::new(WorkerRegistry::new());
    let scheduler = api_scheduler_with(store.clone(), registry.clone());
    let (held, kept, given) = (operation("held"), operation("kept"), operation("given"));
    let elsewhere = operation("elsewhere");
    *store.executing.lock() = HashMap::from([
        (worker_id(), vec![held.clone(), kept.clone(), given.clone()]),
        (WorkerId("other".to_string()), vec![elsewhere]),
    ]);

    // Outside the hold after taking the lease no leader before this one can
    // have given the worker anything, so it costs no listing.
    let (worker, _first) = keeper(1, &[], NOW_TIME);
    scheduler.add_worker(worker).await?;
    assert_eq!(*store.listings.lock(), 0);
    scheduler
        .worker_notify_run_action(worker_id(), held.clone(), plain_action(), NOW_TIME)
        .await?;
    scheduler.worker_disconnected(&worker_id(), 1).await?;
    registry.hold_after_takeover(Duration::from_hours(1));

    let (worker, _second) = keeper(2, core::slice::from_ref(&kept), NOW_TIME + 1);
    scheduler.add_worker(worker).await?;
    assert_eq!(
        store.requeued.lock().clone(),
        vec![given.clone(), held.clone()],
        "the worker's other connection's operation first, then its own hold"
    );
    assert!(
        scheduler
            .running_on_worker(&worker_id(), &kept)
            .await
            .is_some()
    );

    store.requeued.lock().clear();
    let (worker, _third) = keeper(3, &[], NOW_TIME + 2);
    scheduler.add_worker(worker).await?;
    assert_eq!(*store.listings.lock(), 1, "listed again within seconds");
    Ok(())
}

/// Holds that end in the same sweep are requeued worker by worker in a
/// stable order, and each worker's operations in a stable order, not in
/// the order of the maps that hold them.
#[nativelink_test]
async fn holds_that_end_together_are_requeued_in_a_stable_order() -> Result<(), Error> {
    let store = Arc::new(ListedStore::default());
    let scheduler = api_scheduler(store.clone());
    let mut connections = Vec::new();
    for name in ["w5", "w3", "w7", "w1", "w6", "w2", "w8", "w4"] {
        let id = WorkerId(name.to_string());
        let (mut worker, rx) = worker_named(name, NOW_TIME);
        worker.id_chosen_by = WorkerIdChosenBy::Worker;
        worker.connection = 1;
        worker.running_on_connect = Some(Vec::new());
        scheduler.add_worker(worker).await?;
        connections.push(rx);
        let operations = vec![
            operation(&format!("{name}-b")),
            operation(&format!("{name}-a")),
        ];
        for operation_id in &operations {
            scheduler
                .worker_notify_run_action(
                    id.clone(),
                    operation_id.clone(),
                    plain_action(),
                    NOW_TIME,
                )
                .await?;
        }
        store.executing.lock().insert(id.clone(), operations);
        scheduler.worker_disconnected(&id, 1).await?;
    }

    scheduler
        .remove_timedout_workers(NOW_TIME + HELD_FOR_S)
        .await?;
    let expected: Vec<OperationId> = (1..=8)
        .flat_map(|worker| ["a", "b"].map(|op| operation(&format!("w{worker}-{op}"))))
        .collect();
    assert_eq!(store.requeued.lock().clone(), expected);
    // Open until now, so no dispatch above found a connection gone.
    drop(connections);
    Ok(())
}

/// Holds that end together on a leader the store no longer takes changes
/// from stop at the first refusal: it would refuse the rest too.
#[nativelink_test]
async fn holds_that_end_together_stop_at_a_refusal() -> Result<(), Error> {
    let store = Arc::new(ListedStore::default());
    let scheduler = api_scheduler(store.clone());
    let mut connections = Vec::new();
    for name in ["w2", "w1"] {
        let id = WorkerId(name.to_string());
        let (mut worker, rx) = worker_named(name, NOW_TIME);
        worker.id_chosen_by = WorkerIdChosenBy::Worker;
        worker.connection = 1;
        worker.running_on_connect = Some(Vec::new());
        scheduler.add_worker(worker).await?;
        connections.push(rx);
        let operation_id = operation(&format!("{name}-a"));
        scheduler
            .worker_notify_run_action(id.clone(), operation_id.clone(), plain_action(), NOW_TIME)
            .await?;
        store
            .executing
            .lock()
            .insert(id.clone(), vec![operation_id]);
        scheduler.worker_disconnected(&id, 1).await?;
    }

    store.refusing.store(true, Ordering::Relaxed);
    scheduler
        .remove_timedout_workers(NOW_TIME + HELD_FOR_S)
        .await?;
    assert_eq!(store.requeued.lock().clone(), vec![operation("w1-a")]);
    drop(connections);
    Ok(())
}

/// Lists `executing` and says an operation runs on a worker while that
/// listing has it there; records each listing and each requeue, and
/// refuses each requeue as from a deposed leader while `refusing`.
#[derive(Default, MetricsComponent)]
struct ListedStore {
    executing: Mutex<HashMap<WorkerId, Vec<OperationId>>>,
    listings: Mutex<usize>,
    requeued: Mutex<Vec<OperationId>>,
    refusing: AtomicBool,
}

#[async_trait]
impl WorkerStateManager for ListedStore {
    async fn update_operation(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        if matches!(update, UpdateOperationType::UpdateWithDisconnect(_)) {
            self.requeued.lock().push(operation_id.clone());
            if self.refusing.load(Ordering::Relaxed) {
                return Err(not_leader());
            }
            if let Some(operations) = self.executing.lock().get_mut(worker_id) {
                operations.retain(|listed| listed != operation_id);
            }
        }
        Ok(())
    }

    async fn is_executing_on_worker(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        Ok(self
            .executing
            .lock()
            .get(worker_id)
            .is_some_and(|operations| operations.contains(operation_id)))
    }

    async fn executing_action(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
    ) -> Result<Option<(Arc<ActionInfo>, Option<OriginMetadata>, Option<String>)>, Error> {
        Ok(self
            .is_executing_on_worker(operation_id, worker_id)
            .await?
            .then(|| (plain_action().inner, None, None)))
    }

    async fn executing_by_worker(&self) -> Result<HashMap<WorkerId, Vec<OperationId>>, Error> {
        *self.listings.lock() += 1;
        Ok(self.executing.lock().clone())
    }
}

/// A worker scheduler alone, on `store`, with no peers.
fn api_scheduler(store: Arc<dyn WorkerStateManager>) -> Arc<ApiWorkerScheduler> {
    api_scheduler_with(store, Arc::new(WorkerRegistry::new()))
}

fn api_scheduler_with(
    store: Arc<dyn WorkerStateManager>,
    registry: Arc<WorkerRegistry>,
) -> Arc<ApiWorkerScheduler> {
    ApiWorkerScheduler::new(
        store,
        Arc::new(PlatformPropertyManager::new(HashMap::new())),
        WorkerAllocationStrategy::default(),
        None,
        None,
        None,
        None,
        None,
        Arc::new(Notify::new()),
        WORKER_TIMEOUT_S,
        60,
        0,
        registry,
        None,
        None,
    )
}

/// An action as a test dispatches it, with nothing asked of the worker.
fn plain_action() -> ActionInfoWithProps {
    ActionInfoWithProps {
        inner: make_base_action_info(UNIX_EPOCH, DigestInfo::new([1; 32], 1)),
        platform_properties: PlatformProperties::default(),
        origin_metadata: OriginMetadata::default(),
        scheduler_start_execute_event_id: None,
    }
}

/// Says every operation is executing on the worker that asks, once
/// `answer` has a permit for the read, and records each requeue.
#[derive(MetricsComponent)]
struct RacingStore {
    reading: Notify,
    answer: Semaphore,
    requeued: Mutex<Vec<OperationId>>,
}

#[async_trait]
impl WorkerStateManager for RacingStore {
    async fn update_operation(
        &self,
        operation_id: &OperationId,
        _worker_id: &WorkerId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        if matches!(update, UpdateOperationType::UpdateWithDisconnect(_)) {
            self.requeued.lock().push(operation_id.clone());
        }
        Ok(())
    }

    async fn is_executing_on_worker(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        Ok(true)
    }

    async fn executing_action(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<Option<(Arc<ActionInfo>, Option<OriginMetadata>, Option<String>)>, Error> {
        self.reading.notify_one();
        self.answer.acquire().await.expect("never closed").forget();
        Ok(Some((plain_action().inner, None, None)))
    }
}

/// The worker reconnects as its hold ends: the store says the operation is
/// still its own, then the end of the hold requeues it before the
/// reconnect takes it. The reconnect is refused, for the worker to try
/// again; taking the operation would have it run here and wherever the
/// requeue sends it.
#[nativelink_test]
async fn a_reconnect_racing_the_end_of_its_hold_is_refused() -> Result<(), Error> {
    let store = Arc::new(RacingStore {
        reading: Notify::new(),
        answer: Semaphore::new(0),
        requeued: Mutex::new(Vec::new()),
    });
    let scheduler = api_scheduler(store.clone());
    let held = operation("held");
    let (worker, _first) = keeper(1, &[], NOW_TIME);
    scheduler.add_worker(worker).await?;
    scheduler
        .worker_notify_run_action(worker_id(), held.clone(), plain_action(), NOW_TIME)
        .await?;
    scheduler.worker_disconnected(&worker_id(), 1).await?;

    let until = NOW_TIME + HELD_FOR_S;
    let (worker, _second) = keeper(2, core::slice::from_ref(&held), until - 1);
    let connecting = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.add_worker(worker).await }
    });
    store.reading.notified().await;
    scheduler.remove_timedout_workers(until).await?;
    store.answer.add_permits(1);
    let connected = connecting
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    assert_eq!(store.requeued.lock().clone(), vec![held.clone()]);
    assert_eq!(
        connected.map_err(|err| err.code),
        Err(Code::Unavailable),
        "the reconnect took an operation the end of its hold requeued"
    );
    assert!(
        scheduler
            .running_on_worker(&worker_id(), &held)
            .await
            .is_none()
    );
    Ok(())
}

/// Another worker's hold ends while this worker's reconnect reads the
/// store. That requeue touched none of this worker's operations, so the
/// reconnect goes through and takes them.
#[nativelink_test]
async fn another_workers_hold_ending_does_not_refuse_a_reconnect() -> Result<(), Error> {
    let store = Arc::new(RacingStore {
        reading: Notify::new(),
        answer: Semaphore::new(0),
        requeued: Mutex::new(Vec::new()),
    });
    let scheduler = api_scheduler(store.clone());
    let (other_id, others) = (WorkerId("other".to_string()), operation("others"));
    let (mut other, _other_rx) = worker_named("other", NOW_TIME);
    other.id_chosen_by = WorkerIdChosenBy::Worker;
    other.connection = 1;
    other.running_on_connect = Some(Vec::new());
    scheduler.add_worker(other).await?;
    scheduler
        .worker_notify_run_action(other_id.clone(), others.clone(), plain_action(), NOW_TIME)
        .await?;
    scheduler.worker_disconnected(&other_id, 1).await?;

    // This worker is held a little longer than the other.
    let ours = operation("ours");
    let (worker, _first) = keeper(1, &[], NOW_TIME + 5);
    scheduler.add_worker(worker).await?;
    scheduler
        .worker_notify_run_action(worker_id(), ours.clone(), plain_action(), NOW_TIME + 5)
        .await?;
    scheduler.worker_disconnected(&worker_id(), 1).await?;

    let (worker, _second) = keeper(2, core::slice::from_ref(&ours), NOW_TIME + 6);
    let connecting = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.add_worker(worker).await }
    });
    store.reading.notified().await;
    scheduler
        .remove_timedout_workers(NOW_TIME + HELD_FOR_S)
        .await?;
    assert_eq!(store.requeued.lock().clone(), vec![others]);
    store.answer.add_permits(1);
    connecting
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?
        .err_tip(|| "the reconnect was refused for another worker's hold")?;
    assert!(
        scheduler
            .running_on_worker(&worker_id(), &ours)
            .await
            .is_some()
    );
    Ok(())
}

/// Says an operation is executing on whichever worker asks while
/// `executing` is set, for a client named `someone`.
#[derive(Default, MetricsComponent)]
struct ToggledStore {
    executing: AtomicBool,
}

#[async_trait]
impl WorkerStateManager for ToggledStore {
    async fn update_operation(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
        _update: UpdateOperationType,
    ) -> Result<(), Error> {
        Ok(())
    }

    async fn is_executing_on_worker(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        Ok(self.executing.load(Ordering::Acquire))
    }

    async fn executing_action(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<Option<(Arc<ActionInfo>, Option<OriginMetadata>, Option<String>)>, Error> {
        let origin = OriginMetadata {
            identity: "someone".to_string(),
            bazel_metadata: None,
        };
        Ok(self
            .executing
            .load(Ordering::Acquire)
            .then(|| (plain_action().inner, Some(origin), None)))
    }
}

/// The store had the operation elsewhere for a moment, and the worker was
/// told to stop it; then it was the worker's again when the worker
/// reconnected still running it. The kill asked for before is not held
/// against the new connection, which would evict the worker for never
/// acknowledging it.
#[nativelink_test]
async fn a_kill_asked_for_before_the_connection_was_lost_is_not_held_against_it()
-> Result<(), Error> {
    let store = Arc::new(ToggledStore::default());
    store.executing.store(true, Ordering::Release);
    let scheduler = api_scheduler(store.clone());
    let back = operation("revoked-then-back");
    let (worker, _first) = keeper(1, &[], NOW_TIME);
    scheduler.add_worker(worker).await?;
    scheduler
        .worker_notify_run_action(worker_id(), back.clone(), plain_action(), NOW_TIME)
        .await?;
    store.executing.store(false, Ordering::Release);
    scheduler.kill_revoked_operations().await?;
    store.executing.store(true, Ordering::Release);
    scheduler.worker_disconnected(&worker_id(), 1).await?;
    let (worker, _second) = keeper(2, core::slice::from_ref(&back), NOW_TIME + 1);
    scheduler.add_worker(worker).await?;

    // Past the time a kill must be acknowledged in.
    let later = NOW_TIME + 62;
    scheduler
        .worker_keep_alive_received(&worker_id(), later, None)
        .await?;
    scheduler.remove_timedout_workers(later).await?;
    assert!(
        scheduler
            .running_on_worker(&worker_id(), &back)
            .await
            .is_some(),
        "the worker was evicted for an earlier connection's kill"
    );
    Ok(())
}

/// An operation another replica dispatched, rebuilt here as the worker
/// reconnects, keeps who asked for it: the attempts and usage reported for
/// it name that client.
#[nativelink_test]
async fn an_operation_adopted_from_another_replica_keeps_who_asked_for_it() -> Result<(), Error> {
    let store = Arc::new(ToggledStore::default());
    store.executing.store(true, Ordering::Release);
    let scheduler = api_scheduler(store);
    let elsewhere = operation("dispatched-elsewhere");
    let (worker, _rx) = keeper(1, core::slice::from_ref(&elsewhere), NOW_TIME);
    scheduler.add_worker(worker).await?;
    assert_eq!(
        scheduler
            .running_action_info(&worker_id(), &elsewhere)
            .await
            .map(|action| action.origin_metadata.identity),
        Some("someone".to_string())
    );
    Ok(())
}

/// Says an operation is the worker's only once `answer` has a permit, as a
/// store that is slow to answer does.
#[derive(MetricsComponent)]
struct SlowStore {
    reading: Notify,
    answer: Semaphore,
}

#[async_trait]
impl WorkerStateManager for SlowStore {
    async fn update_operation(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
        _update: UpdateOperationType,
    ) -> Result<(), Error> {
        Ok(())
    }

    async fn is_executing_on_worker(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        Ok(true)
    }

    async fn executing_action(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<Option<(Arc<ActionInfo>, Option<OriginMetadata>, Option<String>)>, Error> {
        self.reading.notify_one();
        self.answer.acquire().await.expect("never closed").forget();
        Ok(Some((plain_action().inner, None, None)))
    }
}

/// The store reads that decide what a reconnecting worker keeps are made
/// before the scheduler's lock is taken: a slow store holds up that one
/// connection and nothing else.
#[nativelink_test]
async fn adoption_reads_the_store_outside_the_worker_lock() -> Result<(), Error> {
    let store = Arc::new(SlowStore {
        reading: Notify::new(),
        answer: Semaphore::new(0),
    });
    let scheduler = api_scheduler(store.clone());
    let kept = operation("kept");
    let (worker, _rx) = keeper(1, core::slice::from_ref(&kept), NOW_TIME);
    let connecting = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.add_worker(worker).await }
    });
    store.reading.notified().await;

    let (other, _other_rx) = worker_named("other", NOW_TIME);
    on_the_mock_clock(scheduler.add_worker(other), Duration::from_secs(10))
        .await
        .err_tip(|| "the store read holds the lock")??;

    store.answer.add_permits(1);
    connecting
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))??;
    assert!(
        scheduler
            .running_on_worker(&worker_id(), &kept)
            .await
            .is_some()
    );
    Ok(())
}

/// A journal two schedulers share, as a leader and its successor do
/// through the store: what one writes, the other replays when it takes
/// over.
#[derive(Debug, Default)]
struct SharedJournal(Mutex<Vec<String>>);

#[async_trait]
impl JournalSink for SharedJournal {
    fn push(&self, lines: Vec<String>) -> u64 {
        let mut kept = self.0.lock();
        kept.extend(lines);
        kept.len() as u64
    }

    async fn durable(&self, _ticket: u64) -> Result<(), Error> {
        Ok(())
    }

    async fn read(&self) -> Result<Replayed, Error> {
        let mut replayed = Replayed::default();
        for line in self.0.lock().iter() {
            replayed.apply(line);
        }
        Ok(replayed)
    }

    fn begin(&self, _source: Arc<dyn SnapshotSource>) {}
}

/// A scheduler that takes over `journal`, publishing its origin events to
/// `events`.
async fn replica(
    journal: &Arc<SharedJournal>,
    events: mpsc::Sender<OriginEvent>,
) -> Result<Arc<SimpleScheduler>, Error> {
    let spec = spec();
    let task_change_notify = Arc::new(Notify::new());
    let now: fn() -> MockInstantWrapped = MockInstantWrapped::default;
    let db = MemoryAwaitedActionDb::new_with_journal(
        &EvictionPolicy {
            max_seconds: spec.retain_completed_for_s,
            ..Default::default()
        },
        task_change_notify.clone(),
        now,
        OperationIdFn::default(),
        Some(journal.clone()),
    );
    db.take_over().await?;
    let (scheduler, _) = SimpleScheduler::new_with_callback(
        &spec,
        db,
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        Some(events),
    );
    Ok(scheduler)
}

/// The next origin event that ends an attempt, and its parent's id.
async fn next_attempt_end(
    events: &mut mpsc::Receiver<OriginEvent>,
) -> (ActionAttemptEnded, String) {
    loop {
        let event = on_the_mock_clock(events.recv(), Duration::from_secs(10))
            .await
            .flatten()
            .expect("an attempt's end is published");
        if let Some(event::Event::Response(ResponseEvent {
            event: Some(response_event::Event::ActionAttemptEnded(ended)),
        })) = event.event.and_then(|event| event.event)
        {
            return (ended, event.parent_event_id);
        }
    }
}

/// A worker running an attempt reconnects to the scheduler that took over
/// from the one that started it. The attempt's end, published by the new
/// leader, names the start event the old leader published, as the ends of
/// an attempt that never saw a failover do.
#[nativelink_test]
async fn an_attempt_adopted_after_a_failover_ends_under_its_start_event() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let journal = Arc::new(SharedJournal::default());
    let (events_tx, mut leader_events) = mpsc::channel(64);
    let leader = replica(&journal, events_tx).await?;
    let (worker, mut rx) = keeper(1, &[], NOW_TIME);
    connect(&leader, worker, &mut rx).await?;
    let _client = submit(&leader, 1).await?;
    let operation_id = dispatched(&leader, &mut rx, 1).await?.remove(0);
    let start_event_id = loop {
        let event = leader_events.recv().await.expect("the start is published");
        if matches!(
            event.event.as_ref().and_then(|event| event.event.as_ref()),
            Some(event::Event::Request(RequestEvent {
                event: Some(request_event::Event::SchedulerStartExecute(_)),
            }))
        ) {
            break event.event_id;
        }
    };

    let (events_tx, mut successor_events) = mpsc::channel(64);
    let successor = replica(&journal, events_tx).await?;
    let (worker, mut rx) = keeper(2, core::slice::from_ref(&operation_id), NOW_TIME + 1);
    connect(&successor, worker, &mut rx).await?;
    successor
        .update_action(
            &worker_id(),
            &operation_id,
            UpdateOperationType::UpdateWithError(make_err!(
                Code::DeadlineExceeded,
                "ran past its deadline"
            )),
        )
        .await?;
    let (ended, parent_event_id) = next_attempt_end(&mut successor_events).await;
    assert_eq!(ended.operation_id, operation_id.to_string());
    assert_eq!(parent_event_id, start_event_id);
    Ok(())
}

/// A lease no one else contends for, as each side of a partition that cut
/// the store's primary off with the leader sees its own primary.
struct Uncontended;

#[async_trait]
impl LeaderLease for Uncontended {
    async fn acquire(
        &self,
        token: &str,
        _ttl: Duration,
        _admin_address: &str,
        _confirm_within: Duration,
    ) -> Result<LeaseAnswer, Error> {
        Ok(LeaseAnswer {
            value: token.to_string(),
            ours: true,
            replicas: 1,
        })
    }

    async fn renew(
        &self,
        _value: &str,
        _ttl: Duration,
        _confirm_within: Duration,
    ) -> Result<Option<i64>, Error> {
        Ok(Some(1))
    }

    async fn release(&self, _value: &str) -> Result<(), Error> {
        Ok(())
    }
}

const CLIENT_TIMEOUT_S: u64 = 60;

/// A scheduler that takes the lease on `journal` and leads, having
/// replayed what is there, with the client timeout and record retention
/// at their defaults.
async fn leading_on(journal: &Arc<SharedJournal>) -> Result<Arc<SimpleScheduler>, Error> {
    let spec = SimpleSpec {
        worker_timeout_s: WORKER_TIMEOUT_S,
        client_action_timeout_s: CLIENT_TIMEOUT_S,
        retain_completed_for_s: 60,
        ..Default::default()
    };
    let task_change_notify = Arc::new(Notify::new());
    let now: fn() -> MockInstantWrapped = MockInstantWrapped::default;
    let db = MemoryAwaitedActionDb::new_with_journal(
        &EvictionPolicy {
            max_seconds: spec.retain_completed_for_s,
            ..Default::default()
        },
        task_change_notify.clone(),
        now,
        OperationIdFn::default(),
        Some(journal.clone()),
    )
    .with_leader_lease(
        Leadership::shared(),
        Arc::new(Uncontended),
        LeaseTiming::for_worker_timeout(WORKER_TIMEOUT).hold,
    );
    let (scheduler, _) = SimpleScheduler::new_with_callback(
        &spec,
        db,
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    let mut roles = scheduler.leadership().watch_role();
    on_the_mock_clock(
        roles.wait_for(|role| *role == Role::Leader),
        Duration::from_secs(1),
    )
    .await
    .ok_or_else(|| make_err!(Code::DeadlineExceeded, "never led"))?
    .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    Ok(scheduler)
}

fn now_s() -> u64 {
    MockClock::time().as_secs()
}

/// Lets `seconds` pass second by second, `workers` heartbeating and the
/// wheel firing what came due.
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

/// The stage a client that comes back to `scheduler` finds its operation in.
async fn asked_late(scheduler: &SimpleScheduler, client: &str) -> Result<ActionStage, Error> {
    let found = scheduler
        .filter_operations(OperationFilter {
            client_operation_id: Some(operation(client)),
            ..Default::default()
        })
        .await?
        .next()
        .await
        .err_tip(|| format!("{client} came back to nothing"))?;
    Ok(found.as_state().await?.0.stage.clone())
}

/// A new leader takes over while the clients are still on the last one,
/// as across a partition. Past the client timeout and the retention of
/// client entries, what it adopted is kept for them: a running action is
/// not stopped, a client that asks late finds its operation, and a queued
/// one is not run, as its client may have its result already. Once the
/// takeover hold ends, what no client came back to is retired.
#[nativelink_test]
async fn a_new_leader_keeps_what_it_adopted_for_absent_clients_until_its_hold_ends()
-> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let journal = Arc::new(SharedJournal::default());
    let last = leading_on(&journal).await?;
    let (worker, mut rx) = keeper(1, &[], now_s());
    connect(&last, worker, &mut rx).await?;
    // Never polled here: their clients stay on the last leader.
    let _running_for = [submit(&last, 1).await?, submit(&last, 2).await?];
    let running = dispatched(&last, &mut rx, 2).await?;
    let _queued_for = submit(&last, 3).await?;

    let next = leading_on(&journal).await?;
    last.leadership().stop();
    let (worker, mut rx) = keeper(2, &running, now_s());
    connect(&next, worker, &mut rx).await?;
    pass(&next, &[&worker_id()], CLIENT_TIMEOUT_S + 1).await?;
    assert_eq!(killed(&sent(&mut rx)), Vec::<OperationId>::new());
    assert_eq!(asked_late(&next, "client-1").await?, ActionStage::Executing);
    let idle = WorkerId("pool-1-0193a1f2".to_string());
    let (worker, mut idle_rx) = worker_named(&idle.0, now_s());
    connect(&next, worker, &mut idle_rx).await?;
    assert_eq!(sent_after_a_pass(&next, &mut idle_rx).await?, None);
    assert_eq!(asked_late(&next, "client-3").await?, ActionStage::Queued);

    let hold = LeaseTiming::for_worker_timeout(WORKER_TIMEOUT)
        .hold
        .as_secs();
    pass(&next, &[&worker_id(), &idle], hold - CLIENT_TIMEOUT_S).await?;
    assert_eq!(
        killed(&sent(&mut rx)).len(),
        1,
        "the action no client came back to runs on"
    );
    Ok(())
}

/// A deposed leader dispatched an operation after the next leader replayed
/// it as queued, as across a partition. The worker running it reconnects
/// to the next leader and keeps it: it is not told to stop it and the
/// operation is not run a second time.
#[nativelink_test]
async fn a_worker_keeps_what_a_deposed_leader_dispatched_after_the_takeover() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let journal = Arc::new(SharedJournal::default());
    let last = leading_on(&journal).await?;
    let _client = submit(&last, 1).await?;
    let next = leading_on(&journal).await?;
    let (worker, mut rx) = keeper(1, &[], now_s());
    connect(&last, worker, &mut rx).await?;
    let running = dispatched(&last, &mut rx, 1).await?;
    last.leadership().stop();

    let (worker, mut rx) = keeper(2, &running, now_s());
    connect(&next, worker, &mut rx).await?;
    assert_eq!(killed(&sent(&mut rx)), Vec::<OperationId>::new());
    assert_eq!(stage(&next, &running[0]).await?, ActionStage::Executing);
    let (idle, mut idle_rx) = worker_named("pool-1-0193a1f2", now_s());
    connect(&next, idle, &mut idle_rx).await?;
    assert_eq!(sent_after_a_pass(&next, &mut idle_rx).await?, None);
    Ok(())
}
