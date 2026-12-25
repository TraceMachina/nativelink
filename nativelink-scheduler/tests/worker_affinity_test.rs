// Copyright 2026 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Business Source License, Version 1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may request a copy of the License by emailing contact@nativelink.com.
//
// Use of this module requires an enterprise license agreement, which can be
// attained by emailing contact@nativelink.com or signing up for Nativelink
// Cloud at app.nativelink.com.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use core::time::Duration;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

mod utils {
    pub(crate) mod scheduler_utils;
}

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{
    HistoricalResourceSpec, SchedulerSpec, SimpleSpec, WorkerAffinitySpec,
};
use nativelink_error::{Error, ResultExt};
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::RequestMetadata;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, ConnectionResult, UpdateForWorker, update_for_worker,
};
use nativelink_scheduler::default_scheduler_factory::{
    memory_awaited_action_db_factory, scheduler_factory,
};
use nativelink_scheduler::historical_resource_scheduler::HistoricalResourceScheduler;
use nativelink_scheduler::resource_sketch::{Family, SketchKey};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::{ActionInfoWithProps, Worker};
use nativelink_scheduler::worker_affinity::{MAX_CANDIDATES, WorkerAffinity, key_for};
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, UpdateOperationType,
};
use nativelink_util::origin_event::OriginMetadata;
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::{Notify, mpsc};
use utils::scheduler_utils::make_base_action_info;

const GIB: u64 = 1 << 30;
const WEEK: Duration = Duration::from_hours(7 * 24);

fn key(target: &str) -> SketchKey {
    SketchKey::for_attempt(Some(target), Some("TestRunner"), "c-1")
}

fn worker(n: usize) -> WorkerId {
    WorkerId::from(format!("w{n}"))
}

fn fleet(count: usize) -> HashSet<WorkerId> {
    (1..=count).map(worker).collect()
}

fn affinity(spec: WorkerAffinitySpec) -> WorkerAffinity {
    WorkerAffinity::new(&spec, WEEK)
}

#[test]
fn small_inputs_get_no_affinity_and_cost_no_memory() {
    let affinity = affinity(WorkerAffinitySpec::default());
    affinity.observe(&key("//small"), &worker(1), GIB - 1, 500, 100);
    assert!(affinity.plan(&key("//small"), 100).is_none());
    assert!(affinity.is_empty());
}

#[test]
fn large_inputs_prefer_the_worker_that_ran_them() {
    let affinity = affinity(WorkerAffinitySpec::default());
    affinity.observe(&key("//big"), &worker(7), 2 * GIB, 30_000, 100);
    let plan = affinity.plan(&key("//big"), 100).expect("2 GiB is large");
    let pool = plan.pool(&fleet(500), &[]);
    assert_eq!(pool.len(), 3);
    assert_eq!(pool[0], worker(7));
    assert!(plan.is_warm(&worker(7)));
    assert!(!plan.is_warm(&pool[1]));
}

#[test]
fn the_pool_never_exceeds_candidates_on_any_fleet() {
    for candidates in 1..=MAX_CANDIDATES {
        let affinity = affinity(WorkerAffinitySpec {
            candidates,
            ..WorkerAffinitySpec::default()
        });
        for n in 1..=40 {
            affinity.observe(&key("//big"), &worker(n), 2 * GIB, 0, 100 + n as u64);
        }
        let plan = affinity.plan(&key("//big"), 200).expect("large");
        for size in [0, 1, 2, 3, 10, 500] {
            let pool = plan.pool(&fleet(size), &[]);
            assert!(pool.len() <= candidates);
            assert_eq!(pool.len(), candidates.min(size));
            let unique: HashSet<_> = pool.iter().collect();
            assert_eq!(unique.len(), pool.len(), "no worker appears twice");
        }
    }
}

