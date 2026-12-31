// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

use core::sync::atomic::{AtomicUsize, Ordering};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{Future, FutureExt, StreamExt, future};
use nativelink_config::schedulers::{ExpiringRequirement, SimpleSpec};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::{MetricsComponent, RootMetricsComponent};
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    Event, OriginEvent, RequestEvent, event, request_event,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    StartExecute, WorkerLoad,
};
use nativelink_util::action_messages::{ActionInfo, ActionState, OperationId, WorkerId};
use nativelink_util::instant_wrapper::InstantWrapper;
use nativelink_util::metrics::{
    AgeBuckets, record_awaited_action_orphan, record_executing_ages,
    record_matching_contended_shapes, record_matching_contended_skipped,
    record_matching_dispatches, record_matching_first_attempt, record_matching_pass,
    record_parked_dispatched, record_queue_ages, record_queue_depth, record_sweep_failure,
    record_unsatisfiable_failed, record_unsatisfiable_queued,
};
use nativelink_util::operation_state_manager::{
    ActionStateResult, ActionStateResultStream, ClientStateManager, MatchingEngineStateManager,
    OperationFilter, OperationStageFlags, OrderDirection, UpdateOperationType,
};
use nativelink_util::origin_event::{
    KIND_SCHEDULER_START_EXECUTE, OriginMetadata, get_node_id, reserve_origin_event,
};
use nativelink_util::platform_properties::PlatformProperties;
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::spawn;
use nativelink_util::store_trait::ListingCompleteness;
use nativelink_util::task::JoinHandleDropGuard;
use opentelemetry::KeyValue;
use opentelemetry::baggage::BaggageExt;
use opentelemetry::context::{Context, FutureExt as OtelFutureExt};
use opentelemetry_semantic_conventions::attribute::ENDUSER_ID;
use parking_lot::Mutex;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Duration;
use tracing::{debug, error, info, info_span, warn};
use uuid::Uuid;

use crate::api_worker_scheduler::{
    AVOID_FALLBACK_AFTER, ApiWorkerScheduler, PassHolds, QueuedAction,
};
use crate::awaited_action_db::{AwaitedActionDb, CLIENT_KEEPALIVE_DURATION, PeerScheduler};
use crate::known_platform_property_provider::KnownPlatformPropertyProvider;
use crate::match_outcome::{MatchOutcome, PropertyShape, UnsatisfiableReason};
use crate::platform_property_manager::PlatformPropertyManager;
use crate::resource_sketch::{ResourceSketch, SketchKey};
use crate::simple_scheduler_state_manager::{
    RetryLimits, SimpleSchedulerStateManager, is_lost_record,
};
use crate::unsatisfiable_tracker::UnsatisfiableTracker;
use crate::worker::{ActionInfoWithProps, DispatchReservation, Worker, WorkerTimestamp};
use crate::worker_affinity;
use crate::worker_registry::{SharedWorkerRegistry, WorkerRegistry};
use crate::worker_scheduler::{WorkerScheduler, WorkerSummary};

/// Default timeout for workers in seconds: four default keepalive intervals
/// (2.5s each). The old value of two meant one late keepalive under load
/// evicted the worker and requeued everything it held.
/// If this changes, remember to change the documentation in the config.
const DEFAULT_WORKER_TIMEOUT_S: u64 = 10;

/// How often this scheduler tells its peers what its workers can run and
/// reads what theirs can.
const FLEET_EXCHANGE_INTERVAL: Duration = Duration::from_secs(5);

/// How many exchange intervals a published fleet record outlives its last
/// refresh, so one missed refresh does not make a peer's workers vanish.
const FLEET_RECORD_TTL_INTERVALS: u32 = 3;

/// Floor on how many queued actions one matching pass fails as unsatisfiable.
/// The cap bleeds a large burst over several (back-to-back) passes instead of
/// failing a whole shape-class at once, and bounds the cumulative
/// version-conflict backoff sleeps a single pass can incur.
const MAX_UNSATISFIABLE_FAILS_PER_PASS: usize = 16;

/// A backlog larger than `floor * DIVISOR` raises the cap to `backlog /
/// DIVISOR`, so a large single-shape burst drains in ~DIVISOR back-to-back
/// passes rather than `backlog / floor` of them (whose tail could outlast a
/// client's own timeout).
const UNSATISFIABLE_FAIL_BACKLOG_DIVISOR: usize = 4;

/// The per-pass unsatisfiable-fail cap for a pass, given the previous pass's
/// unsatisfiable backlog: the floor, or a fraction of the backlog if larger.
const fn unsatisfiable_fail_cap(last_backlog: usize) -> usize {
    let scaled = last_backlog / UNSATISFIABLE_FAIL_BACKLOG_DIVISOR;
    if scaled > MAX_UNSATISFIABLE_FAILS_PER_PASS {
        scaled
    } else {
        MAX_UNSATISFIABLE_FAILS_PER_PASS
    }
}

/// Default timeout for a sent kill to be acknowledged in seconds.
/// If this changes, remember to change the documentation in the config.
const DEFAULT_UNACKNOWLEDGED_KILL_TIMEOUT_S: u64 = 60;

/// Mark operations as completed with error if no client has updated them
/// within this duration.
/// If this changes, remember to change the documentation in the config.
pub(crate) const DEFAULT_CLIENT_ACTION_TIMEOUT_S: u64 = 60;

/// Default times a job can retry before failing.
/// If this changes, remember to change the documentation in the config.
const DEFAULT_MAX_JOB_RETRIES: usize = 3;

struct SimpleSchedulerActionStateResult {
    client_operation_id: OperationId,
    action_state_result: Box<dyn ActionStateResult>,
}

impl SimpleSchedulerActionStateResult {
    fn new(
        client_operation_id: OperationId,
        action_state_result: Box<dyn ActionStateResult>,
    ) -> Self {
        Self {
            client_operation_id,
            action_state_result,
        }
    }
}

#[async_trait]
impl ActionStateResult for SimpleSchedulerActionStateResult {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        let (mut action_state, origin_metadata) = self
            .action_state_result
            .as_state()
            .await
            .err_tip(|| "In SimpleSchedulerActionStateResult")?;
        // We need to ensure the client is not aware of the downstream
        // operation id, so override it before it goes out.
        Arc::make_mut(&mut action_state).client_operation_id = self.client_operation_id.clone();
        Ok((action_state, origin_metadata))
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        let (mut action_state, origin_metadata) = self
            .action_state_result
            .changed()
            .await
            .err_tip(|| "In SimpleSchedulerActionStateResult")?;
        // We need to ensure the client is not aware of the downstream
        // operation id, so override it before it goes out.
        Arc::make_mut(&mut action_state).client_operation_id = self.client_operation_id.clone();
        Ok((action_state, origin_metadata))
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        self.action_state_result
            .as_action_info()
            .await
            .err_tip(|| "In SimpleSchedulerActionStateResult")
    }
}

type AbandonedSweep = Arc<dyn Fn() -> BoxFuture<'static, Result<u64, Error>> + Send + Sync>;

/// Engine used to manage the queued/running tasks and relationship with
/// the worker nodes. All state on how the workers and actions are interacting
/// should be held in this struct.
#[derive(MetricsComponent)]
pub struct SimpleScheduler {
    /// Manager for matching engine side of the state manager.
    #[metric(group = "matching_engine_state_manager")]
    matching_engine_state_manager: Arc<dyn MatchingEngineStateManager>,

    /// Manager for client state of this scheduler.
    #[metric(group = "client_state_manager")]
    client_state_manager: Arc<dyn ClientStateManager>,

    /// Manager for platform of this scheduler.
    #[metric(group = "platform_properties")]
    platform_property_manager: Arc<PlatformPropertyManager>,

    /// A `Workers` pool that contains all workers that are available to execute actions in a priority
    /// order based on the allocation strategy.
    #[metric(group = "worker_scheduler")]
    worker_scheduler: Arc<ApiWorkerScheduler>,

    /// The sender to send origin events to the origin events.
    maybe_origin_event_tx: Option<mpsc::Sender<OriginEvent>>,

    /// Background task that tries to match actions to workers. If this struct
    /// is dropped the spawn will be cancelled as well.
    task_worker_matching_spawn: JoinHandleDropGuard<()>,

    /// Background task that retires queued actions nobody is waiting on.
    /// Dropped with the struct, like the matching task.
    task_abandoned_sweep_spawn: JoinHandleDropGuard<()>,

    /// One pass of that sweep, for a test to run when its clock says so;
    /// the task sleeps on real time.
    abandoned_sweep: AbandonedSweep,

    /// Background task that retires executing actions whose worker has gone
    /// quiet or no longer runs them. Dropped with the struct; `None` when
    /// `executing_sweep_interval_s` disables it.
    task_executing_sweep_spawn: Option<JoinHandleDropGuard<()>>,

    /// Background task that swaps worker capabilities with peer schedulers
    /// on the same state. Dropped with the struct, like the matching task.
    task_fleet_exchange_spawn: JoinHandleDropGuard<()>,

    /// Every duration, do logging of worker matching
    /// e.g. "worker busy", "can't find any worker"
    /// Set to None to disable. This is quite noisy, so we limit it
    worker_match_logging_interval: Option<Duration>,

    /// How long each action property shape has gone without any worker able
    /// to run it.
    unsatisfiable_tracker: Mutex<UnsatisfiableTracker>,
    /// The clock for actions queued while no worker is connected anywhere
    /// (`no_worker_action_timeout_s`); `None` when that timeout is off.
    no_worker_tracker: Option<Mutex<UnsatisfiableTracker>>,

    /// When the earliest action the last pass left waiting, because only
    /// workers it failed on were free here, may be offered to one of them:
    /// `AVOID_FALLBACK_AFTER` after its requeue; or, under worker affinity,
    /// when the earliest action waiting for a worker that holds its inputs
    /// may go to any worker; or when an expiring requirement of an action
    /// left queued lapses. The matching task wakes for it, so that
    /// fallback does not wait on some other event.
    avoid_fallback_due: Mutex<Option<SystemTime>>,

    /// Typed platform properties and their canonical `PropertyShape` by the
    /// hash of the raw properties. Typing is a lookup and a parse per property
    /// per queued action per pass, and the raw properties of a queued action
    /// rarely change (an escalation is the exception, and it changes the hash),
    /// so the pass reuses both the typed set and its `Arc<PropertyShape>`.
    /// Cleared when full rather than evicted, like `static_verdicts`.
    typed_properties: Mutex<HashMap<u64, (PlatformProperties, Arc<PropertyShape>)>>,

    /// Property requirements a queued action drops once it has waited.
    expiring_requirements: Vec<ExpiringRequirement>,

    /// The number of unsatisfiable actions still queued at the end of the last
    /// matching pass, used to size the next pass's per-pass fail cap so a large
    /// burst drains in a few passes. See `unsatisfiable_fail_cap`.
    last_unsatisfiable_backlog: AtomicUsize,

    /// The clock the state manager uses.
    now_fn: Box<dyn Fn() -> SystemTime + Send + Sync>,
}

