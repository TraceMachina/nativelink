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

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{PropertyType, ReservationHoldSpec, SimpleSpec};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, WorkerLoad, update_for_worker,
};
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{
    ActionResult, ActionStage, ActionUniqueQualifier, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, UpdateOperationType,
};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use pretty_assertions::assert_eq;
use tokio::sync::{Notify, mpsc};
use utils::scheduler_utils::{Backend, BackendScheduler, make_base_action_info, scheduler_on};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10000;
const HOLD_AFTER_S: u64 = 30;
const MAX_HOLD_S: u64 = 300;
/// Each worker advertises this much memory and runs up to four actions.
const WORKER_KB: u64 = 100_000;
const SMALL_KB: u64 = 10_000;
/// Fits a worker only when nothing else runs on it: beside one small
/// action there is room for it once that one finishes, beside two there
/// is not until both have.
const LARGE_KB: u64 = 95_000;

/// The client listeners of the queued actions, kept so that dropping one
/// does not drop its action.
type Listeners = Vec<Box<dyn ActionStateResult>>;

#[derive(Clone, Copy)]
struct Options {
    max_held_workers: usize,
    live_memory_veto: bool,
    client_action_timeout_s: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_held_workers: 0,
            live_memory_veto: false,
            // The clock jumps past a hold here, and no client polls
            // meanwhile; neither the client timeout nor the backend's
            // retention window may retire a queued action over the jump.
            client_action_timeout_s: 100_000,
        }
    }
}

fn hold_spec(options: Options) -> SimpleSpec {
    SimpleSpec {
        supported_platform_properties: Some(HashMap::from([(
            "memory_kb".to_string(),
            PropertyType::Minimum,
        )])),
        reservation_hold: Some(ReservationHoldSpec {
            hold_after_s: HOLD_AFTER_S,
            max_hold_s: MAX_HOLD_S,
            max_held_workers: options.max_held_workers,
        }),
        live_memory_veto: options.live_memory_veto.then(|| "memory_kb".to_string()),
        client_action_timeout_s: options.client_action_timeout_s,
        retain_completed_for_s: 100_000,
        // No worker sends a keepalive while the clock jumps.
        worker_timeout_s: 100_000,
        ..SimpleSpec::default()
    }
}

fn make_scheduler(options: Options) -> Arc<SimpleScheduler> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let spec = hold_spec(options);
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &spec,
        memory_awaited_action_db_factory(100_000, &task_change_notify, MockInstantWrapped::default),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    scheduler
}

async fn make_scheduler_on(backend: Backend, options: Options) -> Result<BackendScheduler, Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    scheduler_on(backend, &hold_spec(options)).await
}

fn worker_id(name: &str) -> WorkerId {
    WorkerId(name.to_string())
}

async fn add_worker_with(
    scheduler: &SimpleScheduler,
    name: &str,
    admits_when_idle: bool,
    max_inflight_tasks: u64,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    let (tx, mut rx) = mpsc::channel(64);
    let mut worker = Worker::new(
        worker_id(name),
        PlatformProperties::new(HashMap::from([(
            "memory_kb".to_string(),
            PlatformPropertyValue::Minimum(WORKER_KB),
        )])),
        tx,
        NOW_TIME,
        max_inflight_tasks,
    );
    worker.admits_when_idle = admits_when_idle;
    scheduler
        .add_worker(worker)
        .await
        .err_tip(|| "Failed to add worker")?;
    tokio::task::yield_now().await;
    let first = rx.try_recv().expect("worker got no connection result");
    assert!(matches!(
        first.update,
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    Ok(rx)
}

async fn add_worker(
    scheduler: &SimpleScheduler,
    name: &str,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    add_worker_with(scheduler, name, false, 4).await
}

async fn add_action(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    digest_byte: u8,
    kb: u64,
) -> Result<ActionUniqueQualifier, Error> {
    add_action_at_priority(scheduler, listeners, digest_byte, kb, 0).await
}

async fn add_action_at_priority(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    digest_byte: u8,
    kb: u64,
    priority: i32,
) -> Result<ActionUniqueQualifier, Error> {
    let mut action_info = make_base_action_info(
        UNIX_EPOCH + MockClock::time(),
        DigestInfo::new([digest_byte; 32], 512),
    );
    let info = Arc::make_mut(&mut action_info);
    info.platform_properties = HashMap::from([("memory_kb".to_string(), kb.to_string())]);
    info.priority = priority;
    let unique_qualifier = action_info.unique_qualifier.clone();
    let listener = scheduler
        .add_action(OperationId::default(), action_info)
        .await?;
    listeners.push(listener);
    tokio::task::yield_now().await;
    Ok(unique_qualifier)
}

/// The dispatches a worker received since last asked: operation id and the
/// memory each reserved.
fn dispatches(rx: &mut mpsc::Receiver<UpdateForWorker>) -> Vec<(String, u64)> {
    let mut seen = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let Some(update_for_worker::Update::StartAction(start)) = msg.update {
            let memory_kb = start
                .platform
                .as_ref()
                .and_then(|platform| {
                    platform
                        .properties
                        .iter()
                        .find(|p| p.name == "memory_kb")
                        .and_then(|p| p.value.parse().ok())
                })
                .expect("the dispatch carries memory_kb");
            seen.push((start.operation_id, memory_kb));
        }
    }
    seen
}

/// Waits for `count` dispatches to reach the worker: on the fake Redis one
/// can land a moment after the pass that made it.
async fn dispatched(
    rx: &mut mpsc::Receiver<UpdateForWorker>,
    count: usize,
) -> Result<Vec<(String, u64)>, Error> {
    let mut seen = Vec::new();
    while seen.len() < count {
        let msg = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .map_err(|_| make_err!(Code::DeadlineExceeded, "expected {count} dispatches"))?
            .err_tip(|| "the worker's channel closed")?;
        if let Some(update_for_worker::Update::StartAction(start)) = msg.update {
            let memory_kb = start
                .platform
                .as_ref()
                .and_then(|platform| {
                    platform
                        .properties
                        .iter()
                        .find(|p| p.name == "memory_kb")
                        .and_then(|p| p.value.parse().ok())
                })
                .expect("the dispatch carries memory_kb");
            seen.push((start.operation_id, memory_kb));
        }
    }
    Ok(seen)
}

fn memory_of(dispatched: &[(String, u64)]) -> Vec<u64> {
    dispatched.iter().map(|(_, kb)| *kb).collect()
}

async fn complete(
    scheduler: &SimpleScheduler,
    worker: &str,
    operation_id: &str,
) -> Result<(), Error> {
    scheduler
        .update_action(
            &worker_id(worker),
            &OperationId::from(operation_id),
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                ActionResult::default(),
            )),
        )
        .await?;
    tokio::task::yield_now().await;
    Ok(())
}