#[test]
fn most_recent_runs_lead_and_the_oldest_fall_off() {
    let affinity = affinity(WorkerAffinitySpec::default());
    for (n, t) in [(1, 100), (2, 101), (3, 102), (4, 103)] {
        affinity.observe(&key("//big"), &worker(n), 2 * GIB, 0, t);
    }
    let plan = affinity.plan(&key("//big"), 110).expect("large");
    assert_eq!(
        plan.pool(&fleet(4), &[]),
        vec![worker(4), worker(3), worker(2)]
    );
    assert!(
        !plan.is_warm(&worker(1)),
        "only the last three are remembered"
    );

    // A rerun on a remembered worker moves it to the front.
    affinity.observe(&key("//big"), &worker(2), 2 * GIB, 0, 111);
    let plan = affinity.plan(&key("//big"), 112).expect("large");
    assert_eq!(
        plan.pool(&fleet(4), &[]),
        vec![worker(2), worker(4), worker(3)]
    );
}

#[test]
fn a_directory_cache_hit_keeps_affinity_on() {
    // A warm worker serves the inputs from its directory cache and reports
    // few bytes; the key stays large and the worker stays first.
    let affinity = affinity(WorkerAffinitySpec::default());
    affinity.observe(&key("//big"), &worker(1), 4 * GIB, 60_000, 100);
    affinity.observe(&key("//big"), &worker(2), 1024, 5, 101);
    let plan = affinity.plan(&key("//big"), 102).expect("still large");
    assert_eq!(plan.pool(&fleet(2), &[])[0], worker(2));
}

#[test]
fn ineligible_and_avoided_workers_are_left_out() {
    let affinity = affinity(WorkerAffinitySpec::default());
    affinity.observe(&key("//big"), &worker(1), 2 * GIB, 0, 100);
    affinity.observe(&key("//big"), &worker(2), 2 * GIB, 0, 101);
    let plan = affinity.plan(&key("//big"), 102).expect("large");
    let eligible: HashSet<WorkerId> = (2..=10).map(worker).collect();
    let pool = plan.pool(&eligible, &[worker(2)]);
    assert!(!pool.contains(&worker(1)), "w1 cannot run it");
    assert!(!pool.contains(&worker(2)), "w2 is avoided");
    assert!(pool.iter().all(|id| eligible.contains(id)));
    assert_eq!(pool.len(), 3);
}

#[test]
fn filled_members_are_stable_when_another_worker_leaves() {
    let affinity = affinity(WorkerAffinitySpec::default());
    affinity.observe(&key("//big"), &worker(1), 2 * GIB, 0, 100);
    let plan = affinity.plan(&key("//big"), 100).expect("large");
    let before = plan.pool(&fleet(100), &[]);
    let leaving = (1..=100)
        .map(worker)
        .find(|id| !before.contains(id))
        .expect("most workers are outside the pool");
    let mut smaller = fleet(100);
    smaller.remove(&leaving);
    assert_eq!(plan.pool(&smaller, &[]), before);
}

#[test]
fn different_keys_spread_over_different_workers() {
    let affinity = affinity(WorkerAffinitySpec::default());
    let mut filled = HashSet::new();
    for n in 0..50 {
        let target = format!("//big:{n}");
        affinity.observe(&key(&target), &worker(1), 2 * GIB, 0, 100);
        let plan = affinity.plan(&key(&target), 100).expect("large");
        filled.extend(plan.pool(&fleet(500), &[]).into_iter().skip(1));
    }
    assert!(filled.len() > 50, "fills do not pile onto a few workers");
}