impl core::fmt::Debug for SimpleScheduler {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SimpleScheduler")
            .field("platform_property_manager", &self.platform_property_manager)
            .field("worker_scheduler", &self.worker_scheduler)
            .field("maybe_origin_event_tx", &self.maybe_origin_event_tx)
            .field(
                "task_worker_matching_spawn",
                &self.task_worker_matching_spawn,
            )
            .field(
                "task_abandoned_sweep_spawn",
                &self.task_abandoned_sweep_spawn,
            )
            .field(
                "task_executing_sweep_spawn",
                &self.task_executing_sweep_spawn,
            )
            .field("task_fleet_exchange_spawn", &self.task_fleet_exchange_spawn)
            .finish_non_exhaustive()
    }
}

/// How many typed property sets the pass keeps before starting over.
const MAX_TYPED_PROPERTIES: usize = 10_000;

/// The typed form and cached `PropertyShape` of an action's raw properties,
/// from the cache when the same raw set was typed before.
fn typed_properties_for(
    cache: &Mutex<HashMap<u64, (PlatformProperties, Arc<PropertyShape>)>>,
    manager: &PlatformPropertyManager,
    raw: &HashMap<String, String>,
) -> Result<(PlatformProperties, Arc<PropertyShape>), Error> {
    use core::hash::{Hash, Hasher};
    let mut pairs: Vec<(&String, &String)> = raw.iter().collect();
    pairs.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (name, value) in &pairs {
        name.hash(&mut hasher);
        value.hash(&mut hasher);
    }
    let key = hasher.finish();
    if let Some((typed, shape)) = cache.lock().get(&key) {
        return Ok((typed.clone(), Arc::clone(shape)));
    }
    let typed = manager.make_platform_properties(raw.clone())?;
    let shape = Arc::new(PropertyShape::from(&typed));
    let mut cache = cache.lock();
    if cache.len() >= MAX_TYPED_PROPERTIES {
        cache.clear();
    }
    cache.insert(key, (typed.clone(), Arc::clone(&shape)));
    Ok((typed, shape))
}

/// The raw properties a pass matches an action on: a pair an expiring
/// requirement names is left out once the action has `waited` that long.
/// Also how long until the next pair still in force lapses.
fn properties_in_force<'a>(
    raw: &'a HashMap<String, String>,
    expiring: &[ExpiringRequirement],
    waited: Duration,
) -> (Cow<'a, HashMap<String, String>>, Option<Duration>) {
    let mut in_force = Cow::Borrowed(raw);
    let mut lapses_in: Option<Duration> = None;
    for requirement in expiring {
        let Some(value) = raw.get(&requirement.name) else {
            continue;
        };
        if requirement.value.as_ref().is_some_and(|only| only != value) {
            continue;
        }
        let left = Duration::from_secs(requirement.after_s).saturating_sub(waited);
        if left.is_zero() {
            in_force.to_mut().remove(&requirement.name);
        } else {
            lapses_in = Some(lapses_in.map_or(left, |sooner| sooner.min(left)));
        }
    }
    (in_force, lapses_in)
}

