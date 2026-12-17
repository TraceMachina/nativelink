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

//! Regressions for bounded concurrent assignment, plus an opt-in benchmark
//! using an isolated Redis/RediSearch supplied by `NATIVELINK_REDIS_TEST_URL`.
//! The benchmark flushes that database; never point it at a shared server.
//!
//! `NATIVELINK_SCHEDULER_BENCH_ACTIONS` sets the initial queue size. By default,
//! actions stay running after assignment, isolating initial fill and scanning.
//! `NATIVELINK_SCHEDULER_BENCH_DRAIN=1` completes them immediately after filling
//! the first 2,400 slots and reports when every assignment and result finishes.
//! `NATIVELINK_SCHEDULER_BENCH_SERVICE_MS=9000` starts a nine-second service
//! timer at every assignment, without an initial-fill barrier.
//! `NATIVELINK_SCHEDULER_BENCH_STEADY_SECS=120` replaces each assigned action
//! with a fresh arrival, measures a fixed window after 30 seconds of warmup
//! (overridden by `NATIVELINK_SCHEDULER_BENCH_WARMUP_SECS`), then stops without
//! draining. Reported occupancy is simulated service, never worker CPU usage.
//! `NATIVELINK_SCHEDULER_BENCH_ABANDONED=5000` adds that many actions to the
//! steady benchmark whose client leaves at once, as a cancelled build's does.
//! Those still queued after the 60 s client timeout are what matching must
//! skip cheaply, so seed a queue that takes longer than that to reach them.
//! `NATIVELINK_SCHEDULER_BENCH_ARRIVAL_CONCURRENCY` bounds concurrent client
//! submissions (default 32). `NATIVELINK_SCHEDULER_BENCH_CLIENT_PERMITS` sets
//! the Redis store's permit budget (default 64). Record both when comparing
//! runs; the workload rejects a generator that cannot maintain its backlog.
//! Steady mode keeps client subscriptions open and sends worker keepalives.
//! Real Redis runs use the production clock; only the concurrency regression
//! uses a mock clock. Simulated service ends at its requested deadline even
//! when the harness processes the completion later; that delay is reported.
//! `NATIVELINK_SCHEDULER_BENCH_RUNTIME_THREADS` defaults to four. Set it to one
//! for a single-thread control.
//! Use optimized builds for throughput measurements and report the profile.
//! Matching and abandoned-action scans have separate pass accounting. The
//! first matching pass includes creation of the initially absent search index.
//! The four wall-clock sleeps model production pacing, diagnostic cadence,
//! service duration, and worker keepalives, rather than ordering assertions.
//! They are recorded explicitly in the test-sleeps baseline because measuring
//! throughput against real Redis requires elapsed time, not a mock clock.

use core::ops::Bound;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, Stream, StreamExt, TryStreamExt};
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_config::stores::RedisSpec;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_scheduler::awaited_action_db::{
    ActionListingOptions, AwaitedAction, AwaitedActionDb, AwaitedActionSubscriber, PeerScheduler,
    SortedAwaitedAction, SortedAwaitedActionState,
};
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::store_awaited_action_db::StoreAwaitedActionDb;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_registry::SharedWorkerRegistry;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::redis_store::RedisStore;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionUniqueQualifier, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::{InstantWrapper, MockInstantWrapped};
use nativelink_util::operation_state_manager::{ClientStateManager, UpdateOperationType};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use nativelink_util::store_trait::ListingCompleteness;
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use utils::scheduler_utils::make_base_action_info;

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW: u64 = 10_000;

struct WriteGate {
    permits: Semaphore,
    started: mpsc::UnboundedSender<()>,
}

struct PassTiming {
    started: Instant,
    ended: Instant,
    rows: usize,
}

struct QueueTimings {
    first: Duration,
    fill: Option<Duration>,
    first_pass: Option<Duration>,
}

struct ListingProgress {
    started: Instant,
    rows: usize,
}

#[derive(MetricsComponent)]
struct QueueProbe<A: AwaitedActionDb> {
    inner: A,
    listing: Arc<Semaphore>,
    listed: Arc<AtomicUsize>,
    writes: Option<Arc<WriteGate>>,
    listings: Arc<Mutex<HashMap<Option<tokio::task::Id>, ListingProgress>>>,
    updates_started: Arc<AtomicUsize>,
    updates_finished: Arc<AtomicUsize>,
    assign_lost_races: Arc<AtomicUsize>,
}

impl<A: AwaitedActionDb> AwaitedActionDb for QueueProbe<A> {
    type Subscriber = A::Subscriber;

    fn set_worker_registry(&mut self, registry: SharedWorkerRegistry) {
        self.inner.set_worker_registry(registry);
    }

    fn shares_state(&self) -> bool {
        self.inner.shares_state()
    }

    async fn exchange_fleet_capabilities(
        &self,
        scheduler_id: &str,
        local: Vec<PlatformProperties>,
        ttl: Duration,
    ) -> Result<Vec<PeerScheduler>, Error> {
        self.inner
            .exchange_fleet_capabilities(scheduler_id, local, ttl)
            .await
    }

    async fn get_awaited_action_by_id(
        &self,
        id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner.get_awaited_action_by_id(id).await
    }

    async fn get_by_operation_id(
        &self,
        id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner.get_by_operation_id(id).await
    }

    async fn get_all_awaited_actions(
        &self,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.inner.get_all_awaited_actions().await
    }

    async fn get_all_awaited_actions_tracked(
        &self,
    ) -> Result<
        (
            impl Stream<Item = Result<Self::Subscriber, Error>> + Send,
            ListingCompleteness,
        ),
        Error,
    > {
        self.inner.get_all_awaited_actions_tracked().await
    }