#[test]
fn the_wait_is_capped_by_the_input_fetch_it_saves() {
    let affinity = affinity(WorkerAffinitySpec {
        max_wait_s: 60,
        ..WorkerAffinitySpec::default()
    });
    let queued = UNIX_EPOCH + Duration::from_secs(1_000);

    affinity.observe(&key("//quick"), &worker(1), 2 * GIB, 12_000, 100);
    let plan = affinity.plan(&key("//quick"), 100).expect("large");
    assert_eq!(
        plan.wait_until(queued),
        Some(queued + Duration::from_secs(12))
    );

    affinity.observe(&key("//slow"), &worker(1), 2 * GIB, 600_000, 100);
    let plan = affinity.plan(&key("//slow"), 100).expect("large");
    assert_eq!(
        plan.wait_until(queued),
        Some(queued + Duration::from_mins(1))
    );

    let no_wait = WorkerAffinity::new(
        &WorkerAffinitySpec {
            max_wait_s: 0,
            ..WorkerAffinitySpec::default()
        },
        WEEK,
    );
    no_wait.observe(&key("//big"), &worker(1), 2 * GIB, 12_000, 100);
    let plan = no_wait.plan(&key("//big"), 100).expect("large");
    assert_eq!(plan.wait_until(SystemTime::now()), None);
}

#[test]
fn a_key_is_forgotten_after_the_window() {
    let affinity = WorkerAffinity::new(&WorkerAffinitySpec::default(), Duration::from_secs(100));
    affinity.observe(&key("//big"), &worker(1), 2 * GIB, 0, 1_000);
    assert!(affinity.plan(&key("//big"), 1_100).is_some());
    assert!(affinity.plan(&key("//big"), 1_101).is_none());
    // A small run after the window starts the key over, below the threshold.
    affinity.observe(&key("//big"), &worker(2), 1024, 0, 1_200);
    assert!(affinity.plan(&key("//big"), 1_200).is_none());
}

#[test]
fn a_slow_outlier_fetch_ages_out() {
    // One fetch took ten minutes; every cold run since took 30 s. The wait
    // must follow the runs since, not the one bad sample.
    let affinity = affinity(WorkerAffinitySpec {
        candidates: 1,
        max_wait_s: 600,
        ..WorkerAffinitySpec::default()
    });
    let queued = UNIX_EPOCH + Duration::from_secs(1_000);
    affinity.observe(&key("//big"), &worker(1), 2 * GIB, 600_000, 100);
    for n in 2..=8 {
        affinity.observe(&key("//big"), &worker(n), 2 * GIB, 30_000, 100 + n as u64);
    }
    let plan = affinity.plan(&key("//big"), 200).expect("large");
    let wait = plan
        .wait_until(queued)
        .expect("it waits")
        .duration_since(queued)
        .expect("after queued");
    assert!(wait < Duration::from_secs(40), "{wait:?}");
}

#[test]
fn warm_runs_do_not_age_the_cold_fetch_away() {
    // Once the key runs only where its inputs are, it reports little
    // fetched; that is the affinity working, not the inputs shrinking.
    let affinity = affinity(WorkerAffinitySpec::default());
    affinity.observe(&key("//big"), &worker(1), 2 * GIB, 30_000, 100);
    for t in 101..=150 {
        affinity.observe(&key("//big"), &worker(1), 1024, 5, t);
    }
    let plan = affinity.plan(&key("//big"), 150).expect("still large");
    assert_eq!(
        plan.wait_until(UNIX_EPOCH),
        Some(UNIX_EPOCH + Duration::from_secs(30))
    );
}

#[test]
fn actions_without_a_target_are_keyed_by_command_not_mnemonic() {
    // A client that sends a mnemonic but no target: one large compile must
    // not switch affinity on for every compile.
    let action = |command: u8| {
        let mut info =
            (*make_base_action_info(UNIX_EPOCH, DigestInfo::new([command; 32], 1))).clone();
        info.command_digest = DigestInfo::new([command; 32], 1);
        ActionInfoWithProps {
            inner: Arc::new(info),
            platform_properties: PlatformProperties::default(),
            origin_metadata: OriginMetadata {
                identity: String::new(),
                bazel_metadata: Some(RequestMetadata {
                    action_mnemonic: "CppCompile".into(),
                    ..RequestMetadata::default()
                }),
            },
            scheduler_start_execute_event_id: None,
        }
    };
    let (one, two) = (key_for(&action(1)), key_for(&action(2)));
    assert_ne!(one, two);
    assert_eq!(one.family(), Family::Command);
    let affinity = affinity(WorkerAffinitySpec::default());
    affinity.observe(&one, &worker(1), 2 * GIB, 30_000, 100);
    assert!(affinity.plan(&one, 100).is_some());
    assert!(affinity.plan(&two, 100).is_none());
}

