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

//! What a worker event changes is changed under the worker lock, and its
//! journal batch is waited for after the lock is let go: a store that does
//! not answer holds up that event's own caller, once, and nobody else.

use core::time::Duration;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::future::BoxFuture;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_config::stores::{EvictionPolicy, RedisSpec};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_redis_tester::{FakeRedisBackend, Fault};
use nativelink_scheduler::journal::{Journal, JournalSleep};
use nativelink_scheduler::leader_lease::LeaseTiming;
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager};
use nativelink_util::action_messages::{OperationId, WorkerId};
use nativelink_util::background_spawn;
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::{InstantWrapper, MockInstantWrapped};
use nativelink_util::leadership::Leadership;
use nativelink_util::operation_state_manager::{ActionStateResult, ClientStateManager};
use nativelink_util::platform_properties::PlatformProperties;
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::store_trait::SchedulerStore;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use utils::scheduler_utils::{make_base_action_info, on_the_mock_clock};

mod utils {
    pub(crate) mod scheduler_utils;
}

type Fake = FakeRedisBackend<RedisSubscriptionManager>;
type Db = MemoryAwaitedActionDb<MockInstantWrapped, fn() -> MockInstantWrapped>;

const LEASE: &str = "pod-a/1 1 10.0.0.5:9090";
const WORKER_TIMEOUT_S: u64 = 5;
/// The journal's reply bound at that worker timeout: the longest any one
/// change waits for a batch that does not land.
const REPLY_BOUND: Duration = Duration::from_secs(1);
const ACTIONS: u8 = 5;
/// The scheduler's clock and the workers' timestamps start here.
const START_S: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Memory,
    Journaled,
}

const BACKENDS: [Backend; 2] = [Backend::Memory, Backend::Journaled];

fn eviction() -> EvictionPolicy {
    EvictionPolicy {
        max_seconds: 100_000,
        ..Default::default()
    }
}

/// A memory db journaled to `fake`, leading under a lease that does not end.
async fn journaled(fake: &Fake) -> Result<Db, Error> {
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        ..Default::default()
    })
    .await?;
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    fake.set_string("sl_", LEASE);
    assert!(leadership.extend(
        &Arc::from(LEASE),
        leadership.gate(),
        Instant::now() + Duration::from_hours(1)
    ));
    let sleep: JournalSleep =
        Arc::new(|duration| Box::pin(MockInstantWrapped::default().sleep(duration)));
    let journal = Journal::new(
        store,
        Some(leadership),
        LeaseTiming::for_worker_timeout(Duration::from_secs(WORKER_TIMEOUT_S)),
        sleep,
    );
    let db: Db = MemoryAwaitedActionDb::new_with_journal(
        &eviction(),
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationIdFn::default(),
        Some(journal),
    );
    db.take_over().await?;
    Ok(db)
}

fn worker(name: &str, tx: mpsc::Sender<UpdateForWorker>, max_inflight: u64) -> Worker {
    Worker::new(
        WorkerId(name.to_string()),
        PlatformProperties::default(),
        tx,
        START_S,
        max_inflight,
    )
}

/// A scheduler on `backend` with a worker, `busy`, running `ACTIONS`
/// actions it has not acknowledged, and a second worker, `idle`.
struct Running {
    scheduler: Arc<SimpleScheduler>,
    workers: Arc<dyn WorkerScheduler>,
    fake: Option<Fake>,
    _busy_rx: mpsc::Receiver<UpdateForWorker>,
    _idle_rx: mpsc::Receiver<UpdateForWorker>,
    operations: Vec<OperationId>,
    _listeners: Vec<Box<dyn ActionStateResult>>,
}

const BUSY: &str = "busy";
const IDLE: &str = "idle";

fn busy() -> WorkerId {
    WorkerId(BUSY.to_string())
}

fn idle() -> WorkerId {
    WorkerId(IDLE.to_string())
}

