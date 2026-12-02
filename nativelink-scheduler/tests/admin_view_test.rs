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

//! The admin API's pod drains and view, on the memory backend and on the
//! journaled one over a fake Redis: what a provisioner drains stays
//! drained across restarts and failovers, and what a worker drains for
//! itself does not.

use core::time::Duration;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_config::stores::{EvictionPolicy, RedisSpec};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::UpdateForWorker;
use nativelink_redis_tester::FakeRedisBackend;
use nativelink_scheduler::api_worker_scheduler::ApiWorkerScheduler;
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::journal::{
    Journal, JournalSink, JournalSleep, SnapshotCursor, SnapshotSource,
};
use nativelink_scheduler::leader_lease::{LeaderDuties, LeaseTiming};
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_scheduler::pod_facts::EXPIRE_AFTER;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager};
use nativelink_util::action_messages::WorkerId;
use nativelink_util::instant_wrapper::{InstantWrapper, MockInstantWrapped};
use nativelink_util::leadership::Leadership;
use nativelink_util::platform_properties::PlatformProperties;
use nativelink_util::store_trait::SchedulerStore;
use pretty_assertions::assert_eq;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use utils::scheduler_utils::on_the_mock_clock;

mod utils {
    pub(crate) mod scheduler_utils;
}

type Fake = FakeRedisBackend<RedisSubscriptionManager>;
type Db = MemoryAwaitedActionDb<MockInstantWrapped, fn() -> MockInstantWrapped>;

const LEASE: &str = "pod-a/1 7 10.0.0.5:9090";
const WORKER_TIMEOUT: Duration = Duration::from_secs(5);
const WITHIN: Duration = Duration::from_secs(2);
const START_S: u64 = 1_000;

const UUIDS: [&str; 3] = [
    "0f8c2d3e-4a5b-4c6d-8e9f-0a1b2c3d4e5f",
    "1f8c2d3e4a5b4c6d8e9f0a1b2c3d4e5f",
    "2f8c2d3e-4a5b-4c6d-8e9f-0a1b2c3d4e5f",
];

/// A worker id as the chart makes it: the pod name and a UUID, nothing
/// between.
fn worker_of(pod: &str, n: usize) -> WorkerId {
    WorkerId(format!("{pod}{}", UUIDS[n]))
}

fn now() -> SystemTime {
    UNIX_EPOCH + MockClock::time()
}

fn spec() -> SimpleSpec {
    SimpleSpec {
        supported_platform_properties: Some(std::collections::HashMap::from([
            ("cpu_count".to_string(), PropertyType::Minimum),
            ("memory_kb".to_string(), PropertyType::Minimum),
        ])),
        live_memory_veto: Some("memory_kb".to_string()),
        worker_timeout_s: WORKER_TIMEOUT.as_secs(),
        client_action_timeout_s: 60,
        ..SimpleSpec::default()
    }
}

struct Leader {
    scheduler: Arc<SimpleScheduler>,
    workers: Arc<ApiWorkerScheduler>,
    // Kept for the journal's tasks; a leader dropped stops appending.
    journal: Option<Arc<Journal>>,
}

fn memory_leader() -> Leader {
    let notify = Arc::new(Notify::new());
    let (scheduler, _) = SimpleScheduler::new_with_callback(
        &spec(),
        memory_awaited_action_db_factory(0, &notify, MockInstantWrapped::default),
        || async move {},
        notify,
        MockInstantWrapped::default,
        None,
    );
    Leader {
        workers: scheduler.worker_scheduler().clone(),
        scheduler,
        journal: None,
    }
}

fn sleep() -> JournalSleep {
    Arc::new(|duration| Box::pin(MockInstantWrapped::default().sleep(duration)))
}

/// A leader on `fake` that has replayed what it holds, as a new leader
/// does before it opens. `queue_cap` bytes of queue degrade its journal.
async fn redis_leader(fake: &Fake, queue_cap: usize) -> Result<Leader, Error> {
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
    let journal = Journal::with_queue_cap(
        store,
        Some(leadership),
        LeaseTiming::for_worker_timeout(WORKER_TIMEOUT),
        sleep(),
        queue_cap,
    );
    let db: Db = MemoryAwaitedActionDb::new_with_journal(
        &EvictionPolicy {
            max_seconds: 600,
            ..Default::default()
        },
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationIdFn::default(),
        Some(journal.clone()),
    );
    let (scheduler, _) = SimpleScheduler::new_with_callback(
        &spec(),
        db,
        || async move {},
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        None,
    );
    scheduler.prepare().await?;
    Ok(Leader {
        workers: scheduler.worker_scheduler().clone(),
        scheduler,
        journal: Some(journal),
    })
}

fn fake() -> Fake {
    MockClock::set_time(Duration::from_secs(START_S));
    let fake = Fake::new();
    fake.set_clock(MockClock::time);
    fake
}

/// Both backends, each a fresh leader.
async fn leaders() -> Result<Vec<(&'static str, Leader, Option<Fake>)>, Error> {
    MockClock::set_time(Duration::from_secs(START_S));
    let fake = fake();
    Ok(vec![
        ("memory", memory_leader(), None),
        ("redis", redis_leader(&fake, usize::MAX).await?, Some(fake)),
    ])
}

async fn connect(
    leader: &Leader,
    worker_id: &WorkerId,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    let (tx, mut rx) = mpsc::channel(16);
    leader
        .scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::default(),
            tx,
            MockClock::time().as_secs(),
            4,
        ))
        .await?;
    rx.recv().await.expect("the connection result");
    Ok(rx)
}

async fn is_draining(leader: &Leader, worker_id: &WorkerId) -> bool {
    leader
        .workers
        .worker_snapshot()
        .await
        .into_iter()
        .find(|worker| worker.id == worker_id.0)
        .expect("connected")
        .is_draining
}