#[test]
fn keys_beyond_max_keys_evict_the_least_recently_run() {
    let affinity = affinity(WorkerAffinitySpec {
        max_keys: 2,
        ..WorkerAffinitySpec::default()
    });
    for (target, t) in [("//a", 100), ("//b", 101), ("//c", 102)] {
        affinity.observe(&key(target), &worker(1), 2 * GIB, 0, t);
    }
    assert_eq!(affinity.len(), 2);
    assert!(affinity.plan(&key("//a"), 103).is_none());
    assert!(affinity.plan(&key("//c"), 103).is_some());
}

#[test]
fn validation_rejects_what_the_matcher_cannot_honour() {
    let ok = WorkerAffinitySpec::default();
    assert!(WorkerAffinity::validate(&ok, true).is_ok());
    assert!(
        WorkerAffinity::validate(&ok, false).is_err(),
        "affinity learns from worker reports"
    );
    for candidates in [0, MAX_CANDIDATES + 1] {
        let spec = WorkerAffinitySpec {
            candidates,
            ..WorkerAffinitySpec::default()
        };
        assert!(WorkerAffinity::validate(&spec, true).is_err());
    }
    let spec = WorkerAffinitySpec {
        max_keys: 0,
        ..WorkerAffinitySpec::default()
    };
    assert!(WorkerAffinity::validate(&spec, true).is_err());
}

#[test]
fn the_config_parses_with_defaults() {
    let spec: WorkerAffinitySpec = serde_json::from_str("{}").expect("all fields default");
    assert_eq!(spec.candidates, 3);
    assert_eq!(spec.min_input_bytes, GIB);
    assert_eq!(spec.max_wait_s, 60);
    let spec: WorkerAffinitySpec = serde_json::from_str(
        r#"{ "candidates": 2, "min_input_bytes": "512MiB", "max_wait_s": "30s" }"#,
    )
    .expect("explicit fields parse");
    assert_eq!(spec.candidates, 2);
    assert_eq!(spec.min_input_bytes, 512 << 20);
    assert_eq!(spec.max_wait_s, 30);
}

fn historical_spec(
    learn_from_workers: bool,
    worker_affinity: Option<WorkerAffinitySpec>,
) -> HistoricalResourceSpec {
    HistoricalResourceSpec {
        hints_file: String::new(),
        refresh_interval_s: 0,
        learn_from_workers,
        mnemonic_fallback: true,
        headroom_percent: 0,
        window_days: 7,
        memory_budget_bytes: 16 << 20,
        snapshot_store: None,
        replica_id: String::new(),
        snapshot_interval_s: 0,
        cpu_property_name: "cpu_count".to_string(),
        memory_property_name: "memory_kb".to_string(),
        disk_property_name: "disk_kb".to_string(),
        gpu_property_name: "gpu_count".to_string(),
        gpu_memory_property_name: "gpu_memory_kb".to_string(),
        classes: vec![],
        default_class: None,
        class_by_mnemonic: HashMap::new(),
        class_by_timeout: vec![],
        cold_start: None,
        worker_affinity,
        scheduler: Box::new(SchedulerSpec::Simple(SimpleSpec::default())),
    }
}

#[nativelink_test]
async fn the_factory_refuses_affinity_without_learning() -> Result<(), Error> {
    let spec = historical_spec(false, Some(WorkerAffinitySpec::default()));
    let result = scheduler_factory(
        &SchedulerSpec::HistoricalResource(spec),
        &StoreManager::new(),
        None,
    )
    .await;
    let err = result.err().expect("learning is required");
    assert!(err.to_string().contains("learn_from_workers"), "{err}");
    Ok(())
}

const NOW_TIME: u64 = 10_000;