/// The worker acknowledges the dispatch.
async fn acknowledge(
    scheduler: &SimpleScheduler,
    worker: &str,
    operation_id: &str,
) -> Result<(), Error> {
    scheduler
        .worker_dispatch_accepted(&worker_id(worker), &OperationId::from(operation_id))
        .await?;
    tokio::task::yield_now().await;
    Ok(())
}

/// A keepalive from the worker reporting this much memory free.
async fn report_free(scheduler: &SimpleScheduler, worker: &str, free_kb: u64) -> Result<(), Error> {
    scheduler
        .worker_keep_alive_received(
            &worker_id(worker),
            MockClock::time().as_secs(),
            Some(WorkerLoad {
                free_memory_kb: free_kb,
                free_disk_kb: None,
                upload_backlog_bytes: None,
            }),
        )
        .await?;
    tokio::task::yield_now().await;
    Ok(())
}

/// Lets the clock run and runs a pass, as the matcher would.
async fn pass_after(scheduler: &SimpleScheduler, seconds: u64) -> Result<(), Error> {
    MockClock::advance(Duration::from_secs(seconds));
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    Ok(())
}

async fn held(scheduler: &SimpleScheduler) -> Vec<String> {
    let mut held: Vec<String> = scheduler
        .held_workers_for_test()
        .await
        .into_iter()
        .map(|id| id.0)
        .collect();
    held.sort();
    held
}

/// Two workers each running two small actions, and a large action that
/// fits neither until both of its small actions finish. Returns the small
/// actions' operation ids on a and on b, and the large action.
async fn two_busy_workers_and_a_large_action(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    a: &mut mpsc::Receiver<UpdateForWorker>,
    b: &mut mpsc::Receiver<UpdateForWorker>,
) -> Result<(Vec<String>, Vec<String>, ActionUniqueQualifier), Error> {
    for digest in 1..5 {
        add_action(scheduler, listeners, digest, SMALL_KB).await?;
    }
    let (on_a, on_b) = (dispatches(a), dispatches(b));
    assert_eq!(
        (on_a.len(), on_b.len()),
        (2, 2),
        "two small actions per worker"
    );
    let large = add_action(scheduler, listeners, 9, LARGE_KB).await?;
    assert_eq!(
        (dispatches(a).len(), dispatches(b).len()),
        (0, 0),
        "the large action fits neither worker beside two small ones"
    );
    Ok((
        on_a.into_iter().map(|(id, _)| id).collect(),
        on_b.into_iter().map(|(id, _)| id).collect(),
        large,
    ))
}

/// Once a worker is held, two small actions both land on the other one.
/// Returns the names of the held and the free worker.
async fn held_and_free(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    a: &mut mpsc::Receiver<UpdateForWorker>,
    b: &mut mpsc::Receiver<UpdateForWorker>,
) -> Result<(&'static str, &'static str), Error> {
    add_action(scheduler, listeners, 10, SMALL_KB).await?;
    add_action(scheduler, listeners, 11, SMALL_KB).await?;
    let (on_a, on_b) = (dispatches(a).len(), dispatches(b).len());
    let (held_worker, free) = match (on_a, on_b) {
        (0, 2) => ("a", "b"),
        (2, 0) => ("b", "a"),
        other => panic!("one worker should be held and take nothing, got {other:?}"),
    };
    assert_eq!(held(scheduler).await, vec![held_worker.to_string()]);
    Ok((held_worker, free))
}

/// A large action waits behind small ones on every worker. Once it has
/// waited `hold_after_s`, one worker is held: new small actions all go to
/// the other, and when the held worker's own actions finish the large one
/// runs there. The hold ends once the worker takes it, and the worker
/// takes small actions again.
#[nativelink_test]
async fn a_starving_reservation_gets_a_worker_held_then_runs_there() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    let (small_on_a, small_on_b, _) =
        two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;

    // Not long enough yet: nothing is held, a small action goes anywhere.
    pass_after(&scheduler, HOLD_AFTER_S - 1).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());
    add_action(&scheduler, &mut listeners, 12, SMALL_KB).await?;
    let (on_a, on_b) = (dispatches(&mut a), dispatches(&mut b));
    assert_eq!(on_a.len() + on_b.len(), 1, "nothing is held yet");
    // Put the fleet back to two small actions per worker.
    let (third_worker, third) = if on_a.is_empty() {
        ("b", on_b[0].0.clone())
    } else {
        ("a", on_a[0].0.clone())
    };
    complete(&scheduler, third_worker, &third).await?;
    scheduler.do_try_match_for_test().await?;
    assert_eq!(
        (dispatches(&mut a).len(), dispatches(&mut b).len()),
        (0, 0),
        "the room that opened is still too small for the large action"
    );

    pass_after(&scheduler, 1).await?;
    let (held_worker, _free) = held_and_free(&scheduler, &mut listeners, &mut a, &mut b).await?;
    let (held_rx, free_rx) = if held_worker == "a" {
        (&mut a, &mut b)
    } else {
        (&mut b, &mut a)
    };
    let small_on_held = if held_worker == "a" {
        small_on_a
    } else {
        small_on_b
    };

    // One of the held worker's actions finishes: not enough room yet, and
    // nothing else is offered the worker either.
    complete(&scheduler, held_worker, &small_on_held[0]).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(dispatches(held_rx).len(), 0);
    assert_eq!(held(&scheduler).await, vec![held_worker.to_string()]);

    // The other finishes: the large action runs there. The hold lasts
    // until the worker says it took it.
    complete(&scheduler, held_worker, &small_on_held[1]).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    let on_held = dispatches(held_rx);
    assert_eq!(
        memory_of(&on_held),
        vec![LARGE_KB],
        "the held worker runs the action it was held for"
    );
    assert_eq!(dispatches(free_rx).len(), 0);
    assert_eq!(
        held(&scheduler).await,
        vec![held_worker.to_string()],
        "the hold outlives the dispatch"
    );
    acknowledge(&scheduler, held_worker, &on_held[0].0).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());

    // Once the large action is done the worker is idle and the free one
    // is full, so two small actions both run only if it takes them.
    complete(&scheduler, held_worker, &on_held[0].0).await?;
    add_action(&scheduler, &mut listeners, 13, SMALL_KB).await?;
    add_action(&scheduler, &mut listeners, 14, SMALL_KB).await?;
    assert_eq!(
        (dispatches(held_rx).len(), dispatches(free_rx).len()),
        (2, 0),
        "the worker is offered everything again once its action ran"
    );
    Ok(())
}

