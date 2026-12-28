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

use core::ops::Bound;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::{Stream, StreamExt};
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{PropertyType, ReservationHoldSpec, SimpleSpec};
use nativelink_error::{Error, ResultExt};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, WorkerLoad, update_for_worker,
};
use nativelink_scheduler::api_worker_scheduler::hold_owner;
use nativelink_scheduler::awaited_action_db::{
    ActionListingOptions, AwaitedAction, AwaitedActionDb, AwaitedActionSubscriber, PeerScheduler,
    SortedAwaitedAction, SortedAwaitedActionState,
};
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionUniqueQualifier, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::metrics::AgeBuckets;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, UpdateOperationType,
};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use nativelink_util::store_trait::ListingCompleteness;
use pretty_assertions::assert_eq;
use tokio::sync::{Notify, mpsc};
use utils::scheduler_utils::make_base_action_info;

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

fn make_scheduler(options: Options) -> Arc<SimpleScheduler> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let spec = SimpleSpec {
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
        ..SimpleSpec::default()
    };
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

fn worker_id(name: &str) -> WorkerId {
    WorkerId(name.to_string())
}

async fn add_worker_with(
    scheduler: &SimpleScheduler,
    name: &str,
    admits_when_idle: bool,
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
        /* max_inflight_tasks */ 4,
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
    add_worker_with(scheduler, name, false).await
}

/// The priority `make_base_action_info` gives an action.
const DEFAULT_PRIORITY: i32 = 0;

async fn add_action(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    digest_byte: u8,
    kb: u64,
) -> Result<ActionUniqueQualifier, Error> {
    add_action_with_priority(scheduler, listeners, digest_byte, kb, DEFAULT_PRIORITY).await
}