/// A drain posted for a pod drains its registration at once and every
/// later one before it can be matched, a restart under a new id included;
/// a pod whose name the first is a prefix of is left alone.
#[nativelink_test]
async fn a_drain_by_pod_covers_later_registrations() -> Result<(), Error> {
    for (backend, leader, _fake) in leaders().await? {
        let first = worker_of("workers-1", 0);
        let other = worker_of("workers-12", 0);
        let _first_rx = connect(&leader, &first).await?;
        let _other_rx = connect(&leader, &other).await?;
        let (registrations, landed) = leader
            .workers
            .drain_pod("workers-1", true, now(), WITHIN)
            .await?;
        assert!(landed, "{backend}");
        assert_eq!(registrations.len(), 1, "{backend}");
        assert!(registrations[0].is_draining, "{backend}");
        assert!(!is_draining(&leader, &other).await, "{backend}");

        leader.scheduler.remove_worker(&first).await?;
        let restarted = worker_of("workers-1", 1);
        let _restarted_rx = connect(&leader, &restarted).await?;
        assert!(is_draining(&leader, &restarted).await, "{backend}");

        let (registrations, _) = leader
            .workers
            .drain_pod("workers-1", false, now(), WITHIN)
            .await?;
        assert!(!registrations[0].is_draining, "{backend}");
    }
    Ok(())
}

/// A worker's own drain as it goes away is its registration's alone: the
/// container restarted in the same pod, under the same id or a new one,
/// takes work.
#[nativelink_test]
async fn a_workers_own_drain_does_not_outlive_its_registration() -> Result<(), Error> {
    for (backend, leader, _fake) in leaders().await? {
        let worker = worker_of("workers-1", 0);
        let _rx = connect(&leader, &worker).await?;
        leader.scheduler.set_drain_worker(&worker, true).await?;
        assert!(is_draining(&leader, &worker).await, "{backend}");
        // An undrain of the pod leaves the worker's own drain.
        leader
            .workers
            .drain_pod("workers-1", false, now(), WITHIN)
            .await?;
        assert!(is_draining(&leader, &worker).await, "{backend}");

        leader.scheduler.remove_worker(&worker).await?;
        let _rx = connect(&leader, &worker).await?;
        assert!(!is_draining(&leader, &worker).await, "{backend}");
        let restarted = worker_of("workers-1", 1);
        let _restarted_rx = connect(&leader, &restarted).await?;
        assert!(!is_draining(&leader, &restarted).await, "{backend}");
    }
    Ok(())
}

/// Waits on the mock clock for the store's snapshot pointer to change.
async fn next_snapshot(fake: &Fake) {
    let before = fake.string("ss_current");
    let changed = on_the_mock_clock(
        async {
            while fake.string("ss_current") == before {
                tokio::task::yield_now().await;
            }
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(changed.is_some(), "no snapshot was written");
}

/// A drain survives failovers: a leader taking over two hours after it,
/// whose first snapshot runs at once, keeps it for the workers that
/// reconnect late, and the leader after that still drains them.
#[nativelink_test]
async fn a_drain_survives_a_failover_and_the_first_snapshot_after_it() -> Result<(), Error> {
    let fake = fake();
    let first = redis_leader(&fake, usize::MAX).await?;
    let (_, landed) = first
        .workers
        .drain_pod("workers-1", true, now(), WITHIN)
        .await?;
    assert!(landed);
    drop(first);

    MockClock::advance(EXPIRE_AFTER * 2);
    let second = redis_leader(&fake, usize::MAX).await?;
    next_snapshot(&fake).await;
    drop(second);

    MockClock::advance(EXPIRE_AFTER / 2);
    let third = redis_leader(&fake, usize::MAX).await?;
    let late = worker_of("workers-1", 2);
    let _rx = connect(&third, &late).await?;
    assert!(is_draining(&third, &late).await);
    Ok(())
}

/// Lifting one worker's drain through the v1 route lifts its pod's too,
/// durably: the next leader drains no later registration of the pod.
#[nativelink_test]
async fn a_v1_undrain_lifts_the_pods_drain_durably() -> Result<(), Error> {
    let fake = fake();
    let leader = redis_leader(&fake, usize::MAX).await?;
    let worker = worker_of("workers-1", 0);
    let _rx = connect(&leader, &worker).await?;
    leader
        .workers
        .drain_pod("workers-1", true, now(), WITHIN)
        .await?;
    on_the_mock_clock(
        leader.scheduler.admin_set_drain_worker(&worker, false),
        WITHIN,
    )
    .await
    .expect("answered within the bound")?;
    assert!(!is_draining(&leader, &worker).await);
    drop(leader);

    let successor = redis_leader(&fake, usize::MAX).await?;
    let restarted = worker_of("workers-1", 1);
    let _restarted_rx = connect(&successor, &restarted).await?;
    assert!(!is_draining(&successor, &restarted).await);
    Ok(())
}

/// An expiry and a registration at the hour serialise on the pod's lock:
/// a registration that comes first keeps the drain in the snapshot, and
/// one that comes after the expiry is not drained, here or by a successor.
#[nativelink_test]
async fn expiry_racing_a_registration_is_decided_once() -> Result<(), Error> {
    for (backend, leader, fake) in leaders().await? {
        leader
            .workers
            .drain_pod("workers-1", true, now(), WITHIN)
            .await?;
        leader
            .workers
            .drain_pod("workers-2", true, now(), WITHIN)
            .await?;
        MockClock::advance(EXPIRE_AFTER + Duration::from_secs(1));

        let registered = worker_of("workers-1", 0);
        let _rx = connect(&leader, &registered).await?;
        assert!(is_draining(&leader, &registered).await, "{backend}");
        let lines = leader.workers.pod_facts().snapshot_lines(now());
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("fact drain workers-1 ")),
            "{backend}: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("fact drain workers-2 ")),
            "{backend}: {lines:?}"
        );
        let late = worker_of("workers-2", 0);
        let _late_rx = connect(&leader, &late).await?;
        assert!(!is_draining(&leader, &late).await, "{backend}");
        if let Some(fake) = &fake {
            // The expiry deleted the fact in the journal too, so replay does
            // not bring it back. Batches land in order: once this lands,
            // so has the deletion.
            let (_, landed) = leader
                .workers
                .drain_pod("workers-3", true, now(), WITHIN)
                .await?;
            assert!(landed);
            drop(leader);
            let successor = redis_leader(fake, usize::MAX).await?;
            let again = worker_of("workers-2", 1);
            let _again_rx = connect(&successor, &again).await?;
            assert!(!is_draining(&successor, &again).await);
        }
    }
    Ok(())
}