/// Small actions queued behind a full fleet are only waiting their turn:
/// every action running is ahead of them in the queue, and one finishing
/// anywhere makes room for one of them. However long they wait, no worker
/// is held.
#[nativelink_test]
async fn an_action_one_completion_makes_room_for_gets_no_hold() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    for digest in 1..9 {
        add_action(&scheduler, &mut listeners, digest, SMALL_KB).await?;
    }
    assert_eq!((dispatches(&mut a).len(), dispatches(&mut b).len()), (4, 4));
    for digest in 9..12 {
        add_action(&scheduler, &mut listeners, digest, SMALL_KB).await?;
    }
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());
    // Nor for a reservation that fits beside three small actions but not
    // beside four: one finishing makes room for it.
    add_action(&scheduler, &mut listeners, 12, WORKER_KB - 3 * SMALL_KB).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());
    Ok(())
}

/// The action each worker runs before `NEXT_KB` is queued.
const OLDER_KB: u64 = 60_000;
/// Fits a worker once its older action finishes, beside one small action
/// but not beside two.
const NEXT_KB: u64 = 90_000;

/// What `a` and `b` are sent by passes run until each has been sent
/// something. A pass that loses an action to the matcher's own pass leaves
/// the rest of that shape to the next one.
async fn sent_to_both(
    scheduler: &SimpleScheduler,
    a: &mut mpsc::Receiver<UpdateForWorker>,
    b: &mut mpsc::Receiver<UpdateForWorker>,
) -> Result<(Vec<(String, u64)>, Vec<(String, u64)>), Error> {
    let (mut on_a, mut on_b) = (Vec::new(), Vec::new());
    for _ in 0..10 {
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        on_a.extend(dispatches(a));
        on_b.extend(dispatches(b));
        if !on_a.is_empty() && !on_b.is_empty() {
            break;
        }
    }
    Ok((on_a, on_b))
}

/// Two workers that each run one older action and have one slot left, and
/// an action that fits either once its older action finishes. Returns the
/// older actions' operation ids on a and on b.
async fn one_completion_from_fitting(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    a: &mut mpsc::Receiver<UpdateForWorker>,
    b: &mut mpsc::Receiver<UpdateForWorker>,
) -> Result<(String, String), Error> {
    add_action(scheduler, listeners, 1, OLDER_KB).await?;
    add_action(scheduler, listeners, 2, OLDER_KB).await?;
    let (on_a, on_b) = sent_to_both(scheduler, a, b).await?;
    assert_eq!(
        (memory_of(&on_a), memory_of(&on_b)),
        (vec![OLDER_KB], vec![OLDER_KB])
    );
    add_action(scheduler, listeners, 9, NEXT_KB).await?;
    scheduler.do_try_match_for_test().await?;
    Ok((on_a[0].0.clone(), on_b[0].0.clone()))
}

/// A newer small action at `priority` on each worker of
/// `one_completion_from_fitting`, a second after it. Returns their
/// operation ids on a and on b.
async fn newer_small_on_each(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    a: &mut mpsc::Receiver<UpdateForWorker>,
    b: &mut mpsc::Receiver<UpdateForWorker>,
    priority: i32,
) -> Result<(String, String), Error> {
    MockClock::advance(Duration::from_secs(1));
    add_action_at_priority(scheduler, listeners, 10, SMALL_KB, priority).await?;
    add_action_at_priority(scheduler, listeners, 11, SMALL_KB, priority).await?;
    let (on_a, on_b) = sent_to_both(scheduler, a, b).await?;
    assert_eq!(
        (memory_of(&on_a), memory_of(&on_b)),
        (vec![SMALL_KB], vec![SMALL_KB])
    );
    Ok((on_a[0].0.clone(), on_b[0].0.clone()))
}

/// An action one completion from fitting a worker that runs only actions
/// ahead of it is waiting its turn and gets no hold. Once each such worker
/// runs a newer action, the room opening there goes to newer work first, a
/// worker is held, and the action runs there when its older action
/// finishes. Newer actions of a higher priority are ahead of it in the
/// queue and change nothing.
#[nativelink_test]
async fn an_action_one_completion_from_fitting_is_held_once_newer_work_takes_its_room()
-> Result<(), Error> {
    for backend in Backend::ALL {
        for newer_priority in [0, 1] {
            let case = format!("{backend:?}, newer work at priority {newer_priority}");
            let on = make_scheduler_on(backend, Options::default()).await?;
            let scheduler = on.scheduler.as_ref();
            let mut listeners = Listeners::new();
            let mut a = add_worker_with(scheduler, "a", false, 2).await?;
            let mut b = add_worker_with(scheduler, "b", false, 2).await?;
            let (older_on_a, older_on_b) =
                one_completion_from_fitting(scheduler, &mut listeners, &mut a, &mut b).await?;
            pass_after(scheduler, HOLD_AFTER_S).await?;
            assert_eq!(held(scheduler).await, Vec::<String>::new(), "{case}");

            newer_small_on_each(scheduler, &mut listeners, &mut a, &mut b, newer_priority).await?;
            pass_after(scheduler, 1).await?;
            let held_now = held(scheduler).await;
            if newer_priority > 0 {
                assert_eq!(held_now, Vec::<String>::new(), "{case}");
                continue;
            }
            assert_eq!(held_now.len(), 1, "{case}");
            let (held_rx, older) = if held_now[0] == "a" {
                (&mut a, &older_on_a)
            } else {
                (&mut b, &older_on_b)
            };
            complete(scheduler, &held_now[0], older).await?;
            scheduler.do_try_match_for_test().await?;
            // The background pass may be the one that sends it, and on the
            // journaled backend it sends once the assignment is durable.
            let sent = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let sent = dispatches(held_rx);
                    if !sent.is_empty() {
                        return sent;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_default();
            assert_eq!(memory_of(&sent), vec![NEXT_KB], "{case}");
        }
    }
    Ok(())
}

/// An action queued again after its worker went waits `hold_after_s` from
/// then, not from when its client submitted it.
#[nativelink_test]
async fn a_requeued_action_waits_the_hold_delay_from_its_requeue() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    for digest in 1..5 {
        add_action(&scheduler, &mut listeners, digest, SMALL_KB).await?;
    }
    assert_eq!((dispatches(&mut a).len(), dispatches(&mut b).len()), (2, 2));
    // The large action runs on a third worker for a while, and it goes.
    let mut c = add_worker_with(&scheduler, "c", false, 1).await?;
    add_action(&scheduler, &mut listeners, 9, LARGE_KB).await?;
    assert_eq!(memory_of(&dispatches(&mut c)), vec![LARGE_KB]);
    pass_after(&scheduler, MAX_HOLD_S).await?;
    scheduler.remove_worker(&worker_id("c")).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "just requeued"
    );
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await.len(), 1, "a delay after the requeue");
    Ok(())
}