async fn add_action_with_priority(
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
/// one action finishing anywhere makes room for one of them. However long
/// they wait, no worker is held.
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

/// Fills a worker four at a time, so room on a worker of these opens a
/// quarter at a time.
const MEDIUM_KB: u64 = 25_000;
/// Fits a worker beside one medium action and no more: beside another
/// heavy action there is room for it once that one finishes.
const HEAVY_KB: u64 = 60_000;

/// One heavy action running beside a medium one on one worker, four medium
/// ones filling the other, and a heavy action queued for each of `queued`
/// (their digest bytes): one completion (the running heavy one) would make
/// room for any of them, on that worker only. Returns the worker running
/// the heavy action and the other one, the operation ids of the medium
/// actions on the other, and the queued heavy actions.
async fn a_heavy_action_running_and_queued(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    a: &mut mpsc::Receiver<UpdateForWorker>,
    b: &mut mpsc::Receiver<UpdateForWorker>,
    queued: &[u8],
) -> Result<
    (
        &'static str,
        &'static str,
        Vec<String>,
        Vec<ActionUniqueQualifier>,
    ),
    Error,
> {
    add_action(scheduler, listeners, 1, HEAVY_KB).await?;
    let (on_a, on_b) = (dispatches(a), dispatches(b));
    let (heavy_worker, other) = match (on_a.len(), on_b.len()) {
        (1, 0) => ("a", "b"),
        (0, 1) => ("b", "a"),
        got => panic!("the first heavy action runs on one worker, got {got:?}"),
    };
    for digest in 2..7 {
        add_action(scheduler, listeners, digest, MEDIUM_KB).await?;
    }
    let (on_a, on_b) = (dispatches(a), dispatches(b));
    let (beside_heavy, on_other) = if heavy_worker == "a" {
        (on_a, on_b)
    } else {
        (on_b, on_a)
    };
    assert_eq!(
        (beside_heavy.len(), on_other.len()),
        (1, 4),
        "one medium action beside the heavy one, four on the other worker"
    );
    let mut heavy = Vec::new();
    for digest in queued {
        heavy.push(add_action(scheduler, listeners, *digest, HEAVY_KB).await?);
    }
    assert_eq!(
        (dispatches(a).len(), dispatches(b).len()),
        (0, 0),
        "the queued heavy actions fit neither worker"
    );
    Ok((
        heavy_worker,
        other,
        on_other.into_iter().map(|(id, _)| id).collect(),
        heavy,
    ))
}

/// `a_heavy_action_running_and_queued` with two heavy actions queued.
async fn a_heavy_action_running_and_two_queued(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    a: &mut mpsc::Receiver<UpdateForWorker>,
    b: &mut mpsc::Receiver<UpdateForWorker>,
) -> Result<(&'static str, &'static str, Vec<String>), Error> {
    let (heavy_worker, other, medium_on_other, _) =
        a_heavy_action_running_and_queued(scheduler, listeners, a, b, &[7, 8]).await?;
    Ok((heavy_worker, other, medium_on_other))
}

/// One medium action on `worker` finishes and a medium action that joins
/// the queue now takes the quarter that opened, with `priority`: too small
/// a piece for a heavy action. Returns the newer action's operation id.
async fn a_newer_medium_action_takes_a_quarter(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    worker: &str,
    rx: &mut mpsc::Receiver<UpdateForWorker>,
    finishing: &str,
    digest_byte: u8,
    priority: i32,
) -> Result<String, Error> {
    complete(scheduler, worker, finishing).await?;
    add_action_with_priority(scheduler, listeners, digest_byte, MEDIUM_KB, priority).await?;
    let newer = dispatches(rx);
    assert_eq!(
        memory_of(&newer),
        vec![MEDIUM_KB],
        "the newer medium action takes the room a heavy one cannot use"
    );
    Ok(newer[0].0.clone())
}

/// Heavy actions queue while one of their size runs: one completion would
/// make room for one of them, and until anything newer is placed that is a
/// turn to wait for. But the other worker hands its room out a quarter at
/// a time to medium actions that joined the queue after the heavy ones had
/// waited `hold_after_s`. Once what it has given those, with what it has
/// free, would have held a heavy action, the turn is not coming on its
/// own, and that worker is held for a heavy action though one completion
/// elsewhere would make room for it.
///
/// The worker held is the one that gave its room away, whose room is known
/// to come free. The worker running the first heavy action has the fewest
/// actions and is not held: a hold there would wait on that one action,
/// which is the turn the other queued heavy action already has. Each
/// further hold takes another worker that is giving its room away, as
/// `hold_many_queued_test` shows on a fleet.
#[nativelink_test]
async fn actions_passed_over_while_one_completion_would_fit_them_are_held() -> Result<(), Error> {
    let scheduler = make_scheduler(Options {
        max_held_workers: 2,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    let (heavy_worker, other, medium_on_other) =
        a_heavy_action_running_and_two_queued(&scheduler, &mut listeners, &mut a, &mut b).await?;
    let (heavy_rx, other_rx) = if heavy_worker == "a" {
        (&mut a, &mut b)
    } else {
        (&mut b, &mut a)
    };

    // Waited long enough, but nothing newer has been given room.
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "nothing has passed the heavy actions over yet"
    );

    // One newer medium action, then two: room that would not have held a
    // heavy action even if the worker had kept all of it.
    let mut newer = Vec::new();
    for (index, digest) in [(0, 9), (1, 10)] {
        newer.push(
            a_newer_medium_action_takes_a_quarter(
                &scheduler,
                &mut listeners,
                other,
                other_rx,
                &medium_on_other[index],
                digest,
                DEFAULT_PRIORITY,
            )
            .await?,
        );
        pass_after(&scheduler, 1).await?;
        assert_eq!(
            held(&scheduler).await,
            Vec::<String>::new(),
            "{} of the worker given to newer actions is less than a heavy action needs",
            (index + 1) * 25_000
        );
    }

    // A third quarter opens: with the half given to newer actions that
    // is three quarters of the worker, more than a heavy action needs.
    // That worker is held; the one running the first heavy action, which
    // gave nothing away, is not, though a second hold is allowed.
    complete(&scheduler, other, &medium_on_other[2]).await?;
    pass_after(&scheduler, 1).await?;
    assert_eq!(
        held(&scheduler).await,
        vec![other.to_string()],
        "the worker that gave its room away is held, and only it"
    );

    // The room on the held worker is kept: a medium action queued now gets
    // none of it, and once the worker has drained a queued heavy action
    // runs there, while the first heavy action is still running.
    add_action(&scheduler, &mut listeners, 11, MEDIUM_KB).await?;
    assert_eq!(
        (dispatches(heavy_rx).len(), dispatches(other_rx).len()),
        (0, 0),
        "the held worker takes nothing but its action"
    );
    complete(&scheduler, other, &medium_on_other[3]).await?;
    for operation_id in &newer {
        complete(&scheduler, other, operation_id).await?;
    }
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(
        memory_of(&dispatches(other_rx)),
        vec![HEAVY_KB],
        "the drained worker runs the heavy action it was held for"
    );
    Ok(())
}

/// A build queues its actions in a burst: the medium actions join the
/// queue a moment after the heavy ones, long before those have waited
/// `hold_after_s`, and are still being placed long after. They are behind
/// the heavy actions in the queue all the same, and each one placed once
/// the heavy actions were due a hold is room given away. One placed before
/// that is not: no hold was due then.
#[nativelink_test]
async fn actions_queued_in_a_burst_pass_one_over_once_it_is_due() -> Result<(), Error> {
    let scheduler = make_scheduler(Options {
        max_held_workers: 2,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    let (heavy_worker, other, medium_on_other) =
        a_heavy_action_running_and_two_queued(&scheduler, &mut listeners, &mut a, &mut b).await?;
    let other_rx = if heavy_worker == "a" { &mut b } else { &mut a };

    // The burst, a second behind the heavy actions: no worker has a
    // quarter free, so all of it waits.
    MockClock::advance(Duration::from_secs(1));
    for digest in 9..14 {
        add_action(&scheduler, &mut listeners, digest, MEDIUM_KB).await?;
    }
    assert_eq!(dispatches(other_rx).len(), 0);

    // A quarter opens before the heavy actions are due a hold, and the
    // first of the burst takes it.
    let mut burst_running = Vec::new();
    complete(&scheduler, other, &medium_on_other[0]).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    let placed = dispatches(other_rx);
    assert_eq!(memory_of(&placed), vec![MEDIUM_KB]);
    burst_running.push(placed[0].0.clone());
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());

    // Two more quarters go to the burst once the heavy actions are due.
    // With the one given before, that is three quarters of the worker,
    // but only two count: less than a heavy action needs.
    for index in [1, 2] {
        complete(&scheduler, other, &medium_on_other[index]).await?;
        pass_after(&scheduler, 1).await?;
        let placed = dispatches(other_rx);
        assert_eq!(memory_of(&placed), vec![MEDIUM_KB]);
        burst_running.push(placed[0].0.clone());
        assert_eq!(
            held(&scheduler).await,
            Vec::<String>::new(),
            "{index} of the burst placed since the heavy actions were due is not enough room"
        );
    }

    // A fourth quarter opens: with the two given since the heavy actions
    // were due, the worker would have held one. It is held, and the next
    // of the burst does not get the quarter.
    complete(&scheduler, other, &medium_on_other[3]).await?;
    pass_after(&scheduler, 1).await?;
    assert_eq!(
        held(&scheduler).await,
        vec![other.to_string()],
        "actions that joined before the heavy ones were due still pass them over"
    );
    assert_eq!(dispatches(other_rx).len(), 0);

    for operation_id in &burst_running {
        complete(&scheduler, other, operation_id).await?;
    }
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(
        memory_of(&dispatches(other_rx)),
        vec![HEAVY_KB],
        "the drained worker runs the heavy action it was held for"
    );
    Ok(())
}

/// Fits a worker alone, and beside another of its size once that one
/// finishes.
const HEAVIER_KB: u64 = 80_000;

/// A worker that declined a heavy action while idle is not offered that
/// much again until it reports it free, so it is not a worker the action
/// can be held on, and room it gives to later arrivals is not room the
/// action was passed over for. The only other worker is running the action
/// it waits its turn behind: nothing is held, least of all that one.
#[nativelink_test]
async fn room_on_a_worker_that_declined_idle_is_not_room_given_away() -> Result<(), Error> {
    let scheduler = make_scheduler(Options {
        live_memory_veto: true,
        max_held_workers: 2,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    add_action(&scheduler, &mut listeners, 1, HEAVIER_KB).await?;
    let (on_a, on_b) = (dispatches(&mut a), dispatches(&mut b));
    let (declining, declining_rx) = match (on_a.len(), on_b.len()) {
        (1, 0) => ("b", &mut b),
        (0, 1) => ("a", &mut a),
        got => panic!("the first heavy action runs on one worker, got {got:?}"),
    };

    // The second goes to the idle worker, which declines it and then
    // reports less free than it asks.
    add_action(&scheduler, &mut listeners, 2, HEAVIER_KB).await?;
    let sent = dispatches(declining_rx);
    assert_eq!(memory_of(&sent), vec![HEAVIER_KB]);
    scheduler
        .worker_dispatch_declined(
            &worker_id(declining),
            &OperationId::from(sent[0].0.as_str()),
            "load".to_string(),
            Some(HEAVIER_KB),
        )
        .await?;
    tokio::task::yield_now().await;
    report_free(&scheduler, declining, HEAVIER_KB - 5_000).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(dispatches(declining_rx).len(), 0, "not offered it again");
    assert_eq!(held(&scheduler).await, Vec::<String>::new());

    // A medium action that joins now runs on the worker that declined.
    MockClock::advance(Duration::from_secs(1));
    add_action(&scheduler, &mut listeners, 3, MEDIUM_KB).await?;
    assert_eq!(memory_of(&dispatches(declining_rx)), vec![MEDIUM_KB]);
    pass_after(&scheduler, 1).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "the heavy action could not be held on the worker that gave the room"
    );
    Ok(())
}

/// With replicas sharing a queue, the one the hash names holds for an
/// action. For an action passed over it does so only when its own workers
/// show it, and the workers giving their room away may all be connected to
/// another replica. That replica leaves the owner its turn, as long as a
/// hold may last, and then holds for the action itself.
#[nativelink_test]
async fn an_action_passed_over_here_is_held_for_once_its_owner_had_its_turn() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    let (heavy_worker, other, medium_on_other, heavy) =
        a_heavy_action_running_and_queued(&scheduler, &mut listeners, &mut a, &mut b, &[7]).await?;
    let other_rx = if heavy_worker == "a" { &mut b } else { &mut a };

    // A peer whose workers would fit the heavy action, under whichever
    // name makes the hash give the action to it.
    let local = scheduler.scheduler_id_for_test().to_string();
    let peer = ["!peer", "~peer"]
        .into_iter()
        .find(|peer| {
            let mut owners = vec![local.as_str(), *peer];
            owners.sort_unstable();
            hold_owner(&heavy[0], &owners) == *peer
        })
        .expect("one of the names sorts where the hash points");
    scheduler
        .set_peer_schedulers_for_test(vec![PeerScheduler {
            scheduler_id: peer.to_string(),
            workers: vec![PlatformProperties::new(HashMap::from([(
                "memory_kb".to_string(),
                PlatformPropertyValue::Minimum(WORKER_KB),
            )]))],
            renews_worker_leases: true,
        }])
        .await;

    // The heavy action is passed over on this scheduler's workers.
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    for (index, digest) in [(0, 9), (1, 10)] {
        a_newer_medium_action_takes_a_quarter(
            &scheduler,
            &mut listeners,
            other,
            other_rx,
            &medium_on_other[index],
            digest,
            DEFAULT_PRIORITY,
        )
        .await?;
        pass_after(&scheduler, 1).await?;
    }
    complete(&scheduler, other, &medium_on_other[2]).await?;
    pass_after(&scheduler, 1).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "the peer's turn to hold for it"
    );

    // The clock is three seconds past when the action was due a hold.
    pass_after(&scheduler, MAX_HOLD_S - 4).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "the peer's turn lasts as long as a hold may"
    );
    pass_after(&scheduler, 1).await?;
    assert_eq!(
        held(&scheduler).await,
        vec![other.to_string()],
        "still passed over here after the peer's turn: held for here"
    );
    Ok(())
}

/// Newer actions that are more urgent are placed first by the order of the
/// queue, which is not the heavy actions being passed over: no worker is
/// held until actions no more urgent than they are have taken that room.
#[nativelink_test]
async fn more_urgent_newer_actions_do_not_pass_one_over() -> Result<(), Error> {
    let scheduler = make_scheduler(Options {
        max_held_workers: 2,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    let (heavy_worker, other, medium_on_other) =
        a_heavy_action_running_and_two_queued(&scheduler, &mut listeners, &mut a, &mut b).await?;
    let other_rx = if heavy_worker == "a" { &mut b } else { &mut a };
    pass_after(&scheduler, HOLD_AFTER_S).await?;

    let mut urgent = Vec::new();
    for (index, digest) in [(0, 9), (1, 10), (2, 11)] {
        urgent.push(
            a_newer_medium_action_takes_a_quarter(
                &scheduler,
                &mut listeners,
                other,
                other_rx,
                &medium_on_other[index],
                digest,
                DEFAULT_PRIORITY + 1,
            )
            .await?,
        );
    }
    pass_after(&scheduler, 1).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "more urgent actions placed first are the queue's order"
    );

    // The same room given to newer actions no more urgent than the heavy
    // ones is their being passed over.
    for (index, digest) in [(0, 12), (1, 13)] {
        a_newer_medium_action_takes_a_quarter(
            &scheduler,
            &mut listeners,
            other,
            other_rx,
            &urgent[index],
            digest,
            DEFAULT_PRIORITY,
        )
        .await?;
    }
    complete(&scheduler, other, &urgent[2]).await?;
    pass_after(&scheduler, 1).await?;
    assert_eq!(held(&scheduler).await, vec![other.to_string()]);
    Ok(())
}

/// Room a worker has free but the action cannot use there is not room
/// given away: a worker that reports too little memory free for a heavy
/// action is vetoed for it, whatever the ledger says is left. A small
/// action placed there later took nothing the heavy one was waiting for,
/// so no worker is held.
#[nativelink_test]
async fn room_an_action_cannot_use_is_not_its_being_passed_over() -> Result<(), Error> {
    let scheduler = make_scheduler(Options {
        live_memory_veto: true,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    report_free(&scheduler, "a", 2 * SMALL_KB).await?;
    add_action(&scheduler, &mut listeners, 1, HEAVY_KB).await?;
    assert_eq!(
        dispatches(&mut a).len(),
        0,
        "the worker reports too little free for the heavy action"
    );
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());

    add_action(&scheduler, &mut listeners, 2, SMALL_KB).await?;
    assert_eq!(memory_of(&dispatches(&mut a)), vec![SMALL_KB]);
    pass_after(&scheduler, 1).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "the ledger had room for the heavy action all along; the small one took none of it"
    );
    Ok(())
}

/// An action that ran and comes back to the queue keeps the time it first
/// joined. What was placed while it ran did not pass it over: it was not
/// waiting. It is passed over only by what joins the queue after it has
/// waited `hold_after_s` since it was queued again.
#[nativelink_test]
async fn a_requeued_action_is_not_passed_over_by_what_ran_meanwhile() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    add_action(&scheduler, &mut listeners, 1, HEAVY_KB).await?;
    let (on_a, on_b) = (dispatches(&mut a), dispatches(&mut b));
    let (heavy_worker, other) = match (on_a.len(), on_b.len()) {
        (1, 0) => ("a", "b"),
        (0, 1) => ("b", "a"),
        got => panic!("the heavy action runs on one worker, got {got:?}"),
    };
    let (heavy_rx, other_rx) = if heavy_worker == "a" {
        (&mut a, &mut b)
    } else {
        (&mut b, &mut a)
    };

    // While the heavy action runs, and long after it first joined the
    // queue, medium actions arrive. Leave two on the other worker and none
    // beside the heavy action.
    MockClock::advance(Duration::from_secs(HOLD_AFTER_S + 10));
    for digest in 2..5 {
        add_action(&scheduler, &mut listeners, digest, MEDIUM_KB).await?;
    }
    for (operation_id, _) in dispatches(heavy_rx) {
        complete(&scheduler, heavy_worker, &operation_id).await?;
    }
    let mut medium_on_other: Vec<String> =
        dispatches(other_rx).into_iter().map(|(id, _)| id).collect();
    while medium_on_other.len() > 2 {
        let operation_id = medium_on_other.remove(0);
        complete(&scheduler, other, &operation_id).await?;
    }
    assert_eq!(medium_on_other.len(), 2);

    // The heavy action's worker is lost and the action queues again. The
    // other worker has half its room free: one medium action finishing
    // would make room. Past the wait for a worker it did not fail on,
    // nothing has been placed since it queued again, so nothing is held.
    scheduler.remove_worker(&worker_id(heavy_worker)).await?;
    tokio::task::yield_now().await;
    assert_eq!(
        dispatches(other_rx).len(),
        0,
        "the heavy action does not fit yet"
    );
    // Five seconds back in the queue it is not yet due a hold, though it
    // first joined the queue long ago, and is not counted as left waiting
    // its turn for one.
    pass_after(&scheduler, 5).await?;
    assert_eq!(
        scheduler.waiting_turn_for_test().await,
        AgeBuckets::default(),
        "an action just queued again has not waited `hold_after_s`"
    );
    pass_after(&scheduler, HOLD_AFTER_S - 4).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "what was placed while the action ran did not pass it over"
    );
    // Now it is, by how long it has waited since it was queued again.
    let waiting = scheduler.waiting_turn_for_test().await;
    assert_eq!(waiting.counts().iter().sum::<u64>(), 1);
    assert_eq!(waiting.oldest(), Duration::from_secs(HOLD_AFTER_S + 1));

    // It was only waiting its turn: one medium action finishes and it runs.
    complete(&scheduler, other, &medium_on_other[0]).await?;
    scheduler.do_try_match_for_test().await?;
    tokio::task::yield_now().await;
    assert_eq!(memory_of(&dispatches(other_rx)), vec![HEAVY_KB]);
    Ok(())
}