async fn running(backend: Backend, keeps_actions: bool) -> Result<Running, Error> {
    MockClock::set_time(Duration::from_secs(START_S));
    let spec = SimpleSpec {
        worker_timeout_s: WORKER_TIMEOUT_S,
        dispatch_ack_timeout_s: 30,
        client_action_timeout_s: 100_000,
        retain_completed_for_s: 100_000,
        ..Default::default()
    };
    let notify = Arc::new(Notify::new());
    let (fake, db) = match backend {
        Backend::Memory => (
            None,
            Db::new_with_journal(
                &eviction(),
                notify.clone(),
                MockInstantWrapped::default,
                OperationIdFn::default(),
                None,
            ),
        ),
        Backend::Journaled => {
            let fake = Fake::new();
            fake.set_clock(MockClock::time);
            let db = journaled(&fake).await?;
            (Some(fake), db)
        }
    };
    let (scheduler, workers) = SimpleScheduler::new_with_callback(
        &spec,
        db,
        || async move {},
        notify,
        MockInstantWrapped::default,
        None,
    );
    let mut listeners = Vec::new();
    for action in 1..=ACTIONS {
        listeners.push(
            scheduler
                .add_action(
                    OperationId::from(format!("client-{action}")),
                    make_base_action_info(
                        UNIX_EPOCH + Duration::from_secs(u64::from(action)),
                        DigestInfo::new([action; 32], 1),
                    ),
                )
                .await?,
        );
    }
    let (tx, mut busy_rx) = mpsc::channel(64);
    let mut busy = worker(BUSY, tx, u64::from(ACTIONS));
    if keeps_actions {
        busy.running_on_connect = Some(Vec::new());
    }
    workers.add_worker(busy).await?;
    scheduler.do_try_match_for_test().await?;
    let mut operations = Vec::new();
    while operations.len() < usize::from(ACTIONS) {
        match busy_rx.recv().await.and_then(|message| message.update) {
            Some(update_for_worker::Update::StartAction(start)) => {
                operations.push(OperationId::from(start.operation_id.as_str()));
            }
            Some(_) => {}
            None => panic!("the busy worker's channel closed"),
        }
    }
    let (tx, idle_rx) = mpsc::channel(64);
    workers.add_worker(worker(IDLE, tx, 1)).await?;
    Ok(Running {
        scheduler,
        workers,
        fake,
        _busy_rx: busy_rx,
        _idle_rx: idle_rx,
        operations,
        _listeners: listeners,
    })
}

/// Holds every journal append from now on, as a store that does not
/// answer does.
fn hold_appends(fake: Option<&Fake>) {
    if let Some(fake) = fake {
        fake.fail_commands(
            "EVALSHA",
            Some("sj_"),
            Fault::Held(Duration::from_hours(1)),
            None,
        );
    }
}

async fn until(done: impl Fn() -> bool) {
    while !done() {
        tokio::task::yield_now().await;
    }
}

fn appends(fake: &Fake) -> u64 {
    fake.command_counts().get("EVALSHA").copied().unwrap_or(0)
}

/// Resolves once what is spawned after this is called waits for its
/// journal batch: the batch reached the store, which holds it. Without a
/// journal, once it has run.
fn sending(fake: Option<&Fake>) -> impl Future<Output = ()> + '_ {
    let before = fake.map(appends);
    async move {
        let (Some(fake), Some(before)) = (fake, before) else {
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            return;
        };
        assert!(
            on_the_mock_clock(until(|| appends(fake) > before), REPLY_BOUND / 4)
                .await
                .is_some(),
            "no batch reached the store"
        );
    }
}

type Event =
    Box<dyn FnOnce(Arc<dyn WorkerScheduler>) -> BoxFuture<'static, Result<(), Error>> + Send>;

/// Runs `event` with every journal append held. The idle worker's keepalive
/// and a listing of the workers, which take the worker lock, finish
/// meanwhile. On the journal the event answers only once its batch lands
/// or the reply bound passes, and within one bound, not one a change.
async fn holds_up_only_itself(backend: Backend, running: &Running, event: Event) {
    hold_appends(running.fake.as_ref());
    let sent = sending(running.fake.as_ref());
    let task = background_spawn!("worker_lock_test", event(running.workers.clone()));
    sent.await;
    let probe = async {
        running
            .workers
            .worker_keep_alive_received(&idle(), START_S + 1, None)
            .await?;
        drop(running.workers.worker_snapshot().await);
        Ok::<(), Error>(())
    };
    assert!(
        on_the_mock_clock(probe, REPLY_BOUND / 2).await.is_some(),
        "{backend:?}: another worker waited for the event's journal batch"
    );
    if backend == Backend::Journaled {
        assert!(
            !task.is_finished(),
            "{backend:?}: the event answered before its batch landed"
        );
    }
    let answered = on_the_mock_clock(task, REPLY_BOUND * 2)
        .await
        .unwrap_or_else(|| panic!("{backend:?}: the event waited for its changes one by one"));
    answered
        .expect("the event's task")
        .expect("the event succeeds");
}