/// Work sent to a worker before an action was queued again took no room
/// from it, however much newer that work is: the action is one completion
/// from fitting either worker, and waits its turn unheld. Work sent after
/// the requeue does take its room, and a worker is held.
#[nativelink_test]
async fn work_sent_before_a_requeue_does_not_count_as_taking_its_room() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut c = add_worker_with(&scheduler, "c", false, 1).await?;
    add_action(&scheduler, &mut listeners, 9, NEXT_KB).await?;
    assert_eq!(memory_of(&dispatches(&mut c)), vec![NEXT_KB]);
    // Newer work on two more workers while the action runs on the first.
    pass_after(&scheduler, 1).await?;
    let mut a = add_worker_with(&scheduler, "a", false, 2).await?;
    let mut b = add_worker_with(&scheduler, "b", false, 2).await?;
    add_action(&scheduler, &mut listeners, 1, OLDER_KB).await?;
    add_action(&scheduler, &mut listeners, 2, OLDER_KB).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(
        (
            memory_of(&dispatches(&mut a)),
            memory_of(&dispatches(&mut b))
        ),
        (vec![OLDER_KB], vec![OLDER_KB])
    );
    pass_after(&scheduler, 4).await?;
    scheduler.remove_worker(&worker_id("c")).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "waiting its turn"
    );

    newer_small_on_each(&scheduler, &mut listeners, &mut a, &mut b, 0).await?;
    pass_after(&scheduler, 1).await?;
    assert_eq!(held(&scheduler).await.len(), 1, "newer work took its room");
    Ok(())
}

/// A worker held for one action does not make room for another by itself:
/// its room goes to the action it is held for. With two held at most, the
/// second action is held a worker of its own, though the first one's
/// worker runs only older work and would fit it after one completion.
#[nativelink_test]
async fn a_worker_held_for_another_action_makes_no_room_for_this_one() -> Result<(), Error> {
    let scheduler = make_scheduler(Options {
        max_held_workers: 2,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker_with(&scheduler, "a", false, 2).await?;
    add_action(&scheduler, &mut listeners, 1, 30_000).await?;
    add_action(&scheduler, &mut listeners, 2, 30_000).await?;
    assert_eq!(dispatches(&mut a).len(), 2);
    let mut b = add_worker(&scheduler, "b").await?;
    for digest in 3..6 {
        add_action(&scheduler, &mut listeners, digest, 30_000).await?;
    }
    assert_eq!(dispatches(&mut b).len(), 3);
    // The first fits a after both its actions finish and b after all three:
    // a is held for it. The second fits a after one finishes, b after two.
    add_action(&scheduler, &mut listeners, 9, LARGE_KB).await?;
    pass_after(&scheduler, 1).await?;
    add_action(&scheduler, &mut listeners, 10, 70_000).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(
        held(&scheduler).await,
        vec!["a".to_string(), "b".to_string()]
    );
    Ok(())
}

/// Of the busy workers, the one the action fits after the fewest of its
/// actions finish is held, though it runs more actions than the other.
#[nativelink_test]
async fn the_worker_fewest_completions_from_fitting_is_held() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    // Three actions on a, one of them large, and a slot left.
    let mut a = add_worker(&scheduler, "a").await?;
    for (digest, kb) in [(1, 5_000), (2, 5_000), (3, 65_000)] {
        add_action(&scheduler, &mut listeners, digest, kb).await?;
    }
    assert_eq!(dispatches(&mut a).len(), 3);
    // Two on b, each too large for what a has left, and no slot left.
    let mut b = add_worker_with(&scheduler, "b", false, 2).await?;
    add_action(&scheduler, &mut listeners, 4, 36_000).await?;
    add_action(&scheduler, &mut listeners, 5, 36_000).await?;
    assert_eq!((dispatches(&mut a).len(), dispatches(&mut b).len()), (0, 2));
    add_action(&scheduler, &mut listeners, 9, 85_000).await?;
    // A newer action takes a's last slot. The large action finishing on a
    // makes room; on b both have to.
    pass_after(&scheduler, 1).await?;
    add_action(&scheduler, &mut listeners, 10, 5_000).await?;
    assert_eq!(dispatches(&mut a).len(), 1);
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await, vec!["a".to_string()]);
    Ok(())
}

/// A busy worker makes room for a waiting action only by what its running
/// actions still hold. One whose processes ended gave its memory back
/// already, so its result frees no more: here the large action needs both
/// other actions on the worker to finish, no completion soon makes room for
/// it, and the worker is held for it.
#[nativelink_test]
async fn an_action_whose_processes_ended_makes_no_more_room() -> Result<(), Error> {
    for backend in Backend::ALL {
        let on = make_scheduler_on(
            backend,
            Options {
                live_memory_veto: true,
                ..Options::default()
            },
        )
        .await?;
        let scheduler = on.scheduler.as_ref();
        let mut listeners = Listeners::new();
        let mut a = add_worker(scheduler, "a").await?;
        add_action(scheduler, &mut listeners, 1, 60_000).await?;
        scheduler.do_try_match_for_test().await?;
        let uploading = dispatched(&mut a, 1).await?;
        assert_eq!(memory_of(&uploading), vec![60_000], "{backend:?}");
        acknowledge(scheduler, "a", &uploading[0].0).await?;
        scheduler
            .update_action(
                &worker_id("a"),
                &OperationId::from(uploading[0].0.as_str()),
                UpdateOperationType::ExecutionComplete {
                    processes_ended: true,
                },
            )
            .await?;
        add_action(scheduler, &mut listeners, 2, 30_000).await?;
        add_action(scheduler, &mut listeners, 3, 30_000).await?;
        scheduler.do_try_match_for_test().await?;
        assert_eq!(
            memory_of(&dispatched(&mut a, 2).await?),
            vec![30_000, 30_000],
            "{backend:?}"
        );
        add_action(scheduler, &mut listeners, 9, LARGE_KB).await?;
        pass_after(scheduler, 1).await?;
        pass_after(scheduler, HOLD_AFTER_S).await?;
        assert_eq!(held(scheduler).await, vec!["a".to_string()], "{backend:?}");
    }
    Ok(())
}