/// A degraded journal may drop the record, so the drain is not answered as
/// durable, now or when posted again; memory still drains the pod.
#[nativelink_test]
async fn a_degraded_journal_does_not_answer_a_drain_as_landed() -> Result<(), Error> {
    let fake = fake();
    let leader = redis_leader(&fake, 0).await?;
    let worker = worker_of("workers-1", 0);
    let _rx = connect(&leader, &worker).await?;
    for _ in 0..2 {
        let (registrations, landed) = leader
            .workers
            .drain_pod("workers-1", true, now(), WITHIN)
            .await?;
        assert!(!landed);
        assert!(registrations[0].is_draining);
    }
    Ok(())
}

/// The provisioner's reading of the view and the drain answer, field for
/// field: `cloud-platform worker-provisioner/crates/scheduler-admin`.
mod provisioner {
    use std::collections::BTreeMap;

    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    pub(crate) struct View {
        pub api_version: u32,
        pub generation: u64,
        pub started_at_ms: u64,
        pub leading_for_ms: u64,
        pub served_at_ms: u64,
        pub queue_complete: bool,
        #[serde(default)]
        pub incomplete_reason: Option<String>,
        #[serde(default)]
        pub worker_timeout_ms: u64,
        #[serde(default)]
        pub supported_platform_properties: BTreeMap<String, String>,
        #[serde(default)]
        pub workers: Vec<WorkerV2>,
        #[serde(default)]
        pub demand: Vec<DemandGroup>,
        #[serde(default)]
        pub not_dispatchable: u64,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    pub(crate) struct WorkerV2 {
        pub id: String,
        #[serde(default)]
        pub running_actions: u32,
        #[serde(default)]
        pub max_inflight_tasks: u64,
        #[serde(default)]
        pub is_paused: bool,
        #[serde(default)]
        pub is_draining: bool,
        #[serde(default)]
        pub last_update_timestamp: u64,
        #[serde(default)]
        pub platform_properties: BTreeMap<String, String>,
        #[serde(default)]
        pub available_platform_properties: BTreeMap<String, String>,
        #[serde(default)]
        pub free_memory_kb: Option<u64>,
        #[serde(default = "connected_default")]
        pub connected: bool,
        #[serde(default)]
        pub registered_at_ms: u64,
        #[serde(default)]
        pub last_busy_ms: Option<u64>,
        #[serde(default)]
        pub draining_since_ms: Option<u64>,
        #[serde(default)]
        pub drain_source: Option<String>,
        #[serde(default)]
        pub free_slots: Option<u32>,
    }

    const fn connected_default() -> bool {
        true
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    pub(crate) struct DemandGroup {
        #[serde(default)]
        pub platform_properties: BTreeMap<String, String>,
        #[serde(default)]
        pub priority: i32,
        pub count: u64,
        pub oldest_queued_ms: u64,
        #[serde(default)]
        pub newest_queued_ms: u64,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    pub(crate) struct DrainAnswer {
        pub generation: u64,
        pub pod: String,
        pub draining: bool,
        #[serde(default)]
        pub registrations: Vec<DrainedRegistration>,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    pub(crate) struct DrainedRegistration {
        pub id: String,
        #[serde(default = "connected_default")]
        pub connected: bool,
        #[serde(default)]
        pub running_actions: u32,
        pub is_draining: bool,
    }
}

const GOLDEN_VIEW: &str = r#"{"api_version":2,"generation":7,"started_at_ms":1000000,"leading_for_ms":5000,"served_at_ms":1005000,"queue_complete":false,"incomplete_reason":"import_partial","worker_timeout_ms":5000,"supported_platform_properties":{"cpu_count":"minimum"},"workers":[{"id":"workers-10f8c2d3e-4a5b-4c6d-8e9f-0a1b2c3d4e5f","running_actions":1,"max_inflight_tasks":4,"is_paused":false,"is_draining":true,"last_update_timestamp":1000,"platform_properties":{"cpu_count":"8"},"available_platform_properties":{"cpu_count":"6"},"free_memory_kb":1024,"connected":true,"registered_at_ms":999000,"last_busy_ms":1004000,"draining_since_ms":1002000,"drain_source":"admin","free_slots":0},{"id":"workers-2","running_actions":2,"max_inflight_tasks":0,"is_paused":false,"is_draining":false,"last_update_timestamp":0,"platform_properties":{},"available_platform_properties":{},"free_memory_kb":null,"connected":false,"registered_at_ms":1000000,"last_busy_ms":null,"draining_since_ms":null,"drain_source":null,"free_slots":null}],"demand":[{"platform_properties":{"cpu_count":"2"},"priority":5,"count":3,"oldest_queued_ms":990000,"newest_queued_ms":995000}],"not_dispatchable":1}"#;

/// The view the scheduler serialises is exactly the golden one, and the
/// provisioner's structs read every field of it.
#[nativelink_test]
async fn the_view_parses_as_the_provisioner_reads_it() -> Result<(), Error> {
    use std::collections::{BTreeMap, HashMap};

    use nativelink_config::schedulers::PropertyType;
    use nativelink_scheduler::admin::{DemandGroup, View, WorkerV2};
    use nativelink_scheduler::worker_scheduler::WorkerSummary;

    let summary = |id: &str| WorkerSummary {
        id: id.to_string(),
        running_actions: 0,
        max_inflight_tasks: 0,
        is_paused: false,
        is_draining: false,
        last_update_timestamp: 0,
        platform_properties: HashMap::new(),
        available_platform_properties: HashMap::new(),
        free_memory_kb: None,
    };
    let view = View {
        api_version: 2,
        generation: 7,
        started_at_ms: 1_000_000,
        leading_for_ms: 5_000,
        served_at_ms: 1_005_000,
        queue_complete: false,
        incomplete_reason: Some("import_partial"),
        worker_timeout_ms: 5_000,
        supported_platform_properties: BTreeMap::from([(
            "cpu_count".to_string(),
            PropertyType::Minimum,
        )]),
        workers: vec![
            WorkerV2 {
                summary: WorkerSummary {
                    running_actions: 1,
                    max_inflight_tasks: 4,
                    is_draining: true,
                    last_update_timestamp: 1_000,
                    platform_properties: HashMap::from([("cpu_count".into(), "8".into())]),
                    available_platform_properties: HashMap::from([(
                        "cpu_count".into(),
                        "6".into(),
                    )]),
                    free_memory_kb: Some(1_024),
                    ..summary(&worker_of("workers-1", 0).0)
                },
                connected: true,
                registered_at_ms: 999_000,
                last_busy_ms: Some(1_004_000),
                draining_since_ms: Some(1_002_000),
                drain_source: Some("admin"),
                free_slots: Some(0),
            },
            WorkerV2 {
                summary: WorkerSummary {
                    running_actions: 2,
                    ..summary("workers-2")
                },
                connected: false,
                registered_at_ms: 1_000_000,
                last_busy_ms: None,
                draining_since_ms: None,
                drain_source: None,
                free_slots: None,
            },
        ],
        demand: vec![DemandGroup {
            platform_properties: BTreeMap::from([("cpu_count".into(), "2".into())]),
            priority: 5,
            count: 3,
            oldest_queued_ms: 990_000,
            newest_queued_ms: 995_000,
        }],
        not_dispatchable: 1,
    };
    assert_eq!(serde_json::to_string(&view).unwrap(), GOLDEN_VIEW);
    let read: provisioner::View = serde_json::from_str(GOLDEN_VIEW).unwrap();
    assert_eq!(read.workers[0].drain_source.as_deref(), Some("admin"));
    assert!(!read.workers[1].connected);
    assert_eq!(read.workers[1].free_slots, None);
    assert_eq!(read.demand[0].count, 3);
    assert_eq!(read.not_dispatchable, 1);

    // And a live view and drain answer, on both backends.
    for (backend, leader, _fake) in leaders().await? {
        let worker = worker_of("workers-1", 0);
        let _rx = connect(&leader, &worker).await?;
        let answer = leader.scheduler.admin_drain_pod("workers-1", true).await?;
        let answer: provisioner::DrainAnswer = serde_json::from_str(&answer).unwrap();
        assert_eq!(
            (
                answer.pod.as_str(),
                answer.draining,
                answer.registrations.len()
            ),
            ("workers-1", true, 1),
            "{backend}"
        );
        let read: provisioner::View =
            serde_json::from_slice(&leader.scheduler.admin_view().await?).unwrap();
        assert_eq!(read.api_version, 2, "{backend}");
        assert_eq!(read.generation, answer.generation, "{backend}");
        assert_eq!(read.workers[0].drain_source.as_deref(), Some("admin"));
        assert_eq!(
            read.supported_platform_properties
                .get("memory_kb")
                .map(String::as_str),
            Some("minimum")
        );
    }
    Ok(())
}

async fn view_of(leader: &Leader) -> Result<provisioner::View, Error> {
    Ok(serde_json::from_slice(&leader.scheduler.admin_view().await?).expect("the view reads"))
}

/// The generation is the lease's while one is held, and fixed for the
/// process without one; `leading_for_ms` is the scheduler's own count.
#[nativelink_test]
async fn the_view_names_its_generation_and_how_long_it_has_led() -> Result<(), Error> {
    use nativelink_scheduler::admin::AdminViews;
    use nativelink_util::operation_state_manager::ClientStateManager;

    MockClock::set_time(Duration::from_secs(START_S));
    let leader = memory_leader();
    let first = view_of(&leader).await?;
    MockClock::advance(Duration::from_secs(5));
    let later = view_of(&leader).await?;
    assert_eq!(first.generation, later.generation);
    assert_eq!(later.started_at_ms, START_S * 1_000);
    assert_eq!(later.leading_for_ms, 5_000);

    let leasing = Leadership::shared();
    leasing.observe(Some(Arc::from(LEASE)));
    let operations: Arc<dyn ClientStateManager> = leader.scheduler.clone();
    let views = AdminViews::new(
        leader.workers.clone(),
        operations,
        leasing,
        Arc::new(now),
        WORKER_TIMEOUT,
        Duration::from_mins(1),
        &std::collections::HashMap::new(),
    );
    assert_eq!(views.generation(), 7);
    Ok(())
}

/// Readers within a second share one build; a drain makes the next read
/// build again.
#[nativelink_test]
async fn views_within_a_second_are_served_from_the_cache() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(START_S));
    let leader = memory_leader();
    let builds = || leader.scheduler.admin_views().stats().builds;
    let reads = (0..5).map(|_| leader.scheduler.admin_view());
    for read in futures::future::join_all(reads).await {
        read?;
    }
    view_of(&leader).await?;
    assert_eq!(builds(), 1);
    MockClock::advance(Duration::from_secs(1));
    view_of(&leader).await?;
    assert_eq!(builds(), 2);
    leader.scheduler.admin_drain_pod("workers-1", true).await?;
    view_of(&leader).await?;
    assert_eq!(builds(), 3);
    Ok(())
}

async fn queue(leader: &Leader, client: &str, digest: u8, cpu: &str) -> Result<(), Error> {
    use nativelink_util::common::DigestInfo;
    use nativelink_util::operation_state_manager::ClientStateManager;

    let mut action = utils::scheduler_utils::make_base_action_info(
        UNIX_EPOCH + MockClock::time(),
        DigestInfo::new([digest; 32], 1),
    );
    Arc::make_mut(&mut action).platform_properties =
        std::collections::HashMap::from([("cpu_count".to_string(), cpu.to_string())]);
    drop(
        leader
            .scheduler
            .add_action(
                nativelink_util::action_messages::OperationId::from(client),
                action,
            )
            .await?,
    );
    Ok(())
}

/// Queued operations are grouped by their properties and priority, the
/// matcher's order kept; one whose client has gone quiet past the client
/// timeout leaves `demand` for `not_dispatchable`.
#[nativelink_test]
async fn demand_groups_count_each_property_map() -> Result<(), Error> {
    use nativelink_scheduler::admin::{QueuedDemand, group_demand};

    let queued = |seen_s: u64, priority: i32, cpu: &str, since_s: u64| QueuedDemand {
        operation_id: format!("{seen_s}-{priority}-{cpu}-{since_s}"),
        queued_since_ms: since_s * 1_000,
        priority,
        platform_properties: std::collections::HashMap::from([(
            "cpu_count".to_string(),
            cpu.to_string(),
        )]),
        client_last_seen_ms: Some(seen_s * 1_000),
    };
    let (groups, not_dispatchable) = group_demand(
        vec![
            queued(100, 0, "2", 10),
            queued(100, 0, "2", 5),
            queued(100, 5, "2", 20),
            queued(30, 0, "2", 1),
        ],
        Duration::from_mins(1),
        UNIX_EPOCH + Duration::from_secs(100),
    );
    assert_eq!(not_dispatchable, 1);
    let shape: Vec<(i32, u64, u64, u64)> = groups
        .iter()
        .map(|group| {
            (
                group.priority,
                group.count,
                group.oldest_queued_ms,
                group.newest_queued_ms,
            )
        })
        .collect();
    assert_eq!(shape, vec![(5, 1, 20_000, 20_000), (0, 2, 5_000, 10_000)]);

    for (backend, leader, _fake) in leaders().await? {
        queue(&leader, "a", 2, "2").await?;
        queue(&leader, "b", 3, "2").await?;
        queue(&leader, "c", 4, "8").await?;
        let view = view_of(&leader).await?;
        let mut counts: Vec<(String, u64)> = view
            .demand
            .iter()
            .map(|group| (group.platform_properties["cpu_count"].clone(), group.count))
            .collect();
        counts.sort();
        assert_eq!(
            counts,
            vec![("2".to_string(), 2), ("8".to_string(), 1)],
            "{backend}"
        );
        assert_eq!(view.not_dispatchable, 0, "{backend}");
        assert!(view.queue_complete, "{backend}");
    }
    Ok(())
}

/// `free_slots` is the inflight limit less what runs, `null` without a
/// limit, and unaffected by the memory veto, whose room is
/// `free_memory_kb`.
#[nativelink_test]
async fn free_slots_for_an_unlimited_and_a_vetoed_worker() -> Result<(), Error> {
    use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::WorkerLoad;

    for (backend, leader, _fake) in leaders().await? {
        let vetoed = worker_of("workers-1", 0);
        let _vetoed_rx = connect(&leader, &vetoed).await?;
        leader
            .scheduler
            .worker_keep_alive_received(
                &vetoed,
                MockClock::time().as_secs(),
                Some(WorkerLoad {
                    free_memory_kb: 1,
                    ..Default::default()
                }),
            )
            .await?;
        let (tx, mut rx) = mpsc::channel(16);
        let unlimited = worker_of("workers-2", 0);
        leader
            .scheduler
            .add_worker(Worker::new(
                unlimited.clone(),
                PlatformProperties::default(),
                tx,
                MockClock::time().as_secs(),
                0,
            ))
            .await?;
        rx.recv().await.expect("the connection result");
        let view = view_of(&leader).await?;
        let row = |id: &WorkerId| {
            view.workers
                .iter()
                .find(|worker| worker.id == id.0)
                .expect("listed")
        };
        assert_eq!(row(&vetoed).free_slots, Some(4), "{backend}");
        assert_eq!(row(&vetoed).free_memory_kb, Some(1), "{backend}");
        assert_eq!(row(&unlimited).free_slots, None, "{backend}");
    }
    Ok(())
}

/// A replay that found a batch missing leaves the queue incomplete for one
/// client timeout, by when every client of a lost operation has come back
/// or gone.
#[nativelink_test]
async fn a_missing_batch_makes_the_queue_incomplete() -> Result<(), Error> {
    let fake = fake();
    let leader = redis_leader(&fake, usize::MAX).await?;
    queue(&leader, "a", 1, "2").await?;
    let lost = fake.string("sj_head").expect("a batch");
    queue(&leader, "b", 2, "2").await?;
    drop(leader);
    assert_eq!(fake.evict_prefix(&format!("sj_{lost}")), 1);

    let successor = redis_leader(&fake, usize::MAX).await?;
    let view = view_of(&successor).await?;
    assert!(!view.queue_complete);
    assert_eq!(view.incomplete_reason.as_deref(), Some("import_partial"));
    MockClock::advance(Duration::from_secs(61));
    assert!(view_of(&successor).await?.queue_complete);
    Ok(())
}

/// A degraded journal makes the queue incomplete and a drain unanswered.
#[nativelink_test]
async fn a_degraded_journal_makes_the_queue_incomplete_and_a_drain_unavailable() -> Result<(), Error>
{
    let fake = fake();
    let leader = redis_leader(&fake, 0).await?;
    queue(&leader, "a", 1, "2").await?;
    let view = view_of(&leader).await?;
    assert_eq!(view.incomplete_reason.as_deref(), Some("journal_degraded"));
    let refused = leader
        .scheduler
        .admin_drain_pod("workers-1", true)
        .await
        .expect_err("not durable");
    assert_eq!(refused.code, nativelink_error::Code::Unavailable);
    Ok(())
}

/// L: 50,000 queued and 20 readers of the view every 100 ms for three
/// seconds of the scheduler's clock. At most one build a second, each
/// holding a lock briefly, and a matching pass run beside the readers is
/// not slower than without them.
#[nativelink_test]
#[ignore = "load: about a minute in a debug build, with wall-clock bounds"]
async fn fifty_thousand_queued_and_twenty_readers_every_100_ms() -> Result<(), Error> {
    use std::time::Instant as WallClock;

    use nativelink_util::common::DigestInfo;
    use nativelink_util::operation_state_manager::ClientStateManager;

    const QUEUED: u32 = 50_000;
    MockClock::set_time(Duration::from_secs(START_S));
    let leader = memory_leader();
    let mut listeners = Vec::with_capacity(QUEUED as usize);
    for n in 0..QUEUED {
        let mut digest = [0u8; 32];
        digest[..4].copy_from_slice(&n.to_le_bytes());
        let mut action = utils::scheduler_utils::make_base_action_info(
            UNIX_EPOCH + MockClock::time(),
            DigestInfo::new(digest, 1),
        );
        Arc::make_mut(&mut action).platform_properties =
            std::collections::HashMap::from([("cpu_count".to_string(), (n % 8).to_string())]);
        listeners.push(
            leader
                .scheduler
                .add_action(
                    nativelink_util::action_messages::OperationId::from(format!("client-{n}")),
                    action,
                )
                .await?,
        );
    }
    let pass = || async {
        let started = WallClock::now();
        leader.scheduler.do_try_match_for_test().await?;
        Ok::<_, Error>(started.elapsed())
    };
    let mut alone = Vec::new();
    for _ in 0..5 {
        alone.push(pass().await?);
    }
    let mut beside = Vec::new();
    let mut holds = Vec::new();
    let mut builds_seen = 0;
    for _ in 0..30 {
        let reads = futures::future::join_all((0..20).map(|_| leader.scheduler.admin_view()));
        let (reads, took) = futures::join!(reads, pass());
        for read in reads {
            read?;
        }
        beside.push(took?);
        let stats = leader.scheduler.admin_views().stats();
        if stats.builds > builds_seen {
            builds_seen = stats.builds;
            holds.push(stats.workers_hold);
        }
        MockClock::advance(Duration::from_millis(100));
    }
    let view = view_of(&leader).await?;
    assert_eq!(
        view.demand.iter().map(|group| group.count).sum::<u64>(),
        u64::from(QUEUED)
    );
    assert_eq!(view.demand.len(), 8);
    // 3 s of readers, and the read above: four seconds' worth at most.
    assert!(builds_seen <= 4, "{builds_seen} builds in three seconds");
    let median = |mut times: Vec<Duration>| {
        times.sort();
        times[times.len() / 2]
    };
    holds.sort();
    let (alone, beside) = (median(alone), median(beside));
    tracing::info!(
        ?alone,
        ?beside,
        lock_hold_max = ?holds.last(),
        builds = builds_seen,
        "view under 20 readers with 50,000 queued"
    );
    assert!(
        beside <= alone * 2 + Duration::from_millis(50),
        "a pass took {beside:?} beside the readers, {alone:?} alone"
    );
    assert!(
        holds
            .last()
            .is_some_and(|hold| *hold < Duration::from_millis(500)),
        "{holds:?}"
    );
    drop(listeners);
    Ok(())
}

/// A snapshot that stops on its first slice and never becomes current.
struct Stalled;

#[async_trait::async_trait]
impl SnapshotSource for Stalled {
    async fn slice(&self, _cursor: &mut SnapshotCursor) -> Option<Vec<String>> {
        core::future::pending().await
    }

    async fn operations(&self) -> usize {
        0
    }
}

/// A drain a full store dropped, posted again while the recovery snapshot
/// is still being written, is answered only once a record of it lands: a
/// leader that dies before that snapshot is current leaves its successor
/// draining the pod. A record dropped earlier never counts as landed.
#[nativelink_test]
async fn a_drain_posted_again_during_recovery_is_answered_only_once_it_lands() -> Result<(), Error>
{
    let fake = fake();
    let leader = redis_leader(&fake, usize::MAX).await?;
    let journal = leader.journal.clone().expect("journaled");
    fake.set_out_of_memory(true);
    let (_, landed) = on_the_mock_clock(
        leader.workers.drain_pod("workers-1", true, now(), WITHIN),
        WITHIN * 2,
    )
    .await
    .expect("answered")?;
    assert!(!landed);
    assert!(journal.is_degraded());
    let dropped = journal.push(vec!["fact probe x {}".to_string()]);

    fake.set_out_of_memory(false);
    let term = journal.term();
    let recovering = journal.clone();
    let _stalled = nativelink_util::spawn!("stalled_snapshot", async move {
        drop(recovering.snapshot(term, &Stalled).await);
    });
    while journal.is_degraded() {
        tokio::task::yield_now().await;
    }
    assert!(!journal.landed(dropped, WITHIN).await?, "a dropped record");
    let (_, landed) = on_the_mock_clock(
        leader.workers.drain_pod("workers-1", true, now(), WITHIN),
        WITHIN * 2,
    )
    .await
    .expect("answered")?;
    assert!(landed);
    drop(leader);

    let successor = redis_leader(&fake, usize::MAX).await?;
    let worker = worker_of("workers-1", 0);
    let _rx = connect(&successor, &worker).await?;
    assert!(is_draining(&successor, &worker).await);
    Ok(())
}

/// A worker of a drained pod that then drains itself to go away stays
/// draining when the pod's drain is lifted.
#[nativelink_test]
async fn a_workers_own_drain_outlasts_its_pods_undrain() -> Result<(), Error> {
    for (backend, leader, _fake) in leaders().await? {
        let worker = worker_of("workers-1", 0);
        let _rx = connect(&leader, &worker).await?;
        leader
            .workers
            .drain_pod("workers-1", true, now(), WITHIN)
            .await?;
        leader.scheduler.set_drain_worker(&worker, true).await?;
        let (registrations, _) = leader
            .workers
            .drain_pod("workers-1", false, now(), WITHIN)
            .await?;
        assert!(registrations[0].is_draining, "{backend}");
        let view = view_of(&leader).await?;
        assert_eq!(
            view.workers[0].drain_source.as_deref(),
            Some("worker"),
            "{backend}"
        );
    }
    Ok(())
}

/// A queue listing that waits until opened, fails or panics, and counts
/// how often it is asked: one ask per view build.
#[derive(nativelink_metric::MetricsComponent)]
struct Listing {
    calls: core::sync::atomic::AtomicUsize,
    mode: core::sync::atomic::AtomicU8,
    open: tokio::sync::Semaphore,
}

const WAIT: u8 = 0;
const FAIL: u8 = 1;
const PANIC: u8 = 2;

impl Listing {
    fn calls(&self) -> usize {
        self.calls.load(core::sync::atomic::Ordering::Acquire)
    }

    async fn until_calls(&self, calls: usize) -> bool {
        for _ in 0..10_000 {
            if self.calls() >= calls {
                return true;
            }
            tokio::task::yield_now().await;
        }
        false
    }
}

#[async_trait::async_trait]
impl nativelink_util::operation_state_manager::ClientStateManager for Listing {
    async fn add_action(
        &self,
        _client_operation_id: nativelink_util::action_messages::OperationId,
        _action_info: Arc<nativelink_util::action_messages::ActionInfo>,
    ) -> Result<Box<dyn nativelink_util::operation_state_manager::ActionStateResult>, Error> {
        Err(nativelink_error::make_err!(
            nativelink_error::Code::Unimplemented,
            "a listing only"
        ))
    }

    async fn filter_operations(
        &self,
        _filter: nativelink_util::operation_state_manager::OperationFilter,
    ) -> Result<nativelink_util::operation_state_manager::ActionStateResultStream<'_>, Error> {
        self.calls
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        match self.mode.load(core::sync::atomic::Ordering::Acquire) {
            FAIL => Err(nativelink_error::make_err!(
                nativelink_error::Code::Unavailable,
                "the listing failed"
            )),
            PANIC => panic!("the listing panicked"),
            _ => {
                self.open.acquire().await.expect("open").forget();
                Ok(Box::pin(futures::stream::empty()))
            }
        }
    }
}

/// A read after an invalidate never joins a build that began before it; a
/// failed build is not tried again for a second; and a build that panics
/// leaves nothing in flight.
#[nativelink_test]
async fn the_view_cache_follows_its_epoch_and_backs_off_failures() -> Result<(), Error> {
    use core::sync::atomic::Ordering;

    use nativelink_scheduler::admin::AdminViews;

    MockClock::set_time(Duration::from_secs(START_S));
    let leader = memory_leader();
    let listing = Arc::new(Listing {
        calls: core::sync::atomic::AtomicUsize::new(0),
        mode: core::sync::atomic::AtomicU8::new(WAIT),
        open: tokio::sync::Semaphore::new(0),
    });
    let views = AdminViews::new(
        leader.workers.clone(),
        listing.clone(),
        Leadership::alone(),
        Arc::new(now),
        WORKER_TIMEOUT,
        Duration::from_mins(1),
        &std::collections::HashMap::new(),
    );
    let first = {
        let views = views.clone();
        nativelink_util::spawn!("first_view", async move { views.view().await })
    };
    assert!(listing.until_calls(1).await);
    views.invalidate();
    let second = {
        let views = views.clone();
        nativelink_util::spawn!("second_view", async move { views.view().await })
    };
    assert!(
        listing.until_calls(2).await,
        "the read after the invalidate joined the earlier build"
    );
    listing.open.add_permits(2);
    first.await.expect("joined")?;
    second.await.expect("joined")?;

    listing.mode.store(FAIL, Ordering::Release);
    views.invalidate();
    assert!(views.view().await.is_err());
    assert!(views.view().await.is_err());
    assert_eq!(listing.calls(), 3, "a failed build was tried again at once");
    MockClock::advance(Duration::from_secs(1));
    assert!(views.view().await.is_err());
    assert_eq!(listing.calls(), 4);

    listing.mode.store(PANIC, Ordering::Release);
    MockClock::advance(Duration::from_secs(1));
    assert!(views.view().await.is_err());
    listing.mode.store(WAIT, Ordering::Release);
    listing.open.add_permits(1);
    MockClock::advance(Duration::from_secs(1));
    views.view().await?;
    assert_eq!(listing.calls(), 6);
    Ok(())
}

/// Runs nothing and cannot list what it has executing.
#[derive(nativelink_metric::MetricsComponent)]
struct Unlistable {
    _fails: (),
}

#[async_trait::async_trait]
impl nativelink_util::operation_state_manager::WorkerStateManager for Unlistable {
    async fn update_operation(
        &self,
        _operation_id: &nativelink_util::action_messages::OperationId,
        _worker_id: &WorkerId,
        _update: nativelink_util::operation_state_manager::UpdateOperationType,
    ) -> Result<(), Error> {
        Ok(())
    }