#[nativelink_test]
async fn removing_a_worker_holds_up_only_itself() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, false).await?;
        holds_up_only_itself(
            backend,
            &running,
            Box::new(|workers| Box::pin(async move { workers.remove_worker(&busy()).await })),
        )
        .await;
    }
    Ok(())
}

#[nativelink_test]
async fn a_lost_connection_holds_up_only_itself() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, false).await?;
        holds_up_only_itself(
            backend,
            &running,
            Box::new(|workers| {
                Box::pin(async move { workers.worker_disconnected(&busy(), 0).await })
            }),
        )
        .await;
    }
    Ok(())
}

#[nativelink_test]
async fn a_timed_out_worker_holds_up_only_itself() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, false).await?;
        let now = START_S + WORKER_TIMEOUT_S + 1;
        running
            .workers
            .worker_keep_alive_received(&idle(), now, None)
            .await?;
        holds_up_only_itself(
            backend,
            &running,
            Box::new(move |workers| {
                Box::pin(async move { workers.remove_timedout_workers(now).await })
            }),
        )
        .await;
        assert!(
            running
                .workers
                .worker_snapshot()
                .await
                .iter()
                .all(|worker| worker.id != BUSY),
            "{backend:?}: the silent worker was not removed"
        );
    }
    Ok(())
}

#[nativelink_test]
async fn a_hold_that_ran_out_holds_up_only_itself() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, true).await?;
        // Held for it to reconnect, then the hold runs out.
        running.workers.worker_disconnected(&busy(), 0).await?;
        let past_the_hold = START_S + 10 * WORKER_TIMEOUT_S + 60;
        running
            .workers
            .worker_keep_alive_received(&idle(), past_the_hold, None)
            .await?;
        holds_up_only_itself(
            backend,
            &running,
            Box::new(move |workers| {
                Box::pin(async move { workers.remove_timedout_workers(past_the_hold).await })
            }),
        )
        .await;
    }
    Ok(())
}

/// Holds that run out together are requeued in one batch under the worker
/// lock, waited for once, not once a worker.
#[nativelink_test]
async fn holds_that_ran_out_together_hold_up_only_themselves() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, true).await?;
        running.workers.worker_disconnected(&busy(), 0).await?;
        // Two more that keep their actions, each given one and then held.
        running.workers.remove_worker(&idle()).await?;
        let mut listeners = Vec::new();
        for n in 1..=2 {
            let action = ACTIONS + n;
            listeners.push(
                running
                    .scheduler
                    .add_action(
                        OperationId::from(format!("client-{action}")),
                        make_base_action_info(
                            UNIX_EPOCH + Duration::from_secs(u64::from(action)),
                            DigestInfo::new([action; 32], 1),
                        ),
                    )
                    .await?,
            );
            let (tx, mut rx) = mpsc::channel(64);
            let mut keeper = worker(&format!("keeper-{n}"), tx, 1);
            keeper.running_on_connect = Some(Vec::new());
            running.workers.add_worker(keeper).await?;
            running.scheduler.do_try_match_for_test().await?;
            loop {
                match rx.recv().await.and_then(|message| message.update) {
                    Some(update_for_worker::Update::StartAction(_)) => break,
                    Some(_) => {}
                    None => panic!("keeper-{n}'s channel closed"),
                }
            }
            running
                .workers
                .worker_disconnected(&WorkerId(format!("keeper-{n}")), 0)
                .await?;
        }
        let (tx, _idle_rx) = mpsc::channel(64);
        running.workers.add_worker(worker(IDLE, tx, 1)).await?;
        let past_the_hold = START_S + 10 * WORKER_TIMEOUT_S + 60;
        running
            .workers
            .worker_keep_alive_received(&idle(), past_the_hold, None)
            .await?;
        holds_up_only_itself(
            backend,
            &running,
            Box::new(move |workers| {
                Box::pin(async move { workers.remove_timedout_workers(past_the_hold).await })
            }),
        )
        .await;
        drop(listeners);
    }
    Ok(())
}