/// When to wake for a requirement that lapses `left` after `now`: the next
/// whole second, so that the lapses of a burst queued over a minute cost a
/// pass a second rather than one each.
fn lapse_wake(now: SystemTime, left: Duration) -> Option<SystemTime> {
    let due = now.checked_add(left)?.duration_since(UNIX_EPOCH).ok()?;
    let secs = due.as_secs() + u64::from(due.subsec_nanos() > 0);
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

impl SimpleScheduler {
    fn origin_event_id(event: &Event) -> String {
        Uuid::now_v6(&get_node_id(Some(event)))
            .hyphenated()
            .to_string()
    }

    fn scheduler_start_execute_event(
        worker_id: &WorkerId,
        operation_id: &OperationId,
        action_info: &ActionInfoWithProps,
    ) -> Event {
        let start_execute = StartExecute {
            execute_request: Some(action_info.inner.as_ref().into()),
            operation_id: operation_id.to_string(),
            queued_timestamp: Some(action_info.inner.insert_timestamp.into()),
            platform: Some((&action_info.platform_properties).into()),
            worker_id: worker_id.to_string(),
            request_metadata: action_info.origin_metadata.bazel_metadata.clone(),
        };
        Event {
            event: Some(event::Event::Request(RequestEvent {
                event: Some(request_event::Event::SchedulerStartExecute(start_execute)),
            })),
        }
    }

    /// Attempts to find a worker to execute an action and begins executing it.
    /// If an action is already running that is cacheable it may merge this
    /// action with the results and state changes of the already running
    /// action. If the task cannot be executed immediately it will be queued
    /// for execution based on priority and other metrics.
    /// All further updates to the action will be provided through the returned
    /// value.
    async fn inner_add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
    ) -> Result<Box<dyn ActionStateResult>, Error> {
        let action_state_result = self
            .client_state_manager
            .add_action(client_operation_id.clone(), action_info)
            .await
            .err_tip(|| "In SimpleScheduler::add_action")?;
        Ok(Box::new(SimpleSchedulerActionStateResult::new(
            client_operation_id.clone(),
            action_state_result,
        )))
    }

    async fn inner_filter_operations(
        &self,
        filter: OperationFilter,
    ) -> Result<ActionStateResultStream<'_>, Error> {
        self.client_state_manager
            .filter_operations(filter)
            .await
            .err_tip(|| "In SimpleScheduler::find_by_client_operation_id getting filter result")
    }

    async fn get_queued_operations(
        &self,
    ) -> Result<(ActionStateResultStream<'_>, ListingCompleteness), Error> {
        let filter = OperationFilter {
            stages: OperationStageFlags::Queued,
            order_by_priority_direction: Some(OrderDirection::Desc),
            ..Default::default()
        };
        self.matching_engine_state_manager
            .filter_operations_tracked(filter)
            .await
            .err_tip(|| "In SimpleScheduler::get_queued_operations getting filter result")
    }

    /// An action's properties with every expiring pair left out, and why no
    /// worker could run it so, if none could.
    async fn lapsed_verdict(
        &self,
        raw: &HashMap<String, String>,
        now: SystemTime,
    ) -> Option<(PlatformProperties, Arc<UnsatisfiableReason>)> {
        let (lapsed, _) = properties_in_force(raw, &self.expiring_requirements, Duration::MAX);
        // A subset of pairs the pass has already typed, so this cannot fail.
        let (typed, _) = typed_properties_for(
            &self.typed_properties,
            &self.platform_property_manager,
            &lapsed,
        )
        .ok()?;
        let reason = self
            .worker_scheduler
            .unsatisfiable_reason(&typed, now)
            .await?;
        Some((typed, reason))
    }

    pub async fn do_try_match_for_test(&self) -> Result<(), Error> {
        self.do_try_match(true).await
    }

    pub async fn do_try_match_with_outcome_for_test(&self) -> Result<bool, Error> {
        self.do_try_match_with_outcome(false).await
    }

    /// Runs the abandoned-queue sweep once, as its task does every client
    /// timeout; returns how many actions it retired.
    pub async fn sweep_abandoned_queued_actions_for_test(&self) -> Result<u64, Error> {
        (self.abandoned_sweep)().await
    }

    /// A pass as production runs it between logging intervals: cached
    /// verdicts are used rather than recomputed.
    pub async fn do_try_match_quietly_for_test(&self) -> Result<(), Error> {
        self.do_try_match(false).await
    }

    /// Stands in for the fleet exchange with peer schedulers: one peer with
    /// these workers.
    pub async fn set_peer_fleet_for_test(&self, peer_fleet: Vec<PlatformProperties>) {
        self.set_peer_schedulers_for_test(vec![PeerScheduler {
            scheduler_id: "peer".to_string(),
            workers: peer_fleet,
            renews_worker_leases: true,
        }])
        .await;
    }

    /// Stands in for the fleet exchange with peer schedulers.
    pub async fn set_peer_schedulers_for_test(&self, peers: Vec<PeerScheduler>) {
        self.worker_scheduler
            .set_peer_fleet(Some(peers), (self.now_fn)())
            .await;
    }

    /// The id this scheduler publishes to its peers under.
    pub fn worker_registry_for_test(&self) -> &SharedWorkerRegistry {
        self.worker_scheduler.worker_registry()
    }

    pub fn scheduler_id_for_test(&self) -> &str {
        self.worker_scheduler.scheduler_id()
    }

    /// The workers held for a queued action right now.
    pub async fn held_workers_for_test(&self) -> Vec<WorkerId> {
        self.worker_scheduler.held_workers_for_test().await
    }

    /// The actions the last pass left waiting their turn, by how long they
    /// have waited since they were last queued.
    pub async fn waiting_turn_for_test(&self) -> AgeBuckets {
        self.worker_scheduler.waiting_turn_for_test().await
    }

    /// Number of active hold cooldown entries tracked for expired holds.
    pub async fn hold_cooldown_count_for_test(&self) -> usize {
        self.worker_scheduler.hold_cooldown_count_for_test().await
    }

    /// Number of actions successfully sent to workers.
    pub fn actions_dispatched_for_test(&self) -> u64 {
        self.worker_scheduler
            .get_metrics()
            .actions_dispatched
            .load(Ordering::Relaxed)
    }

    /// Stands in for a failed fleet exchange with peer schedulers.
    pub async fn set_peers_unknown_for_test(&self) {
        self.worker_scheduler
            .set_peer_fleet(None, (self.now_fn)())
            .await;
    }

    /// A counter that changes every time the fleet does.
    pub async fn fleet_generation_for_test(&self) -> u64 {
        self.worker_scheduler.fleet_generation().await
    }

    /// What this scheduler would publish to peer schedulers.
    pub async fn fleet_shapes_for_test(&self) -> Vec<PlatformProperties> {
        self.worker_scheduler.fleet_shapes().await
    }

    /// How long until the matching loop would next wake on behalf of an
    /// unsatisfiable shape, if at all.
    pub fn next_wake_for_test(&self) -> Option<Duration> {
        self.next_wake((self.now_fn)())
    }

    /// How long until a pass should run without being told to: for an
    /// unsatisfiable or a no-worker shape, or for an action whose avoidance
    /// fallback or expiring requirement comes due, whichever comes first.
    fn next_wake(&self, now: SystemTime) -> Option<Duration> {
        let unsatisfiable = self.unsatisfiable_tracker.lock().next_deadline(now);
        let no_worker = self
            .no_worker_tracker
            .as_ref()
            .and_then(|tracker| tracker.lock().next_deadline(now));
        let avoid_fallback = self
            .avoid_fallback_due
            .lock()
            .map(|due| due.duration_since(now).unwrap_or(Duration::ZERO));
        [unsatisfiable, no_worker, avoid_fallback]
            .into_iter()
            .flatten()
            .min()
    }

    // TODO(palfrey) This is an O(n*m) (aka n^2) algorithm. In theory we
    // can create a map of capabilities of each worker and then try and match
    // the actions to the worker using the map lookup (ie. map reduce).
    async fn do_try_match(&self, full_worker_logging: bool) -> Result<(), Error> {
        self.do_try_match_with_outcome(full_worker_logging)
            .await
            .map(|_| ())
    }

    async fn do_try_match_with_outcome(&self, full_worker_logging: bool) -> Result<bool, Error> {
        let match_started = Instant::now();
        let result = self.do_try_match_inner(full_worker_logging).await;
        record_matching_pass(match_started.elapsed().as_secs_f64(), result.is_ok());
        result
    }

    async fn do_try_match_inner(&self, full_worker_logging: bool) -> Result<bool, Error> {
        struct UnsatisfiablePass<'a> {
            tracker: &'a Mutex<UnsatisfiableTracker>,
            now: SystemTime,
            fleet_generation: u64,
            /// Most actions this pass may fail as unsatisfiable (blast-radius
            /// cap, sized from the last pass's backlog by `unsatisfiable_fail_cap`).
            cap: usize,
            /// How many it has failed so far this pass.
            fails_this_pass: AtomicUsize,
        }

        /// Logs an action no worker can run and, once its property shape has
        /// been unsatisfiable for the configured timeout and the action has
        /// itself been queued that long, fails it.
        async fn handle_unsatisfiable(
            action_state_result: &dyn ActionStateResult,
            matching_engine_state_manager: &dyn MatchingEngineStateManager,
            workers: &ApiWorkerScheduler,
            platform_properties: &PlatformProperties,
            insert_timestamp: SystemTime,
            reason: &UnsatisfiableReason,
            pass: &UnsatisfiablePass<'_>,
        ) -> Result<(), Error> {
            let shape = PropertyShape::from(platform_properties);
            let (observation, fails_actions) = {
                let mut tracker = pass.tracker.lock();
                let observation = tracker.observe(
                    shape.clone(),
                    pass.now,
                    pass.fleet_generation,
                    insert_timestamp,
                );
                (observation, tracker.fails_actions())
            };
            if observation.should_warn {
                // Without a timeout nothing is failed, and a pool that
                // scales up from zero shows up here on every cold start.
                if fails_actions {
                    warn!(
                        %reason,
                        waited_s = observation.waited.as_secs(),
                        "Queued action cannot run on any connected worker"
                    );
                } else {
                    info!(
                        %reason,
                        waited_s = observation.waited.as_secs(),
                        "Queued action cannot run on any connected worker"
                    );
                }
            }
            if !observation.is_due {
                return Ok(());
            }
            // The action must also have waited the timeout itself, so one that
            // arrives while its shape is already due is not failed on sight.
            // Actions queued together still fail within about one timeout;
            // during a pool outage later actions fail as they age instead of
            // in an immediate burst. The tracker wakes the loop when it does.
            if !observation.action_eligible {
                return Ok(());
            }
            // A worker that joined here or on a peer since the pass began may
            // be able to run it, so leave it for the next pass to judge.
            if workers.fleet_generation().await != pass.fleet_generation {
                return Ok(());
            }

            // Blast-radius cap: fail at most `cap` actions per pass. Over-cap
            // actions were still observed above (their timers keep running) and
            // are reconsidered next pass, so a large burst bleeds off over a few
            // back-to-back passes rather than failing all at once.
            if pass.fails_this_pass.load(Ordering::Relaxed) >= pass.cap {
                return Ok(());
            }
            pass.fails_this_pass.fetch_add(1, Ordering::Relaxed);

            let operation_id = {
                let (action_state, _origin_metadata) = action_state_result
                    .as_state()
                    .await
                    .err_tip(|| "Failed to get state of an unsatisfiable action")?;
                action_state.client_operation_id.clone()
            };
            // The client only hears what it asked for; what workers offer
            // stays in the server log above.
            let err = make_err!(
                Code::FailedPrecondition,
                "Action cannot be scheduled, {}. No capable worker has been connected for {}s.",
                reason.for_client(),
                observation.waited.as_secs()
            );
            let failed = matching_engine_state_manager
                .fail_queued_operation(&operation_id, err)
                .await
                .err_tip(|| "Failed to fail an unsatisfiable action in do_try_match")?;
            if failed {
                record_unsatisfiable_failed(reason.property_names());
                // So a pass that retires every eligible action of the shape
                // does not read as stuck and back off the next wake.
                pass.tracker.lock().note_failed(&shape);
            }
            Ok(())
        }

        /// A listed action with what matching needs of it.
        struct Loaded {
            operation_id: Option<OperationId>,
            action_state_result: Box<dyn ActionStateResult>,
            action_info: ActionInfoWithProps,
            /// Cached canonical shape for `action_info.platform_properties`.
            shape: Arc<PropertyShape>,
            /// Workers a retry of this action should not go back to, and
            /// their nodes.
            avoid: Vec<WorkerId>,
            avoid_nodes: Vec<String>,
            /// When the action was last queued.
            queued_since: SystemTime,
            /// The action's worker affinity key, when affinity is on.
            affinity_key: Option<SketchKey>,
            /// How long until an expiring requirement still in force for
            /// it lapses.
            requirement_lapses_in: Option<Duration>,
        }

        /// Reads what matching needs of a listed action. `None` when the
        /// record cannot be read: gone from the store (eviction), or
        /// unreadable. Counted so an operator can see the store losing
        /// records, skipped so the rest of the pass still runs, and not an
        /// error, since an error here made the pass rerun at once and log
        /// ten times a second until the entry went away.
        async fn load_action(
            action_state_result: Box<dyn ActionStateResult>,
            platform_property_manager: &PlatformPropertyManager,
            typed_properties: &Mutex<HashMap<u64, (PlatformProperties, Arc<PropertyShape>)>>,
            expiring_requirements: &[ExpiringRequirement],
            now: SystemTime,
            worker_affinity: bool,
        ) -> Result<Option<Loaded>, Error> {
            let (action_info, maybe_origin_metadata) =
                match action_state_result.as_action_info().await {
                    Ok(found) => found,
                    Err(err) if is_lost_record(&err) => {
                        if err.code == Code::NotFound {
                            debug!(
                                ?err,
                                "Queued operation listed but its record is gone; skipping"
                            );
                        } else {
                            warn!(
                                ?err,
                                "Queued operation listed but its record cannot be read; skipping"
                            );
                        }
                        record_awaited_action_orphan("matching");
                        return Ok(None);
                    }
                    // The store itself failed, so the pass is incomplete:
                    // an error here reruns it at once, as before.
                    Err(err) => {
                        return Err(err).err_tip(
                            || "Failed to get action info in SimpleScheduler::do_try_match",
                        );
                    }
                };

            let (in_force, requirement_lapses_in) = properties_in_force(
                &action_info.platform_properties,
                expiring_requirements,
                now.duration_since(action_info.insert_timestamp)
                    .unwrap_or_default(),
            );
            let (platform_properties, shape) =
                typed_properties_for(typed_properties, platform_property_manager, &in_force)
                    .err_tip(
                        || "Failed to make platform properties in SimpleScheduler::do_try_match",
                    )?;

            // One read of the record for what the pass needs of it.
            let facts = action_state_result
                .dispatch_facts()
                .await
                .unwrap_or_default();
            let queued_since = facts.queued_since.unwrap_or(action_info.insert_timestamp);
            let action_info = ActionInfoWithProps {
                inner: action_info,
                platform_properties,
                origin_metadata: maybe_origin_metadata.unwrap_or_default(),
                scheduler_start_execute_event_id: None,
            };
            let affinity_key = worker_affinity.then(|| worker_affinity::key_for(&action_info));
            Ok(Some(Loaded {
                operation_id: facts.operation_id,
                action_state_result,
                action_info,
                shape,
                avoid: facts.avoid_worker_ids,
                avoid_nodes: facts.avoid_node_names,
                queued_since,
                affinity_key,
                requirement_lapses_in,
            }))
        }

        /// What became of a dispatch that did not fail.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Dispatch {
            /// The worker was told to run the action.
            Sent,
            /// Another scheduler assigned the action first; nothing was sent.
            LostRace,
            /// The matched worker left, reconnected, or had a full channel and
            /// the action was cleanly requeued; nothing was sent.
            NotSent,
        }

        /// Hands a matched action to its worker. `Ok(Dispatch::Sent)` means
        /// the worker was actually told; a lost assignment race is not an
        /// error but sends nothing.
        #[expect(clippy::too_many_arguments)]
        async fn dispatch_to_worker(
            action_state_result: &dyn ActionStateResult,
            workers: &ApiWorkerScheduler,
            matching_engine_state_manager: &dyn MatchingEngineStateManager,
            maybe_origin_event_tx: Option<&mpsc::Sender<OriginEvent>>,
            worker_id: WorkerId,
            reservation: DispatchReservation,
            action_info: ActionInfoWithProps,
            now_fn: &(dyn Fn() -> SystemTime + Send + Sync),
        ) -> Result<Dispatch, Error> {
            let origin_metadata = action_info.origin_metadata.clone();
            let event_origin_metadata = origin_metadata.clone();
            let attach_operation_fut = async move {
                // Extract the operation_id from the action_state.
                let operation_id = {
                    let (action_state, _origin_metadata) = action_state_result
                        .as_state()
                        .await
                        .err_tip(|| "Failed to get action_info from as_state_result stream")?;
                    action_state.client_operation_id.clone()
                };

                // Tell the matching engine that the operation is being assigned to a worker.
                let assign_result = match action_state_result.try_assign_to(&worker_id).await {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        matching_engine_state_manager
                            .assign_operation(&operation_id, Ok(&worker_id))
                            .await
                    }
                    Err(err) => Err(err),
                }
                .err_tip(|| "Failed to assign operation in do_try_match");
                if let Err(err) = assign_result {
                    if err.code == Code::Aborted {
                        // If the operation was aborted, it means that the operation was
                        // cancelled due to another operation being assigned to the worker.
                        return Ok(Dispatch::LostRace);
                    }
                    // Any other error is a real error.
                    return Err(err);
                }

                let mut action_info = action_info;
                // The start event's place in the queue is taken before the
                // worker is told. Later events of this attempt name the
                // start event as their parent, so its id is only given out
                // once it is known that the event will not be dropped.
                let scheduler_start_execute_event = maybe_origin_event_tx
                    .and_then(|tx| reserve_origin_event(tx, KIND_SCHEDULER_START_EXECUTE))
                    .map(|place| {
                        let event = SimpleScheduler::scheduler_start_execute_event(
                            &worker_id,
                            &operation_id,
                            &action_info,
                        );
                        let event_id = SimpleScheduler::origin_event_id(&event);
                        action_info.scheduler_start_execute_event_id = Some(event_id.clone());
                        (place, event_id, event)
                    });

                debug!(%worker_id, %operation_id, ?action_info, "Notifying worker of operation");
                let dispatched_at = now_fn()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let sent = workers
                    .worker_notify_reserved_action(worker_id, operation_id, action_info, dispatched_at, reservation)
                    .await
                    .err_tip(|| {
                        "Failed to run worker_notify_run_action in SimpleScheduler::do_try_match"
                    })?;
                if !sent {
                    return Ok(Dispatch::NotSent);
                }

                // Only once the worker was told; an early return above gives
                // the place back with nothing published.
                if let Some((place, event_id, event)) = scheduler_start_execute_event {
                    place.send(OriginEvent {
                        version: 0,
                        event_id,
                        parent_event_id: String::new(),
                        bazel_request_metadata: event_origin_metadata.bazel_metadata.clone(),
                        identity: event_origin_metadata.identity.clone(),
                        event: Some(event),
                    });
                }

                Ok(Dispatch::Sent)
            };
            tokio::pin!(attach_operation_fut);

            let ctx = Context::current_with_baggage(vec![KeyValue::new(
                ENDUSER_ID,
                origin_metadata.identity,
            )]);

            info_span!("do_try_match")
                .in_scope(|| attach_operation_fut)
                .with_context(ctx)
                .await
        }

        /// Actions this pass read that found no room, in the order the
        /// queue listed them: highest priority first, then oldest. That is
        /// the order room is offered to them in, before the action the
        /// pass is reading, whenever the fleet's capacity changes. Parking
        /// is a push; a replay walks the list once and asks the fleet once
        /// per property shape it meets, since every action of one shape
        /// asks the same of a worker: a shape whose first parked action
        /// finds no room is skipped for the rest of that replay.
        #[derive(Default)]
        struct Parked {
            /// Queued actions waiting for capacity, each carrying its cached shape.
            queue: VecDeque<Loaded>,
            /// Actions that were not parked because the list was full.
            cap_dropped: u64,
            /// The earliest time an action this pass left waiting for a
            /// worker that holds its inputs (worker affinity) stops
            /// waiting. Kept even for an action the cap did not park, so
            /// the wake-up that ends its wait is never lost.
            affinity_due: Option<SystemTime>,
        }

        /// Past this many parked actions a pass stops parking, so a newer
        /// action past that point may take room ahead of one of them. The
        /// head of the queue, which is what a client waits on, is always
        /// parked.
        const PARKED_CAP: usize = 10_000;

        impl Parked {
            fn park(&mut self, loaded: Loaded) {
                if self.queue.len() >= PARKED_CAP {
                    self.cap_dropped += 1;
                    return;
                }
                self.queue.push_back(loaded);
            }

            /// Parks an action waiting, until `until`, for a worker that
            /// holds its inputs.
            fn park_awaiting_preferred(&mut self, loaded: Loaded, until: SystemTime) {
                self.affinity_due = Some(self.affinity_due.map_or(until, |due| due.min(until)));
                self.park(loaded);
            }

            fn is_empty(&self) -> bool {
                self.queue.is_empty()
            }
        }

        /// What one pass did with its parked actions.
        #[derive(Default)]
        struct Placement {
            /// Parked actions that found a worker and were dispatched to it.
            attempted: u64,
            /// Of those, the ones the worker was actually told to run.
            dispatched: u64,
            /// Of those, the ones another scheduler assigned first.
            lost_race: u64,
            /// Of those, the ones whose dispatch failed.
            failed: u64,
        }

        /// Bound assignments independently of queue depth. Reservations are
        /// acquired in queue order; store writes may finish in any order.
        const MAX_DISPATCHES: usize = 32;
        /// After this many consecutive `LostRace` outcomes for the same
        /// `PropertyShape` in a single pass, skip an exponentially growing
        /// stride of actions of that shape before probing again. In shallow
        /// bursts this skips the contended head; in deep multi-replica queues
        /// each replica jumps past peers' claimed prefix in O(log N) probes
        /// and resumes full-speed dispatch as soon as a probe wins.
        const MAX_CONSECUTIVE_LOST_RACES_PER_SHAPE: usize = 2;
        const INITIAL_CONTENDED_SKIP_STRIDE: usize = 16;
        const MAX_CONTENDED_SKIP_STRIDE: usize = 512;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ContentionDecision {
            Dispatch,
            Probe,
            Skip,
        }

        #[derive(Default)]
        struct ContentionState {
            consecutive_lost_races: usize,
            skip_remaining: usize,
            stride: usize,
        }

        type DispatchOutcome = (Result<Dispatch, Error>, Arc<PropertyShape>, bool);
        #[derive(Default)]
        struct Dispatches<'a> {
            pending: FuturesUnordered<BoxFuture<'a, DispatchOutcome>>,
            dispatched: u64,
            placement: Placement,
            contention: HashMap<Arc<PropertyShape>, ContentionState>,
            skipped_contended: u64,
            contended_transitions: u64,
        }
        impl<'a> Dispatches<'a> {
            fn is_backing_off(&self, shape: &PropertyShape) -> bool {
                self.contention.get(shape).is_some_and(|s| s.stride > 0)
            }

            fn check_contention(&mut self, shape: &PropertyShape) -> ContentionDecision {
                let Some(state) = self.contention.get_mut(shape) else {
                    return ContentionDecision::Dispatch;
                };
                if state.stride == 0 {
                    return ContentionDecision::Dispatch;
                }
                if state.skip_remaining > 0 {
                    state.skip_remaining -= 1;
                    return ContentionDecision::Skip;
                }
                // Schedule the next exponential skip window before dispatching
                // this single probe so pipelined iterations do not fire a burst
                // of concurrent probes before the first probe resolves.
                state.stride = (state.stride * 2).min(MAX_CONTENDED_SKIP_STRIDE);
                state.skip_remaining = state.stride;
                ContentionDecision::Probe
            }

            const fn note_skipped_contended(&mut self) {
                self.skipped_contended += 1;
            }

            fn push(
                &mut self,
                dispatch: impl Future<Output = Result<Dispatch, Error>> + Send + 'a,
                shape: Arc<PropertyShape>,
                parked: bool,
            ) {
                if parked {
                    self.placement.attempted += 1;
                }
                self.pending
                    .push(async move { (dispatch.await, shape, parked) }.boxed());
            }

            async fn next(&mut self) -> Result<(), Error> {
                let Some((result, shape, parked)) = self.pending.next().await else {
                    return Ok(());
                };
                match result {
                    Ok(Dispatch::Sent) => {
                        self.dispatched += 1;
                        self.contention.remove(&shape);
                        if parked {
                            self.placement.dispatched += 1;
                        }
                        Ok(())
                    }
                    Ok(Dispatch::LostRace) => {
                        if parked {
                            self.placement.lost_race += 1;
                        }
                        let state = self.contention.entry(shape).or_default();
                        state.consecutive_lost_races += 1;
                        if state.consecutive_lost_races >= MAX_CONSECUTIVE_LOST_RACES_PER_SHAPE
                            && state.stride == 0
                        {
                            state.stride = INITIAL_CONTENDED_SKIP_STRIDE;
                            state.skip_remaining = state.stride;
                            self.contended_transitions += 1;
                        }
                        Ok(())
                    }
                    Ok(Dispatch::NotSent) => Ok(()),
                    Err(err) => {
                        if parked {
                            self.placement.failed += 1;
                        }
                        Err(err)
                    }
                }
            }

            async fn drain(&mut self) -> Result<(), Error> {
                let mut result = Ok(());
                while !self.pending.is_empty() {
                    result = result.merge(self.next().await);
                }
                result
            }

            /// Dispatch futures run inside this pass. A dispatch can already
            /// be queued ahead of placement for the worker mutex, even when
            /// it does not yet hold the mutex. Keep polling those futures
            /// while other pass work waits, or FIFO mutex ordering deadlocks
            /// placement behind a dispatch that this task stopped polling.
            async fn while_waiting<T>(
                &mut self,
                future: impl Future<Output = T>,
            ) -> (T, Result<(), Error>) {
                tokio::pin!(future);
                let mut result = Ok(());
                loop {
                    tokio::select! {
                        biased;
                        output = &mut future => return (output, result),
                        completed = self.next(), if !self.pending.is_empty() => {
                            result = result.merge(completed);
                        }
                    }
                }
            }
        }

        /// Offers the room that opened since the pass last looked to the
        /// parked actions in listing order. Every parked action that found
        /// a worker leaves the list, whatever its dispatch came to.
        #[expect(clippy::too_many_arguments)]
        async fn place_parked<'a>(
            parked: &mut Parked,
            dispatches: &mut Dispatches<'a>,
            workers: &'a ApiWorkerScheduler,
            matching_engine_state_manager: &'a dyn MatchingEngineStateManager,
            maybe_origin_event_tx: Option<&'a mpsc::Sender<OriginEvent>>,
            full_worker_logging: bool,
            now: SystemTime,
            now_fn: &'a (dyn Fn() -> SystemTime + Send + Sync),
            pass_holds: &PassHolds,
            capacity_seen: &mut u64,
        ) -> Result<(), Error> {
            let mut result = Ok(());
            let mut blocked: HashSet<Arc<PropertyShape>> = HashSet::new();
            let mut still_parked = VecDeque::with_capacity(parked.queue.len());
            while let Some(loaded) = parked.queue.pop_front() {
                let has_local_hold = pass_holds
                    .active_holds
                    .contains(&loaded.action_info.inner.unique_qualifier);
                if blocked.contains(&loaded.shape) {
                    still_parked.push_back(loaded);
                    continue;
                }
                let decision = if has_local_hold {
                    ContentionDecision::Dispatch
                } else {
                    dispatches.check_contention(&loaded.shape)
                };
                if decision == ContentionDecision::Skip {
                    dispatches.note_skipped_contended();
                    still_parked.push_back(loaded);
                    continue;
                }
                let ((outcome, _, reservation), completed) = dispatches
                    .while_waiting(workers.reserve_worker_for_action(
                        &loaded.action_info.platform_properties,
                        full_worker_logging,
                        now,
                        Some(QueuedAction {
                            unique_qualifier: &loaded.action_info.inner.unique_qualifier,
                            operation_id: loaded.operation_id.as_ref(),
                            insert_timestamp: loaded.action_info.inner.insert_timestamp,
                            priority: loaded.action_info.inner.priority,
                            avoid: &loaded.avoid,
                            avoid_nodes: &loaded.avoid_nodes,
                            queued_since: loaded.queued_since,
                            pass: pass_holds.pass,
                            affinity_key: loaded.affinity_key.as_ref(),
                        }),
                    ))
                    .await;
                result = result.merge(completed);
                if matches!(outcome, MatchOutcome::Matched(_))
                    && decision == ContentionDecision::Dispatch
                    && dispatches.is_backing_off(&loaded.shape)
                    && !has_local_hold
                {
                    drop(reservation);
                    *capacity_seen = workers.capacity_generation();
                    dispatches.note_skipped_contended();
                    still_parked.push_back(loaded);
                    continue;
                }
                let (MatchOutcome::Matched(worker_id), Some(reservation)) = (&outcome, reservation)
                else {
                    // An action waiting for a worker that holds its inputs
                    // says nothing about room for the rest of its shape.
                    if let MatchOutcome::AwaitingPreferredWorker { until } = outcome {
                        parked.affinity_due =
                            Some(parked.affinity_due.map_or(until, |due| due.min(until)));
                    } else {
                        blocked.insert(Arc::clone(&loaded.shape));
                    }
                    still_parked.push_back(loaded);
                    continue;
                };
                let worker_id = worker_id.clone();
                let shape = Arc::clone(&loaded.shape);
                dispatches.push(
                    async move {
                        dispatch_to_worker(
                            loaded.action_state_result.as_ref(),
                            workers,
                            matching_engine_state_manager,
                            maybe_origin_event_tx,
                            worker_id,
                            reservation,
                            loaded.action_info,
                            now_fn,
                        )
                        .await
                    },
                    shape,
                    true,
                );
                if dispatches.pending.len() >= MAX_DISPATCHES {
                    result = result.merge(dispatches.next().await);
                }
            }
            parked.queue = still_parked;
            result
        }

        let mut result = Ok(());

        let start = Instant::now();

        let unsatisfiable_pass = UnsatisfiablePass {
            tracker: &self.unsatisfiable_tracker,
            now: (self.now_fn)(),
            fleet_generation: self.worker_scheduler.fleet_generation().await,
            cap: unsatisfiable_fail_cap(self.last_unsatisfiable_backlog.load(Ordering::Relaxed)),
            fails_this_pass: AtomicUsize::new(0),
        };
        // With no worker connected anywhere and the no-worker timeout set,
        // every queued action is judged by that clock instead. A fleet the
        // census cannot vouch for counts as having workers.
        let no_worker_pass = match &self.no_worker_tracker {
            Some(tracker)
                if self
                    .worker_scheduler
                    .no_worker_anywhere(unsatisfiable_pass.now)
                    .await =>
            {
                Some(UnsatisfiablePass {
                    tracker,
                    now: unsatisfiable_pass.now,
                    fleet_generation: unsatisfiable_pass.fleet_generation,
                    cap: unsatisfiable_pass.cap,
                    fails_this_pass: AtomicUsize::new(0),
                })
            }
            _ => None,
        };
        let no_workers_reason = UnsatisfiableReason::no_workers();

        let (mut stream, listing_completeness) = self
            .get_queued_operations()
            .await
            .err_tip(|| "Failed to get queued operations in do_try_match")?;

        let query_elapsed = start.elapsed();
        if query_elapsed > Duration::from_secs(1) {
            warn!(
                elapsed_ms = query_elapsed.as_millis(),
                "Slow get_queued_operations query"
            );
        }

        let workers = self.worker_scheduler.as_ref();
        let worker_affinity = workers.worker_affinity_enabled();
        let matching_engine_state_manager = self.matching_engine_state_manager.as_ref();
        let maybe_origin_event_tx = self.maybe_origin_event_tx.as_ref();
        let mut parked = Parked::default();
        let mut dispatches = Dispatches::default();
        let mut skipped_contended = Vec::new();
        let mut oldest_queued = Vec::new();
        let pass_holds = workers.begin_pass_holds().await;
        let hold_pass = pass_holds.pass;
        let mut capacity_seen = workers.capacity_generation();
        let mut queued_seen: u64 = 0;
        let mut stream_had_error = false;
        let mut first_attempt = Some(start);
        // How long each action read has waited since its client submitted
        // it, requeues included: the pass already reads every queued action,
        // so the ages cost nothing more from the store.
        let mut queued_ages = AgeBuckets::default();
        // How long until the first expiring requirement keeping an action
        // queued lapses.
        let mut requirement_lapses_in: Option<Duration> = None;
        'actions: loop {
            let action_state_result = tokio::select! {
                biased;
                completed = dispatches.next(), if !dispatches.pending.is_empty() => {
                    result = result.merge(completed);
                    continue;
                }
                listed = stream.next(), if dispatches.pending.len() < MAX_DISPATCHES => {
                    let Some(listed) = listed else { break; };
                    listed
                }
            };
            queued_seen += 1;
            let (loaded, completed) = dispatches
                .while_waiting(load_action(
                    action_state_result,
                    self.platform_property_manager.as_ref(),
                    &self.typed_properties,
                    &self.expiring_requirements,
                    unsatisfiable_pass.now,
                    worker_affinity,
                ))
                .await;
            result = result.merge(completed);
            let loaded = match loaded {
                Ok(Some(loaded)) => loaded,
                Ok(None) => continue,
                Err(err) => {
                    stream_had_error = true;
                    result = result.merge(Err(err));
                    continue;
                }
            };
            queued_ages.observe_since(
                loaded.action_info.inner.insert_timestamp,
                unsatisfiable_pass.now,
            );
            if full_worker_logging {
                oldest_queued.push(loaded.action_info.inner.clone());
                oldest_queued.sort_unstable_by_key(|action| action.insert_timestamp);
                oldest_queued.truncate(5);
            }
            let has_local_hold = pass_holds
                .active_holds
                .contains(&loaded.action_info.inner.unique_qualifier);
            let mut decision = if has_local_hold {
                ContentionDecision::Dispatch
            } else {
                dispatches.check_contention(&loaded.shape)
            };
            if decision == ContentionDecision::Skip {
                dispatches.note_skipped_contended();
                if pass_holds
                    .tracked_actions
                    .contains(&loaded.action_info.inner.unique_qualifier)
                {
                    skipped_contended.push((
                        loaded.action_info.inner.unique_qualifier.clone(),
                        loaded.operation_id.clone(),
                    ));
                }
                continue;
            }
            // Room that opened since the pass last placed anything belongs
            // to the oldest action still waiting, not to this one, which is
            // newer than everything parked. The generation is read under the
            // placement lock, so a change cannot slip between the two.
            if let Some(start) = first_attempt.take() {
                record_matching_first_attempt(start.elapsed().as_secs_f64());
            }
            let (outcome, reservation) = loop {
                let ((outcome, generation, reservation), completed) = dispatches
                    .while_waiting(workers.reserve_worker_for_action(
                        &loaded.action_info.platform_properties,
                        full_worker_logging,
                        unsatisfiable_pass.now,
                        Some(QueuedAction {
                            unique_qualifier: &loaded.action_info.inner.unique_qualifier,
                            operation_id: loaded.operation_id.as_ref(),
                            insert_timestamp: loaded.action_info.inner.insert_timestamp,
                            priority: loaded.action_info.inner.priority,
                            avoid: &loaded.avoid,
                            avoid_nodes: &loaded.avoid_nodes,
                            queued_since: loaded.queued_since,
                            pass: hold_pass,
                            affinity_key: loaded.affinity_key.as_ref(),
                        }),
                    ))
                    .await;
                result = result.merge(completed);
                if matches!(outcome, MatchOutcome::Matched(_))
                    && decision == ContentionDecision::Dispatch
                    && !has_local_hold
                    && dispatches.is_backing_off(&loaded.shape)
                {
                    drop(reservation);
                    capacity_seen = workers.capacity_generation();
                    dispatches.note_skipped_contended();
                    if pass_holds
                        .tracked_actions
                        .contains(&loaded.action_info.inner.unique_qualifier)
                    {
                        skipped_contended.push((
                            loaded.action_info.inner.unique_qualifier.clone(),
                            loaded.operation_id.clone(),
                        ));
                    }
                    continue 'actions;
                }
                if generation == capacity_seen || parked.is_empty() {
                    capacity_seen = generation;
                    break (outcome, reservation);
                }
                // Offer newly freed room to older parked actions first.
                drop(reservation);
                capacity_seen = workers.capacity_generation();
                result = result.merge(
                    place_parked(
                        &mut parked,
                        &mut dispatches,
                        workers,
                        matching_engine_state_manager,
                        maybe_origin_event_tx,
                        full_worker_logging,
                        unsatisfiable_pass.now,
                        self.now_fn.as_ref(),
                        &pass_holds,
                        &mut capacity_seen,
                    )
                    .await,
                );
                decision = if has_local_hold {
                    ContentionDecision::Dispatch
                } else {
                    dispatches.check_contention(&loaded.shape)
                };
                if decision == ContentionDecision::Skip {
                    dispatches.note_skipped_contended();
                    if pass_holds
                        .tracked_actions
                        .contains(&loaded.action_info.inner.unique_qualifier)
                    {
                        skipped_contended.push((
                            loaded.action_info.inner.unique_qualifier.clone(),
                            loaded.operation_id.clone(),
                        ));
                    }
                    continue 'actions;
                }
            };

            if !matches!(
                outcome,
                MatchOutcome::Matched(_) | MatchOutcome::NoWorkersConnected
            ) && let Some(left) = loaded.requirement_lapses_in
            {
                requirement_lapses_in =
                    Some(requirement_lapses_in.map_or(left, |sooner| sooner.min(left)));
            }
            match outcome {
                MatchOutcome::Matched(worker_id) => {
                    let reservation = reservation.expect("a matched worker is reserved");
                    let shape = Arc::clone(&loaded.shape);
                    dispatches.push(
                        async move {
                            dispatch_to_worker(
                                loaded.action_state_result.as_ref(),
                                workers,
                                matching_engine_state_manager,
                                maybe_origin_event_tx,
                                worker_id,
                                reservation,
                                loaded.action_info,
                                self.now_fn.as_ref(),
                            )
                            .await
                        },
                        shape,
                        false,
                    );
                }
                // A worker could run it once one has room. The match
                // considered holding a worker for it (`reservation_hold`).
                MatchOutcome::WaitingForCapacity => {
                    parked.park(loaded);
                }
                // A worker is free but the action waits for one that holds
                // its inputs (worker affinity); the pass wakes when it may
                // stop waiting.
                MatchOutcome::AwaitingPreferredWorker { until } => {
                    parked.park_awaiting_preferred(loaded, until);
                }
                // Nothing to wait for; a worker connecting starts a new pass,
                // unless the no-worker clock is running.
                MatchOutcome::NoWorkersConnected => {
                    if let Some(no_worker_pass) = &no_worker_pass {
                        let (failed, completed) = dispatches
                            .while_waiting(handle_unsatisfiable(
                                loaded.action_state_result.as_ref(),
                                matching_engine_state_manager,
                                workers,
                                &loaded.action_info.platform_properties,
                                loaded.action_info.inner.insert_timestamp,
                                &no_workers_reason,
                                no_worker_pass,
                            ))
                            .await;
                        result = result.merge(completed).merge(failed);
                    }
                }
                MatchOutcome::Unsatisfiable(reason) => {
                    // An expiring requirement never fails an action by
                    // itself: while one holds, judge the form it lapses to.
                    let lapsed = if loaded.requirement_lapses_in.is_some() {
                        let (lapsed, completed) = dispatches
                            .while_waiting(self.lapsed_verdict(
                                &loaded.action_info.inner.platform_properties,
                                unsatisfiable_pass.now,
                            ))
                            .await;
                        result = result.merge(completed);
                        let Some(lapsed) = lapsed else {
                            continue;
                        };
                        Some(lapsed)
                    } else {
                        None
                    };
                    let (platform_properties, reason) = lapsed.as_ref().map_or(
                        (&loaded.action_info.platform_properties, &reason),
                        |(properties, reason)| (properties, reason),
                    );
                    let (failed, completed) = dispatches
                        .while_waiting(handle_unsatisfiable(
                            loaded.action_state_result.as_ref(),
                            matching_engine_state_manager,
                            workers,
                            platform_properties,
                            loaded.action_info.inner.insert_timestamp,
                            reason,
                            &unsatisfiable_pass,
                        ))
                        .await;
                    result = result.merge(completed).merge(failed);
                }
            }
        }
        result = result.merge(dispatches.drain().await);
        // Room that opened after the last action was read.
        if !parked.is_empty() && workers.capacity_generation() != capacity_seen {
            result = result.merge(
                place_parked(
                    &mut parked,
                    &mut dispatches,
                    workers,
                    matching_engine_state_manager,
                    maybe_origin_event_tx,
                    full_worker_logging,
                    unsatisfiable_pass.now,
                    self.now_fn.as_ref(),
                    &pass_holds,
                    &mut capacity_seen,
                )
                .await,
            );
        }
        result = result.merge(dispatches.drain().await);
        let placement = &dispatches.placement;
        // An action left waiting because only workers it failed on were
        // free here goes to one of them once it has waited
        // AVOID_FALLBACK_AFTER (RFC-0017). Nothing else need happen by
        // then, so the pass arranges the wake-up for the earliest one.
        // An action left waiting for a worker that holds its inputs (worker
        // affinity) may go to any worker once its wait is over, and so may
        // an action whose expiring requirement lapses; the same wake-up
        // serves both.
        *self.avoid_fallback_due.lock() = parked
            .queue
            .iter()
            .filter(|loaded| !loaded.avoid.is_empty() || !loaded.avoid_nodes.is_empty())
            .filter_map(|loaded| loaded.queued_since.checked_add(AVOID_FALLBACK_AFTER))
            .chain(parked.affinity_due)
            .chain(requirement_lapses_in.and_then(|left| lapse_wake(unsatisfiable_pass.now, left)))
            .min();
        // If the listing read the whole queue without dropping rows or
        // erroring, any held action the pass did not meet is gone and its hold
        // can be released. When the listing was incomplete, check each unseen
        // held action directly in the store (at most `max_held_workers` point
        // reads) so actions placed by a peer or cancelled still release their
        // holds promptly while actions merely skipped by the listing keep theirs.
        if !skipped_contended.is_empty() {
            workers
                .note_held_actions_seen(hold_pass, skipped_contended)
                .await;
        }
        let listing_complete = !stream_had_error && listing_completeness.is_complete();
        let mut confirmed_gone = HashSet::new();
        if !listing_complete {
            for (action, maybe_op_id) in workers
                .unseen_held_actions(hold_pass, unsatisfiable_pass.now)
                .await
            {
                let Some(op_id) = maybe_op_id else {
                    continue;
                };
                match matching_engine_state_manager
                    .is_operation_queued(&op_id)
                    .await
                {
                    Ok(false) => {
                        confirmed_gone.insert(action);
                    }
                    Ok(true) => {}
                    Err(err) => {
                        warn!(
                            %op_id,
                            ?err,
                            "Could not verify whether an unseen held action is still queued; keeping hold"
                        );
                    }
                }
            }
        }
        workers
            .end_pass_holds(
                hold_pass,
                unsatisfiable_pass.now,
                listing_complete,
                &confirmed_gone,
            )
            .await;
        record_parked_dispatched(placement.dispatched);
        record_matching_dispatches(dispatches.dispatched);
        record_matching_contended_skipped(dispatches.skipped_contended);
        record_matching_contended_shapes(dispatches.contended_transitions);
        if placement.attempted > 0 || parked.cap_dropped > 0 {
            debug!(
                attempted = placement.attempted,
                dispatched = placement.dispatched,
                lost_race = placement.lost_race,
                failed = placement.failed,
                cap_dropped = parked.cap_dropped,
                still_parked = parked.queue.len(),
                elapsed_ms = start.elapsed().as_millis(),
                "Parked actions offered the room that opened mid-pass"
            );
        }

        let mut unsatisfiable_queued = self
            .unsatisfiable_tracker
            .lock()
            .end_pass(unsatisfiable_pass.now, unsatisfiable_pass.fleet_generation);
        if let Some(tracker) = &self.no_worker_tracker {
            unsatisfiable_queued += tracker
                .lock()
                .end_pass(unsatisfiable_pass.now, unsatisfiable_pass.fleet_generation);
        }
        record_unsatisfiable_queued(unsatisfiable_queued);
        record_queue_depth(queued_seen);
        record_queue_ages(&queued_ages);
        if full_worker_logging {
            let actions: Vec<_> = oldest_queued
                .iter()
                .map(|action| (&action.unique_qualifier, action.insert_timestamp))
                .collect();
            info!(?actions, queued_seen, "Oldest actions in the matching pass");
        }
        // Remember this pass's backlog so the next pass can size its fail cap:
        // a large backlog lets more of it drain per pass (unsatisfiable_fail_cap).
        self.last_unsatisfiable_backlog.store(
            usize::try_from(unsatisfiable_queued).unwrap_or(usize::MAX),
            Ordering::Relaxed,
        );

        let total_elapsed = start.elapsed();
        if total_elapsed > Duration::from_secs(5) {
            warn!(
                total_ms = total_elapsed.as_millis(),
                query_ms = query_elapsed.as_millis(),
                "Slow do_try_match cycle"
            );
        }

        let contended_without_dispatch =
            dispatches.dispatched == 0 && dispatches.skipped_contended > 0;
        result.map(|()| contended_without_dispatch)
    }
}