/// A hold taken because newer work takes the room keeps the bounds: it is
/// given up after `max_hold_s`, and the action is not held for again until
/// as long has passed.
#[nativelink_test]
async fn a_hold_taken_for_newer_work_expires_and_cools_down() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker_with(&scheduler, "a", false, 2).await?;
    let mut b = add_worker_with(&scheduler, "b", false, 2).await?;
    one_completion_from_fitting(&scheduler, &mut listeners, &mut a, &mut b).await?;
    newer_small_on_each(&scheduler, &mut listeners, &mut a, &mut b, 0).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await.len(), 1);

    // Nothing finishes.
    pass_after(&scheduler, MAX_HOLD_S).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new(), "expired");
    pass_after(&scheduler, MAX_HOLD_S - 1).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "still cooling down"
    );
    pass_after(&scheduler, 1).await?;
    assert_eq!(held(&scheduler).await.len(), 1, "held again");
    Ok(())
}

/// Work that fits elsewhere passes the held worker by: with room for a
/// small action on both workers, it goes to the one not held.
#[nativelink_test]
async fn work_that_fits_elsewhere_passes_the_held_worker_by() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker_with(&scheduler, "a", false, 2).await?;
    let mut b = add_worker_with(&scheduler, "b", false, 2).await?;
    one_completion_from_fitting(&scheduler, &mut listeners, &mut a, &mut b).await?;
    let (newer_on_a, newer_on_b) =
        newer_small_on_each(&scheduler, &mut listeners, &mut a, &mut b, 0).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    let held_now = held(&scheduler).await;
    assert_eq!(held_now.len(), 1);
    let (held_rx, free_rx) = if held_now[0] == "a" {
        (&mut a, &mut b)
    } else {
        (&mut b, &mut a)
    };
    complete(&scheduler, "a", &newer_on_a).await?;
    complete(&scheduler, "b", &newer_on_b).await?;
    add_action(&scheduler, &mut listeners, 12, SMALL_KB).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(dispatches(held_rx).len(), 0);
    assert_eq!(memory_of(&dispatches(free_rx)), vec![SMALL_KB]);
    assert_eq!(held(&scheduler).await, held_now, "the hold stands");
    Ok(())
}

/// A hold that never fits is given up after `max_hold_s`, and the action is
/// not held for again straight away: the worker takes other work.
#[nativelink_test]
async fn a_hold_expires_and_the_worker_takes_other_work() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    let (held_worker, free) = held_and_free(&scheduler, &mut listeners, &mut a, &mut b).await?;
    let (held_rx, free_rx) = if held_worker == "a" {
        (&mut a, &mut b)
    } else {
        (&mut b, &mut a)
    };

    // The free worker is full now; a small action has nowhere to go, since
    // the held worker takes nothing else.
    add_action(&scheduler, &mut listeners, 12, SMALL_KB).await?;
    assert_eq!(
        (dispatches(held_rx).len(), dispatches(free_rx).len()),
        (0, 0)
    );

    // The hold runs out; the pass that notices wakes the matcher, and the
    // next pass places the small action on the worker, which is not held
    // for the large action again while its cooldown lasts.
    pass_after(&scheduler, MAX_HOLD_S).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(
        memory_of(&dispatches(held_rx)),
        vec![SMALL_KB],
        "the expired hold's worker takes the small action, not the large one"
    );
    assert_eq!(dispatches(free_rx).len(), 0, "{free} was full");

    // Cooldown over (as long as the hold, since the worker was busy when
    // it expired), and the large action still waits: a worker is held for
    // it again.
    pass_after(&scheduler, MAX_HOLD_S).await?;
    assert_eq!(held(&scheduler).await.len(), 1);
    Ok(())
}

/// With the live veto on, a held worker that drains but never reports room
/// for the action keeps the hold to its expiry while idle. Each such expiry
/// in a row doubles how long the action is left unheld.
#[nativelink_test]
async fn an_expiry_on_an_idle_worker_doubles_the_cooldown() -> Result<(), Error> {
    let scheduler = make_scheduler(Options {
        live_memory_veto: true,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    let (small_on_a, small_on_b, _) =
        two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    let (held_worker, _free) = held_and_free(&scheduler, &mut listeners, &mut a, &mut b).await?;
    let held_rx = if held_worker == "a" { &mut a } else { &mut b };
    let small_on_held = if held_worker == "a" {
        small_on_a
    } else {
        small_on_b
    };

    // The held worker reports less free than the action asks and then
    // drains: the ledger would place it, the veto does not.
    report_free(&scheduler, held_worker, LARGE_KB / 2).await?;
    for operation_id in &small_on_held {
        complete(&scheduler, held_worker, operation_id).await?;
    }
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(dispatches(held_rx).len(), 0, "vetoed, not placed");
    assert_eq!(held(&scheduler).await, vec![held_worker.to_string()]);

    // Expiry on an idle worker: the cooldown is twice the hold.
    pass_after(&scheduler, MAX_HOLD_S).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());
    pass_after(&scheduler, MAX_HOLD_S).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "still cooling down after one hold's worth"
    );
    pass_after(&scheduler, MAX_HOLD_S).await?;
    assert_eq!(held(&scheduler).await.len(), 1, "held again after two");
    Ok(())
}

/// The held worker declines the action for load once it is sent: the hold
/// stays, and when the worker reports room the action is offered it again.
#[nativelink_test]
async fn a_declined_dispatch_keeps_the_hold() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    // Workers that admit when idle: a decline for load from one is about
    // what else it runs, not a verdict on the action.
    let mut a = add_worker_with(&scheduler, "a", true, 4).await?;
    let mut b = add_worker_with(&scheduler, "b", true, 4).await?;
    let (small_on_a, small_on_b, _) =
        two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    let (held_worker, _free) = held_and_free(&scheduler, &mut listeners, &mut a, &mut b).await?;
    let held_rx = if held_worker == "a" { &mut a } else { &mut b };
    let small_on_held = if held_worker == "a" {
        small_on_a
    } else {
        small_on_b
    };
    for operation_id in &small_on_held {
        complete(&scheduler, held_worker, operation_id).await?;
    }
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    let sent = dispatches(held_rx);
    assert_eq!(memory_of(&sent), vec![LARGE_KB]);

    scheduler
        .worker_dispatch_declined(
            &worker_id(held_worker),
            0,
            &OperationId::from(sent[0].0.as_str()),
            "load".to_string(),
            Some(LARGE_KB),
        )
        .await?;
    tokio::task::yield_now().await;
    assert_eq!(
        held(&scheduler).await,
        vec![held_worker.to_string()],
        "the hold outlives the decline"
    );
    // Paused until it reports room; meanwhile the matcher offers it
    // nothing, and a pass does not release the hold either.
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(dispatches(held_rx).len(), 0);
    assert_eq!(held(&scheduler).await, vec![held_worker.to_string()]);

    report_free(&scheduler, held_worker, WORKER_KB).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    let sent = dispatches(held_rx);
    assert_eq!(memory_of(&sent), vec![LARGE_KB], "offered again");
    acknowledge(&scheduler, held_worker, &sent[0].0).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());
    Ok(())
}