    async fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.get_range_of_actions_tracked(state, start, end, desc, ActionListingOptions::default())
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
        let queued = matches!(state, SortedAwaitedActionState::Queued);
        let task_id = tokio::task::try_id();
        if queued {
            self.listing.acquire().await.unwrap().forget();
            self.listings.lock().unwrap().insert(
                task_id,
                ListingProgress {
                    started: Instant::now(),
                    rows: 0,
                },
            );
        }
        let (stream, completeness) = self
            .inner
            .get_range_of_actions_tracked(state, start, end, desc, options)
            .await
            .inspect_err(|err| eprintln!("listing_open_error={err}"))?;
        let stream = stream.inspect(move |row| {
            if let Err(err) = row {
                eprintln!("listing_row_error={err}");
            }
            if queued {
                self.listed.fetch_add(1, Ordering::Relaxed);
                self.listings
                    .lock()
                    .unwrap()
                    .get_mut(&task_id)
                    .unwrap()
                    .rows += 1;
            }
        });
        Ok((stream, completeness))
    }

    async fn update_awaited_action(&self, action: AwaitedAction) -> Result<(), Error> {
        let is_assign = action.state().stage == ActionStage::Executing;
        self.updates_started.fetch_add(1, Ordering::Relaxed);
        if is_assign && let Some(writes) = &self.writes {
            writes.started.send(()).unwrap();
            writes.permits.acquire().await.unwrap().forget();
        }
        let result = self.inner.update_awaited_action(action).await;
        if is_assign
            && result
                .as_ref()
                .is_err_and(|err| err.code == nativelink_error::Code::Aborted)
        {
            self.assign_lost_races.fetch_add(1, Ordering::Relaxed);
        }
        self.updates_finished.fetch_add(1, Ordering::Relaxed);
        result
    }

    async fn add_action(
        &self,
        id: OperationId,
        action: Arc<ActionInfo>,
        timeout: Duration,
    ) -> Result<Self::Subscriber, Error> {
        self.inner.add_action(id, action, timeout).await
    }
}

/// The client timeout the store is told about. It must be the one the
/// scheduler applies (its default, 60 s), as in production: told a longer one,
/// listings take old keepalives for fresh and every live action queued past
/// the timeout looks abandoned.
const BENCH_CLIENT_TIMEOUT_S: u64 = 60;

fn benchmark_action(index: usize, now: SystemTime) -> Arc<ActionInfo> {
    let mut hash = [0; 32];
    hash[..8].copy_from_slice(&(index as u64).to_be_bytes());
    let mut action = make_base_action_info(now, DigestInfo::new(hash, 1));
    let info = Arc::make_mut(&mut action);
    info.platform_properties
        .insert("cpu_count".into(), "1".into());
    if let ActionUniqueQualifier::Cacheable(key) = &info.unique_qualifier {
        info.unique_qualifier = ActionUniqueQualifier::Uncacheable(key.clone());
    }
    action
}

async fn seed<A: AwaitedActionDb, I: InstantWrapper>(
    db: &A,
    count: usize,
    now_fn: fn() -> I,
) -> Result<Vec<A::Subscriber>, Error> {
    // Bound ingestion separately from dispatch. Distinct uncacheable actions
    // avoid measuring the duplicate-client grace period during setup.
    futures::stream::iter(0..count)
        .map(|index| async move {
            db.add_action(
                OperationId::from(format!("client-{index}")),
                benchmark_action(index, now_fn().now()),
                Duration::from_hours(1),
            )
            .await
        })
        .buffer_unordered(32)
        .try_collect()
        .await
}