impl SimpleScheduler {
    pub fn new<A: AwaitedActionDb>(
        spec: &SimpleSpec,
        awaited_action_db: A,
        task_change_notify: Arc<Notify>,
        maybe_origin_event_tx: Option<mpsc::Sender<OriginEvent>>,
    ) -> (Arc<Self>, Arc<dyn WorkerScheduler>) {
        Self::new_with_resource_sketch(
            spec,
            awaited_action_db,
            task_change_notify,
            maybe_origin_event_tx,
            None,
        )
    }

    /// `new`, with the sketch a `historical_resource` parent learns from:
    /// every sampled usage report the workers send goes into it.
    pub fn new_with_resource_sketch<A: AwaitedActionDb>(
        spec: &SimpleSpec,
        awaited_action_db: A,
        task_change_notify: Arc<Notify>,
        maybe_origin_event_tx: Option<mpsc::Sender<OriginEvent>>,
        resource_sketch: Option<Arc<ResourceSketch>>,
    ) -> (Arc<Self>, Arc<dyn WorkerScheduler>) {
        Self::new_with_fleet_exchange_interval(
            spec,
            awaited_action_db,
            || {
                // The cost of running `do_try_match()` is very high, but constant
                // in relation to the number of changes that have happened. This
                // means that grabbing this lock to process `do_try_match()` should
                // always yield to any other tasks that might want the lock. The
                // easiest and most fair way to do this is to sleep for a small
                // amount of time. Using something like tokio::task::yield_now()
                // does not yield as aggressively as we'd like if new futures are
                // scheduled within a future.
                tokio::time::sleep(Duration::from_millis(1))
            },
            task_change_notify,
            SystemTime::now,
            maybe_origin_event_tx,
            resource_sketch,
            FLEET_EXCHANGE_INTERVAL,
        )
    }