    async fn is_executing_on_worker(
        &self,
        _operation_id: &nativelink_util::action_messages::OperationId,
        _worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        Ok(false)
    }

    async fn executing_by_worker(
        &self,
    ) -> Result<
        std::collections::HashMap<WorkerId, Vec<nativelink_util::action_messages::OperationId>>,
        Error,
    > {
        Err(nativelink_error::make_err!(
            nativelink_error::Code::Unavailable,
            "the store is unreachable"
        ))
    }
}

/// A view that cannot list the executing operations fails rather than
/// leave out the workers holding them.
#[nativelink_test]
async fn a_view_without_the_executing_listing_fails() -> Result<(), Error> {
    use nativelink_config::schedulers::WorkerAllocationStrategy;
    use nativelink_scheduler::admin::AdminViews;
    use nativelink_scheduler::platform_property_manager::PlatformPropertyManager;
    use nativelink_scheduler::worker_registry::WorkerRegistry;

    MockClock::set_time(Duration::from_secs(START_S));
    let leader = memory_leader();
    let workers = ApiWorkerScheduler::new(
        Arc::new(Unlistable { _fails: () }),
        Arc::new(PlatformPropertyManager::new(
            std::collections::HashMap::new(),
        )),
        WorkerAllocationStrategy::default(),
        None,
        None,
        None,
        None,
        None,
        Arc::new(Notify::new()),
        WORKER_TIMEOUT.as_secs(),
        60,
        0,
        Arc::new(WorkerRegistry::new()),
        None,
        None,
    );
    let views = AdminViews::new(
        workers,
        leader.scheduler.clone(),
        Leadership::alone(),
        Arc::new(now),
        WORKER_TIMEOUT,
        Duration::from_mins(1),
        &std::collections::HashMap::new(),
    );
    let failed = views.view().await.expect_err("no listing, no view");
    assert!(
        failed.message_string().contains("the store is unreachable"),
        "{failed:?}"
    );
    Ok(())
}

/// Stepping down and taking over each make the next read build afresh,
/// and a takeover starts a new generation's clock.
#[nativelink_test]
async fn a_role_change_makes_the_next_view_build_afresh() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(START_S));
    let leader = memory_leader();
    let builds = || leader.scheduler.admin_views().stats().builds;
    view_of(&leader).await?;
    assert_eq!(builds(), 1);
    leader.scheduler.step_down("a test").await;
    view_of(&leader).await?;
    assert_eq!(builds(), 2, "the view outlived a step down");
    MockClock::advance(Duration::from_millis(500));
    leader.scheduler.take_over().await;
    let view = view_of(&leader).await?;
    assert_eq!(builds(), 3, "the view outlived a takeover");
    assert_eq!(view.started_at_ms, START_S * 1_000 + 500);
    Ok(())
}