/// A worker that declined that much while idle is not offered the action
/// again until it reports room, so it is never the one held; and a held
/// worker that declines the action idle loses the hold to another.
#[nativelink_test]
async fn a_worker_that_declined_idle_is_passed_over() -> Result<(), Error> {
    // A decline for load, and the verdict it leaves on an idle worker,
    // exist with the live veto on.
    let scheduler = make_scheduler(Options {
        live_memory_veto: true,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    for digest in 1..5 {
        add_action(&scheduler, &mut listeners, digest, SMALL_KB).await?;
    }
    let (on_a, on_b) = (dispatches(&mut a), dispatches(&mut b));
    assert_eq!((on_a.len(), on_b.len()), (2, 2));

    // An idle worker joins; the large action goes to it at once, and it
    // declines it. Paused by the decline, it is offered nothing until its
    // next keepalive, and that much never again until it reports room.
    let mut c = add_worker(&scheduler, "c").await?;
    let large = add_action(&scheduler, &mut listeners, 9, LARGE_KB).await?;
    let sent = dispatches(&mut c);
    assert_eq!(memory_of(&sent), vec![LARGE_KB]);
    scheduler
        .worker_dispatch_declined(
            &worker_id("c"),
            0,
            &OperationId::from(sent[0].0.as_str()),
            "load".to_string(),
            Some(LARGE_KB),
        )
        .await?;
    tokio::task::yield_now().await;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(dispatches(&mut c).len(), 0, "not offered the action again");
    let held_now = held(&scheduler).await;
    assert_eq!(held_now.len(), 1);
    assert_ne!(
        held_now[0], "c",
        "the idle worker that declined is not held"
    );
    drop(large);

    // The held worker drains and declines the action idle: the hold moves.
    let held_worker = held_now[0].clone();
    let held_rx = if held_worker == "a" { &mut a } else { &mut b };
    let other = if held_worker == "a" { "b" } else { "a" };
    let running = if held_worker == "a" { on_a } else { on_b };
    for (operation_id, _) in &running {
        complete(&scheduler, &held_worker, operation_id).await?;
    }
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    let sent = dispatches(held_rx);
    assert_eq!(memory_of(&sent), vec![LARGE_KB]);
    scheduler
        .worker_dispatch_declined(
            &worker_id(&held_worker),
            0,
            &OperationId::from(sent[0].0.as_str()),
            "load".to_string(),
            Some(LARGE_KB),
        )
        .await?;
    tokio::task::yield_now().await;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(
        held(&scheduler).await,
        vec![other.to_string()],
        "the hold moved to the other busy worker"
    );
    Ok(())
}

/// Of two equally busy workers, the one with more memory free as last
/// reported is held.
#[nativelink_test]
async fn the_worker_with_more_memory_free_is_held() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    report_free(&scheduler, "a", 30_000).await?;
    report_free(&scheduler, "b", 60_000).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await, vec!["b".to_string()]);
    Ok(())
}

/// A hold ends when its worker drains or leaves, and the next pass holds
/// another.
#[nativelink_test]
async fn a_hold_ends_when_its_worker_drains_or_leaves() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    let held_now = held(&scheduler).await;
    assert_eq!(held_now.len(), 1);
    let (held_worker, other) = if held_now[0] == "a" {
        ("a", "b")
    } else {
        ("b", "a")
    };

    scheduler
        .set_drain_worker(&worker_id(held_worker), true)
        .await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(held(&scheduler).await, vec![other.to_string()]);

    scheduler.remove_worker(&worker_id(other)).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "a draining worker is not held"
    );
    Ok(())
}

/// A hold ends when its action leaves the queue: here the client gives up
/// on it and the client timeout retires it.
#[nativelink_test]
async fn a_hold_ends_when_its_action_leaves_the_queue() -> Result<(), Error> {
    let scheduler = make_scheduler(Options {
        client_action_timeout_s: 100,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    // The large action's client goes away.
    drop(listeners.pop());
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await.len(), 1);
    pass_after(&scheduler, 100).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "released once no pass meets the action"
    );
    Ok(())
}

/// The large action is placed elsewhere first: an idle worker joins and
/// takes it at once; the hold ends once that worker takes it, and the held
/// worker takes small actions again.
#[nativelink_test]
async fn a_hold_ends_when_its_action_runs_elsewhere() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    let (held_worker, _free) = held_and_free(&scheduler, &mut listeners, &mut a, &mut b).await?;
    let (held_rx, free_rx) = if held_worker == "a" {
        (&mut a, &mut b)
    } else {
        (&mut b, &mut a)
    };

    let mut c = add_worker(&scheduler, "c").await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    let on_c = dispatches(&mut c);
    assert_eq!(
        memory_of(&on_c),
        vec![LARGE_KB],
        "an idle worker that fits the action takes it at once"
    );
    assert_eq!(dispatches(held_rx).len(), 0);
    assert_eq!(
        held(&scheduler).await,
        vec![held_worker.to_string()],
        "held until the new worker takes it"
    );
    acknowledge(&scheduler, "c", &on_c[0].0).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());

    // The new worker has no memory left beside the large action, the free
    // worker is full, and the formerly held worker has two slots: two
    // small actions run only if it takes them.
    add_action(&scheduler, &mut listeners, 20, SMALL_KB).await?;
    add_action(&scheduler, &mut listeners, 21, SMALL_KB).await?;
    assert_eq!(
        (
            dispatches(held_rx).len(),
            dispatches(free_rx).len(),
            dispatches(&mut c).len()
        ),
        (2, 0, 0),
        "the formerly held worker takes small actions again"
    );
    Ok(())
}