    pub fn new_with_callback<
        Fut: Future<Output = ()> + Send,
        F: Fn() -> Fut + Send + Sync + 'static,
        A: AwaitedActionDb,
        I: InstantWrapper,
        NowFn: Fn() -> I + Clone + Send + Unpin + Sync + 'static,
    >(
        spec: &SimpleSpec,
        awaited_action_db: A,
        on_matching_engine_run: F,
        task_change_notify: Arc<Notify>,
        now_fn: NowFn,
        maybe_origin_event_tx: Option<mpsc::Sender<OriginEvent>>,
    ) -> (Arc<Self>, Arc<dyn WorkerScheduler>) {
        Self::new_with_fleet_exchange_interval(
            spec,
            awaited_action_db,
            on_matching_engine_run,
            task_change_notify,
            now_fn,
            maybe_origin_event_tx,
            None,
            FLEET_EXCHANGE_INTERVAL,
        )
    }

    /// Same as `new_with_callback`, with the interval at which worker
    /// capabilities are swapped with peer schedulers, so a test need not wait
    /// out the real one.
    #[expect(clippy::too_many_arguments, reason = "the full constructor")]
    pub fn new_with_fleet_exchange_interval<
        Fut: Future<Output = ()> + Send,
        F: Fn() -> Fut + Send + Sync + 'static,
        A: AwaitedActionDb,
        I: InstantWrapper,
        NowFn: Fn() -> I + Clone + Send + Unpin + Sync + 'static,
    >(
        spec: &SimpleSpec,
        mut awaited_action_db: A,
        on_matching_engine_run: F,
        task_change_notify: Arc<Notify>,
        now_fn: NowFn,
        maybe_origin_event_tx: Option<mpsc::Sender<OriginEvent>>,
        resource_sketch: Option<Arc<ResourceSketch>>,
        fleet_exchange_interval: Duration,
    ) -> (Arc<Self>, Arc<dyn WorkerScheduler>) {
        let platform_property_manager = Arc::new(PlatformPropertyManager::new(
            spec.supported_platform_properties
                .clone()
                .unwrap_or_default(),
        ));

        let mut worker_timeout_s = spec.worker_timeout_s;
        if worker_timeout_s == 0 {
            worker_timeout_s = DEFAULT_WORKER_TIMEOUT_S;
        }

        let mut client_action_timeout_s = spec.client_action_timeout_s;
        if client_action_timeout_s == 0 {
            client_action_timeout_s = DEFAULT_CLIENT_ACTION_TIMEOUT_S;
        }
        // This matches the value of CLIENT_KEEPALIVE_DURATION which means that
        // tasks are going to be dropped all over the place, this isn't a good
        // setting.
        if client_action_timeout_s <= CLIENT_KEEPALIVE_DURATION.as_secs() {
            error!(
                client_action_timeout_s,
                "Setting client_action_timeout_s to less than the client keep alive interval is going to cause issues, please set above {}.",
                CLIENT_KEEPALIVE_DURATION.as_secs()
            );
        }

        let mut max_job_retries = spec.max_job_retries;
        if max_job_retries == 0 {
            max_job_retries = DEFAULT_MAX_JOB_RETRIES;
        }

        let mut unacknowledged_kill_timeout_s = spec.unacknowledged_kill_timeout_s;
        if unacknowledged_kill_timeout_s == 0 {
            unacknowledged_kill_timeout_s = DEFAULT_UNACKNOWLEDGED_KILL_TIMEOUT_S;
        }

        let worker_change_notify = Arc::new(Notify::new());

        // Create shared worker registry for single heartbeat per worker.
        let worker_registry = Arc::new(WorkerRegistry::new());

        // The db decides on its own whether an executing action was abandoned,
        // so it needs the same liveness view the state manager uses.
        awaited_action_db.set_worker_registry(worker_registry.clone());

        let unsatisfiable_action_timeout = match spec.unsatisfiable_action_timeout_s {
            0 => None,
            secs => Some(Duration::from_secs(secs)),
        };
        let no_worker_action_timeout = match spec.no_worker_action_timeout_s {
            0 => None,
            secs => Some(Duration::from_secs(secs)),
        };
        let scheduler_now_fn = {
            let now_fn = now_fn.clone();
            Box::new(move || now_fn().now())
        };
        // A second SystemTime clock for the fleet-exchange task, cloned before
        // `now_fn` is moved into the state manager below.
        let exchange_now_fn: Box<dyn Fn() -> SystemTime + Send + Sync> = {
            let now_fn = now_fn.clone();
            Box::new(move || now_fn().now())
        };
        // One peer-record TTL: the fleet-exchange record's lifetime and the
        // census warm-up / staleness bound the worker scheduler applies.
        let record_ttl = fleet_exchange_interval * FLEET_RECORD_TTL_INTERVALS;

        let has_peers = awaited_action_db.shares_state();
        let retry_limits = RetryLimits {
            max_job_retries,
            max_timeout_retries: spec
                .max_timeout_retries
                .unwrap_or(RetryLimits::DEFAULT_TIMEOUT_RETRIES),
            max_worker_loss_retries: if spec.max_worker_loss_retries == 0 {
                RetryLimits::DEFAULT_WORKER_LOSS_RETRIES
            } else {
                spec.max_worker_loss_retries
            },
            max_escalations: spec.memory_escalation.as_ref().map_or(0, |policy| {
                usize::try_from(policy.max_steps).unwrap_or(usize::MAX)
            }),
            escalate_after_worker_losses: spec.memory_escalation.as_ref().map_or(0, |policy| {
                usize::try_from(policy.escalate_after_worker_losses).unwrap_or(usize::MAX)
            }),
        };
        let state_manager = SimpleSchedulerStateManager::new(
            retry_limits,
            Duration::from_secs(worker_timeout_s),
            Duration::from_secs(client_action_timeout_s),
            Duration::from_secs(spec.max_action_executing_timeout_s),
            awaited_action_db,
            now_fn,
            Some(worker_registry.clone()),
        );

        // The id this scheduler publishes its fleet to its peers under, and
        // takes its turn holding workers by.
        let scheduler_id = Uuid::new_v4().hyphenated().to_string();
        let worker_scheduler = ApiWorkerScheduler::new(
            state_manager.clone(),
            platform_property_manager.clone(),
            spec.allocation_strategy,
            spec.live_memory_veto.clone(),
            spec.memory_escalation.clone(),
            spec.reservation_hold,
            spec.worker_outcome_tripwire,
            worker_change_notify.clone(),
            worker_timeout_s,
            unacknowledged_kill_timeout_s,
            spec.dispatch_ack_timeout_s,
            worker_registry,
            maybe_origin_event_tx.clone(),
            resource_sketch,
            has_peers,
            record_ttl,
            scheduler_id.clone(),
        );

        let worker_scheduler_clone = worker_scheduler.clone();

        let fallback_match_interval = match spec.fallback_match_interval_s {
            // Zero or any negative value means disabled.
            ..=0 => None,
            secs => Some(Duration::from_secs(secs.unsigned_abs())),
        };

        // Retiring abandoned queued actions is its own task rather than part
        // of the matching pass. The matching pass is exactly what stops
        // running when they pile up, so making the cleanup depend on it
        // means the cleanup stops precisely when it is needed. Sweeping on
        // the client timeout bounds how long one can sit there to roughly
        // twice that.
        let sweep_interval = Duration::from_secs(client_action_timeout_s);
        let abandoned_sweep: AbandonedSweep = {
            let state_manager = Arc::downgrade(&state_manager);
            Arc::new(move || {
                let state_manager = state_manager.clone();
                async move {
                    match state_manager.upgrade() {
                        Some(state_manager) => state_manager.sweep_abandoned_queued_actions().await,
                        None => Ok(0),
                    }
                }
                .boxed()
            })
        };
        let sweep_state_manager = Arc::downgrade(&state_manager);
        let task_abandoned_sweep_spawn =
            spawn!("simple_scheduler_task_abandoned_sweep", async move {
                loop {
                    tokio::time::sleep(sweep_interval).await;
                    // Weak, so the sweep stops when the scheduler goes away.
                    let Some(state_manager) = sweep_state_manager.upgrade() else {
                        return;
                    };
                    if let Err(err) = state_manager.sweep_abandoned_queued_actions().await {
                        record_sweep_failure();
                        error!(?err, "Error while sweeping abandoned queued actions");
                    }
                }
            });

        // Executing actions get their own sweep for the same reason, on the
        // scheduler's clock rather than a waiting client's.
        let executing_sweep_interval = match spec.executing_sweep_interval_s {
            ..=0 => None,
            secs => Some(Duration::from_secs(secs.unsigned_abs())),
        };
        // Disabled means no task at all, not a task that returns at once.
        let task_executing_sweep_spawn = executing_sweep_interval.map(|interval| {
            let state_manager = Arc::downgrade(&state_manager);
            let worker_scheduler = Arc::downgrade(&worker_scheduler);
            spawn!("simple_scheduler_task_executing_sweep", async move {
                // Long enough that an assignment's store write and the
                // dispatch behind it are never mistaken for a lost result.
                let lost_grace = (interval * 2).max(Duration::from_mins(1));
                let mut lost_since = HashMap::new();
                loop {
                    tokio::time::sleep(interval).await;
                    let (Some(state_manager), Some(worker_scheduler)) =
                        (state_manager.upgrade(), worker_scheduler.upgrade())
                    else {
                        // Only on process shutdown, when the scheduler that
                        // owned this task is gone; worth a line if it ever
                        // happens any other way.
                        info!("Scheduler dropped, stopping the executing sweep");
                        return;
                    };
                    let check_scheduler = worker_scheduler.clone();
                    let running_on_worker =
                        move |worker_id: WorkerId, operation_id: OperationId| {
                            let worker_scheduler = check_scheduler.clone();
                            async move {
                                worker_scheduler
                                    .running_on_worker(&worker_id, &operation_id)
                                    .await
                            }
                            .boxed()
                        };
                    match state_manager
                        .sweep_executing_actions(&running_on_worker, &mut lost_since, lost_grace)
                        .await
                    {
                        Ok(report) => {
                            record_executing_ages(&report.ages);
                            for ended in &report.ended {
                                worker_scheduler
                                    .report_swept_attempt(
                                        &ended.worker_id,
                                        &ended.operation_id,
                                        ended.reason,
                                        ended.detail.clone(),
                                    )
                                    .await;
                            }
                            for (worker_id, operation_id) in &report.results_written {
                                worker_scheduler
                                    .settle_held_result(worker_id, operation_id, true)
                                    .await;
                            }
                            for (worker_id, operation_id) in &report.results_stale {
                                worker_scheduler
                                    .settle_held_result(worker_id, operation_id, false)
                                    .await;
                            }
                            if report.retired
                                + report.requeued
                                + report.failed
                                + report.results_written.len() as u64
                                > 0
                            {
                                info!(
                                    retired = report.retired,
                                    requeued = report.requeued,
                                    failed = report.failed,
                                    results_written = report.results_written.len(),
                                    "Executing sweep"
                                );
                            }
                        }
                        Err(err) => {
                            record_sweep_failure();
                            error!(?err, "Error while sweeping executing actions");
                        }
                    }
                    drop((state_manager, worker_scheduler));
                }
            })
        });

        // Only runs when the state is shared. It runs whatever the timeout,
        // so that a peer which does fail actions sees these workers even
        // while this scheduler is still rolling out or has the timeout off.
        let task_fleet_exchange_spawn = {
            let state_manager = Arc::downgrade(&state_manager);
            let local_fleet_change_notify = worker_scheduler.local_fleet_change_notify().clone();
            let worker_scheduler = Arc::downgrade(&worker_scheduler);
            spawn!("simple_scheduler_task_fleet_exchange", async move {
                if !has_peers {
                    return;
                }
                let mut last_exchange_ok = true;
                loop {
                    let (Some(state_manager), Some(worker_scheduler)) =
                        (state_manager.upgrade(), worker_scheduler.upgrade())
                    else {
                        return;
                    };
                    let local = worker_scheduler.fleet_shapes().await;
                    match state_manager
                        .exchange_fleet_capabilities(&scheduler_id, local, record_ttl)
                        .await
                    {
                        Ok(peer_fleet) => {
                            if !last_exchange_ok {
                                info!("Exchanging fleet capabilities with peer schedulers again");
                            }
                            last_exchange_ok = true;
                            // A missing lease means a dead worker only once
                            // no older peer, which renews none, is running.
                            worker_scheduler.worker_registry().set_peers_renew_leases(
                                peer_fleet.iter().all(|peer| peer.renews_worker_leases),
                            );
                            worker_scheduler
                                .set_peer_fleet(Some(peer_fleet), exchange_now_fn())
                                .await;
                        }
                        Err(err) => {
                            // A peer that cannot be seen might have a worker
                            // for any action, so no action is judged
                            // unsatisfiable until the peers can be read again.
                            if last_exchange_ok {
                                warn!(
                                    ?err,
                                    "Could not exchange fleet capabilities with peer schedulers, no queued action is failed as unsatisfiable until this recovers"
                                );
                            }
                            last_exchange_ok = false;
                            worker_scheduler
                                .worker_registry()
                                .set_peers_renew_leases(false);
                            worker_scheduler
                                .set_peer_fleet(None, exchange_now_fn())
                                .await;
                        }
                    }
                    drop((state_manager, worker_scheduler));
                    // A worker joining or leaving here is published straight
                    // away, so peers see it within one of their intervals.
                    tokio::select! {
                        () = tokio::time::sleep(fleet_exchange_interval) => {}
                        () = local_fleet_change_notify.notified() => {}
                    }
                }
            })
        };

        // The matching task starts before `new_cyclic` returns, while its weak
        // handle cannot upgrade yet; woken then (a change notice is often
        // waiting), it would read that as shutdown and never run again.
        let (built_tx, built_rx) = oneshot::channel::<()>();
        let action_scheduler = Arc::new_cyclic(move |weak_self| -> Self {
            let weak_inner = weak_self.clone();
            let task_worker_matching_spawn =
                spawn!("simple_scheduler_task_worker_matching", async move {
                    /// Coalesce `task_change_notify` wakeups while every
                    /// connected worker is full (or none is connected). No
                    /// queued action can be dispatched until a worker frees
                    /// capacity (`worker_change_notify`, which still wakes
                    /// immediately); scanning the entire queue on every
                    /// arriving action would hammer the store with full-queue
                    /// listings during submission bursts for zero dispatches.
                    const FULL_FLEET_TASK_COALESCE: Duration = Duration::from_millis(250);

                    if built_rx.await.is_err() {
                        return;
                    }
                    let mut last_match_successful = true;
                    let mut last_full_fleet_pass: Option<SystemTime> = None;
                    let mut worker_match_logging_last: Option<Instant> = None;
                    // Break out of the loop only when the inner is dropped.
                    loop {
                        let next_wake = match weak_inner.upgrade() {
                            Some(scheduler) => scheduler.next_wake((scheduler.now_fn)()),
                            None => return,
                        };
                        // The wait is a scope of its own so that its futures are
                        // dropped before the pass starts. `task_change_fut` can be
                        // left waiting for the worker-pool mutex when the other arm
                        // wins; alive but never polled again, it keeps its place in
                        // the mutex's wait queue, takes the wake-up meant for the
                        // next waiter, and the pass below then waits for that mutex
                        // behind it for good.
                        {
                            let last_full_fleet = last_full_fleet_pass;
                            let task_change_fut = async {
                                task_change_notify.notified().await;
                                if let Some(last_full) = last_full_fleet
                                    && let Some(scheduler) = weak_inner.upgrade()
                                    && !scheduler
                                        .worker_scheduler
                                        .any_worker_can_accept_work()
                                        .await
                                {
                                    let remaining = FULL_FLEET_TASK_COALESCE.saturating_sub(
                                        (scheduler.now_fn)()
                                            .duration_since(last_full)
                                            .unwrap_or_default(),
                                    );
                                    if !remaining.is_zero() {
                                        tokio::time::sleep(remaining).await;
                                    }
                                }
                            };
                            let worker_change_fut = worker_change_notify.notified();
                            tokio::pin!(task_change_fut);
                            tokio::pin!(worker_change_fut);
                            // Wait for either of these futures to be ready.
                            let state_changed = future::select(task_change_fut, worker_change_fut);
                            let max_wait = if last_match_successful {
                                // Even on success, periodically re-run the match as a
                                // fallback for missed notifications and eventually
                                // consistent backends (e.g. a re-queued operation that
                                // was not yet visible to the search triggered by its
                                // own notification). Without this, such an operation
                                // can stay queued until an unrelated event triggers
                                // another matching pass.
                                fallback_match_interval
                            } else {
                                // If the last match failed, then run again after a short sleep.
                                // This resolves issues where we tried to re-schedule a job to
                                // a disconnected worker.  The sleep ensures we don't enter a
                                // hard loop if there's something wrong inside do_try_match.
                                Some(Duration::from_millis(100))
                            };
                            // Wake in time to fail actions no worker can run,
                            // and to offer an action back to the workers it
                            // failed on, even when nothing else triggers a pass.
                            let max_wait = match (max_wait, next_wake) {
                                (Some(max_wait), Some(deadline)) => Some(max_wait.min(deadline)),
                                (max_wait, deadline) => max_wait.or(deadline),
                            };
                            if let Some(max_wait) = max_wait {
                                let sleep_fut = tokio::time::sleep(max_wait);
                                tokio::pin!(sleep_fut);
                                let _ = future::select(state_changed, sleep_fut).await;
                            } else {
                                let _ = state_changed.await;
                            }
                        }

                        let (result, full_fleet_now) = match weak_inner.upgrade() {
                            Some(scheduler) => {
                                let now = Instant::now();
                                let full_worker_logging = {
                                    match scheduler.worker_match_logging_interval {
                                        None => false,
                                        Some(duration) => match worker_match_logging_last {
                                            None => true,
                                            Some(when) => now.duration_since(when) >= duration,
                                        },
                                    }
                                };

                                let res = scheduler
                                    .do_try_match_with_outcome(full_worker_logging)
                                    .await;
                                if full_worker_logging {
                                    worker_match_logging_last.replace(now);
                                }
                                let full_fleet_now = if res.is_ok()
                                    && !scheduler
                                        .worker_scheduler
                                        .any_worker_can_accept_work()
                                        .await
                                {
                                    Some((scheduler.now_fn)())
                                } else {
                                    None
                                };
                                (res, full_fleet_now)
                            }
                            // If the inner went away it means the scheduler is shutting
                            // down, so we need to resolve our future.
                            None => return,
                        };
                        last_match_successful = result.is_ok();
                        last_full_fleet_pass = full_fleet_now;
                        match result {
                            Err(err) => {
                                error!(?err, "Error while running do_try_match");
                            }
                            Ok(true) => {
                                // Brief jittered backoff when a pass skipped contended
                                // actions and made zero dispatches, preventing replicas
                                // from spinning full-queue listings every 1 ms via
                                // `worker_change_notify` on dropped reservations.
                                let jitter_ms = u64::from(
                                    SystemTime::now()
                                        .duration_since(UNIX_EPOCH)
                                        .unwrap_or_default()
                                        .subsec_nanos()
                                        % 35,
                                );
                                tokio::time::sleep(Duration::from_millis(15 + jitter_ms)).await;
                            }
                            Ok(false) => {}
                        }

                        on_matching_engine_run().await;
                    }
                    // Unreachable.
                });

            let worker_match_logging_interval = match spec.worker_match_logging_interval_s {
                // -1 or 0 means disabled (0 used to cause expensive logging on every call)
                -1 | 0 => None,
                signed_secs => {
                    if let Ok(secs) = TryInto::<u64>::try_into(signed_secs) {
                        Some(Duration::from_secs(secs))
                    } else {
                        error!(
                            worker_match_logging_interval_s = spec.worker_match_logging_interval_s,
                            "Valid values for worker_match_logging_interval_s are -1, 0, or a positive integer, setting to disabled",
                        );
                        None
                    }
                }
            };
            Self {
                matching_engine_state_manager: state_manager.clone(),
                client_state_manager: state_manager.clone(),
                worker_scheduler,
                platform_property_manager,
                maybe_origin_event_tx,
                task_worker_matching_spawn,
                task_abandoned_sweep_spawn,
                abandoned_sweep,
                task_executing_sweep_spawn,
                task_fleet_exchange_spawn,
                worker_match_logging_interval,
                typed_properties: Mutex::new(HashMap::new()),
                expiring_requirements: spec.expiring_requirements.clone(),
                unsatisfiable_tracker: Mutex::new(UnsatisfiableTracker::new(
                    unsatisfiable_action_timeout,
                )),
                no_worker_tracker: no_worker_action_timeout
                    .map(|timeout| Mutex::new(UnsatisfiableTracker::new(Some(timeout)))),
                avoid_fallback_due: Mutex::new(None),
                last_unsatisfiable_backlog: AtomicUsize::new(0),
                now_fn: scheduler_now_fn,
            }
        });
        let _ = built_tx.send(());
        (action_scheduler, worker_scheduler_clone)
    }
}