/// A full fleet served in turn holds nothing: as actions finish the oldest
/// queued action takes the room, so what runs never joined the queue long
/// after what still waits.
#[nativelink_test]
async fn a_queue_served_in_turn_gets_no_hold() -> Result<(), Error> {
    let scheduler = make_scheduler(Options {
        max_held_workers: 2,
        ..Options::default()
    });
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    for digest in 1..9 {
        add_action(&scheduler, &mut listeners, digest, SMALL_KB).await?;
    }
    let mut running: Vec<(&str, String)> = Vec::new();
    running.extend(dispatches(&mut a).into_iter().map(|(id, _)| ("a", id)));
    running.extend(dispatches(&mut b).into_iter().map(|(id, _)| ("b", id)));
    assert_eq!(running.len(), 8);
    // A backlog that arrives over several times `hold_after_s`, and is
    // served one completion at a time, oldest first.
    for digest in 9..15 {
        add_action(&scheduler, &mut listeners, digest, SMALL_KB).await?;
        pass_after(&scheduler, HOLD_AFTER_S / 2).await?;
    }
    for _ in 0..6 {
        let (worker, operation_id) = running.remove(0);
        complete(&scheduler, worker, &operation_id).await?;
        pass_after(&scheduler, HOLD_AFTER_S).await?;
        running.extend(dispatches(&mut a).into_iter().map(|(id, _)| ("a", id)));
        running.extend(dispatches(&mut b).into_iter().map(|(id, _)| ("b", id)));
        assert_eq!(running.len(), 8, "the room went to a queued action");
        assert_eq!(held(&scheduler).await, Vec::<String>::new());
    }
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
    let mut a = add_worker_with(&scheduler, "a", true).await?;
    let mut b = add_worker_with(&scheduler, "b", true).await?;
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

/// Scheduler replicas sharing a queue take turns holding, by a hash of the
/// action over the replicas whose workers would fit it: a peer whose
/// workers would not fit it is never the owner, and when the peer would,
/// this scheduler holds only for the actions that fall to it.
#[nativelink_test]
async fn replicas_take_turns_holding() -> Result<(), Error> {
    let scheduler = make_scheduler(Options::default());
    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    let shape = |memory_kb: u64| {
        PlatformProperties::new(HashMap::from([(
            "memory_kb".to_string(),
            PlatformPropertyValue::Minimum(memory_kb),
        )]))
    };
    // A peer with workers too small for the large action: this scheduler
    // holds for it whatever the hash says.
    scheduler
        .set_peer_schedulers_for_test(vec![PeerScheduler {
            scheduler_id: "peer".to_string(),
            workers: vec![shape(LARGE_KB - 1)],
            renews_worker_leases: true,
        }])
        .await;
    let (_, _, large) =
        two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await.len(), 1);

    // A peer whose workers would fit it: whichever of the two the hash
    // names holds, and the other does not.
    let local = scheduler.scheduler_id_for_test().to_string();
    let mut owners = vec![local.as_str(), "peer"];
    owners.sort_unstable();
    let local_owns = hold_owner(&large, &owners) == local;
    scheduler
        .set_peer_schedulers_for_test(vec![PeerScheduler {
            scheduler_id: "peer".to_string(),
            workers: vec![shape(WORKER_KB)],
            renews_worker_leases: true,
        }])
        .await;
    // The existing hold stands; a fresh one goes by the owner. Expire it
    // and let the cooldown pass, then see whether it comes back.
    pass_after(&scheduler, MAX_HOLD_S).await?;
    assert_eq!(held(&scheduler).await, Vec::<String>::new());
    pass_after(&scheduler, MAX_HOLD_S).await?;
    assert_eq!(
        held(&scheduler).await.len(),
        usize::from(local_owns),
        "held here only when the hash names this scheduler (owner: {})",
        hold_owner(&large, &owners)
    );
    // Another action, which the hash sends to the other owner, shows the
    // turn-taking rather than a fixed verdict.
    let other = loop {
        let digest = u8::try_from(30 + listeners.len()).unwrap_or(250);
        let action = add_action(&scheduler, &mut listeners, digest, LARGE_KB).await?;
        if (hold_owner(&action, &owners) == local) != local_owns {
            break action;
        }
    };
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(
        held(&scheduler).await.len(),
        usize::from(!local_owns),
        "the other action falls to the other owner ({})",
        hold_owner(&other, &owners)
    );
    Ok(())
}