fn make_pass_callback(
    pass_tx: mpsc::UnboundedSender<PassTiming>,
    callback_listings: Arc<Mutex<HashMap<Option<tokio::task::Id>, ListingProgress>>>,
    pause: bool,
) -> impl Fn() -> BoxFuture<'static, ()> + Send + Sync + 'static {
    move || {
        let tx = pass_tx.clone();
        // The abandoned-action sweep also lists queued actions. Its task
        // must not overwrite the matching task's pass timer or row count.
        let progress = callback_listings
            .lock()
            .unwrap()
            .remove(&tokio::task::try_id())
            .unwrap();
        async move {
            let _sent = tx.send(PassTiming {
                started: progress.started,
                ended: Instant::now(),
                rows: progress.rows,
            });
            if pause {
                // Match the production callback's cooperative pause.
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        .boxed()
    }
}

async fn check_queue<A: AwaitedActionDb, I: InstantWrapper>(
    db: A,
    notify: Arc<Notify>,
    count: usize,
    (workers, cpus, slots): (usize, u64, u64),
    now_fn: fn() -> I,
    gate_writes: bool,
    drain: bool,
) -> Result<QueueTimings, Error> {
    let seeded_clients = seed(&db, count, now_fn).await?;
    let steady = !gate_writes && std::env::var("NATIVELINK_SCHEDULER_BENCH_STEADY_SECS").is_ok();
    let listing = Arc::new(Semaphore::new(0));
    let listed = Arc::new(AtomicUsize::new(0));
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let writes = Arc::new(WriteGate {
        permits: Semaphore::new(0),
        started: started_tx,
    });
    let (pass_tx, mut pass_rx) = mpsc::unbounded_channel();
    let listings = Arc::new(Mutex::new(HashMap::<
        Option<tokio::task::Id>,
        ListingProgress,
    >::new()));
    let callback_listings = listings.clone();
    let updates_started = Arc::new(AtomicUsize::new(0));
    let updates_finished = Arc::new(AtomicUsize::new(0));
    let assign_lost_races = Arc::new(AtomicUsize::new(0));
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".into(),
                PropertyType::Minimum,
            )])),
            executing_sweep_interval_s: -1,
            fallback_match_interval_s: -1,
            worker_match_logging_interval_s: -1,
            // Fill/drain isolate matching without client listeners. Steady
            // mode uses the normal client timeout and keeps listeners alive.
            client_action_timeout_s: if steady { 0 } else { 3600 },
            ..SimpleSpec::default()
        },
        QueueProbe {
            inner: db,
            listing: listing.clone(),
            listed: listed.clone(),
            writes: gate_writes.then(|| writes.clone()),
            listings: listings.clone(),
            updates_started: updates_started.clone(),
            updates_finished: updates_finished.clone(),
            assign_lost_races: assign_lost_races.clone(),
        },
        make_pass_callback(pass_tx, callback_listings, !gate_writes),
        notify,
        now_fn,
        None,
    );
    let mut streams = futures::stream::SelectAll::new();
    for index in 0..workers {
        let (tx, mut rx) = mpsc::channel(16);
        scheduler
            .add_worker(Worker::new(
                WorkerId(format!("worker-{index}")),
                PlatformProperties::new(HashMap::from([(
                    "cpu_count".into(),
                    PlatformPropertyValue::Minimum(cpus),
                )])),
                tx,
                now_fn().unix_timestamp(),
                slots,
            ))
            .await?;
        assert!(matches!(
            rx.recv().await.unwrap().update,
            Some(update_for_worker::Update::ConnectionResult(_))
        ));
        streams.push(ReceiverStream::new(rx).map(move |message| (index, message)));
    }
    let start = Instant::now();
    let _watchdog = if std::env::var("NATIVELINK_SCHEDULER_BENCH_DIAGNOSTICS").as_deref() == Ok("1")
    {
        let scheduler = scheduler.clone();
        let listed = listed.clone();
        Some(nativelink_util::spawn!("deep_queue_watchdog", async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let pool_responsive = tokio::time::timeout(
                    Duration::from_millis(500),
                    scheduler.fleet_generation_for_test(),
                )
                .await
                .is_ok();
                let passes = listings
                    .lock()
                    .unwrap()
                    .values()
                    .map(|pass| format!("{}:{}ms", pass.rows, pass.started.elapsed().as_millis()))
                    .collect::<Vec<_>>()
                    .join(",");
                eprintln!(
                    "watchdog_s={} pool_responsive={pool_responsive} listed={} updates_started={} updates_finished={} active_passes={passes}",
                    start.elapsed().as_secs(),
                    listed.load(Ordering::Relaxed),
                    updates_started.load(Ordering::Relaxed),
                    updates_finished.load(Ordering::Relaxed),
                );
            }
        }))
    } else {
        None
    };
    // Keep one pass deterministic in the concurrency regression. Real Redis
    // benchmarks must permit production's retry/wake behavior after a query
    // fails or a cursor expires; a one-shot gate would deadlock that retry.
    listing.add_permits(if gate_writes { 1 } else { 1_000_000 });
    if steady {
        let abandoned = std::env::var("NATIVELINK_SCHEDULER_BENCH_ABANDONED")
            .map_or(0, |count| count.parse::<usize>().unwrap());
        let cancelled_builds = scheduler.clone();
        let _abandoned = nativelink_util::spawn!("deep_queue_abandoned", async move {
            futures::stream::iter(0..abandoned)
                .for_each_concurrent(32, |index| {
                    let scheduler = cancelled_builds.clone();
                    async move {
                        // Numbered apart from the live actions. Dropping the
                        // result is the client going away.
                        drop(
                            scheduler
                                .add_action(
                                    OperationId::from(format!("abandoned-{index}")),
                                    benchmark_action(1 << 40 | index, SystemTime::now()),
                                )
                                .await
                                .unwrap(),
                        );
                    }
                })
                .await;
        });
        let clients = seeded_clients
            .into_iter()
            .map(|mut subscriber| {
                async move {
                    loop {
                        if subscriber.changed().await?.state().stage.is_finished() {
                            return Ok(());
                        }
                    }
                }
                .boxed()
            })
            .collect();
        let mut tagged_streams = streams.map(|(index, msg)| (0_usize, index, msg));
        return steady_workload(
            &[scheduler],
            &[assign_lost_races],
            &mut tagged_streams,
            &mut pass_rx,
            count,
            (workers, workers * usize::try_from(cpus.min(slots)).unwrap()),
            (
                start,
                Duration::from_millis(
                    std::env::var("NATIVELINK_SCHEDULER_BENCH_SERVICE_MS")
                        .unwrap_or_else(|_| "9000".into())
                        .parse()
                        .unwrap(),
                ),
            ),
            clients,
        )
        .await;
    }
    drop(seeded_clients);
    if !gate_writes && let Ok(service_ms) = std::env::var("NATIVELINK_SCHEDULER_BENCH_SERVICE_MS") {
        return timed_workload(
            &scheduler,
            &mut streams,
            &mut pass_rx,
            count,
            workers * usize::try_from(cpus.min(slots)).unwrap(),
            start,
            Duration::from_millis(service_ms.parse().unwrap()),
        )
        .await;
    }
    if gate_writes {
        // This cannot finish with serialized assignment. With unbounded
        // concurrency, more than 32 starts would be visible while blocked.
        tokio::time::timeout(Duration::from_secs(10), async {
            for _ in 0..32 {
                started_rx.recv().await.unwrap();
            }
        })
        .await
        .expect("32 assignments must overlap");
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            started_rx.try_recv().is_err(),
            "dispatch concurrency is bounded"
        );
        assert!(
            futures::poll!(Box::pin(streams.next())).is_pending(),
            "no send before the store commits"
        );
        writes.permits.add_permits(count);
    }
    let expected = count.min(workers * usize::try_from(cpus.min(slots)).unwrap());
    let mut per_worker = vec![0; workers];
    let mut operations = HashSet::new();
    let mut to_complete = VecDeque::new();
    let mut first = None;
    let fill = tokio::time::timeout(Duration::from_mins(3), async {
        for _ in 0..expected {
            let (
                index,
                UpdateForWorker {
                    update: Some(update_for_worker::Update::StartAction(action)),
                    ..
                },
            ) = streams.next().await.unwrap()
            else {
                panic!("expected dispatch");
            };
            first.get_or_insert_with(|| start.elapsed());
            assert!(
                operations.insert(action.operation_id.clone()),
                "no duplicate assignment"
            );
            per_worker[index] += 1;
            to_complete.push_back((index, action.operation_id));
        }
        start.elapsed()
    })
    .await
    .expect("the fleet must fill with a deep backlog");
    assert!(per_worker.iter().all(|&n| n <= cpus.min(slots)));
    if drain {
        // Synthetic zero-work actions: measure the control plane's ability
        // to commit results and refill capacity, without claiming CPU work.
        listing.add_permits(1_000_000);
        let mut pending = FuturesUnordered::new();
        let mut completed = 0;
        let mut all_assigned = fill;
        let complete = |(index, id): (usize, String)| {
            let scheduler = scheduler.clone();
            async move {
                let mut result = ActionResult {
                    exit_code: 0,
                    ..ActionResult::default()
                };
                result.execution_metadata.worker = format!("worker-{index}");
                scheduler
                    .update_action(
                        &WorkerId(format!("worker-{index}")),
                        &OperationId::from(id),
                        UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result)),
                    )
                    .await
            }
        };
        tokio::time::timeout(Duration::from_mins(10), async {
            while completed < count {
                while pending.len() < 32 {
                    let Some(action) = to_complete.pop_front() else { break; };
                    pending.push(complete(action));
                }
                tokio::select! {
                    result = pending.next(), if !pending.is_empty() => {
                        result.unwrap()?;
                        completed += 1;
                    }
                    message = streams.next(), if operations.len() < count => {
                        let (index, UpdateForWorker { update: Some(update_for_worker::Update::StartAction(action)), .. }) = message.unwrap() else { panic!("expected dispatch"); };
                        assert!(operations.insert(action.operation_id.clone()), "no duplicate assignment while draining");
                        to_complete.push_back((index, action.operation_id));
                        all_assigned = start.elapsed();
                    }
                }
            }
            Ok::<(), Error>(())
        }).await.expect("the queue must drain")?;
        assert_eq!(operations.len(), count);
        eprintln!(
            "drain_count={count} all_assigned_ms={} all_completed_ms={}",
            all_assigned.as_millis(),
            start.elapsed().as_millis()
        );
    }
    let ended = tokio::time::timeout(Duration::from_mins(3), pass_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ended.rows, count,
        "the first matching pass must read the full initial queue"
    );
    assert!(
        listed.load(Ordering::Relaxed) >= count,
        "a complete streaming pass"
    );
    assert!(
        futures::poll!(Box::pin(streams.next())).is_pending(),
        "no worker oversubscription"
    );
    Ok(QueueTimings {
        first: first.unwrap(),
        fill: Some(fill),
        first_pass: Some(ended.ended.duration_since(ended.started)),
    })
}