#[async_trait]
impl ClientStateManager for SimpleScheduler {
    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
    ) -> Result<Box<dyn ActionStateResult>, Error> {
        self.inner_add_action(client_operation_id, action_info)
            .await
    }

    async fn filter_operations<'a>(
        &'a self,
        filter: OperationFilter,
    ) -> Result<ActionStateResultStream<'a>, Error> {
        self.inner_filter_operations(filter).await
    }
}

#[async_trait]
impl KnownPlatformPropertyProvider for SimpleScheduler {
    async fn get_known_properties(&self, _instance_name: &str) -> Result<Vec<String>, Error> {
        Ok(self
            .worker_scheduler
            .get_platform_property_manager()
            .get_known_properties()
            .keys()
            .cloned()
            .collect())
    }
}

#[async_trait]
impl WorkerScheduler for SimpleScheduler {
    fn get_platform_property_manager(&self) -> &PlatformPropertyManager {
        self.worker_scheduler.get_platform_property_manager()
    }

    async fn add_worker(&self, worker: Worker) -> Result<(), Error> {
        self.worker_scheduler.add_worker(worker).await
    }

    async fn worker_dispatch_accepted(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_dispatch_accepted(worker_id, operation_id)
            .await
    }

    async fn worker_dispatch_declined(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        reason: String,
        needs_kb: Option<u64>,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_dispatch_declined(worker_id, operation_id, reason, needs_kb)
            .await
    }