async fn connect(
    scheduler: &SimpleScheduler,
    worker_id: &WorkerId,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    let (tx, mut rx) = mpsc::channel(64);
    // One action at a time, so a worker running one is busy.
    let worker = Worker::new(
        worker_id.clone(),
        PlatformProperties::default(),
        tx,
        NOW_TIME,
        1,
    );
    scheduler
        .add_worker(worker)
        .await
        .err_tip(|| "Failed to add worker")?;
    tokio::task::yield_now().await;
    let Some(update_for_worker::Update::ConnectionResult(ConnectionResult { .. })) =
        rx.recv().await.expect("connected").update
    else {
        panic!("expected a ConnectionResult first");
    };
    Ok(rx)
}

/// Every action here has the same command and no target or mnemonic, so
/// all of them share one affinity key.
async fn submit(
    scheduler: &SimpleScheduler,
    digest_byte: u8,
) -> Result<Box<dyn ActionStateResult>, Error> {
    let insert = UNIX_EPOCH + Duration::from_secs(NOW_TIME);
    let action_info = make_base_action_info(insert, DigestInfo::new([digest_byte; 32], 512));
    let listener = scheduler
        .add_action(OperationId::default(), action_info)
        .await;
    tokio::task::yield_now().await;
    listener
}

fn started(update: Option<UpdateForWorker>) -> OperationId {
    match update.and_then(|u| u.update) {
        Some(update_for_worker::Update::StartAction(exec)) => {
            OperationId::from(exec.operation_id.as_str())
        }
        other => panic!("expected a StartAction, got {other:?}"),
    }
}

async fn next_start(rx: &mut mpsc::Receiver<UpdateForWorker>) -> OperationId {
    started(
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("no dispatch to the worker within 5 s"),
    )
}

async fn nothing_for(rx: &mut mpsc::Receiver<UpdateForWorker>) -> bool {
    tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_err()
}

/// A scheduler under a `historical_resource` layer with worker affinity,
/// two one-action workers, and the notify that wakes its matching pass.
struct Fleet {
    scheduler: Arc<SimpleScheduler>,
    worker_scheduler: Arc<dyn WorkerScheduler>,
    notify: Arc<Notify>,
    rx: [mpsc::Receiver<UpdateForWorker>; 2],
}

async fn fleet_with_affinity(affinity: WorkerAffinitySpec) -> Result<Fleet, Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let sketch = Arc::new(HistoricalResourceScheduler::sketch_from_spec(
        &historical_spec(true, Some(affinity)),
    ));
    sketch.set_worker_affinity(Arc::new(WorkerAffinity::new(&affinity, WEEK)));
    let notify = Arc::new(Notify::new());
    let (scheduler, worker_scheduler) = SimpleScheduler::new_with_fleet_exchange_interval(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(0, &notify.clone(), MockInstantWrapped::default),
        || async move {},
        notify.clone(),
        MockInstantWrapped::default,
        None,
        Some(sketch),
        Duration::from_hours(1),
    );
    let rx = [
        connect(&scheduler, &worker(1)).await?,
        connect(&scheduler, &worker(2)).await?,
    ];
    Ok(Fleet {
        scheduler,
        worker_scheduler,
        notify,
        rx,
    })
}

/// Runs one action to completion, reporting `input_bytes` fetched in
/// `input_fetch_ms`. Returns the index of the worker that ran it.
async fn run_first(
    fleet: &mut Fleet,
    input_bytes: u64,
    input_fetch_ms: u64,
) -> Result<usize, Error> {
    run_first_with(fleet, input_bytes, 0, input_fetch_ms).await
}