/// Lifting one registration's drain through the v1 route lifts its pod's
/// on every registration of the pod, since the pod's record goes.
#[nativelink_test]
async fn a_v1_undrain_lifts_every_registration_of_the_pod() -> Result<(), Error> {
    for (backend, leader, _fake) in leaders().await? {
        let first = worker_of("workers-1", 0);
        let second = worker_of("workers-1", 1);
        let _first_rx = connect(&leader, &first).await?;
        let _second_rx = connect(&leader, &second).await?;
        leader
            .workers
            .drain_pod("workers-1", true, now(), WITHIN)
            .await?;
        on_the_mock_clock(
            leader.scheduler.admin_set_drain_worker(&first, false),
            WITHIN,
        )
        .await
        .expect("answered within the bound")?;
        assert!(!is_draining(&leader, &first).await, "{backend}");
        assert!(!is_draining(&leader, &second).await, "{backend}");
    }
    Ok(())
}

/// A pod's last busy time is when its last action completed, not its last
/// keepalive, and a successor reads the same.
#[nativelink_test]
async fn last_busy_is_the_completion_time_and_survives_a_failover() -> Result<(), Error> {
    use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker;
    use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId};
    use nativelink_util::common::DigestInfo;
    use nativelink_util::operation_state_manager::{ClientStateManager, UpdateOperationType};

    for (backend, leader, fake) in leaders().await? {
        let worker = worker_of("workers-1", 0);
        let mut rx = connect(&leader, &worker).await?;
        drop(
            leader
                .scheduler
                .add_action(
                    OperationId::from("client-a"),
                    utils::scheduler_utils::make_base_action_info(
                        UNIX_EPOCH + MockClock::time(),
                        DigestInfo::new([1; 32], 1),
                    ),
                )
                .await?,
        );
        on_the_mock_clock(leader.scheduler.do_try_match_for_test(), WITHIN)
            .await
            .expect("a pass")?;
        let operation_id = loop {
            match rx.recv().await.and_then(|message| message.update) {
                Some(update_for_worker::Update::StartAction(start)) => break start.operation_id,
                Some(_) => {}
                None => panic!("{backend}: never dispatched"),
            }
        };
        MockClock::advance(Duration::from_secs(30));
        let completed_ms = nativelink_scheduler::pod_facts::epoch_ms(now());
        on_the_mock_clock(
            leader.scheduler.update_action(
                &worker,
                &OperationId::from(operation_id.as_str()),
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    ActionResult::default(),
                )),
            ),
            WITHIN,
        )
        .await
        .expect("answered")?;
        let view = view_of(&leader).await?;
        assert_eq!(
            view.workers[0].last_busy_ms,
            Some(completed_ms),
            "{backend}"
        );
        if let Some(fake) = &fake {
            // Batches land in order: once this lands, so has the busy fact.
            let (_, landed) = leader
                .workers
                .drain_pod("workers-9", true, now(), WITHIN)
                .await?;
            assert!(landed);
            drop(leader);
            let successor = redis_leader(fake, usize::MAX).await?;
            assert_eq!(
                successor.workers.pod_facts().view(now())["workers-1"].last_busy_ms,
                Some(completed_ms)
            );
        }
    }
    Ok(())
}