    async fn update_action(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .update_action(worker_id, operation_id, update)
            .await
    }

    async fn worker_keep_alive_received(
        &self,
        worker_id: &WorkerId,
        timestamp: WorkerTimestamp,
        load: Option<WorkerLoad>,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_keep_alive_received(worker_id, timestamp, load)
            .await
    }

    async fn worker_running_operations_reported(
        &self,
        worker_id: &WorkerId,
        operation_ids: Vec<OperationId>,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_running_operations_reported(worker_id, operation_ids)
            .await
    }

    async fn worker_operation_memory_reported(
        &self,
        worker_id: &WorkerId,
        peaks: Vec<(OperationId, u64)>,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_operation_memory_reported(worker_id, peaks)
            .await
    }

    async fn worker_liveness_refreshed(
        &self,
        worker_id: &WorkerId,
        timestamp: WorkerTimestamp,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_liveness_refreshed(worker_id, timestamp)
            .await
    }

    async fn worker_message_received(&self, worker_id: &WorkerId, timestamp: WorkerTimestamp) {
        self.worker_scheduler
            .worker_message_received(worker_id, timestamp)
            .await;
    }

    async fn remove_worker(&self, worker_id: &WorkerId) -> Result<(), Error> {
        self.worker_scheduler.remove_worker(worker_id).await
    }