/// As `run_first`, with `input_cached_bytes` of the inputs already in the
/// worker's local store.
async fn run_first_with(
    fleet: &mut Fleet,
    input_bytes: u64,
    input_cached_bytes: u64,
    input_fetch_ms: u64,
) -> Result<usize, Error> {
    let _listener = submit(&fleet.scheduler, 1).await?;
    let [rx1, rx2] = &mut fleet.rx;
    let (ran, operation_id) = tokio::select! {
        update = rx1.recv() => (0, started(update)),
        update = rx2.recv() => (1, started(update)),
    };
    let worker_id = worker(ran + 1);
    fleet
        .worker_scheduler
        .record_action_resource_usage(
            &worker_id,
            &operation_id,
            ActionResourceUsage {
                input_bytes,
                input_cached_bytes,
                input_fetch_ms,
                ..ActionResourceUsage::default()
            },
        )
        .await?;
    fleet
        .scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                ActionResult::default(),
            )),
        )
        .await?;
    Ok(ran)
}

#[nativelink_test]
async fn without_large_inputs_the_strategy_pick_stands() -> Result<(), Error> {
    // The control for the test below: with small inputs there is no
    // affinity, and least recently used sends the next action to the other
    // worker. Were it to pick the same worker anyway, the test below would
    // prove nothing.
    let mut fleet = fleet_with_affinity(WorkerAffinitySpec::default()).await?;
    let ran = run_first(&mut fleet, 1024, 5).await?;
    let _second = submit(&fleet.scheduler, 2).await?;
    let other = 1 - ran;
    next_start(&mut fleet.rx[other]).await;
    assert!(nothing_for(&mut fleet.rx[ran]).await);
    Ok(())
}

#[nativelink_test]
async fn inputs_already_in_the_local_store_get_no_affinity() -> Result<(), Error> {
    // 2 GiB of inputs, every byte already in the worker's local store (a
    // toolchain all workers hold): nothing was fetched, so going back saves
    // nothing, and least recently used picks as in the control above.
    let mut fleet = fleet_with_affinity(WorkerAffinitySpec::default()).await?;
    let ran = run_first_with(&mut fleet, 2 * GIB, 2 * GIB, 30_000).await?;
    let _second = submit(&fleet.scheduler, 2).await?;
    let other = 1 - ran;
    next_start(&mut fleet.rx[other]).await;
    assert!(nothing_for(&mut fleet.rx[ran]).await);
    Ok(())
}

#[nativelink_test]
async fn a_matching_pass_returns_large_inputs_to_their_worker_and_waits_boundedly()
-> Result<(), Error> {
    // The pool is exactly the warm worker, so its being busy is what makes
    // the next action wait.
    let mut fleet = fleet_with_affinity(WorkerAffinitySpec {
        candidates: 1,
        max_wait_s: 60,
        ..WorkerAffinitySpec::default()
    })
    .await?;
    let warm = run_first(&mut fleet, 2 * GIB, 30_000).await?;
    let cold = 1 - warm;

    // Least recently used would now pick the cold worker (see the control
    // above); the action goes back to the worker that holds its inputs.
    let _second = submit(&fleet.scheduler, 2).await?;
    let second_op = next_start(&mut fleet.rx[warm]).await;
    assert!(
        nothing_for(&mut fleet.rx[cold]).await,
        "the cold worker was not chosen"
    );

    // The warm worker is busy with it. The next one waits for it rather
    // than download 2 GiB on the free worker, and the pass arms the wake-up
    // for the end of that wait: the 30 s fetch, under the 60 s cap.
    let _third = submit(&fleet.scheduler, 3).await?;
    fleet.scheduler.do_try_match_for_test().await?;
    assert!(
        nothing_for(&mut fleet.rx[cold]).await,
        "the action waited for its worker"
    );
    let wake = fleet
        .scheduler
        .next_wake_for_test()
        .expect("a wake-up is armed");
    assert!(
        wake > Duration::ZERO && wake <= Duration::from_secs(30),
        "the wait ends within the fetch it saves: {wake:?}"
    );

    // Past the wait, the free worker takes it.
    MockClock::advance(Duration::from_secs(31));
    assert_eq!(fleet.scheduler.next_wake_for_test(), Some(Duration::ZERO));
    fleet.notify.notify_one();
    let third_op = next_start(&mut fleet.rx[cold]).await;
    assert_ne!(third_op, second_op);
    Ok(())
}
