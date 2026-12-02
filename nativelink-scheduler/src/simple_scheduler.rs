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

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{Future, FutureExt, StreamExt, future};
use nativelink_config::schedulers::SimpleSpec;
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::{MetricsComponent, RootMetricsComponent};
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    Event, OriginEvent, RequestEvent, event, request_event,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, StartExecute, WorkerLoad,
};
use nativelink_util::action_messages::{ActionInfo, ActionState, OperationId, WorkerId};
use nativelink_util::instant_wrapper::{InstantWrapper, SteadyInstant, sample_steady_clock};
use nativelink_util::leadership::{Leadership, Role, is_not_leader, not_leader};
use nativelink_util::metrics::{
    AgeBuckets, record_awaited_action_orphan, record_executing_ages, record_matching_pass,
    record_parked_dispatched, record_queue_ages, record_queue_depth, record_sweep_failure,
    record_unsatisfiable_failed, record_unsatisfiable_queued, record_unsatisfiable_remembered,
};
use nativelink_util::operation_state_manager::{
    ActionStateResult, ActionStateResultStream, ClientStateManager, DispatchFacts,
    MatchingEngineStateManager, OperationFilter, OperationStageFlags, OrderDirection,
    UpdateOperationType,
};
use nativelink_util::origin_event::{
    KIND_SCHEDULER_START_EXECUTE, OriginMetadata, get_node_id, reserve_origin_event,
};
use nativelink_util::platform_properties::PlatformProperties;
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::spawn;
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

use crate::admin::AdminViews;
use crate::api_worker_scheduler::{AVOID_FALLBACK_AFTER, ApiWorkerScheduler, QueuedAction};
use crate::awaited_action_db::{AwaitedActionDb, CLIENT_KEEPALIVE_DURATION};
use crate::fleet_census::FleetCensus;
use crate::journal::{Deferred, deferring_durability};
use crate::known_platform_property_provider::KnownPlatformPropertyProvider;
use crate::leader_lease::{LeaderDuties, LeaseTiming, StateReplay, run_lease};
use crate::liveness::{Due, LivenessWheel, MAX_DUE_PER_PASS};
use crate::match_outcome::{MatchOutcome, PropertyShape, UnsatisfiableReason};
use crate::platform_property_manager::PlatformPropertyManager;
use crate::resource_sketch::ResourceSketch;
use crate::simple_scheduler_state_manager::{
    ExecutingSweepReport, RetryLimits, SimpleSchedulerStateManager, WorkerView, is_lost_record,
};
use crate::unsatisfiable_tracker::UnsatisfiableTracker;
use crate::worker::{ActionInfoWithProps, HeldStarts, Worker, WorkerTimestamp, holding_starts};
use crate::worker_registry::{SharedWorkerRegistry, WorkerRegistry};
use crate::worker_scheduler::{WorkerScheduler, WorkerSummary};

/// Default timeout for workers in seconds: four default keepalive intervals
/// (2.5s each). The old value of two meant one late keepalive under load
/// evicted the worker and requeued everything it held.
/// If this changes, remember to change the documentation in the config.
pub(crate) const DEFAULT_WORKER_TIMEOUT_S: u64 = 10;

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

/// One pass of the executing sweep; false once the scheduler is gone.
type ExecutingSweep = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// What a batch of fired keys decided to tell workers and observers: sent
/// once the batch's changes are durable, since none of it can be undone.
#[derive(Default)]
struct Decided {
    /// Ceilings: attempts ended, held results written or stale, kills.
    sweep: ExecutingSweepReport,
    /// Executing operations whose clients all went: their workers stop them.
    abandoned: Vec<(WorkerId, OperationId)>,
}

/// What the timer wheel's keys are judged by, behind the state manager's
/// generic types.
#[async_trait]
trait LivenessJudge: Send + Sync {
    /// Judges one due key, inside its batch's deferral; what it decides to
    /// tell anyone goes in `decided`. A refusal for the lease comes back as
    /// is.
    async fn fire(&self, key: Due, now: SystemTime, decided: &mut Decided) -> Result<(), Error>;
    /// Tells workers and observers what a durable batch decided.
    async fn publish(&self, decided: Decided);
    /// Arms what a new leader's replayed state needs.
    async fn rebuild(&self, hold: Duration) -> Result<(), Error>;
}

struct Judges<T, I, NowFn>
where
    T: AwaitedActionDb,
    I: InstantWrapper,
    NowFn: Fn() -> I + Clone + Send + Unpin + Sync + 'static,
{
    state_manager: Weak<SimpleSchedulerStateManager<T, I, NowFn>>,
    worker_scheduler: Weak<ApiWorkerScheduler>,
}