/// At most the cap is held: one worker with the cap at one, and one on a
/// two-worker fleet with the cap at a tenth of the fleet.
#[nativelink_test]
async fn at_most_the_cap_is_held() -> Result<(), Error> {
    for max_held_workers in [1, 0] {
        let scheduler = make_scheduler(Options {
            max_held_workers,
            ..Options::default()
        });
        let mut listeners = Listeners::new();
        let mut a = add_worker(&scheduler, "a").await?;
        let mut b = add_worker(&scheduler, "b").await?;
        two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
        add_action(&scheduler, &mut listeners, 10, LARGE_KB).await?;
        pass_after(&scheduler, HOLD_AFTER_S).await?;
        assert_eq!(
            held(&scheduler).await.len(),
            1,
            "cap {max_held_workers}: one worker held, the other still takes work"
        );
        add_action(&scheduler, &mut listeners, 11, SMALL_KB).await?;
        add_action(&scheduler, &mut listeners, 12, SMALL_KB).await?;
        assert_eq!(dispatches(&mut a).len() + dispatches(&mut b).len(), 2);
    }
    Ok(())
}

const GIB_KB: u64 = 1 << 20;
/// Eight workers of this size, as a real fleet sized for 16 GiB actions.
const FLEET_WORKERS: usize = 8;
const FLEET_WORKER_KB: u64 = 20 * GIB_KB;
/// How long every small action runs.
const SMALL_RUN_S: u64 = 10;
const FLEET_MAX_HOLD_S: u64 = 120;

/// A fleet of real-sized workers under a steady stream of small actions,
/// one second at a time.
struct SteadyFleet {
    scheduler: Arc<SimpleScheduler>,
    /// Keeps the backend alive.
    _on: BackendScheduler,
    workers: Vec<(String, mpsc::Receiver<UpdateForWorker>)>,
    /// Finish second, worker and operation of each small action running.
    running: Vec<(u64, String, String)>,
    listeners: Listeners,
    small_kb: u64,
    /// Small actions arriving each second, in hundredths.
    arrivals_per_100_s: u64,
    arrival_credit: u64,
    submitted: u64,
}

impl SteadyFleet {
    async fn new(
        backend: Backend,
        hold: bool,
        small_kb: u64,
        load_percent: u64,
    ) -> Result<Self, Error> {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let spec = SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "memory_kb".to_string(),
                PropertyType::Minimum,
            )])),
            reservation_hold: hold.then_some(ReservationHoldSpec {
                hold_after_s: HOLD_AFTER_S,
                max_hold_s: FLEET_MAX_HOLD_S,
                max_held_workers: 1,
            }),
            client_action_timeout_s: 100_000,
            retain_completed_for_s: 100_000,
            unsatisfiable_action_timeout_s: HOLD_AFTER_S,
            // No worker sends a keepalive while the clock moves.
            worker_timeout_s: 100_000,
            ..SimpleSpec::default()
        };
        let on = scheduler_on(backend, &spec).await?;
        let scheduler = on.scheduler.clone();
        let mut workers = Vec::new();
        for n in 0..FLEET_WORKERS {
            let name = format!("worker-{n}");
            let (tx, mut rx) = mpsc::channel(4096);
            scheduler
                .add_worker(Worker::new(
                    worker_id(&name),
                    PlatformProperties::new(HashMap::from([(
                        "memory_kb".to_string(),
                        PlatformPropertyValue::Minimum(FLEET_WORKER_KB),
                    )])),
                    tx,
                    NOW_TIME,
                    0,
                ))
                .await?;
            tokio::task::yield_now().await;
            drop(rx.try_recv());
            workers.push((name, rx));
        }
        let slots = FLEET_WORKERS as u64 * (FLEET_WORKER_KB / small_kb);
        Ok(Self {
            scheduler,
            _on: on,
            workers,
            running: Vec::new(),
            listeners: Listeners::new(),
            small_kb,
            arrivals_per_100_s: slots * load_percent / SMALL_RUN_S,
            arrival_credit: 0,
            submitted: 0,
        })
    }

    async fn submit(&mut self, kb: u64) -> Result<(), Error> {
        self.submitted += 1;
        let mut hash = [0u8; 32];
        hash[..8].copy_from_slice(&self.submitted.to_le_bytes());
        let mut action_info =
            make_base_action_info(UNIX_EPOCH + MockClock::time(), DigestInfo::new(hash, 512));
        Arc::make_mut(&mut action_info).platform_properties =
            HashMap::from([("memory_kb".to_string(), kb.to_string())]);
        self.listeners.push(
            self.scheduler
                .add_action(OperationId::default(), action_info)
                .await?,
        );
        Ok(())
    }

    /// One second: the small actions due finish, new ones arrive, and a
    /// pass runs. Returns how many actions of `big_kb` were dispatched.
    async fn second(&mut self, big_kb: u64) -> Result<usize, Error> {
        MockClock::advance(Duration::from_secs(1));
        let now = MockClock::time().as_secs();
        let (due, running) = core::mem::take(&mut self.running)
            .into_iter()
            .partition(|(finish, _, _)| *finish <= now);
        self.running = running;
        for (_, worker, operation_id) in due {
            complete(&self.scheduler, &worker, &operation_id).await?;
        }
        self.arrival_credit += self.arrivals_per_100_s;
        while self.arrival_credit >= 100 {
            self.arrival_credit -= 100;
            self.submit(self.small_kb).await?;
        }
        self.scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        let mut big_dispatched = 0;
        for (worker, rx) in &mut self.workers {
            for (operation_id, kb) in dispatches(rx) {
                if kb == big_kb {
                    big_dispatched += 1;
                } else {
                    self.running
                        .push((now + SMALL_RUN_S, worker.clone(), operation_id));
                }
            }
        }
        assert!(
            self.scheduler.held_workers_for_test().await.len() <= 1,
            "more workers held than configured"
        );
        Ok(big_dispatched)
    }
}

/// The second after `big_kb` is submitted, at steady state, that it is
/// dispatched, if it is within `limit_s`.
async fn big_action_dispatched_after(
    backend: Backend,
    big_kb: u64,
    small_kb: u64,
    load_percent: u64,
    hold: bool,
    limit_s: u64,
) -> Result<Option<u64>, Error> {
    let mut fleet = SteadyFleet::new(backend, hold, small_kb, load_percent).await?;
    for _ in 0..SMALL_RUN_S {
        fleet.second(big_kb).await?;
    }
    fleet.submit(big_kb).await?;
    for second in 1..=limit_s {
        if fleet.second(big_kb).await? > 0 {
            return Ok(Some(second));
        }
    }
    Ok(None)
}