/// Holds every record pushed until `land`, as a store that has not
/// answered yet.
#[derive(Debug)]
struct HeldRecords {
    pushed: std::sync::atomic::AtomicU64,
    landed: tokio::sync::watch::Sender<u64>,
}

impl HeldRecords {
    fn new() -> Self {
        Self {
            pushed: std::sync::atomic::AtomicU64::new(0),
            landed: tokio::sync::watch::channel(0).0,
        }
    }

    fn land(&self) {
        self.landed.send_replace(u64::MAX);
    }
}

#[async_trait::async_trait]
impl JournalSink for HeldRecords {
    fn push(&self, lines: Vec<String>) -> u64 {
        let count = lines.len() as u64;
        self.pushed
            .fetch_add(count, std::sync::atomic::Ordering::SeqCst)
            + count
    }

    async fn durable(&self, ticket: u64) -> Result<(), Error> {
        drop(
            self.landed
                .subscribe()
                .wait_for(|landed| *landed >= ticket)
                .await,
        );
        Ok(())
    }

    async fn read(&self) -> Result<nativelink_scheduler::journal::Replayed, Error> {
        Ok(nativelink_scheduler::journal::Replayed::default())
    }

    fn begin(&self, _source: Arc<dyn SnapshotSource>) {}
}

/// A completion's update defers its waits to one, after the worker lock:
/// the pod's busy record the completion writes joins that wait, so the
/// result is accepted only once the record has landed.
#[nativelink_test]
async fn a_result_is_accepted_only_once_its_pods_busy_record_lands() -> Result<(), Error> {
    use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker;
    use nativelink_scheduler::worker::WorkerIdChosenBy;
    use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId};
    use nativelink_util::common::DigestInfo;
    use nativelink_util::operation_state_manager::{ClientStateManager, UpdateOperationType};

    MockClock::set_time(Duration::from_secs(START_S));
    let leader = memory_leader();
    let records = Arc::new(HeldRecords::new());
    leader.workers.pod_facts().load(
        std::collections::HashMap::new(),
        false,
        records.clone(),
        now(),
    );
    let worker_id = worker_of("workers-1", 0);
    let (tx, mut rx) = mpsc::channel(16);
    let mut worker = Worker::new(
        worker_id.clone(),
        PlatformProperties::default(),
        tx,
        MockClock::time().as_secs(),
        4,
    );
    worker.id_chosen_by = WorkerIdChosenBy::Worker;
    leader.scheduler.add_worker(worker).await?;
    let _listener = leader
        .scheduler
        .add_action(
            OperationId::from("client-a"),
            utils::scheduler_utils::make_base_action_info(
                UNIX_EPOCH + MockClock::time(),
                DigestInfo::new([1; 32], 1),
            ),
        )
        .await?;
    on_the_mock_clock(leader.scheduler.do_try_match_for_test(), WITHIN)
        .await
        .expect("a pass")?;
    let operation_id = loop {
        match rx.recv().await.and_then(|message| message.update) {
            Some(update_for_worker::Update::StartAction(start)) => {
                break OperationId::from(start.operation_id.as_str());
            }
            Some(_) => {}
            None => panic!("never dispatched"),
        }
    };

    // What the worker API does with a result: apply it, then accept it.
    let scheduler = leader.scheduler.clone();
    let completing = tokio::spawn(async move {
        scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    ActionResult::default(),
                )),
            )
            .await?;
        scheduler
            .worker_result_settled(&worker_id, &operation_id)
            .await
    });
    let accepted = async {
        loop {
            match rx.recv().await.and_then(|message| message.update) {
                Some(update_for_worker::Update::ExecuteResultAccepted(_)) => return,
                Some(_) => {}
                None => panic!("the worker's channel closed"),
            }
        }
    };
    tokio::pin!(accepted);
    assert!(
        on_the_mock_clock(&mut accepted, WITHIN).await.is_none(),
        "the result was accepted before its pod's busy record landed"
    );
    records.land();
    assert!(
        on_the_mock_clock(&mut accepted, WITHIN).await.is_some(),
        "the result was not accepted once the record landed"
    );
    completing.await.expect("the completion's task")?;
    Ok(())
}