#[async_trait]
impl<T, I, NowFn> LivenessJudge for Judges<T, I, NowFn>
where
    T: AwaitedActionDb,
    I: InstantWrapper,
    NowFn: Fn() -> I + Clone + Send + Unpin + Sync + 'static,
{
    async fn fire(&self, key: Due, now: SystemTime, decided: &mut Decided) -> Result<(), Error> {
        let (Some(state_manager), Some(worker_scheduler)) = (
            self.state_manager.upgrade(),
            self.worker_scheduler.upgrade(),
        ) else {
            return Ok(());
        };
        let now_s = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        match key {
            Due::Lease(worker_id) => worker_scheduler.fire_lease(&worker_id, now_s).await,
            Due::Kill(worker_id, operation_id) => {
                worker_scheduler
                    .fire_kill(&worker_id, &operation_id, now_s)
                    .await
            }
            Due::HoldEnd(_) => worker_scheduler.fire_hold_ends(now_s).await,
            Due::Ceiling(operation_id) => {
                let check_scheduler = worker_scheduler.clone();
                let running_on_worker = move |worker_id: WorkerId, operation_id: OperationId| {
                    let worker_scheduler = check_scheduler.clone();
                    async move {
                        worker_scheduler
                            .running_on_worker(&worker_id, &operation_id)
                            .await
                    }
                    .boxed()
                };
                let report = state_manager
                    .fire_ceiling(&operation_id, &running_on_worker)
                    .await?;
                decided.sweep.absorb(report);
                Ok(())
            }
            Due::Client(operation_id) => {
                if let Some(worker_id) = state_manager.fire_client(&operation_id).await? {
                    decided.abandoned.push((worker_id, operation_id));
                }
                Ok(())
            }
        }
    }

    async fn publish(&self, decided: Decided) {
        if let Some(worker_scheduler) = self.worker_scheduler.upgrade() {
            act_on_sweep_report(&worker_scheduler, &decided.sweep).await;
            for (worker_id, operation_id) in decided.abandoned {
                if let Err(err) = worker_scheduler
                    .kill_abandoned_operation(&worker_id, operation_id)
                    .await
                {
                    warn!(
                        ?worker_id,
                        ?err,
                        "Could not tell a worker to stop an abandoned operation"
                    );
                }
            }
        }
    }

    async fn rebuild(&self, hold: Duration) -> Result<(), Error> {
        match self.state_manager.upgrade() {
            Some(state_manager) => state_manager.arm_executing_ceilings(hold).await,
            None => Ok(()),
        }
    }
}

/// Sends what an executing sweep, or a fired ceiling, decided: the attempts
/// it ended, the held results it wrote or found stale, the kills.
async fn act_on_sweep_report(worker_scheduler: &ApiWorkerScheduler, report: &ExecutingSweepReport) {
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
    for (worker_id, operation_id, cause) in &report.kills {
        if let Err(err) = worker_scheduler
            .kill_overdue_operation(worker_id, operation_id.clone(), cause.clone())
            .await
        {
            warn!(
                ?worker_id,
                ?err,
                "Could not tell a worker to stop an overdue operation"
            );
        }
    }
}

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

    /// The admin API v2 view and drain.
    admin_views: Arc<AdminViews>,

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

    /// One pass of that sweep, for a test to run when its clock says so.
    executing_sweep: ExecutingSweep,

    /// Every deadline the scheduler keeps, and what judges them when they
    /// come due. The task fires them while this process leads.
    liveness: Arc<LivenessWheel>,
    liveness_judge: Arc<dyn LivenessJudge>,
    task_liveness_spawn: JoinHandleDropGuard<()>,
    /// Set for a test that drives its own clock: the wheel then fires only
    /// when the test asks, as the sweeps run only when it asks.
    fires_by_hand: AtomicBool,

    /// Every duration, do logging of worker matching
    /// e.g. "worker busy", "can't find any worker"
    /// Set to None to disable. This is quite noisy, so we limit it
    worker_match_logging_interval: Option<Duration>,

    /// Whether this scheduler leads; on shared state, under the lease that
    /// `lease_task` keeps.
    leadership: Arc<Leadership>,
    lease_task: OnceLock<JoinHandleDropGuard<()>>,

    /// What a new leader replays before it opens.
    state_replay: Option<Arc<dyn StateReplay>>,
    /// How long, after taking the lease, a worker the last leader had is
    /// held before what it ran is requeued.
    takeover_hold: Duration,

    /// How long each action property shape has gone without any worker able
    /// to run it.
    unsatisfiable_tracker: Mutex<UnsatisfiableTracker>,
    /// The clock for actions queued while no worker is connected anywhere
    /// (`no_worker_action_timeout_s`); `None` when that timeout is off.
    no_worker_tracker: Option<Mutex<UnsatisfiableTracker>>,

    /// When the earliest action the last pass left waiting, because only
    /// workers it failed on were free here, may be offered to one of them:
    /// `AVOID_FALLBACK_AFTER` after its requeue. The matching task wakes
    /// for it, so that fallback does not wait on some other event.
    avoid_fallback_due: Mutex<Option<SystemTime>>,

    /// Typed platform properties by the hash of the raw ones. Typing is a
    /// lookup and a parse per property per queued action per pass, and the
    /// raw properties of a queued action rarely change (an escalation is
    /// the exception, and it changes the hash), so the pass reuses the
    /// typed set. Cleared when full rather than evicted, like
    /// `static_verdicts`.
    typed_properties: Mutex<HashMap<u64, PlatformProperties>>,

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
            .field("task_liveness_spawn", &self.task_liveness_spawn)
            .finish_non_exhaustive()
    }
}

/// How many typed property sets the pass keeps before starting over.
const MAX_TYPED_PROPERTIES: usize = 10_000;