/// At real sizes, an action needing most or all of a worker gets one under
/// a steady stream of small actions within the hold's bounds, with one
/// worker held at a time; without the hold, on a full fleet, it is still
/// waiting ten holds later. One a worker can never fit is failed and holds
/// nothing.
#[nativelink_test]
async fn a_big_action_at_real_sizes_gets_a_worker_under_steady_small_load() -> Result<(), Error> {
    let bound_s = HOLD_AFTER_S + FLEET_MAX_HOLD_S + 1;
    for big_kb in [
        // 15.99 GiB.
        16_766_730,
        16 * GIB_KB,
        FLEET_WORKER_KB,
    ] {
        for small_kb in [2 * GIB_KB, 4 * GIB_KB] {
            // Without the hold only a full fleet is checked: below it a worker
            // can find room for the big action on its own.
            for (hold, load_percent) in [(true, 50), (true, 90), (true, 100), (false, 100)] {
                let case = format!(
                    "big {big_kb} kB, small {small_kb} kB, load {load_percent}%, hold {hold}"
                );
                let limit_s = if hold { bound_s } else { 10 * FLEET_MAX_HOLD_S };
                let dispatched = big_action_dispatched_after(
                    Backend::Memory,
                    big_kb,
                    small_kb,
                    load_percent,
                    hold,
                    limit_s,
                )
                .await?;
                assert_eq!(dispatched.is_some(), hold, "{case}: {dispatched:?}");
            }
        }
    }

    // One byte more than a whole worker.
    let too_big_kb = FLEET_WORKER_KB + 1;
    let mut fleet = SteadyFleet::new(Backend::Memory, true, 2 * GIB_KB, 90).await?;
    for _ in 0..SMALL_RUN_S {
        fleet.second(too_big_kb).await?;
    }
    fleet.submit(too_big_kb).await?;
    let too_big = fleet.listeners.len() - 1;
    for _ in 0..bound_s {
        assert_eq!(fleet.second(too_big_kb).await?, 0);
        assert_eq!(held(&fleet.scheduler).await, Vec::<String>::new());
    }
    let stage = fleet.listeners[too_big].as_state().await?.0.stage.clone();
    let ActionStage::Completed(result) = &stage else {
        panic!("not failed as unsatisfiable: {stage:?}");
    };
    assert_eq!(
        result.error.as_ref().map(|error| error.code),
        Some(Code::FailedPrecondition),
        "{stage:?}"
    );
    Ok(())
}

/// An action that one completion on a busy worker would make room for is
/// still held under a steady stream of small actions: the matcher spreads
/// the small ones, so every worker the action could fit after one
/// completion takes a new small action before that completion comes, and
/// the room never forms on its own. It gets a worker within the hold's
/// bounds, on both backends.
#[nativelink_test]
async fn a_big_action_one_completion_from_fitting_gets_a_worker_under_steady_load()
-> Result<(), Error> {
    let bound_s = HOLD_AFTER_S + FLEET_MAX_HOLD_S + 1;
    for backend in Backend::ALL {
        for big_kb in [16_766_730, 16 * GIB_KB] {
            let dispatched =
                big_action_dispatched_after(backend, big_kb, 4 * GIB_KB, 50, true, bound_s).await?;
            assert!(
                dispatched.is_some(),
                "{backend:?}: big {big_kb} kB not dispatched within {bound_s} s"
            );
        }
    }
    Ok(())
}

/// Under lighter steady load the room a big action needs forms on its own
/// within the hold delay (at once at 20%, after a few seconds at 44%): it
/// is placed and no worker is ever held.
#[nativelink_test]
async fn under_light_load_a_big_action_is_placed_without_a_hold() -> Result<(), Error> {
    let big_kb = 16 * GIB_KB;
    for load_percent in [20, 44] {
        let mut fleet = SteadyFleet::new(Backend::Memory, true, 4 * GIB_KB, load_percent).await?;
        for _ in 0..SMALL_RUN_S {
            fleet.second(big_kb).await?;
        }
        fleet.submit(big_kb).await?;
        let mut placed = None;
        for second in 1..HOLD_AFTER_S + FLEET_MAX_HOLD_S {
            if fleet.second(big_kb).await? > 0 {
                placed.get_or_insert(second);
            }
            assert_eq!(
                held(&fleet.scheduler).await,
                Vec::<String>::new(),
                "load {load_percent}%"
            );
        }
        assert!(
            placed.is_some_and(|second| second < HOLD_AFTER_S),
            "load {load_percent}%: placed at {placed:?}"
        );
    }
    Ok(())
}

/// Two big actions one completion from fitting under steady load, with one
/// worker held at most: both get a worker, one hold after the other.
#[nativelink_test]
async fn two_big_actions_under_steady_load_are_held_one_at_a_time() -> Result<(), Error> {
    let bound_s = 2 * (HOLD_AFTER_S + FLEET_MAX_HOLD_S + 1);
    let big_kb = 16 * GIB_KB;
    let mut fleet = SteadyFleet::new(Backend::Memory, true, 4 * GIB_KB, 50).await?;
    for _ in 0..SMALL_RUN_S {
        fleet.second(big_kb).await?;
    }
    fleet.submit(big_kb).await?;
    fleet.submit(big_kb).await?;
    let mut dispatched = 0;
    for _ in 0..bound_s {
        dispatched += fleet.second(big_kb).await?;
    }
    assert_eq!(dispatched, 2, "within {bound_s} s");
    Ok(())
}

/// A held worker has no free slots in the admin view, whatever its limit
/// leaves: dispatch offers it nothing but its action.
#[nativelink_test]
async fn a_held_worker_has_no_free_slots_in_the_admin_view() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    let (held_worker, _free) = held_and_free(&scheduler, &mut listeners, &mut a, &mut b).await?;

    let view: serde_json::Value =
        serde_json::from_slice(&scheduler.admin_view().await?).expect("the view is JSON");
    let held_row = view["workers"]
        .as_array()
        .expect("workers")
        .iter()
        .find(|worker| worker["id"] == held_worker)
        .expect("the held worker is listed");
    let (limit, running) = (
        held_row["max_inflight_tasks"].as_u64().expect("a limit"),
        held_row["running_actions"].as_u64().expect("a count"),
    );
    assert!(limit == 0 || limit > running, "its limit alone leaves room");
    assert_eq!(held_row["free_slots"], 0);
    Ok(())
}