#[nativelink_test]
async fn a_declined_dispatch_holds_up_only_itself() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, false).await?;
        let operation = running.operations[0].clone();
        holds_up_only_itself(
            backend,
            &running,
            Box::new(move |workers| {
                Box::pin(async move {
                    workers
                        .worker_dispatch_declined(&busy(), 0, &operation, "load".to_string(), None)
                        .await
                })
            }),
        )
        .await;
    }
    Ok(())
}

#[nativelink_test]
async fn unacknowledged_dispatches_hold_up_only_their_keepalive() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, false).await?;
        holds_up_only_itself(
            backend,
            &running,
            Box::new(|workers| {
                Box::pin(async move {
                    workers
                        .worker_keep_alive_received(&busy(), START_S + 31, None)
                        .await
                })
            }),
        )
        .await;
    }
    Ok(())
}

#[nativelink_test]
async fn unreported_operations_hold_up_only_their_report() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, false).await?;
        for operation in &running.operations {
            running
                .workers
                .worker_dispatch_accepted(&busy(), operation)
                .await?;
        }
        // Left out once is not yet lost.
        running
            .workers
            .worker_running_operations_reported(&busy(), 0, Vec::new())
            .await?;
        holds_up_only_itself(
            backend,
            &running,
            Box::new(|workers| {
                Box::pin(async move {
                    workers
                        .worker_running_operations_reported(&busy(), 0, Vec::new())
                        .await
                })
            }),
        )
        .await;
    }
    Ok(())
}

#[nativelink_test]
async fn a_reconnect_holds_up_only_itself() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, false).await?;
        let (tx, rx) = mpsc::channel(64);
        let mut again = worker(BUSY, tx, u64::from(ACTIONS));
        again.connection = 1;
        holds_up_only_itself(
            backend,
            &running,
            Box::new(move |workers| Box::pin(async move { workers.add_worker(again).await })),
        )
        .await;
        drop(rx);
    }
    Ok(())
}

#[nativelink_test]
async fn a_shutdown_waits_for_its_journal_once() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, false).await?;
        hold_appends(running.fake.as_ref());
        let sent = sending(running.fake.as_ref());
        let workers = running.workers.clone();
        let task = background_spawn!("worker_lock_test", async move {
            workers.shutdown(ShutdownGuard::default()).await;
        });
        sent.await;
        assert!(
            on_the_mock_clock(running.workers.worker_snapshot(), REPLY_BOUND / 2)
                .await
                .is_some(),
            "{backend:?}: a listing of the workers waited for the shutdown's journal batch"
        );
        assert!(
            on_the_mock_clock(task, REPLY_BOUND * 2).await.is_some(),
            "{backend:?}: the shutdown waited for its changes one by one"
        );
    }
    Ok(())
}

/// A dispatch inside a matching pass that finds the worker's channel full
/// requeues the action; that change joins the pass's batch, and the pass
/// waits once for both.
#[nativelink_test]
async fn a_requeue_inside_a_pass_adds_no_wait_of_its_own() -> Result<(), Error> {
    for backend in BACKENDS {
        let running = running(backend, false).await?;
        running.workers.remove_worker(&idle()).await?;
        // A worker whose channel is full: its connection result is unread.
        let (tx, full_rx) = mpsc::channel(1);
        running
            .workers
            .add_worker(worker("full", tx, u64::from(ACTIONS)))
            .await?;
        // Queued again, with the busy worker paused.
        running
            .workers
            .worker_dispatch_declined(&busy(), 0, &running.operations[0], "load".to_string(), None)
            .await?;
        hold_appends(running.fake.as_ref());
        let scheduler = running.scheduler.clone();
        let pass = background_spawn!("worker_lock_test", async move {
            scheduler.do_try_match_for_test().await
        });
        assert!(
            on_the_mock_clock(pass, REPLY_BOUND + REPLY_BOUND / 2)
                .await
                .is_some(),
            "{backend:?}: the pass waited for the requeue on its own"
        );
        assert_eq!(
            full_rx.len(),
            1,
            "{backend:?}: the full worker was sent more than its connection result"
        );
    }
    Ok(())
}