/// Workers begin their service timers at receipt, including while the first
/// pass is filling the fleet. Results therefore contend with later dispatches,
/// as they do in a real workload. Sleeping models occupancy, not CPU execution.
async fn timed_workload<S>(
    scheduler: &Arc<SimpleScheduler>,
    streams: &mut S,
    pass_rx: &mut mpsc::UnboundedReceiver<PassTiming>,
    count: usize,
    capacity: usize,
    start: Instant,
    service: Duration,
) -> Result<QueueTimings, Error>
where
    S: Stream<Item = (usize, UpdateForWorker)> + Unpin,
{
    let mut pending = FuturesUnordered::new();
    let mut operations = HashSet::new();
    let mut intervals = Vec::with_capacity(count);
    let mut first = None;
    let mut last_assignment = Duration::ZERO;
    let mut completed = 0;
    tokio::time::timeout(Duration::from_mins(30), async {
        while completed < count {
            tokio::select! {
                completion = pending.next(), if !pending.is_empty() => {
                    let (result, assigned, finished) = completion.unwrap();
                    result?;
                    intervals.push((assigned, finished));
                    completed += 1;
                }
                message = streams.next(), if operations.len() < count => {
                    let (index, UpdateForWorker { update: Some(update_for_worker::Update::StartAction(action)), .. }) = message.unwrap() else { panic!("expected dispatch"); };
                    assert!(operations.insert(action.operation_id.clone()), "no duplicate assignment");
                    let assigned = start.elapsed();
                    first.get_or_insert(assigned);
                    last_assignment = assigned;
                    let scheduler = scheduler.clone();
                    pending.push(async move {
                        tokio::time::sleep(service).await;
                        let finished = assigned + service;
                        let mut result = ActionResult { exit_code: 0, ..ActionResult::default() };
                        result.execution_metadata.worker = format!("worker-{index}");
                        let result = scheduler.update_action(
                            &WorkerId(format!("worker-{index}")),
                            &OperationId::from(action.operation_id),
                            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result)),
                        ).await;
                        (result, assigned, finished)
                    });
                }
            }
        }
        Ok::<(), Error>(())
    }).await.expect("timed workload must drain")?;
    let all_completed = start.elapsed();
    let first = first.unwrap();
    let window_start = first + service;
    let window_seconds = last_assignment.saturating_sub(window_start).as_secs_f64();
    let mut occupied_seconds = 0.0;
    let mut assigned_in_window = 0;
    let mut events = Vec::with_capacity(count * 2);
    for (assigned, finished) in intervals {
        occupied_seconds += finished
            .min(last_assignment)
            .saturating_sub(assigned.max(window_start))
            .as_secs_f64();
        assigned_in_window += usize::from(assigned >= window_start);
        events.push((assigned, 1_i64));
        events.push((finished, -1_i64));
    }
    events.sort_unstable();
    let mut running = 0_i64;
    let mut peak_running = 0_i64;
    let mut filled = None;
    for (at, change) in events {
        running += change;
        peak_running = peak_running.max(running);
        if running == i64::try_from(capacity).unwrap() && filled.is_none() {
            filled = Some(at);
        }
    }
    assert!(peak_running <= i64::try_from(capacity).unwrap());
    let pass = pass_rx.recv().await.unwrap();
    let first_pass = pass.ended.duration_since(pass.started);
    eprintln!(
        "timed_count={count} service_ms={} all_assigned_ms={} all_completed_ms={} peak_running={peak_running} fleet_full={} backlog_window_ms={} backlog_assignments_per_s={:.2} backlog_mean_running={:.2}",
        service.as_millis(),
        last_assignment.as_millis(),
        all_completed.as_millis(),
        filled.is_some(),
        last_assignment.saturating_sub(window_start).as_millis(),
        assigned_in_window as f64 / window_seconds,
        occupied_seconds / window_seconds,
    );
    Ok(QueueTimings {
        first,
        fill: filled,
        first_pass: Some(first_pass),
    })
}