    async fn worker_result_settled(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_result_settled(worker_id, operation_id)
            .await
    }

    async fn worker_disconnected(
        &self,
        worker_id: &WorkerId,
        connection: u64,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_disconnected(worker_id, connection)
            .await
    }

    async fn shutdown(&self, shutdown_guard: ShutdownGuard) {
        self.worker_scheduler.shutdown(shutdown_guard).await;
    }

    async fn remove_timedout_workers(&self, now_timestamp: WorkerTimestamp) -> Result<(), Error> {
        self.worker_scheduler
            .remove_timedout_workers(now_timestamp)
            .await
    }

    async fn set_drain_worker(&self, worker_id: &WorkerId, is_draining: bool) -> Result<(), Error> {
        self.worker_scheduler
            .set_drain_worker(worker_id, is_draining)
            .await
    }

    async fn worker_snapshot(&self) -> Vec<WorkerSummary> {
        self.worker_scheduler.worker_snapshot().await
    }

    async fn kill_revoked_operations(&self) -> Result<(), Error> {
        self.worker_scheduler.kill_revoked_operations().await
    }
}

impl RootMetricsComponent for SimpleScheduler {}

#[cfg(test)]
mod unsatisfiable_fail_cap_tests {
    use super::{
        MAX_UNSATISFIABLE_FAILS_PER_PASS, UNSATISFIABLE_FAIL_BACKLOG_DIVISOR,
        unsatisfiable_fail_cap,
    };

    #[test]
    fn small_backlog_stays_at_the_floor() {
        // Zero and any backlog whose fraction is below the floor use the floor.
        assert_eq!(unsatisfiable_fail_cap(0), MAX_UNSATISFIABLE_FAILS_PER_PASS);
        assert_eq!(unsatisfiable_fail_cap(20), MAX_UNSATISFIABLE_FAILS_PER_PASS);
        // Exactly at the boundary (floor * divisor) still yields the floor.
        let boundary = MAX_UNSATISFIABLE_FAILS_PER_PASS * UNSATISFIABLE_FAIL_BACKLOG_DIVISOR;
        assert_eq!(
            unsatisfiable_fail_cap(boundary),
            MAX_UNSATISFIABLE_FAILS_PER_PASS
        );
    }

    #[test]
    fn large_backlog_scales_to_drain_in_a_few_passes() {
        // A big burst drains in ~DIVISOR back-to-back passes.
        assert_eq!(
            unsatisfiable_fail_cap(4000),
            4000 / UNSATISFIABLE_FAIL_BACKLOG_DIVISOR
        );
        // Just past the boundary crosses over to the fraction.
        let over = MAX_UNSATISFIABLE_FAILS_PER_PASS * UNSATISFIABLE_FAIL_BACKLOG_DIVISOR
            + UNSATISFIABLE_FAIL_BACKLOG_DIVISOR;
        assert!(unsatisfiable_fail_cap(over) > MAX_UNSATISFIABLE_FAILS_PER_PASS);
    }
}