/// The typed form of an action's raw properties, from the cache when the
/// same raw set was typed before.
fn typed_properties_for(
    cache: &Mutex<HashMap<u64, PlatformProperties>>,
    manager: &PlatformPropertyManager,
    raw: &HashMap<String, String>,
) -> Result<PlatformProperties, Error> {
    use core::hash::{Hash, Hasher};
    let mut pairs: Vec<(&String, &String)> = raw.iter().collect();
    pairs.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (name, value) in &pairs {
        name.hash(&mut hasher);
        value.hash(&mut hasher);
    }
    let key = hasher.finish();
    if let Some(typed) = cache.lock().get(&key) {
        return Ok(typed.clone());
    }
    let typed = manager.make_platform_properties(raw.clone())?;
    let mut cache = cache.lock();
    if cache.len() >= MAX_TYPED_PROPERTIES {
        cache.clear();
    }
    cache.insert(key, typed.clone());
    Ok(typed)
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

    async fn get_queued_operations(&self) -> Result<ActionStateResultStream<'_>, Error> {
        let filter = OperationFilter {
            stages: OperationStageFlags::Queued,
            order_by_priority_direction: Some(OrderDirection::Desc),
            ..Default::default()
        };
        self.matching_engine_state_manager
            .filter_operations(filter)
            .await
            .err_tip(|| "In SimpleScheduler::get_queued_operations getting filter result")
    }

    /// A pass, after the timer wheel fires what is due, as its task would
    /// have by then.
    pub async fn do_try_match_for_test(&self) -> Result<(), Error> {
        self.fire_due().await;
        self.do_try_match(true).await
    }

    /// Runs the abandoned-queue sweep once, as its task does every client
    /// timeout; returns how many actions it retired.
    pub async fn sweep_abandoned_queued_actions_for_test(&self) -> Result<u64, Error> {
        (self.abandoned_sweep)().await
    }

    /// Runs the executing sweep once, as its task does every
    /// `executing_sweep_interval_s`, sending the kills it decides on.
    pub async fn sweep_executing_actions_for_test(&self) {
        (self.executing_sweep)().await;
    }

    /// A pass as production runs it between logging intervals: cached
    /// verdicts are used rather than recomputed.
    pub async fn do_try_match_quietly_for_test(&self) -> Result<(), Error> {
        self.fire_due().await;
        self.do_try_match(false).await
    }

    pub fn worker_registry_for_test(&self) -> &SharedWorkerRegistry {
        self.worker_scheduler.worker_registry()
    }

    /// The workers held for a queued action right now.
    pub async fn held_workers_for_test(&self) -> Vec<WorkerId> {
        self.worker_scheduler.held_workers_for_test().await
    }

    /// A counter that changes every time the fleet does.
    pub async fn fleet_generation_for_test(&self) -> u64 {
        self.worker_scheduler.fleet_generation().await
    }

    /// How long until the matching loop would next wake on behalf of an
    /// unsatisfiable shape, if at all.
    pub fn next_wake_for_test(&self) -> Option<Duration> {
        self.next_wake((self.now_fn)())
    }

    /// How long the liveness task sleeps: until the earliest deadline on
    /// the scheduler's clock, or until a nearer one is armed.
    fn liveness_wait(&self) -> Option<Duration> {
        let next = self.liveness.next_deadline()?;
        Some(next.duration_since((self.now_fn)()).unwrap_or_default())
    }

    /// Hands every due key to its judge, a bounded batch at a time. A batch
    /// waits once for its changes to be durable, then tells anyone what it
    /// decided. A refusal for the lease ends the run and tells no one: the
    /// next leader judges the rest.
    async fn fire_due(&self) {
        loop {
            let now = (self.now_fn)();
            let due = self.liveness.pop_due(now, MAX_DUE_PER_PASS);
            if due.is_empty() {
                return;
            }
            let ((refused, decided), deferred) = deferring_durability(async {
                let mut decided = Decided::default();
                for key in due {
                    if let Err(err) = self
                        .liveness_judge
                        .fire(key.clone(), now, &mut decided)
                        .await
                    {
                        if is_not_leader(&err) {
                            return (true, decided);
                        }
                        warn!(
                            ?key,
                            ?err,
                            "Could not judge a liveness deadline; trying again in a second"
                        );
                        self.liveness.arm(key, now + Duration::from_secs(1));
                    }
                }
                (false, decided)
            })
            .await;
            if refused || deferred.durable().await.is_err() {
                return;
            }
            self.liveness_judge.publish(decided).await;
        }
    }

    /// Fires what is due on the scheduler's clock now, as the liveness task
    /// does when it wakes.
    pub async fn fire_liveness_for_test(&self) {
        self.fire_due().await;
    }

    pub const fn liveness_for_test(&self) -> &Arc<LivenessWheel> {
        &self.liveness
    }

    /// How long until a pass should run without being told to: for an
    /// unsatisfiable or a no-worker shape, or for an action whose avoidance
    /// fallback comes due, whichever comes first.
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
        if !self.leadership.is_leading() {
            return Ok(());
        }
        let match_started = Instant::now();
        // The pass's changes go to the journal as they are made, in as few
        // batches as it takes, and the pass waits once, for the last, before
        // any worker is told to start: one round trip a pass, not one an
        // assignment, and no worker runs what a successor would not know.
        let ((result, starts), deferred) = if self.state_replay.is_some() {
            // Boxed: the pass's state is large to carry twice more.
            let pass = Box::pin(self.do_try_match_inner(full_worker_logging));
            deferring_durability(holding_starts(pass)).await
        } else {
            let result = self.do_try_match_inner(full_worker_logging).await;
            ((result, HeldStarts::default()), Deferred::default())
        };
        let result = match deferred.durable().await {
            Ok(()) => {
                starts.send();
                result
            }
            // The store refused the lease: no worker is told.
            Err(err) => result.merge(Err(err)),
        };
        record_matching_pass(match_started.elapsed().as_secs_f64(), result.is_ok());
        result
    }

    async fn do_try_match_inner(&self, full_worker_logging: bool) -> Result<(), Error> {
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
            action_state_result: Box<dyn ActionStateResult>,
            action_info: ActionInfoWithProps,
            /// Workers a retry of this action should not go back to, and
            /// their nodes.
            avoid: Vec<WorkerId>,
            avoid_nodes: Vec<String>,
            /// When the action was last queued.
            queued_since: SystemTime,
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
            typed_properties: &Mutex<HashMap<u64, PlatformProperties>>,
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

            let platform_properties = typed_properties_for(
                typed_properties,
                platform_property_manager,
                &action_info.platform_properties,
            )
            .err_tip(|| "Failed to make platform properties in SimpleScheduler::do_try_match")?;

            // One read of the record for what the pass needs of it.
            let facts = action_state_result
                .dispatch_facts()
                .await
                .unwrap_or_default();
            let queued_since = facts.queued_since.unwrap_or(action_info.insert_timestamp);
            Ok(Some(Loaded {
                action_state_result,
                action_info: ActionInfoWithProps {
                    inner: action_info,
                    platform_properties,
                    origin_metadata: maybe_origin_metadata.unwrap_or_default(),
                    scheduler_start_execute_event_id: None,
                },
                avoid: facts.avoid_worker_ids,
                avoid_nodes: facts.avoid_node_names,
                queued_since,
            }))
        }

        /// What became of a dispatch that did not fail.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Dispatch {
            /// The worker was told to run the action.
            Sent,
            /// Another scheduler assigned the action first; nothing was sent.
            LostRace,
            /// No client has listened for nearly all of the action's lease;
            /// nothing was sent.
            Withheld,
        }

        /// Hands a matched action to its worker. `Ok(Dispatch::Sent)` means
        /// the worker was actually told; a lost assignment race is not an
        /// error but sends nothing.
        async fn dispatch_to_worker(
            action_state_result: &dyn ActionStateResult,
            workers: &ApiWorkerScheduler,
            matching_engine_state_manager: &dyn MatchingEngineStateManager,
            maybe_origin_event_tx: Option<&mpsc::Sender<OriginEvent>>,
            worker_id: WorkerId,
            action_info: ActionInfoWithProps,
            now_fn: &(dyn Fn() -> SystemTime + Send + Sync),
        ) -> Result<Dispatch, Error> {
            // A step-down stops a pass between dispatches, never inside one:
            // an assignment the store took is always followed by its notify.
            if workers
                .leadership()
                .is_some_and(|leadership| !leadership.is_leading())
            {
                return Err(not_leader());
            }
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

                // Its client lease would kill it on the worker within seconds.
                if matching_engine_state_manager
                    .withhold_unwatched(&operation_id)
                    .await
                    .err_tip(|| "Failed to judge an operation's client lease in do_try_match")?
                {
                    return Ok(Dispatch::Withheld);
                }

                let mut action_info = action_info;
                // The start event's place in the queue is taken before the
                // assignment, which stores its id for a scheduler that adopts
                // the attempt. Later events of this attempt name the start
                // event as their parent, so its id is only given out once it
                // is known that the event will not be dropped.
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

                // Tell the matching engine that the operation is being assigned to a worker.
                let assign_result = matching_engine_state_manager
                    .assign_operation_started(
                        &operation_id,
                        &worker_id,
                        action_info.scheduler_start_execute_event_id.as_deref(),
                    )
                    .await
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

                debug!(%worker_id, %operation_id, ?action_info, "Notifying worker of operation");
                let dispatched_at = now_fn()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                workers
                    .worker_notify_run_action(worker_id, operation_id, action_info, dispatched_at)
                    .await
                    .err_tip(|| {
                        "Failed to run worker_notify_run_action in SimpleScheduler::do_try_match"
                    })?;

                // Only once the worker was told; a failed notify above
                // gives the place back with nothing published.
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
            /// Each with its shape, computed once at parking.
            queue: VecDeque<(PropertyShape, Loaded)>,
            /// Actions that were not parked because the list was full.
            cap_dropped: u64,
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
                let shape = PropertyShape::from(&loaded.action_info.platform_properties);
                self.queue.push_back((shape, loaded));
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

        /// Offers the room that opened since the pass last looked to the
        /// parked actions in listing order. Every parked action that found
        /// a worker leaves the list, whatever its dispatch came to.
        #[expect(clippy::too_many_arguments)]
        async fn place_parked(
            parked: &mut Parked,
            placement: &mut Placement,
            contended: &mut HashSet<PropertyShape>,
            workers: &ApiWorkerScheduler,
            matching_engine_state_manager: &dyn MatchingEngineStateManager,
            maybe_origin_event_tx: Option<&mpsc::Sender<OriginEvent>>,
            full_worker_logging: bool,
            now: SystemTime,
            now_fn: &(dyn Fn() -> SystemTime + Send + Sync),
        ) -> Result<(), Error> {
            let mut result = Ok(());
            let mut blocked: HashSet<PropertyShape> = HashSet::new();
            let mut still_parked = VecDeque::with_capacity(parked.queue.len());
            while let Some((shape, loaded)) = parked.queue.pop_front() {
                if blocked.contains(&shape) || contended.contains(&shape) {
                    still_parked.push_back((shape, loaded));
                    continue;
                }
                let MatchOutcome::Matched(worker_id) = workers
                    .find_worker_for_action(
                        &loaded.action_info.platform_properties,
                        full_worker_logging,
                        now,
                        Some(QueuedAction {
                            unique_qualifier: &loaded.action_info.inner.unique_qualifier,
                            insert_timestamp: loaded.action_info.inner.insert_timestamp,
                            priority: loaded.action_info.inner.priority,
                            avoid: &loaded.avoid,
                            avoid_nodes: &loaded.avoid_nodes,
                            queued_since: loaded.queued_since,
                        }),
                    )
                    .await
                else {
                    still_parked.push_back((shape.clone(), loaded));
                    blocked.insert(shape);
                    continue;
                };
                placement.attempted += 1;
                match dispatch_to_worker(
                    loaded.action_state_result.as_ref(),
                    workers,
                    matching_engine_state_manager,
                    maybe_origin_event_tx,
                    worker_id,
                    loaded.action_info,
                    now_fn,
                )
                .await
                {
                    Ok(Dispatch::Sent) => placement.dispatched += 1,
                    Ok(Dispatch::Withheld) => {}
                    Ok(Dispatch::LostRace) => {
                        placement.lost_race += 1;
                        contended.insert(shape);
                    }
                    Err(err) => {
                        placement.failed += 1;
                        result = result.merge(Err(err));
                    }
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
        // With no worker connected and the no-worker timeout set, every
        // queued action is judged by that clock instead.
        let no_worker_pass = match &self.no_worker_tracker {
            Some(tracker) if self.worker_scheduler.no_worker_anywhere().await => {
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

        let mut stream = self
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
        let matching_engine_state_manager = self.matching_engine_state_manager.as_ref();
        let maybe_origin_event_tx = self.maybe_origin_event_tx.as_ref();
        let mut parked = Parked::default();
        let mut placement = Placement::default();
        // Once a peer wins an assignment, let it advance through that
        // property shape for this pass. Other shapes can still use this
        // scheduler's workers, and the next pass tries every shape again.
        let mut contended = HashSet::new();
        let mut oldest_queued = Vec::new();
        let hold_pass = workers.begin_pass_holds().await;
        let mut capacity_seen = workers.capacity_generation();
        let mut queued_seen: u64 = 0;
        let mut remembered_queued: u64 = 0;
        // How long each action read has waited since its client submitted
        // it, requeues included: the pass already reads every queued action,
        // so the ages cost nothing more from the store.
        let mut queued_ages = AgeBuckets::default();
        'actions: while let Some(action_state_result) = stream.next().await {
            queued_seen += 1;
            let loaded = match load_action(
                action_state_result,
                self.platform_property_manager.as_ref(),
                &self.typed_properties,
            )
            .await
            {
                Ok(Some(loaded)) => loaded,
                Ok(None) => continue,
                Err(err) => {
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
            let shape = PropertyShape::from(&loaded.action_info.platform_properties);
            if contended.contains(&shape) {
                continue;
            }

            // Room that opened since the pass last placed anything belongs
            // to the oldest action still waiting, not to this one, which is
            // newer than everything parked. The generation is read under the
            // placement lock, so a change cannot slip between the two.
            let outcome = loop {
                let (outcome, generation) = workers
                    .find_worker_for_action_observed(
                        &loaded.action_info.platform_properties,
                        full_worker_logging,
                        unsatisfiable_pass.now,
                        Some(QueuedAction {
                            unique_qualifier: &loaded.action_info.inner.unique_qualifier,
                            insert_timestamp: loaded.action_info.inner.insert_timestamp,
                            priority: loaded.action_info.inner.priority,
                            avoid: &loaded.avoid,
                            avoid_nodes: &loaded.avoid_nodes,
                            queued_since: loaded.queued_since,
                        }),
                    )
                    .await;
                if generation == capacity_seen || parked.is_empty() {
                    capacity_seen = generation;
                    break outcome;
                }
                capacity_seen = generation;
                result = result.merge(
                    place_parked(
                        &mut parked,
                        &mut placement,
                        &mut contended,
                        workers,
                        matching_engine_state_manager,
                        maybe_origin_event_tx,
                        full_worker_logging,
                        unsatisfiable_pass.now,
                        self.now_fn.as_ref(),
                    )
                    .await,
                );
                if contended.contains(&shape) {
                    continue 'actions;
                }
            };

            match outcome {
                MatchOutcome::Matched(worker_id) => {
                    result = result.merge(
                        dispatch_to_worker(
                            loaded.action_state_result.as_ref(),
                            workers,
                            matching_engine_state_manager,
                            maybe_origin_event_tx,
                            worker_id,
                            loaded.action_info,
                            self.now_fn.as_ref(),
                        )
                        .await
                        .map(|dispatch| {
                            if dispatch == Dispatch::LostRace {
                                contended.insert(shape);
                            }
                        }),
                    );
                }
                // A worker could run it once one has room. The match
                // considered holding a worker for it (`reservation_hold`).
                MatchOutcome::WaitingForCapacity => {
                    parked.park(loaded);
                }
                // Nothing to wait for; a worker connecting starts a new pass,
                // unless the no-worker clock is running.
                MatchOutcome::NoWorkersConnected => {
                    if let Some(no_worker_pass) = &no_worker_pass {
                        result = result.merge(
                            handle_unsatisfiable(
                                loaded.action_state_result.as_ref(),
                                matching_engine_state_manager,
                                workers,
                                &loaded.action_info.platform_properties,
                                loaded.action_info.inner.insert_timestamp,
                                &no_workers_reason,
                                no_worker_pass,
                            )
                            .await,
                        );
                    }
                }
                // A worker of a shape the fleet has had could run it; no
                // timeout fails it while it waits for one.
                MatchOutcome::Remembered => remembered_queued += 1,
                MatchOutcome::Unsatisfiable(reason) => {
                    result = result.merge(
                        handle_unsatisfiable(
                            loaded.action_state_result.as_ref(),
                            matching_engine_state_manager,
                            workers,
                            &loaded.action_info.platform_properties,
                            loaded.action_info.inner.insert_timestamp,
                            &reason,
                            &unsatisfiable_pass,
                        )
                        .await,
                    );
                }
            }
        }
        // Room that opened after the last action was read.
        if !parked.is_empty() && workers.capacity_generation() != capacity_seen {
            result = result.merge(
                place_parked(
                    &mut parked,
                    &mut placement,
                    &mut contended,
                    workers,
                    matching_engine_state_manager,
                    maybe_origin_event_tx,
                    full_worker_logging,
                    unsatisfiable_pass.now,
                    self.now_fn.as_ref(),
                )
                .await,
            );
        }
        // An action left waiting because only workers it failed on were
        // free here goes to one of them once it has waited
        // AVOID_FALLBACK_AFTER (RFC-0017). Nothing else need happen by
        // then, so the pass arranges the wake-up for the earliest one.
        *self.avoid_fallback_due.lock() = parked
            .queue
            .iter()
            .filter(|(_, loaded)| !loaded.avoid.is_empty() || !loaded.avoid_nodes.is_empty())
            .filter_map(|(_, loaded)| loaded.queued_since.checked_add(AVOID_FALLBACK_AFTER))
            .min();
        // The whole queue was read: a held action the pass did not meet
        // is gone, and a hold past its time is given up.
        workers
            .end_pass_holds(hold_pass, unsatisfiable_pass.now)
            .await;
        record_parked_dispatched(placement.dispatched);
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
        record_unsatisfiable_remembered(remembered_queued);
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

        result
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
        let (steady, wall) = sample_steady_clock();
        info!(
            ?steady,
            ?wall,
            "The scheduler judges liveness on the steady clock, which a step of the wall clock does not move"
        );
        Self::new_with_now_fn(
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
            SteadyInstant::now,
            maybe_origin_event_tx,
            resource_sketch,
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
        let (scheduler, worker_scheduler) = Self::new_with_now_fn(
            spec,
            awaited_action_db,
            on_matching_engine_run,
            task_change_notify,
            now_fn,
            maybe_origin_event_tx,
            None,
        );
        // A test drives this clock by hand; see `fire_liveness_for_test`.
        scheduler.fires_by_hand.store(true, Ordering::Relaxed);
        (scheduler, worker_scheduler)
    }

    /// Same as `new_with_callback`, with the clock and the resource sketch.
    pub fn new_with_now_fn<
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
        let view_now_fn: Arc<dyn Fn() -> SystemTime + Send + Sync> = {
            let now_fn = now_fn.clone();
            Arc::new(move || now_fn().now())
        };
        let state_replay = awaited_action_db.state_replay();
        let (leadership, leader_lease) = match awaited_action_db.leader_lease() {
            Some((leadership, lease)) => (leadership, Some(lease)),
            None => (Leadership::alone(), None),
        };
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

        // The id this scheduler's lease tokens begin with.
        let scheduler_id = Uuid::new_v4().hyphenated().to_string();
        let admin_address = spec.admin_address.clone();
        let worker_scheduler = ApiWorkerScheduler::new(
            state_manager.clone(),
            platform_property_manager.clone(),
            spec.allocation_strategy,
            spec.live_memory_veto.clone(),
            spec.live_disk_veto.clone(),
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
        );
        worker_scheduler.set_best_fit_score(spec.best_fit_score);
        if let Some(census) = worker_scheduler.census() {
            state_manager.set_census(census);
        }
        state_manager.set_worker_view({
            let running = Arc::downgrade(&worker_scheduler);
            let killing = Arc::downgrade(&worker_scheduler);
            let settling = Arc::downgrade(&worker_scheduler);
            WorkerView {
                running_on_worker: Box::new(move |worker_id, operation_id| {
                    let worker_scheduler = running.clone();
                    async move {
                        match worker_scheduler.upgrade() {
                            Some(worker_scheduler) => {
                                worker_scheduler
                                    .running_on_worker(&worker_id, &operation_id)
                                    .await
                            }
                            None => None,
                        }
                    }
                    .boxed()
                }),
                kill: Box::new(move |worker_id, operation_id, cause| {
                    let worker_scheduler = killing.clone();
                    async move {
                        let Some(worker_scheduler) = worker_scheduler.upgrade() else {
                            return;
                        };
                        if let Err(err) = worker_scheduler
                            .kill_overdue_operation(&worker_id, operation_id, cause)
                            .await
                        {
                            warn!(
                                ?worker_id,
                                ?err,
                                "Could not tell a worker to stop an overdue operation"
                            );
                        }
                    }
                    .boxed()
                }),
                settle: Box::new(move |worker_id, operation_id, written| {
                    let worker_scheduler = settling.clone();
                    async move {
                        if let Some(worker_scheduler) = worker_scheduler.upgrade() {
                            worker_scheduler
                                .settle_held_result(&worker_id, &operation_id, written)
                                .await;
                        }
                    }
                    .boxed()
                }),
            }
        });

        worker_scheduler.set_leadership(leadership.clone());
        worker_scheduler.pod_facts().set_clock(view_now_fn.clone());
        let admin_views = AdminViews::new(
            worker_scheduler.clone(),
            state_manager.clone(),
            leadership.clone(),
            view_now_fn,
            Duration::from_secs(worker_timeout_s),
            Duration::from_secs(client_action_timeout_s),
            platform_property_manager.get_known_properties(),
        );
        let worker_scheduler_clone = worker_scheduler.clone();

        let liveness = Arc::new(LivenessWheel::default());
        state_manager.set_liveness(liveness.clone());
        worker_scheduler.set_liveness(liveness.clone());
        let liveness_judge: Arc<dyn LivenessJudge> = Arc::new(Judges {
            state_manager: Arc::downgrade(&state_manager),
            worker_scheduler: Arc::downgrade(&worker_scheduler),
        });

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
        // The wheel retires them at their lease; this is its backstop.
        let sweep_interval =
            Duration::from_secs(client_action_timeout_s).max(Duration::from_mins(5));
        let abandoned_sweep: AbandonedSweep = {
            let state_manager = Arc::downgrade(&state_manager);
            let leadership = leadership.clone();
            Arc::new(move || {
                let state_manager = state_manager.clone();
                let leadership = leadership.clone();
                async move {
                    let Some(state_manager) = state_manager.upgrade() else {
                        return Ok(0);
                    };
                    // A sweep a step-down catches writes nothing more.
                    leadership
                        .while_leading(state_manager.sweep_abandoned_queued_actions())
                        .await
                        .unwrap_or(Ok(0))
                }
                .boxed()
            })
        };
        let sweep = abandoned_sweep.clone();
        let sweep_state_manager = Arc::downgrade(&state_manager);
        let sweep_leadership = leadership.clone();
        let task_abandoned_sweep_spawn =
            spawn!("simple_scheduler_task_abandoned_sweep", async move {
                loop {
                    tokio::time::sleep(sweep_interval).await;
                    if !sweep_leadership.is_leading() {
                        continue;
                    }
                    // Weak, so the sweep stops when the scheduler goes away.
                    if sweep_state_manager.strong_count() == 0 {
                        return;
                    }
                    if let Err(err) = sweep().await {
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
        // Long enough that an assignment's store write and the dispatch
        // behind it are never mistaken for a lost result.
        let lost_grace = executing_sweep_interval.map_or(Duration::from_mins(1), |interval| {
            (interval * 2).max(Duration::from_mins(1))
        });
        let executing_sweep: ExecutingSweep = {
            let state_manager = Arc::downgrade(&state_manager);
            let worker_scheduler = Arc::downgrade(&worker_scheduler);
            let lost_since = Arc::new(Mutex::new(HashMap::new()));
            let leadership = leadership.clone();
            Arc::new(move || {
                let state_manager = state_manager.clone();
                let worker_scheduler = worker_scheduler.clone();
                let lost_since = lost_since.clone();
                let leadership = leadership.clone();
                let sweep = async move {
                    let (Some(state_manager), Some(worker_scheduler)) =
                        (state_manager.upgrade(), worker_scheduler.upgrade())
                    else {
                        return false;
                    };
                    let mut lost_since_now = core::mem::take(&mut *lost_since.lock());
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
                        .sweep_executing_actions(
                            &running_on_worker,
                            &mut lost_since_now,
                            lost_grace,
                        )
                        .await
                    {
                        Ok(report) => {
                            record_executing_ages(&report.ages);
                            act_on_sweep_report(&worker_scheduler, &report).await;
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
                    *lost_since.lock() = lost_since_now;
                    true
                };
                // A sweep a step-down catches writes nothing more.
                async move { leadership.while_leading(sweep).await.unwrap_or(true) }.boxed()
            })
        };
        // Disabled means no task at all, not a task that returns at once.
        let task_executing_sweep_spawn = executing_sweep_interval.map(|interval| {
            let executing_sweep = executing_sweep.clone();
            let leadership = leadership.clone();
            spawn!("simple_scheduler_task_executing_sweep", async move {
                loop {
                    tokio::time::sleep(interval).await;
                    if !leadership.is_leading() {
                        continue;
                    }
                    if !executing_sweep().await {
                        // Only on process shutdown, when the scheduler that
                        // owned this task is gone; worth a line if it ever
                        // happens any other way.
                        info!("Scheduler dropped, stopping the executing sweep");
                        return;
                    }
                }
            })
        });

        // The liveness and matching tasks start before `new_cyclic` returns,
        // while their weak handle cannot upgrade yet. Run then (a lone
        // leader's liveness task goes straight to it, the matching task does
        // when a change notice is waiting), either would read that as
        // shutdown and never run again.
        let (liveness_built_tx, liveness_built_rx) = oneshot::channel::<()>();
        let (matching_built_tx, matching_built_rx) = oneshot::channel::<()>();
        let action_scheduler = Arc::new_cyclic(move |weak_self| -> Self {
            let weak_liveness = weak_self.clone();
            let wheel = liveness.clone();
            let mut roles = leadership.watch_role();
            let task_liveness_spawn = spawn!("simple_scheduler_task_liveness", async move {
                if liveness_built_rx.await.is_err() {
                    return;
                }
                loop {
                    // Nothing is due here until this process leads; its
                    // takeover arms what is.
                    if roles.wait_for(|role| *role == Role::Leader).await.is_err() {
                        return;
                    }
                    loop {
                        let wait = match weak_liveness.upgrade() {
                            Some(scheduler) => scheduler.liveness_wait(),
                            None => return,
                        };
                        let nearer = wheel.nearer_armed();
                        let due = async {
                            match wait {
                                Some(wait) => tokio::time::sleep(wait).await,
                                None => future::pending().await,
                            }
                        };
                        tokio::select! {
                            () = due => {}
                            () = nearer => {}
                            changed = roles.changed() => if changed.is_err() {
                                return;
                            },
                        }
                        let Some(scheduler) = weak_liveness.upgrade() else {
                            return;
                        };
                        if scheduler.fires_by_hand.load(Ordering::Relaxed) {
                            return;
                        }
                        if *roles.borrow_and_update() != Role::Leader
                            || scheduler
                                .leadership
                                .while_leading(scheduler.fire_due())
                                .await
                                .is_none()
                        {
                            break;
                        }
                    }
                    wheel.clear();
                }
            });
            let weak_inner = weak_self.clone();
            let task_worker_matching_spawn =
                spawn!("simple_scheduler_task_worker_matching", async move {
                    if matching_built_rx.await.is_err() {
                        return;
                    }
                    let mut last_match_successful = true;
                    let mut worker_match_logging_last: Option<Instant> = None;
                    // Break out of the loop only when the inner is dropped.
                    loop {
                        let task_change_fut = task_change_notify.notified();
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
                        let next_wake = weak_inner.upgrade().and_then(|scheduler| {
                            let now = (scheduler.now_fn)();
                            scheduler.next_wake(now)
                        });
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

                        let result = match weak_inner.upgrade() {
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

                                let res = scheduler.do_try_match(full_worker_logging).await;
                                if full_worker_logging {
                                    worker_match_logging_last.replace(now);
                                }
                                res
                            }
                            // If the inner went away it means the scheduler is shutting
                            // down, so we need to resolve our future.
                            None => return,
                        };
                        last_match_successful = result.is_ok();
                        if let Err(err) = result {
                            error!(?err, "Error while running do_try_match");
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
                admin_views,
                platform_property_manager,
                maybe_origin_event_tx,
                task_worker_matching_spawn,
                task_abandoned_sweep_spawn,
                abandoned_sweep,
                task_executing_sweep_spawn,
                executing_sweep,
                liveness,
                liveness_judge,
                task_liveness_spawn,
                fires_by_hand: AtomicBool::new(false),
                worker_match_logging_interval,
                leadership: leadership.clone(),
                lease_task: OnceLock::new(),
                state_replay,
                takeover_hold: LeaseTiming::for_worker_timeout(Duration::from_secs(
                    worker_timeout_s,
                ))
                .hold,
                typed_properties: Mutex::new(HashMap::new()),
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
        let _ = liveness_built_tx.send(());
        let _ = matching_built_tx.send(());
        if let Some(lease) = leader_lease {
            let weak_scheduler = Arc::downgrade(&action_scheduler);
            let duties: Weak<dyn LeaderDuties> = weak_scheduler;
            let task = spawn!(
                "simple_scheduler_lease",
                run_lease(
                    lease,
                    action_scheduler.leadership.clone(),
                    LeaseTiming::for_worker_timeout(Duration::from_secs(worker_timeout_s)),
                    duties,
                    scheduler_id,
                    admin_address,
                )
            );
            drop(action_scheduler.lease_task.set(task));
        }
        (action_scheduler, worker_scheduler_clone)
    }

    /// Whether this scheduler leads: on shared state, while it holds the
    /// lease; otherwise always.
    #[must_use]
    pub const fn leadership(&self) -> &Arc<Leadership> {
        &self.leadership
    }

    /// The worker scheduler this matches onto.
    #[must_use]
    pub const fn worker_scheduler(&self) -> &Arc<ApiWorkerScheduler> {
        &self.worker_scheduler
    }

    /// The admin API v2 of this scheduler.
    #[must_use]
    pub const fn admin_views(&self) -> &Arc<AdminViews> {
        &self.admin_views
    }

    fn while_leading(&self, result: Box<dyn ActionStateResult>) -> Box<dyn ActionStateResult> {
        if self.leadership.is_alone() {
            return result;
        }
        Box::new(WhileLeading {
            inner: result,
            roles: self.leadership.watch_role(),
        })
    }

    fn refuse_unless_leading(&self) -> Result<(), Error> {
        if self.leadership.is_leading() {
            Ok(())
        } else {
            Err(not_leader())
        }
    }
}

#[async_trait]
impl LeaderDuties for SimpleScheduler {
    async fn prepare(&self) -> Result<(), Error> {
        match &self.state_replay {
            Some(state_replay) => state_replay.replay(self.worker_scheduler.pod_facts()).await,
            None => Ok(()),
        }
    }

    async fn take_over(&self) {
        self.worker_scheduler.take_over(self.takeover_hold).await;
        if let Err(err) = self.liveness_judge.rebuild(self.takeover_hold).await {
            warn!(
                ?err,
                "Could not arm the replayed state's deadlines; the backstop scans judge them"
            );
        }
        self.admin_views.took_over();
    }

    async fn step_down(&self, _reason: &str) {
        if let Some(state_replay) = &self.state_replay {
            state_replay.end().await;
        }
        self.liveness.clear();
        self.worker_scheduler.step_down().await;
        self.admin_views.invalidate();
    }
}

#[async_trait]
impl ClientStateManager for SimpleScheduler {
    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
    ) -> Result<Box<dyn ActionStateResult>, Error> {
        self.refuse_unless_leading()?;
        let result = self
            .inner_add_action(client_operation_id, action_info)
            .await?;
        Ok(self.while_leading(result))
    }

    async fn filter_operations<'a>(
        &'a self,
        filter: OperationFilter,
    ) -> Result<ActionStateResultStream<'a>, Error> {
        self.refuse_unless_leading()?;
        let results = self.inner_filter_operations(filter).await?;
        Ok(Box::pin(
            results.map(move |result| self.while_leading(result)),
        ))
    }
}

/// A client's view of an operation on a scheduler that leads under the
/// lease. It ends, as not the leader, once this process stops leading, so
/// the client subscribes again on the leader; left open, its keepalives
/// would be refused and the leader would retire the action as abandoned.
struct WhileLeading {
    inner: Box<dyn ActionStateResult>,
    roles: tokio::sync::watch::Receiver<Role>,
}

#[async_trait]
impl ActionStateResult for WhileLeading {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        self.inner.as_state().await
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        tokio::select! {
            changed = self.inner.changed() => changed,
            _ = self.roles.wait_for(|role| *role != Role::Leader) => Err(not_leader()),
        }
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        self.inner.as_action_info().await
    }

    async fn client_last_seen(&self) -> Result<Option<SystemTime>, Error> {
        self.inner.client_last_seen().await
    }

    async fn dispatch_facts(&self) -> Result<DispatchFacts, Error> {
        self.inner.dispatch_facts().await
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
        self.refuse_unless_leading()?;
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
        connection: u64,
        operation_id: &OperationId,
        reason: String,
        needs_kb: Option<u64>,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_dispatch_declined(worker_id, connection, operation_id, reason, needs_kb)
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

    async fn record_action_resource_usage(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        resource_usage: ActionResourceUsage,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .record_action_resource_usage(worker_id, operation_id, resource_usage)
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
        connection: u64,
        operation_ids: Vec<OperationId>,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_running_operations_reported(worker_id, connection, operation_ids)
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

    async fn worker_going_away(
        &self,
        worker_id: &WorkerId,
        connection: u64,
        drain: bool,
    ) -> Result<(), Error> {
        self.worker_scheduler
            .worker_going_away(worker_id, connection, drain)
            .await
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

    async fn send_keepalives(&self, now_timestamp: WorkerTimestamp) {
        self.worker_scheduler.send_keepalives(now_timestamp).await;
    }

    fn leadership(&self) -> Option<Arc<Leadership>> {
        self.worker_scheduler.leadership()
    }

    async fn admin_set_drain_worker(
        &self,
        worker_id: &WorkerId,
        is_draining: bool,
    ) -> Result<(), Error> {
        let drained = self
            .worker_scheduler
            .admin_set_drain_worker(worker_id, is_draining)
            .await;
        self.admin_views.invalidate();
        drained
    }

    async fn admin_view(&self) -> Result<Bytes, Error> {
        self.admin_views.view().await
    }

    async fn admin_drain_pod(&self, pod: &str, draining: bool) -> Result<String, Error> {
        self.admin_views.drain(pod, draining).await
    }

    fn census(&self) -> Option<Arc<FleetCensus>> {
        self.worker_scheduler.census()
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