async fn keep_workers_alive(
    schedulers: Vec<Arc<SimpleScheduler>>,
    workers: usize,
) -> Result<(), Error> {
    let replicas = schedulers.len();
    loop {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        futures::stream::iter(0..workers)
            .map(|index| {
                let scheduler = schedulers[index % replicas].clone();
                async move {
                    scheduler
                        .worker_keep_alive_received(&WorkerId(format!("worker-{index}")), now, None)
                        .await
                }
            })
            .buffer_unordered(32)
            .try_collect::<()>()
            .await?;
    }
}

/// Replace each assigned action through the normal client entry point, keeping
/// the queue deep. The measured window excludes warmup and has no drain tail.
#[expect(clippy::too_many_arguments)]
async fn steady_workload<S>(
    schedulers: &[Arc<SimpleScheduler>],
    assign_lost_races: &[Arc<AtomicUsize>],
    streams: &mut S,
    pass_rx: &mut mpsc::UnboundedReceiver<PassTiming>,
    initial_queue: usize,
    (workers, capacity): (usize, usize),
    (start, service): (Instant, Duration),
    mut clients: FuturesUnordered<BoxFuture<'static, Result<(), Error>>>,
) -> Result<QueueTimings, Error>
where
    S: Stream<Item = (usize, usize, UpdateForWorker)> + Unpin,
{
    let seconds = |name: &str, fallback: &str| {
        Duration::from_secs(
            std::env::var(name)
                .unwrap_or_else(|_| fallback.into())
                .parse()
                .unwrap(),
        )
    };
    let warmup = seconds("NATIVELINK_SCHEDULER_BENCH_WARMUP_SECS", "30");
    let measurement = seconds("NATIVELINK_SCHEDULER_BENCH_STEADY_SECS", "120");
    let end = warmup + measurement;
    let arrival_concurrency = std::env::var("NATIVELINK_SCHEDULER_BENCH_ARRIVAL_CONCURRENCY")
        .unwrap_or_else(|_| "32".into())
        .parse::<usize>()
        .unwrap();
    assert!(arrival_concurrency > 0);
    let stop = tokio::time::sleep_until(tokio::time::Instant::from_std(start + end));
    tokio::pin!(stop);
    let heartbeats = keep_workers_alive(schedulers.to_vec(), workers);
    tokio::pin!(heartbeats);
    let mut pending = FuturesUnordered::new();
    let mut arrivals = FuturesUnordered::new();
    let mut waiting_arrivals: VecDeque<usize> = VecDeque::new();
    let mut accepted = initial_queue;
    let mut operations = HashSet::new();
    let mut events = Vec::new();
    let mut completed = 0;
    let mut client_completions = 0;
    let mut callback_lags = Vec::new();
    let mut dispatched = 0;
    let mut min_queue = usize::MAX;
    let mut max_queue = 0;
    let mut previous_sample = Duration::ZERO;
    let mut previous_queue = initial_queue;
    let mut queued_seconds = 0.0;
    let mut first = None;
    let mut lost_races_at_warmup: Option<usize> = None;
    let total_lost_races = || -> usize {
        assign_lost_races
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .sum()
    };
    loop {
        while arrivals.len() < arrival_concurrency {
            let Some(index) = waiting_arrivals.pop_front() else {
                break;
            };
            let scheduler = schedulers[index % schedulers.len()].clone();
            arrivals.push(async move {
                scheduler
                    .add_action(
                        OperationId::from(format!("client-{index}")),
                        benchmark_action(index, SystemTime::now()),
                    )
                    .await
            });
        }
        tokio::select! {
            biased;
            () = &mut stop => break,
            result = &mut heartbeats => {
                result?;
                unreachable!("worker keepalive loop runs until the measurement ends");
            }
            completion = pending.next(), if !pending.is_empty() => {
                let (result, at, lag) = completion.unwrap();
                result?;
                completed += usize::from(at >= warmup && at < end);
                if at >= warmup && at < end {
                    callback_lags.push(lag);
                }
            }
            arrival = arrivals.next(), if !arrivals.is_empty() => {
                let mut state = arrival.unwrap()?;
                accepted += 1;
                clients.push(async move {
                    loop {
                        if state.changed().await?.0.stage.is_finished() {
                            return Ok(());
                        }
                    }
                }.boxed());
            }
            result = clients.next(), if !clients.is_empty() => {
                result.unwrap()?;
                client_completions += 1;
            }
            message = streams.next() => {
                let (replica, index, UpdateForWorker { update: Some(update_for_worker::Update::StartAction(action)), .. }) = message.unwrap() else { panic!("expected dispatch"); };
                assert!(operations.insert(action.operation_id.clone()), "no duplicate assignment");
                let assigned = start.elapsed();
                first.get_or_insert(assigned);
                events.push((assigned, 1_i64));
                events.push((assigned + service, -1_i64));
                dispatched += usize::from(assigned >= warmup && assigned < end);
                waiting_arrivals.push_back(initial_queue + operations.len() - 1);
                let scheduler = schedulers[replica].clone();
                pending.push(async move {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(start + assigned + service)).await;
                    let callback_lag = start.elapsed().saturating_sub(assigned + service);
                    let mut result = ActionResult { exit_code: 0, ..ActionResult::default() };
                    result.execution_metadata.worker = format!("worker-{index}");
                    let result = scheduler.update_action(
                        &WorkerId(format!("worker-{index}")),
                        &OperationId::from(action.operation_id),
                        UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result)),
                    ).await;
                    (result, start.elapsed(), callback_lag)
                });
            }
        }
        let at = start.elapsed().min(end);
        let queued = accepted.saturating_sub(operations.len());
        queued_seconds = (previous_queue as f64).mul_add(
            at.saturating_sub(previous_sample.max(warmup)).as_secs_f64(),
            queued_seconds,
        );
        previous_sample = at;
        previous_queue = queued;
        if at >= warmup {
            lost_races_at_warmup.get_or_insert_with(total_lost_races);
            min_queue = min_queue.min(queued);
            max_queue = max_queue.max(queued);
        }
    }
    let window_lost_races =
        total_lost_races().saturating_sub(lost_races_at_warmup.unwrap_or_else(total_lost_races));
    queued_seconds = (previous_queue as f64).mul_add(
        end.saturating_sub(previous_sample.max(warmup))
            .as_secs_f64(),
        queued_seconds,
    );
    // A stall can leave no events after warmup. The last observed queue
    // persists through that interval and must still contribute to extrema.
    min_queue = min_queue.min(previous_queue);
    max_queue = max_queue.max(previous_queue);
    // Service ends at the requested deadline. Time spent waiting for this
    // runtime to process completion or for Redis to accept it is idle time,
    // not simulated CPU work. Pending callbacks cannot extend occupancy.
    events.sort_unstable();
    let mut running = 0_i64;
    let mut peak = 0_i64;
    let mut filled = None;
    let mut previous = Duration::ZERO;
    let mut occupied_seconds = 0.0;
    for (at, change) in events.into_iter().filter(|(at, _)| *at <= end) {
        occupied_seconds = (running as f64).mul_add(
            at.saturating_sub(previous.max(warmup)).as_secs_f64(),
            occupied_seconds,
        );
        running += change;
        peak = peak.max(running);
        if running == i64::try_from(capacity).unwrap() && filled.is_none() {
            filled = Some(at);
        }
        previous = at;
    }
    occupied_seconds = (running as f64).mul_add(
        end.saturating_sub(previous.max(warmup)).as_secs_f64(),
        occupied_seconds,
    );
    assert!(
        peak <= i64::try_from(capacity).unwrap(),
        "no oversubscription"
    );
    let mut passes = Vec::new();
    let mut first_pass = None;
    while let Ok(pass) = pass_rx.try_recv() {
        let duration = pass.ended.duration_since(pass.started);
        first_pass.get_or_insert(duration);
        if pass.started >= start + warmup && pass.ended <= start + end {
            passes.push(duration);
        }
    }
    passes.sort_unstable();
    callback_lags.sort_unstable();
    let callback_percentile = |n: usize| {
        callback_lags
            .get(callback_lags.len().saturating_sub(1) * n / 100)
            .map_or(0, Duration::as_millis)
    };
    let percentile = |n: usize| {
        passes
            .get(passes.len().saturating_sub(1) * n / 100)
            .map_or_else(|| "none".to_string(), |d| d.as_millis().to_string())
    };
    let lost_races_per_pass = if passes.is_empty() {
        0.0
    } else {
        window_lost_races as f64 / passes.len() as f64
    };
    eprintln!(
        "replicas={} steady_queue={initial_queue} client_subscriptions=1 worker_keepalive_ms=2500 client_completions={client_completions} callback_lag_p50_ms={} callback_lag_p95_ms={} arrival_concurrency={arrival_concurrency} pending_arrivals={} warmup_s={} measurement_s={} service_ms={} completions={completed} completions_per_s={:.2} dispatched={dispatched} dispatches_per_s={:.2} lost_races={window_lost_races} lost_races_per_pass={lost_races_per_pass:.2} mean_running={:.2} peak_running={peak} min_queue={min_queue} max_queue={max_queue} mean_queue={:.2} completed_passes={} pass_p50_ms={} pass_p90_ms={}",
        schedulers.len(),
        callback_percentile(50),
        callback_percentile(95),
        waiting_arrivals.len() + arrivals.len(),
        warmup.as_secs(),
        measurement.as_secs(),
        service.as_millis(),
        completed as f64 / measurement.as_secs_f64(),
        dispatched as f64 / measurement.as_secs_f64(),
        occupied_seconds / measurement.as_secs_f64(),
        queued_seconds / measurement.as_secs_f64(),
        passes.len(),
        percentile(50),
        percentile(90),
    );
    // A full fleet can complete together, then consume another fleet's worth
    // of queued work before the bounded arrival writer catches up. Report the
    // actual queue range; callers wanting a floor must seed above that floor
    // by at least the fleet capacity. Never silently drain the backlog.
    assert!(initial_queue > capacity, "steady mode needs a deep queue");
    assert!(
        completed > 0 && dispatched > 0,
        "steady mode must continue completing and assigning actions after warmup"
    );
    assert!(
        min_queue >= initial_queue - capacity,
        "arrivals must restore the queue before another fleet refill"
    );
    Ok(QueueTimings {
        first: first.expect("at least one assignment"),
        fill: filled,
        first_pass,
    })
}