/// A mid-listing rewrite can drop a queued row from a deferred-`LOAD` pass,
/// and concurrent peer dispatches can make a listing incomplete. When a pass
/// reports an incomplete listing, `do_try_match` checks each unseen held action
/// directly in the store:
/// - if the held action is still `Queued`, its worker hold stays intact so
///   smaller actions cannot steal the draining worker;
/// - if the held action is no longer `Queued` (e.g. a peer replica placed it),
///   its hold is released immediately instead of waiting out `max_hold_s`;
/// - holds past `max_hold_s` still expire even while the listing is incomplete;
/// - a complete pass releases any unseen hold without per-action point reads.
#[nativelink_test]
async fn incomplete_listing_verifies_held_actions_directly() -> Result<(), Error> {
    #[derive(MetricsComponent)]
    struct DroppingDb<A: AwaitedActionDb> {
        inner: Arc<A>,
        drop_large: Arc<AtomicBool>,
        mark_incomplete: Arc<AtomicBool>,
    }

    impl<A: AwaitedActionDb> AwaitedActionDb for DroppingDb<A> {
        type Subscriber = A::Subscriber;

        async fn get_awaited_action_by_id(
            &self,
            client_operation_id: &OperationId,
        ) -> Result<Option<Self::Subscriber>, Error> {
            self.inner
                .get_awaited_action_by_id(client_operation_id)
                .await
        }

        async fn get_all_awaited_actions(
            &self,
        ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
            self.inner.get_all_awaited_actions().await
        }

        async fn get_by_operation_id(
            &self,
            operation_id: &OperationId,
        ) -> Result<Option<Self::Subscriber>, Error> {
            self.inner.get_by_operation_id(operation_id).await
        }

        async fn get_range_of_actions(
            &self,
            state: SortedAwaitedActionState,
            start: Bound<SortedAwaitedAction>,
            end: Bound<SortedAwaitedAction>,
            desc: bool,
        ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
            self.get_range_of_actions_tracked(
                state,
                start,
                end,
                desc,
                ActionListingOptions::default(),
            )
            .await
            .map(|(stream, _)| stream)
        }

        async fn get_range_of_actions_tracked(
            &self,
            state: SortedAwaitedActionState,
            start: Bound<SortedAwaitedAction>,
            end: Bound<SortedAwaitedAction>,
            desc: bool,
            options: ActionListingOptions,
        ) -> Result<
            (
                impl Stream<Item = Result<Self::Subscriber, Error>> + Send,
                ListingCompleteness,
            ),
            Error,
        > {
            let (raw_stream, completeness) = self
                .inner
                .get_range_of_actions_tracked(state, start, end, desc, options)
                .await?;
            let mut items: Vec<_> = raw_stream.collect().await;
            if matches!(state, SortedAwaitedActionState::Queued) {
                if self.drop_large.load(Ordering::Acquire) {
                    let mut filtered = Vec::with_capacity(items.len());
                    for item in items {
                        let is_large = match &item {
                            Ok(sub) => sub.borrow().await.is_ok_and(|action| {
                                action
                                    .action_info()
                                    .platform_properties
                                    .get("memory_kb")
                                    .is_some_and(|v| v == &LARGE_KB.to_string())
                            }),
                            Err(_) => false,
                        };
                        if !is_large {
                            filtered.push(item);
                        }
                    }
                    items = filtered;
                }
                if self.mark_incomplete.load(Ordering::Acquire) {
                    completeness.mark_incomplete();
                }
            }
            Ok((futures::stream::iter(items), completeness))
        }

        async fn update_awaited_action(
            &self,
            new_awaited_action: AwaitedAction,
        ) -> Result<(), Error> {
            self.inner.update_awaited_action(new_awaited_action).await
        }

        async fn add_action(
            &self,
            client_operation_id: OperationId,
            action_info: Arc<ActionInfo>,
            no_event_action_timeout: Duration,
        ) -> Result<Self::Subscriber, Error> {
            self.inner
                .add_action(client_operation_id, action_info, no_event_action_timeout)
                .await
        }
    }

    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let spec = SimpleSpec {
        supported_platform_properties: Some(HashMap::from([(
            "memory_kb".to_string(),
            PropertyType::Minimum,
        )])),
        reservation_hold: Some(ReservationHoldSpec {
            hold_after_s: HOLD_AFTER_S,
            max_hold_s: MAX_HOLD_S,
            max_held_workers: 0,
        }),
        client_action_timeout_s: 100_000,
        ..SimpleSpec::default()
    };
    let drop_large = Arc::new(AtomicBool::new(false));
    let mark_incomplete = Arc::new(AtomicBool::new(true));
    let task_change_notify = Arc::new(Notify::new());
    let db_inner = Arc::new(memory_awaited_action_db_factory(
        100_000,
        &task_change_notify,
        MockInstantWrapped::default,
    ));
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &spec,
        DroppingDb {
            inner: db_inner.clone(),
            drop_large: drop_large.clone(),
            mark_incomplete: mark_incomplete.clone(),
        },
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );

    let mut listeners = Listeners::new();
    let mut a = add_worker(&scheduler, "a").await?;
    let mut b = add_worker(&scheduler, "b").await?;
    let (_, _, large_qualifier) =
        two_busy_workers_and_a_large_action(&scheduler, &mut listeners, &mut a, &mut b).await?;
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    let initial_held = held(&scheduler).await;
    assert_eq!(initial_held.len(), 1, "one worker must be held");

    // 1. Simulate the large action dropping out of an incomplete pass while it
    //    is still Queued in the store. The direct store check sees it is still
    //    Queued, so the hold stays intact and small actions cannot steal it.
    drop_large.store(true, Ordering::Release);
    pass_after(&scheduler, 5).await?;
    assert_eq!(
        held(&scheduler).await,
        initial_held,
        "an incomplete listing must preserve a hold whose action is still queued"
    );
    drop(add_action(&scheduler, &mut listeners, 20, SMALL_KB).await?);
    pass_after(&scheduler, 1).await?;
    let (on_a, on_b) = (dispatches(&mut a), dispatches(&mut b));
    let held_dispatches = if initial_held[0] == "a" { on_a } else { on_b };
    assert_eq!(
        held_dispatches,
        Vec::new(),
        "smaller actions must not steal the held worker while the large action is still queued"
    );

    // 2. Simulate a peer replica taking the large action (moving it out of
    //    Queued to Executing) while listings are STILL incomplete. The direct
    //    check sees it is no longer Queued and releases the hold immediately
    //    instead of holding the worker for the full `max_hold_s`.
    let mut queued_stream = db_inner
        .get_range_of_actions(
            SortedAwaitedActionState::Queued,
            Bound::Unbounded,
            Bound::Unbounded,
            true,
        )
        .await?;
    let mut large_action = None;
    while let Some(sub) = queued_stream.next().await {
        let action = sub?.borrow().await?;
        if action.action_info().unique_qualifier == large_qualifier {
            large_action = Some(action);
            break;
        }
    }
    let mut placed_by_peer = large_action.expect("large action must exist in queued state");
    let now = UNIX_EPOCH + MockClock::time();
    let mut next_state = placed_by_peer.state().as_ref().clone();
    next_state.stage = ActionStage::Executing;
    next_state.last_transition_timestamp = now;
    placed_by_peer.set_worker_id(Some(WorkerId("peer-worker".to_string())), now);
    placed_by_peer.worker_set_state(Arc::new(next_state), now);
    db_inner.update_awaited_action(placed_by_peer).await?;

    pass_after(&scheduler, 1).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "an incomplete pass must still release a hold once a direct check confirms the action is no longer queued"
    );

    // 3. Re-establish a hold for a new large action, drop it from incomplete
    //    listings while it stays Queued, and verify holds past `max_hold_s`
    //    still expire.
    drop_large.store(false, Ordering::Release);
    drop(add_action(&scheduler, &mut listeners, 21, LARGE_KB).await?);
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await.len(), 1);
    drop_large.store(true, Ordering::Release);
    pass_after(&scheduler, MAX_HOLD_S).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "expired holds must still be released on an incomplete listing"
    );

    // 4. Re-establish a hold after cooldown, then run a *complete* pass where
    //    the large action is absent: the hold is released immediately.
    drop_large.store(false, Ordering::Release);
    pass_after(&scheduler, MAX_HOLD_S).await?;
    drop(add_action(&scheduler, &mut listeners, 22, LARGE_KB).await?);
    pass_after(&scheduler, HOLD_AFTER_S).await?;
    assert_eq!(held(&scheduler).await.len(), 1);
    mark_incomplete.store(false, Ordering::Release);
    drop_large.store(true, Ordering::Release);
    pass_after(&scheduler, 1).await?;
    assert_eq!(
        held(&scheduler).await,
        Vec::<String>::new(),
        "a complete pass releases the hold once the action is gone"
    );
    Ok(())
}