#[nativelink_test]
async fn deep_queue_dispatch_is_concurrent_and_respects_resource_and_slot_limits()
-> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW));
    for (cpus, slots) in [(2, 3), (4, 2)] {
        let notify = Arc::new(Notify::new());
        let db = memory_awaited_action_db_factory(0, &notify, MockInstantWrapped::default);
        check_queue(
            db,
            notify,
            5_000,
            (40, cpus, slots),
            MockInstantWrapped::default,
            true,
            false,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[expect(
    clippy::disallowed_methods,
    reason = "concurrent worker updates must exercise the production runtime's mutex ordering"
)]
async fn deep_queue_drains_while_worker_updates_contend_for_the_pool() -> Result<(), Error> {
    let notify = Arc::new(Notify::new());
    let db = memory_awaited_action_db_factory(0, &notify, SystemTime::now);
    tokio::time::timeout(
        Duration::from_secs(30),
        check_queue(db, notify, 5_000, (40, 2, 2), SystemTime::now, false, true),
    )
    .await
    .expect("worker updates and concurrent dispatches must keep making progress")?;
    Ok(())
}

// Avoid the per-command trace subscriber installed by nativelink_test:
// measuring its output would obscure the scheduling and Redis cost.
#[test]
#[ignore = "requires an isolated Redis instance; run explicitly with --ignored"]
#[expect(
    clippy::disallowed_methods,
    reason = "the benchmark compares configurable runtimes with identical workloads"
)]
fn real_redis_deep_queue_benchmark() -> Result<(), Error> {
    if std::env::var("NATIVELINK_REDIS_TEST_URL").is_err() {
        return Ok(());
    }
    if std::env::var("NATIVELINK_SCHEDULER_BENCH_DIAGNOSTICS").as_deref() == Ok("1") {
        nativelink_util::telemetry::init_stderr_tracing();
    }
    let threads = std::env::var("NATIVELINK_SCHEDULER_BENCH_RUNTIME_THREADS")
        .unwrap_or_else(|_| "4".into())
        .parse::<usize>()
        .unwrap();
    assert!(threads > 0);
    let mut builder = if threads == 1 {
        tokio::runtime::Builder::new_current_thread()
    } else {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(threads);
        builder
    };
    eprintln!(
        "runtime_threads={threads} debug_assertions={}",
        cfg!(debug_assertions)
    );
    builder
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_real_redis_deep_queue_benchmark())
}

async fn run_real_redis_deep_queue_benchmark() -> Result<(), Error> {
    let Ok(url) = std::env::var("NATIVELINK_REDIS_TEST_URL") else {
        return Ok(());
    };
    let script = redis::Script::new(nativelink_store::redis_store::LUA_VERSION_SET_SCRIPT);
    eprintln!("script_sha={}", script.get_hash());
    if let Ok(expected) = std::env::var("NATIVELINK_SCHEDULER_BENCH_SCRIPT_SHA") {
        assert_eq!(
            script.get_hash(),
            expected,
            "benchmark binary must match its source revision"
        );
    }
    let count = std::env::var("NATIVELINK_SCHEDULER_BENCH_ACTIONS")
        .unwrap_or_else(|_| "5000".into())
        .parse::<usize>()
        .unwrap();
    let mut raw = redis::Client::open(url.as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let indexes: Vec<String> = redis::cmd("FT._LIST").query_async(&mut raw).await.unwrap();
    for index in indexes {
        let _: () = redis::cmd("FT.DROPINDEX")
            .arg(index)
            .query_async(&mut raw)
            .await
            .unwrap();
    }
    let _: () = redis::cmd("FLUSHDB").query_async(&mut raw).await.unwrap();
    let _: () = redis::cmd("CONFIG")
        .arg("RESETSTAT")
        .query_async(&mut raw)
        .await
        .unwrap();
    let replicas = std::env::var("NATIVELINK_SCHEDULER_BENCH_REPLICAS")
        .unwrap_or_else(|_| "1".into())
        .parse::<usize>()
        .unwrap();
    assert!(replicas > 0);
    let client_permits = std::env::var("NATIVELINK_SCHEDULER_BENCH_CLIENT_PERMITS")
        .unwrap_or_else(|_| "64".into())
        .parse::<usize>()
        .unwrap();
    assert!(client_permits > 0);
    eprintln!("client_permits={client_permits} replicas={replicas}");

    let QueueTimings {
        first,
        fill,
        first_pass: pass,
    } = if replicas == 1 {
        let notify = Arc::new(Notify::new());
        let store = RedisStore::new_standard(RedisSpec {
            addresses: vec![url],
            experimental_pub_sub_channel: Some("deep_queue_benchmark".into()),
            max_client_permits: client_permits,
            ..RedisSpec::default()
        })
        .await?;
        let db = StoreAwaitedActionDb::new(
            store,
            notify.clone(),
            SystemTime::now,
            OperationId::default,
            60,
            BENCH_CLIENT_TIMEOUT_S,
            false,
        )
        .await?;
        check_queue(
            db,
            notify,
            count,
            (600, 4, 4),
            SystemTime::now,
            false,
            std::env::var("NATIVELINK_SCHEDULER_BENCH_DRAIN").as_deref() == Ok("1"),
        )
        .await?
    } else {
        // Multi-replica steady benchmark: split the same 600-worker (2,400-slot)
        // fleet evenly across `replicas` independent schedulers sharing Redis.
        assert!(
            std::env::var("NATIVELINK_SCHEDULER_BENCH_STEADY_SECS").is_ok(),
            "NATIVELINK_SCHEDULER_BENCH_REPLICAS > 1 requires NATIVELINK_SCHEDULER_BENCH_STEADY_SECS"
        );
        let (pass_tx, mut pass_rx) = mpsc::unbounded_channel();
        let mut schedulers = Vec::with_capacity(replicas);
        let mut lost_races = Vec::with_capacity(replicas);
        let mut listing_semaphores = Vec::with_capacity(replicas);
        let mut seeded_clients = None;
        for replica in 0..replicas {
            let notify = Arc::new(Notify::new());
            let store = RedisStore::new_standard(RedisSpec {
                addresses: vec![url.clone()],
                experimental_pub_sub_channel: Some("deep_queue_benchmark".into()),
                max_client_permits: client_permits,
                ..RedisSpec::default()
            })
            .await?;
            let db = StoreAwaitedActionDb::new(
                store,
                notify.clone(),
                SystemTime::now,
                OperationId::default,
                60,
                BENCH_CLIENT_TIMEOUT_S,
                false,
            )
            .await?;
            if replica == 0 {
                seeded_clients = Some(seed(&db, count, SystemTime::now).await?);
            }
            let listing = Arc::new(Semaphore::new(0));
            let listings = Arc::new(Mutex::new(HashMap::<
                Option<tokio::task::Id>,
                ListingProgress,
            >::new()));
            let callback_listings = listings.clone();
            let tx = pass_tx.clone();
            let replica_lost = Arc::new(AtomicUsize::new(0));
            let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
                &SimpleSpec {
                    supported_platform_properties: Some(HashMap::from([(
                        "cpu_count".into(),
                        PropertyType::Minimum,
                    )])),
                    executing_sweep_interval_s: -1,
                    fallback_match_interval_s: -1,
                    worker_match_logging_interval_s: -1,
                    client_action_timeout_s: 0,
                    ..SimpleSpec::default()
                },
                QueueProbe {
                    inner: db,
                    listing: listing.clone(),
                    listed: Arc::new(AtomicUsize::new(0)),
                    writes: None,
                    listings,
                    updates_started: Arc::new(AtomicUsize::new(0)),
                    updates_finished: Arc::new(AtomicUsize::new(0)),
                    assign_lost_races: replica_lost.clone(),
                },
                make_pass_callback(tx, callback_listings, true),
                notify,
                SystemTime::now,
                None,
            );
            schedulers.push(scheduler);
            lost_races.push(replica_lost);
            listing_semaphores.push(listing);
        }
        let workers = 600_usize;
        let (cpus, slots) = (4_u64, 4_u64);
        let mut streams = futures::stream::SelectAll::new();
        for index in 0..workers {
            let replica = index % replicas;
            let (tx, mut rx) = mpsc::channel(16);
            schedulers[replica]
                .add_worker(Worker::new(
                    WorkerId(format!("worker-{index}")),
                    PlatformProperties::new(HashMap::from([(
                        "cpu_count".into(),
                        PlatformPropertyValue::Minimum(cpus),
                    )])),
                    tx,
                    SystemTime::now().unix_timestamp(),
                    slots,
                ))
                .await?;
            assert!(matches!(
                rx.recv().await.unwrap().update,
                Some(update_for_worker::Update::ConnectionResult(_))
            ));
            streams.push(ReceiverStream::new(rx).map(move |message| (replica, index, message)));
        }
        let start = Instant::now();
        for semaphore in &listing_semaphores {
            semaphore.add_permits(1_000_000);
        }
        let clients = seeded_clients
            .unwrap()
            .into_iter()
            .map(|mut subscriber| {
                async move {
                    loop {
                        if subscriber.changed().await?.state().stage.is_finished() {
                            return Ok(());
                        }
                    }
                }
                .boxed()
            })
            .collect();
        steady_workload(
            &schedulers,
            &lost_races,
            &mut streams,
            &mut pass_rx,
            count,
            (workers, workers * usize::try_from(cpus.min(slots)).unwrap()),
            (
                start,
                Duration::from_millis(
                    std::env::var("NATIVELINK_SCHEDULER_BENCH_SERVICE_MS")
                        .unwrap_or_else(|_| "9000".into())
                        .parse()
                        .unwrap(),
                ),
            ),
            clients,
        )
        .await?
    };
    let memory: String = redis::cmd("INFO")
        .arg("memory")
        .query_async(&mut raw)
        .await
        .unwrap();
    eprintln!(
        "queue={count} first_ms={} fill_ms={} pass_ms={} slots=2400",
        first.as_millis(),
        fill.map_or_else(|| "none".to_string(), |d| d.as_millis().to_string()),
        pass.map_or_else(|| "none".to_string(), |d| d.as_millis().to_string())
    );
    for line in memory
        .lines()
        .filter(|line| line.starts_with("used_memory:") || line.starts_with("used_memory_peak:"))
    {
        eprintln!("{line}");
    }
    Ok(())
}
