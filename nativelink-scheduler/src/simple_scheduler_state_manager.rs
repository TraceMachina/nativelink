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

use core::ops::Bound;
use core::time::Duration;
use std::collections::HashMap;
use std::string::ToString;
use std::sync::Arc;
use std::time::SystemTime;

use async_lock::Mutex;
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::{StreamExt, TryStreamExt, stream};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::AttemptEndReason;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionState, ActionUniqueQualifier,
    BOUND_KILL_ERROR_TIP, ExecutionMetadata, LOST_RESULT_ERROR_TIP, OperationId,
    STORE_UNREACHABLE_ERROR_TIP, WorkerId,
};
use nativelink_util::instant_wrapper::InstantWrapper;
use nativelink_util::leadership::is_not_leader;
use nativelink_util::metrics::{
    AgeBuckets, EXECUTION_METRICS, EXECUTION_RESULT, EXECUTION_STAGE, ExecutionResult,
    ExecutionStage, record_awaited_action_orphan, record_dispatch_requeue, record_queue_retired,
    record_retry_outcome,
};
use nativelink_util::operation_state_manager::{
    ActionStateResult, ActionStateResultStream, ClientStateManager, DispatchFacts, Escalation,
    EscalationKind, MatchingEngineStateManager, OperationFilter, OperationStageFlags,
    OrderDirection, UpdateOperationType, WorkerStateManager,
};
use nativelink_util::origin_event::OriginMetadata;
use opentelemetry::KeyValue;
use tracing::{debug, info, trace, warn};

use super::awaited_action_db::{
    AwaitedAction, AwaitedActionDb, AwaitedActionSubscriber, CLIENT_KEEPALIVE_DURATION,
    SortedAwaitedActionState,
};
use crate::fleet_census::FleetCensus;
use crate::journal::{deferring, deferring_durability};
use crate::liveness::{BACKSTOP_SLACK, Due, LivenessWheel};
use crate::worker_registry::{SharedWorkerRegistry, WorkerLiveness};

/// An attempt the executing sweep ended, for the scheduler to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweptAttempt {
    pub operation_id: OperationId,
    pub worker_id: WorkerId,
    pub reason: AttemptEndReason,
    pub detail: String,
}

/// What the worker scheduler knows of an executing operation's worker.
#[derive(Debug, Clone)]
pub enum OnWorker {
    /// The worker runs it.
    Running,
    /// The worker no longer runs it, and no result of it is held.
    NotRunning,
    /// The worker sent this result and the store refused it.
    ResultHeld(Box<ActionStage>),
}

/// What one executing sweep did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExecutingSweepReport {
    /// Retired as overdue, through `timeout_operation_id`.
    pub retired: u64,
    /// Sent back to the queue because their worker no longer ran them.
    pub requeued: u64,
    /// Could not be moved this sweep; they are tried again on the next.
    pub failed: u64,
    /// How long each executing action the sweep read had been executing,
    /// counted before any was retired or requeued.
    pub ages: AgeBuckets,
    /// The attempts it retired or requeued.
    pub ended: Vec<SweptAttempt>,
    /// Held results it wrote, which completed their action.
    pub results_written: Vec<(WorkerId, OperationId)>,
    /// Held results the record had moved past (another worker took the
    /// action, or it ended); there is nothing left to write them to.
    pub results_stale: Vec<(WorkerId, OperationId)>,
    /// Overdue actions their worker, connected here, still runs: it is told
    /// to stop each, and the action is queued again once it no longer runs
    /// it, or once the worker is removed for not answering. With why.
    pub kills: Vec<(WorkerId, OperationId, String)>,
}

impl ExecutingSweepReport {
    /// Adds what another judgement decided to this report's.
    pub fn absorb(&mut self, other: Self) {
        self.retired += other.retired;
        self.requeued += other.requeued;
        self.failed += other.failed;
        self.ended.extend(other.ended);
        self.results_written.extend(other.results_written);
        self.results_stale.extend(other.results_stale);
        self.kills.extend(other.kills);
    }
}

/// Whether a worker connected to this scheduler runs an operation; `None`
/// for a worker it does not hold.
pub type RunningOnWorker<'a> =
    dyn Fn(WorkerId, OperationId) -> BoxFuture<'static, Option<OnWorker>> + Send + Sync + 'a;

/// What the state manager may ask of this scheduler's workers to retire an
/// overdue action without a second copy running: whether a worker still
/// runs it, and telling the worker to stop it.
pub struct WorkerView {
    pub running_on_worker: Box<RunningOnWorker<'static>>,
    /// Tells the worker to stop it, and why.
    pub kill: Box<dyn Fn(WorkerId, OperationId, String) -> BoxFuture<'static, ()> + Send + Sync>,
    /// Forgets a held result once it is written (`true`) or stale.
    pub settle: Box<dyn Fn(WorkerId, OperationId, bool) -> BoxFuture<'static, ()> + Send + Sync>,
}

impl core::fmt::Debug for WorkerView {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WorkerView").finish_non_exhaustive()
    }
}

/// What becomes of an action `timeout_cause` says is overdue.
enum Overdue {
    /// Its worker no longer runs it, or may not: queued again.
    Requeue,
    /// Its live worker, connected here, still runs it: told to stop first.
    Kill(WorkerId),
    /// Left to the scheduler that holds its live worker.
    Leave,
    /// Its worker's result reached here and the store refused it: written
    /// as the attempt's outcome instead.
    WriteHeld(Box<ActionStage>),
}

/// What the overdue check made of one executing action.
enum Judged {
    /// Not past its time.
    NotDue,
    /// Killed, left to its hold, or queued again.
    Done,
    /// Past its time with its result held here, to be written.
    WriteHeld(Box<ActionStage>),
}

/// Why the scheduler times out an executing action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutCause {
    /// The action's `Action.timeout` passed, plus the grace a live worker
    /// has to report its own result.
    ActionTimeout { timeout: Duration, grace: Duration },
    /// The worker sent no update on the action for this long.
    NoWorkerUpdate(Duration),
}

impl core::fmt::Display for TimeoutCause {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ActionTimeout { timeout, grace } => write!(
                f,
                "exceeded its Action.timeout of {} seconds, and its worker had not reported within {} seconds after that",
                timeout.as_secs_f32(),
                grace.as_secs_f32(),
            ),
            Self::NoWorkerUpdate(ceiling) => write!(
                f,
                "timed out after {} seconds with no update from its worker",
                ceiling.as_secs_f32(),
            ),
        }
    }
}

/// Maximum number of times an update to the database
/// can fail before giving up.
const MAX_UPDATE_RETRIES: usize = 5;

/// How many times an action is requeued after its worker's disk ran short
/// before it fails: each requeue reserves at least what it wrote, so an
/// action that still outgrows its worker that often will not fit.
const MAX_DISK_PRESSURE_REQUEUES: usize = 3;

/// Requeues the same action asking for more: the next dispatch carries the
/// raised reservation and the worker holds it to that. The last step also
/// asks for the worker's whole CPU, so it runs alone.
fn raise_reservation(awaited_action: &mut AwaitedAction, escalation: &Escalation) {
    let mut action_info = (**awaited_action.action_info()).clone();
    action_info
        .platform_properties
        .insert(escalation.property.clone(), escalation.value.to_string());
    if let Some((cpu_property, cpu_value)) = &escalation.cpu {
        action_info
            .platform_properties
            .insert(cpu_property.clone(), cpu_value.to_string());
    }
    awaited_action.set_action_info(Arc::new(action_info));
}

/// Base delay for exponential backoff on version conflicts (in ms).
const BASE_RETRY_DELAY_MS: u64 = 10;

/// Maximum jitter to add to retry delay (in ms).
const MAX_RETRY_JITTER_MS: u64 = 20;

/// How long to wait before the `retry_count`th attempt at an update that
/// lost a version conflict: exponential in the attempt, plus jitter.
/// The store errors an operation update retries within its budget: the
/// record moved (`Aborted`), or the store did not take the write for a
/// reason that passes (unreachable, slow, out of room, or a server reply the
/// client could not classify, which is what a Redis `-ERR` arrives as).
/// Everything else, `Internal` included, is final at once: an internal
/// error is the scheduler's own, not the store's weather.
const fn is_transient_store_error(code: Code) -> bool {
    matches!(
        code,
        Code::Aborted
            | Code::Unavailable
            | Code::DeadlineExceeded
            | Code::ResourceExhausted
            | Code::Unknown
    )
}

/// The pause before retry `retry_count` after `last` failed: none after a
/// version conflict, since the record changed in memory and reading it again
/// is enough, a backoff after a store that did not take the write.
fn retry_pause(retry_count: usize, last: Option<&Error>) -> Option<Duration> {
    last.is_some_and(|err| err.code != Code::Aborted)
        .then(|| version_conflict_backoff(retry_count))
}

fn version_conflict_backoff(retry_count: usize) -> Duration {
    let base_delay = BASE_RETRY_DELAY_MS * (1 << retry_count.saturating_sub(2).min(4));
    let jitter = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| {
            u64::try_from(d.as_nanos()).expect("u64 error") % MAX_RETRY_JITTER_MS
        });
    Duration::from_millis(base_delay + jitter)
}

/// Records the execution metrics for an action whose new state was just
/// stored. `is_retry` is set when a failed attempt re-queued the action.
fn record_execution_metrics(awaited_action: &AwaitedAction, is_retry: bool) {
    let action_state = awaited_action.state();
    let instance_name = awaited_action
        .action_info()
        .unique_qualifier
        .instance_name()
        .as_str();
    let worker_id = awaited_action
        .worker_id()
        .map(std::string::ToString::to_string);
    let priority = Some(awaited_action.action_info().priority);

    // Build base attributes for metrics
    let mut attrs = nativelink_util::metrics::make_execution_attributes(
        instance_name,
        worker_id.as_deref(),
        priority,
    );

    // Add stage attribute
    let execution_stage: ExecutionStage = (&action_state.stage).into();
    attrs.push(KeyValue::new(EXECUTION_STAGE, execution_stage));

    // Record stage transition
    EXECUTION_METRICS.execution_stage_transitions.add(1, &attrs);

    // For completed actions, record the completion count with result
    match &action_state.stage {
        ActionStage::Completed(action_result) => {
            let result = if action_result.exit_code == 0 {
                ExecutionResult::Success
            } else {
                ExecutionResult::Failure
            };
            attrs.push(KeyValue::new(EXECUTION_RESULT, result));
            EXECUTION_METRICS.execution_completed_count.add(1, &attrs);
            nativelink_util::metrics::record_completed_execution_metrics(
                action_result,
                instance_name,
                worker_id.as_deref(),
                priority,
            );
        }
        ActionStage::CompletedFromCache(_) => {
            attrs.push(KeyValue::new(EXECUTION_RESULT, ExecutionResult::CacheHit));
            EXECUTION_METRICS.execution_completed_count.add(1, &attrs);
        }
        _ => {}
    }

    // A failed attempt that re-queued the action counts as a retry.
    if is_retry {
        let retry_attrs = nativelink_util::metrics::make_execution_attributes(
            instance_name,
            worker_id.as_deref(),
            priority,
        );
        EXECUTION_METRICS.execution_retry_count.add(1, &retry_attrs);
    }
}

/// Whether an error reading a listed queue entry means the entry itself is
/// lost: its record is gone from the store or cannot be decoded. Such an
/// entry is skipped and counted. Any other error (the store unreachable, a
/// listing page that failed to load) is about the store, not the entry, and
/// is propagated so the caller retries instead of reporting a clean pass.
pub(crate) const fn is_lost_record(err: &Error) -> bool {
    matches!(err.code, Code::NotFound | Code::InvalidArgument)
}

/// Simple struct that implements the `ActionStateResult` trait and always returns an error.
struct ErrorActionStateResult(Error);

#[async_trait]
impl ActionStateResult for ErrorActionStateResult {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        Err(self.0.clone())
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        Err(self.0.clone())
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        Err(self.0.clone())
    }
}

struct ClientActionStateResult<U: AwaitedActionSubscriber> {
    inner: MatchingEngineActionStateResult<U>,
}

impl<U: AwaitedActionSubscriber> ClientActionStateResult<U> {
    const fn new(sub: U) -> Self {
        Self {
            inner: MatchingEngineActionStateResult::new(sub),
        }
    }
}

#[async_trait]
impl<U: AwaitedActionSubscriber> ActionStateResult for ClientActionStateResult<U> {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        self.inner.as_state().await
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        self.inner.changed().await
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        self.inner.as_action_info().await
    }

    async fn client_last_seen(&self) -> Result<Option<SystemTime>, Error> {
        self.inner.client_last_seen().await
    }
}

/// A waiting client's view of its action. It only waits: the timer wheel
/// times the action out whether or not anyone waits.
struct MatchingEngineActionStateResult<U: AwaitedActionSubscriber> {
    awaited_action_sub: U,
}

impl<U: AwaitedActionSubscriber> MatchingEngineActionStateResult<U> {
    const fn new(awaited_action_sub: U) -> Self {
        Self { awaited_action_sub }
    }
}

#[async_trait]
impl<U: AwaitedActionSubscriber> ActionStateResult for MatchingEngineActionStateResult<U> {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        let awaited_action = self
            .awaited_action_sub
            .borrow()
            .await
            .err_tip(|| "In MatchingEngineActionStateResult::as_state")?;
        Ok((
            awaited_action.state().clone(),
            awaited_action.maybe_origin_metadata().cloned(),
        ))
    }

    async fn client_last_seen(&self) -> Result<Option<SystemTime>, Error> {
        let awaited_action = self
            .awaited_action_sub
            .borrow()
            .await
            .err_tip(|| "In MatchingEngineActionStateResult::client_last_seen")?;
        Ok(Some(awaited_action.last_client_keepalive_timestamp()))
    }

    async fn dispatch_facts(&self) -> Result<DispatchFacts, Error> {
        let awaited_action = self
            .awaited_action_sub
            .borrow()
            .await
            .err_tip(|| "In MatchingEngineActionStateResult::dispatch_facts")?;
        Ok(DispatchFacts {
            avoid_worker_ids: awaited_action.avoid_worker_ids().to_vec(),
            avoid_node_names: awaited_action.avoid_node_names().to_vec(),
            queued_since: Some(awaited_action.state().last_transition_timestamp),
        })
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        self.awaited_action_sub
            .changed()
            .await
            .err_tip(|| "In MatchingEngineActionStateResult::changed")
            .map(|v| (v.state().clone(), v.maybe_origin_metadata().cloned()))
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        let awaited_action = self
            .awaited_action_sub
            .borrow()
            .await
            .err_tip(|| "In MatchingEngineActionStateResult::as_action_info")?;
        Ok((
            awaited_action.action_info().clone(),
            awaited_action.maybe_origin_metadata().cloned(),
        ))
    }
}

/// How often an action is queued again, by cause, before the scheduler
/// completes it with `FailedPrecondition`. Each cause has its own budget:
/// an action's own failures, the workers it lost through no fault of its
/// own, and the memory escalations it was granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryLimits {
    /// Internal errors and timeouts the action produced.
    pub max_job_retries: usize,
    /// Workers lost while the action ran.
    pub max_worker_loss_retries: usize,
    /// Memory escalations; 0 leaves only the fleet's ceiling to bound them.
    pub max_escalations: usize,
    /// The worker loss from which a lost worker escalates the action's
    /// memory (RFC-0018); 0 never does.
    pub escalate_after_worker_losses: usize,
    /// Command timeouts queued again for another worker; 0 keeps the
    /// first timeout final.
    pub max_timeout_retries: usize,
}

impl RetryLimits {
    /// Lost workers allowed by default; the action did nothing wrong.
    pub const DEFAULT_WORKER_LOSS_RETRIES: usize = 10;
    /// Kills at a worker's memory bound within the reservation allowed, or
    /// `max_worker_loss_retries` when that is more.
    pub const BOUND_KILL_RETRIES: usize = Self::DEFAULT_WORKER_LOSS_RETRIES;
    /// Command timeouts tried again elsewhere by default: one second
    /// opinion, since a worker gone slow times out whatever it is given.
    pub const DEFAULT_TIMEOUT_RETRIES: usize = 1;
}

/// Only the job budget stated: the other two take their defaults, which is
/// what older callers meant.
impl From<usize> for RetryLimits {
    fn from(max_job_retries: usize) -> Self {
        Self {
            max_job_retries,
            max_worker_loss_retries: Self::DEFAULT_WORKER_LOSS_RETRIES,
            max_escalations: 0,
            escalate_after_worker_losses: 0,
            max_timeout_retries: Self::DEFAULT_TIMEOUT_RETRIES,
        }
    }
}

/// The shortest gap between two judgements of elapsed time taken as a clock
/// step. The matching pass judges every few seconds, so a longer gap is a
/// step or a stalled process; shorter ones are left to the timeouts.
const CLOCK_STEP_MIN: Duration = Duration::from_mins(10);

/// The last time client keepalives were judged, and the end of a hold set by
/// a forward clock step.
#[derive(Debug)]
struct ClientJudgement {
    last: Option<SystemTime>,
    held_until: Option<SystemTime>,
}

/// `SimpleSchedulerStateManager` is responsible for maintaining the state of the scheduler.
/// Scheduler state includes the actions that are queued, active, and recently completed.
/// It also includes the workers that are available to execute actions based on allocation
/// strategy.

#[derive(MetricsComponent, Debug)]
pub struct SimpleSchedulerStateManager<T, I, NowFn>
where
    T: AwaitedActionDb,
    I: InstantWrapper,
    NowFn: Fn() -> I + Clone + Send + Unpin + Sync + 'static,
{
    /// Database for storing the state of all actions.
    #[metric(group = "action_db")]
    action_db: T,

    /// Maximum number of times a job can be retried.
    // TODO(palfrey) This should be a scheduler decorator instead
    // of always having it on every SimpleScheduler.
    #[metric(help = "Maximum number of times a job can be retried")]
    max_job_retries: usize,

    #[metric(help = "Maximum number of times a job is queued again after losing its worker")]
    max_worker_loss_retries: usize,

    #[metric(
        help = "Maximum number of memory escalations for a job; 0 leaves the ceiling to bound them"
    )]
    max_escalations: usize,

    #[metric(
        help = "Worker losses before a requeue also raises the memory reservation; 0 never does"
    )]
    escalate_after_worker_losses: usize,

    #[metric(
        help = "Maximum number of times a job is queued again for another worker after its command timed out"
    )]
    max_timeout_retries: usize,

    /// Duration after which an action is considered to be timed out if
    /// no event is received.
    #[metric(
        help = "Duration after which an action is considered to be timed out if no event is received"
    )]
    no_event_action_timeout: Duration,

    /// Mark operation as timed out if the worker has not updated in this duration.
    /// This is used to prevent operations from being stuck in the queue forever
    /// if it is not being processed by any worker.
    client_action_timeout: Duration,

    /// Maximum time an action can stay in Executing state without any worker
    /// update, regardless of worker keepalive status. `Duration::ZERO` disables.
    max_executing_timeout: Duration,

    // A lock to ensure only one timeout operation is running at a time
    // on this service.
    timeout_operation_mux: Mutex<()>,

    /// When elapsed time was last judged, and until when a forward clock
    /// step holds the judgement back (see `may_judge_elapsed`).
    client_judgement: parking_lot::Mutex<ClientJudgement>,

    /// Function to get the current time.
    now_fn: NowFn,

    /// Worker registry for checking worker liveness.
    worker_registry: Option<SharedWorkerRegistry>,

    /// This scheduler's workers, once its worker scheduler exists. Without
    /// it a waiting client's check queues an overdue action again at once.
    worker_view: std::sync::OnceLock<WorkerView>,

    /// The scheduler's timer wheel, once it has one: an assignment arms its
    /// action's ceiling there.
    liveness: std::sync::OnceLock<Arc<LivenessWheel>>,
}

impl<T, I, NowFn> SimpleSchedulerStateManager<T, I, NowFn>
where
    T: AwaitedActionDb,
    I: InstantWrapper,
    NowFn: Fn() -> I + Clone + Send + Unpin + Sync + 'static,
{
    pub fn new(
        retry_limits: impl Into<RetryLimits>,
        no_event_action_timeout: Duration,
        client_action_timeout: Duration,
        max_executing_timeout: Duration,
        action_db: T,
        now_fn: NowFn,
        worker_registry: Option<SharedWorkerRegistry>,
    ) -> Arc<Self> {
        let RetryLimits {
            max_job_retries,
            max_worker_loss_retries,
            max_escalations,
            escalate_after_worker_losses,
            max_timeout_retries,
        } = retry_limits.into();
        Arc::new(Self {
            action_db,
            max_job_retries,
            max_worker_loss_retries,
            max_escalations,
            escalate_after_worker_losses,
            max_timeout_retries,
            no_event_action_timeout,
            client_action_timeout,
            max_executing_timeout,
            timeout_operation_mux: Mutex::new(()),
            // Seeded here: a step before the first judgement is a step too.
            client_judgement: parking_lot::Mutex::new(ClientJudgement {
                last: Some((now_fn)().now()),
                held_until: None,
            }),
            now_fn,
            worker_registry,
            worker_view: std::sync::OnceLock::new(),
            liveness: std::sync::OnceLock::new(),
        })
    }

    /// Gives the state manager its scheduler's workers; see `WorkerView`.
    pub fn set_worker_view(&self, worker_view: WorkerView) {
        drop(self.worker_view.set(worker_view));
    }

    /// Gives the state its scheduler's fleet census to journal and replay.
    pub fn set_census(&self, census: Arc<FleetCensus>) {
        self.action_db.set_census(census);
    }

    /// Gives the state manager its scheduler's timer wheel.
    pub fn set_liveness(&self, liveness: Arc<LivenessWheel>) {
        self.action_db
            .set_client_leases(liveness.clone(), self.client_action_timeout);
        drop(self.liveness.set(liveness));
    }

    /// Judges one operation whose client lease came due: retired with
    /// `DeadlineExceeded` when every client has been silent past the client
    /// timeout, whatever its stage, else armed again for when it could be.
    /// Returns the worker to tell to stop it when it was executing; the
    /// caller tells it once the change is durable and this lock is released.
    pub async fn fire_client(&self, operation_id: &OperationId) -> Result<Option<WorkerId>, Error> {
        let Some(liveness) = self.liveness.get() else {
            return Ok(None);
        };
        let Some(subscriber) = self
            .action_db
            .get_by_operation_id(operation_id)
            .await
            .err_tip(|| "In fire_client")?
        else {
            return Ok(None);
        };
        for attempt in 1..=MAX_UPDATE_RETRIES {
            let Ok(awaited_action) = subscriber.borrow().await else {
                return Ok(None);
            };
            if awaited_action.state().stage.is_finished() {
                return Ok(None);
            }
            let now = (self.now_fn)().now();
            let lease_end = awaited_action.client_lease_end(self.client_action_timeout);
            if lease_end >= now || !self.may_judge_elapsed(now) {
                liveness.arm(
                    Due::Client(operation_id.clone()),
                    lease_end.max(now + Duration::from_secs(1)),
                );
                return Ok(None);
            }
            let worker_id = matches!(awaited_action.state().stage, ActionStage::Executing)
                .then(|| awaited_action.worker_id().cloned())
                .flatten();
            match self
                .action_db
                .update_awaited_action(self.retired_unwatched(awaited_action, now))
                .await
            {
                Ok(()) => {
                    warn!(
                        %operation_id,
                        timeout_secs = self.client_action_timeout.as_secs_f32(),
                        "Operation timed out having no more clients listening"
                    );
                    return Ok(worker_id);
                }
                Err(err) if err.code == Code::Aborted && attempt < MAX_UPDATE_RETRIES => {}
                Err(err) => return Err(err),
            }
        }
        Ok(None)
    }

    /// `awaited_action` completed with `DeadlineExceeded` at `now`: no
    /// client has listened for the client timeout.
    fn retired_unwatched(
        &self,
        mut awaited_action: AwaitedAction,
        now: SystemTime,
    ) -> AwaitedAction {
        let mut state = awaited_action.state().as_ref().clone();
        state.stage = ActionStage::Completed(ActionResult {
            error: Some(make_err!(
                Code::DeadlineExceeded,
                "Operation timed out {} seconds of having no more clients listening",
                self.client_action_timeout.as_secs_f32(),
            )),
            ..ActionResult::default()
        });
        state.last_transition_timestamp = now;
        awaited_action.worker_set_state(Arc::new(state), now);
        awaited_action
    }

    async fn inner_assign_operation(
        &self,
        operation_id: &OperationId,
        worker_id_or_reason_for_unassign: Result<&WorkerId, Error>,
        start_event_id: Option<&str>,
    ) -> Result<(), Error> {
        let (maybe_worker_id, update) = match worker_id_or_reason_for_unassign {
            Ok(worker_id) => (
                Some(worker_id),
                UpdateOperationType::UpdateWithActionStage(ActionStage::Executing),
            ),
            Err(err) => (None, UpdateOperationType::UpdateWithError(err)),
        };
        let mut unknown_writes = Vec::new();
        let result = self
            .update_operation_noting_unknown_writes(
                operation_id,
                maybe_worker_id,
                None,
                update,
                start_event_id,
                &mut unknown_writes,
            )
            .await;
        if let (Err(err), Some(worker_id)) = (&result, maybe_worker_id)
            && !unknown_writes.is_empty()
        {
            self.undo_unknown_assignment(operation_id, worker_id, &unknown_writes, err)
                .await;
        }
        if result.is_ok() && maybe_worker_id.is_some() {
            self.arm_ceiling(operation_id).await;
        }
        result
    }

    /// See `MatchingEngineStateManager::withhold_unwatched`. When a build's
    /// client goes, every lease of the build lapses within one keepalive
    /// interval; an action sent to a worker in that interval is killed
    /// there within seconds. An attached client refreshes every
    /// `CLIENT_KEEPALIVE_DURATION`, so one silent for two of those and
    /// within one of its lease's end is held back, not retired: its client
    /// may still come back before the lease ends.
    async fn inner_withhold_unwatched(&self, operation_id: &OperationId) -> Result<bool, Error> {
        let Some(subscriber) = self
            .action_db
            .get_by_operation_id(operation_id)
            .await
            .err_tip(|| "In withhold_unwatched")?
        else {
            return Ok(false);
        };
        for attempt in 1..=MAX_UPDATE_RETRIES {
            let Ok(awaited_action) = subscriber.borrow().await else {
                return Ok(false);
            };
            if awaited_action.state().stage != ActionStage::Queued {
                return Ok(false);
            }
            let now = (self.now_fn)().now();
            let last_keepalive = awaited_action.last_client_keepalive_timestamp();
            let lease_end = last_keepalive + self.client_action_timeout;
            let lapsed = lease_end < now;
            let lapsing = lease_end < now + CLIENT_KEEPALIVE_DURATION
                && last_keepalive + CLIENT_KEEPALIVE_DURATION * 2 < now;
            if !(lapsed || lapsing) || !self.may_judge_elapsed(now) {
                return Ok(false);
            }
            if !lapsed {
                debug!(%operation_id, "Queued operation's client is silent near its lease's end; not dispatching it");
                return Ok(true);
            }
            // Adopted at the takeover: kept for a client still on the last
            // leader, but not run for one that may have its result already.
            if awaited_action.client_lease_end(self.client_action_timeout) >= now {
                return Ok(true);
            }
            match self
                .action_db
                .update_awaited_action(self.retired_unwatched(awaited_action, now))
                .await
            {
                Ok(()) => {
                    warn!(
                        %operation_id,
                        timeout_secs = self.client_action_timeout.as_secs_f32(),
                        "Operation timed out having no more clients listening"
                    );
                    record_queue_retired(1);
                    return Ok(true);
                }
                Err(err) if err.code == Code::Aborted && attempt < MAX_UPDATE_RETRIES => {}
                Err(err) => return Err(err),
            }
        }
        Ok(false)
    }

    /// The ceiling an action is held to on a live worker: the configured
    /// one, but never short of the action's own timeout and its grace. An
    /// action that states none arrives with `Duration::MAX`.
    fn ceiling_for(&self, action_timeout: Duration) -> Duration {
        let stated = action_timeout > Duration::ZERO && action_timeout < Duration::MAX;
        if stated && self.max_executing_timeout > Duration::ZERO {
            self.max_executing_timeout
                .max(action_timeout.saturating_add(self.no_event_action_timeout))
        } else {
            self.max_executing_timeout
        }
    }

    /// The earliest time `timeout_cause` could time out an executing action,
    /// or `None` when nothing does.
    fn ceiling_deadline(&self, awaited_action: &AwaitedAction) -> Option<SystemTime> {
        if !matches!(awaited_action.state().stage, ActionStage::Executing) {
            return None;
        }
        let action_timeout = awaited_action.action_info().timeout;
        let last_update = awaited_action.last_worker_updated_timestamp();
        // A deadline past what the clock can say is never.
        let own = (action_timeout > Duration::ZERO)
            .then(|| {
                awaited_action
                    .state()
                    .last_transition_timestamp
                    .max(last_update)
                    .checked_add(action_timeout.saturating_add(self.no_event_action_timeout))
            })
            .flatten();
        let ceiling = self.ceiling_for(action_timeout);
        let ceiling = (ceiling > Duration::ZERO)
            .then(|| last_update.checked_add(ceiling))
            .flatten();
        own.into_iter().chain(ceiling).min()
    }

    /// Puts an executing operation's ceiling on the wheel, at the earliest
    /// time it could be due.
    async fn arm_ceiling(&self, operation_id: &OperationId) {
        let Some(liveness) = self.liveness.get() else {
            return;
        };
        let Ok(Some(subscriber)) = self.action_db.get_by_operation_id(operation_id).await else {
            return;
        };
        if let Ok(awaited_action) = subscriber.borrow().await
            && let Some(at) = self.ceiling_deadline(&awaited_action)
        {
            liveness.arm(Due::Ceiling(operation_id.clone()), at);
        }
    }

    /// Arms the ceiling of every executing operation: a new leader's wheel
    /// starts empty and its state came from the journal. Each is judged no
    /// later than the end of `hold`, the takeover hold, when the worker of
    /// one that never came back is taken for gone.
    pub async fn arm_executing_ceilings(&self, hold: Duration) -> Result<(), Error> {
        let Some(liveness) = self.liveness.get() else {
            return Ok(());
        };
        let stream = self
            .action_db
            .get_range_of_actions(
                SortedAwaitedActionState::Executing,
                Bound::Unbounded,
                Bound::Unbounded,
                true,
            )
            .await
            .err_tip(|| "In arm_executing_ceilings")?;
        tokio::pin!(stream);
        while let Some(subscriber) = stream.next().await {
            let Ok(awaited_action) = (match subscriber {
                Ok(subscriber) => subscriber.borrow().await,
                Err(err) => Err(err),
            }) else {
                continue;
            };
            let hold_end = (self.now_fn)().now() + hold;
            let at = self
                .ceiling_deadline(&awaited_action)
                .map_or(hold_end, |at| at.min(hold_end));
            liveness.arm(Due::Ceiling(awaited_action.operation_id().clone()), at);
        }
        Ok(())
    }

    /// Judges one executing operation whose ceiling came due, as the
    /// executing sweep does, and puts it back on the wheel while it can still
    /// come due. What it decides to tell workers is in the report, for the
    /// caller to send once the change is durable. A refusal for the lease is
    /// returned: the next leader judges it.
    pub async fn fire_ceiling(
        &self,
        operation_id: &OperationId,
        running_on_worker: &RunningOnWorker<'_>,
    ) -> Result<ExecutingSweepReport, Error> {
        let mut report = ExecutingSweepReport::default();
        let Some(liveness) = self.liveness.get() else {
            return Ok(report);
        };
        let Some(subscriber) = self
            .action_db
            .get_by_operation_id(operation_id)
            .await
            .err_tip(|| "In fire_ceiling")?
        else {
            return Ok(report);
        };
        let Ok(awaited_action) = subscriber.borrow().await else {
            return Ok(report);
        };
        if !matches!(awaited_action.state().stage, ActionStage::Executing) {
            return Ok(report);
        }
        let deadline = self.ceiling_deadline(&awaited_action);
        let now = (self.now_fn)().now();
        let again = match self
            .judge_overdue(&awaited_action, running_on_worker, &mut report)
            .await?
        {
            // A clock guard or a hold kept it, or the deadline moved; with
            // no deadline left, nothing will time it out. A hold keeps it
            // until the hold ends.
            Judged::NotDue => match deadline {
                Some(deadline) => {
                    let hold_end = self
                        .worker_registry
                        .as_ref()
                        .zip(awaited_action.worker_id())
                        .and_then(|(registry, worker_id)| registry.hold_end(worker_id, now));
                    deadline.max(hold_end.unwrap_or(now + Duration::from_secs(1)))
                }
                None => return Ok(report),
            },
            Judged::Done => now + self.no_event_action_timeout,
            Judged::WriteHeld(stage) => {
                if let Some(worker_id) = awaited_action.worker_id() {
                    match self
                        .write_held_result(operation_id, worker_id, *stage)
                        .await
                    {
                        Ok(true) => report
                            .results_written
                            .push((worker_id.clone(), operation_id.clone())),
                        Ok(false) => report
                            .results_stale
                            .push((worker_id.clone(), operation_id.clone())),
                        Err(err) if is_not_leader(&err) => return Err(err),
                        Err(err) => {
                            warn!(%operation_id, ?err, "Could not write a held result; trying again");
                            report.failed += 1;
                        }
                    }
                }
                now + Duration::from_secs(1)
            }
        };
        liveness.arm(Due::Ceiling(operation_id.clone()), again);
        Ok(report)
    }

    /// The overdue part of the executing sweep for one action: told to stop
    /// on a live worker that runs it, left to a hold, or queued again.
    async fn judge_overdue(
        &self,
        awaited_action: &AwaitedAction,
        running_on_worker: &RunningOnWorker<'_>,
        report: &mut ExecutingSweepReport,
    ) -> Result<Judged, Error> {
        let Some(cause) = self.timeout_cause(awaited_action).await else {
            return Ok(Judged::NotDue);
        };
        let operation_id = awaited_action.operation_id().clone();
        match self.overdue_step(awaited_action, running_on_worker).await {
            Overdue::Kill(worker_id) => {
                report
                    .kills
                    .push((worker_id, operation_id, format!("Operation {cause}")));
            }
            Overdue::Leave => {}
            Overdue::WriteHeld(stage) => return Ok(Judged::WriteHeld(stage)),
            Overdue::Requeue => {
                match self
                    .timeout_operation_id(&operation_id, Some(running_on_worker))
                    .await
                {
                    Ok(false) => {}
                    Ok(true) => {
                        report.retired += 1;
                        if let Some(worker_id) = awaited_action.worker_id() {
                            report.ended.push(SweptAttempt {
                                operation_id: operation_id.clone(),
                                worker_id: worker_id.clone(),
                                reason: AttemptEndReason::Timeout,
                                detail: format!("Operation {cause}"),
                            });
                        }
                    }
                    // A conflicting write means someone else moved it, which
                    // is what we wanted.
                    Err(err) if err.code == Code::Aborted => {}
                    Err(err) if is_not_leader(&err) => return Err(err),
                    Err(err) => {
                        warn!(%operation_id, ?err, "Could not time out an executing operation");
                        report.failed += 1;
                    }
                }
            }
        }
        Ok(Judged::Done)
    }

    /// Counts a lease the abandoned sweep retired that the wheel should have
    /// retired first: more than two seconds past its end, with no current
    /// turn on the wheel.
    fn note_late_client(&self, operation_id: &OperationId, lease_end: SystemTime, now: SystemTime) {
        let Some(liveness) = self.liveness.get() else {
            return;
        };
        let late = |at: SystemTime| at.checked_add(BACKSTOP_SLACK).is_some_and(|at| at < now);
        if late(lease_end)
            && liveness
                .deadline(&Due::Client(operation_id.clone()))
                .is_none_or(late)
        {
            liveness.note_backstop("client");
        }
    }

    /// Whether a judgement the executing sweep just made was the wheel's to
    /// make more than two seconds ago and the wheel holds no nearer turn.
    fn swept_late(&self, awaited_action: &AwaitedAction, now: SystemTime) -> bool {
        let Some(liveness) = self.liveness.get() else {
            return false;
        };
        let late = |at: SystemTime| at.checked_add(BACKSTOP_SLACK).is_some_and(|at| at < now);
        self.ceiling_deadline(awaited_action).is_some_and(late)
            && liveness
                .deadline(&Due::Ceiling(awaited_action.operation_id().clone()))
                .is_none_or(late)
    }

    /// Retires queued actions whose client has stopped listening.
    ///
    /// A queued action has no worker, so neither of the other two timeout
    /// paths can reach it. `MatchingEngineActionStateResult::changed` skips
    /// the `Queued` stage outright, and `should_timeout_operation` only
    /// considers `Executing`. That leaves the matching pass as the only
    /// thing that retires them, and it only does so for actions it happens
    /// to visit.
    ///
    /// When it does not, they accumulate with no expiry and are handed to
    /// the matcher again on every pass. Every pass reads the whole queued
    /// set, so enough of them make each read slow and each pass cost more
    /// than it places: workers sit idle, nothing executes or completes, and
    /// clients eventually report a remote execution failure.
    ///
    /// Returns how many were retired.
    /// Retires executing actions that nothing else will reach.
    ///
    /// The timeout check in `MatchingEngineActionStateResult::changed` runs
    /// only while a client is waiting on the action, once per
    /// `no_event_action_timeout`. An action whose client has gone, or whose
    /// result the worker sent but the store did not take, stays `Executing`
    /// with its slot's worth of fleet capacity accounted to it until
    /// something lists it. This does, on the scheduler's own clock:
    ///
    /// - an action `timeout_cause` says is overdue is retired through
    ///   `timeout_operation_id`, which re-checks under its lock;
    /// - an action whose worker `running_on_worker` knows and reports as no
    ///   longer running it has lost its result. It goes back to the queue
    ///   untried once that has been so for `lost_grace`, which covers the
    ///   moment between the store write of an assignment and the dispatch
    ///   that follows it. `lost_since` carries the first sighting between
    ///   sweeps and is pruned of actions no longer in that state.
    /// - an action whose result the worker sent and the store refused, and
    ///   which this scheduler still holds, gets that result written, so the
    ///   action completes as it would have and is not run again.
    ///
    /// `running_on_worker` answers `None` for a worker this scheduler is not
    /// connected to and holds no result of: the last leader's worker, or one
    /// already gone, which the timeout path handles. A record the listing names but
    /// cannot read is skipped, so one bad entry does not stop the sweep.
    ///
    /// The sweep's changes wait for the journal once, after the last, and
    /// before the report goes out: not once for each action in turn.
    pub async fn sweep_executing_actions(
        &self,
        running_on_worker: &RunningOnWorker<'_>,
        lost_since: &mut HashMap<OperationId, SystemTime>,
        lost_grace: Duration,
    ) -> Result<ExecutingSweepReport, Error> {
        let (report, deferred) = deferring_durability(self.sweep_executing_actions_deferred(
            running_on_worker,
            lost_since,
            lost_grace,
        ))
        .await;
        deferred.durable().await.and(report)
    }

    async fn sweep_executing_actions_deferred(
        &self,
        running_on_worker: &RunningOnWorker<'_>,
        lost_since: &mut HashMap<OperationId, SystemTime>,
        lost_grace: Duration,
    ) -> Result<ExecutingSweepReport, Error> {
        let now = (self.now_fn)().now();
        let stream = self
            .action_db
            .get_range_of_actions(
                SortedAwaitedActionState::Executing,
                Bound::Unbounded,
                Bound::Unbounded,
                true,
            )
            .await
            .err_tip(|| "In sweep_executing_actions")?;
        tokio::pin!(stream);

        let mut report = ExecutingSweepReport::default();
        let mut still_lost = HashMap::new();
        while let Some(subscriber) = stream.next().await {
            let awaited_action = match subscriber {
                Ok(subscriber) => subscriber.borrow().await,
                Err(err) => Err(err),
            };
            let awaited_action = match awaited_action {
                Ok(awaited_action) => awaited_action,
                Err(err) => {
                    if !is_lost_record(&err) {
                        return Err(err).err_tip(|| "In sweep_executing_actions");
                    }
                    warn!(
                        ?err,
                        "Executing operation listed but its record cannot be read; skipping"
                    );
                    record_awaited_action_orphan("executing_sweep");
                    continue;
                }
            };
            if !matches!(awaited_action.state().stage, ActionStage::Executing) {
                continue;
            }
            report
                .ages
                .observe_since(awaited_action.state().last_transition_timestamp, now);
            let operation_id = awaited_action.operation_id().clone();

            let swept_late = self.swept_late(&awaited_action, now);
            match self
                .judge_overdue(&awaited_action, running_on_worker, &mut report)
                .await
            {
                Ok(Judged::Done) => {
                    if swept_late && let Some(liveness) = self.liveness.get() {
                        liveness.note_backstop("ceiling");
                    }
                    continue;
                }
                // Written below, as the attempt's outcome.
                Ok(Judged::NotDue | Judged::WriteHeld(_)) => {}
                Err(err) => {
                    warn!(%operation_id, ?err, "Could not time out an executing operation");
                    report.failed += 1;
                    continue;
                }
            }

            let Some(worker_id) = awaited_action.worker_id() else {
                continue;
            };
            // Freshly assigned: the dispatch that puts it on the worker may
            // not have happened yet.
            if now
                .duration_since(awaited_action.state().last_transition_timestamp)
                .is_ok_and(|since| since < lost_grace)
            {
                continue;
            }
            let on_worker = running_on_worker(worker_id.clone(), operation_id.clone()).await;
            if let Some(OnWorker::ResultHeld(stage)) = on_worker {
                match self
                    .write_held_result(&operation_id, worker_id, *stage)
                    .await
                {
                    Ok(true) => {
                        report
                            .results_written
                            .push((worker_id.clone(), operation_id.clone()));
                    }
                    Ok(false) => {
                        report
                            .results_stale
                            .push((worker_id.clone(), operation_id.clone()));
                    }
                    Err(err) => {
                        warn!(%operation_id, ?err, "Could not write a held result; the next sweep tries again");
                        report.failed += 1;
                    }
                }
                continue;
            }
            if matches!(on_worker, Some(OnWorker::NotRunning)) {
                let first_seen = *lost_since.get(&operation_id).unwrap_or(&now);
                if now
                    .duration_since(first_seen)
                    .is_ok_and(|lost| lost >= lost_grace)
                {
                    warn!(
                        %operation_id,
                        ?worker_id,
                        lost_for_s = lost_grace.as_secs(),
                        "Executing operation is not running on its worker; its result was lost, requeuing"
                    );
                    // Through the error path, so the loss spends one of the
                    // action's `max_job_retries` and a result the store keeps
                    // refusing ends in a failure the client sees, not a loop.
                    // This is a lost execution result, not a worker-reported
                    // Unavailable store read that uses the store-loss budget.
                    match self
                        .inner_update_operation(
                            &operation_id,
                            Some(worker_id),
                            None,
                            UpdateOperationType::UpdateWithError(make_err!(
                                Code::Internal,
                                "{LOST_RESULT_ERROR_TIP}"
                            )),
                        )
                        .await
                    {
                        Ok(()) => {
                            record_dispatch_requeue("lost_result");
                            report.requeued += 1;
                            report.ended.push(SweptAttempt {
                                operation_id: operation_id.clone(),
                                worker_id: worker_id.clone(),
                                reason: AttemptEndReason::LostResult,
                                detail: String::new(),
                            });
                        }
                        Err(err) if err.code == Code::Aborted => {}
                        Err(err) => {
                            warn!(%operation_id, ?err, "Could not requeue an operation whose result was lost");
                            report.failed += 1;
                            still_lost.insert(operation_id.clone(), first_seen);
                        }
                    }
                } else {
                    still_lost.insert(operation_id.clone(), first_seen);
                }
            }
        }
        *lost_since = still_lost;
        Ok(report)
    }

    /// Whether time measured on the clock may be judged at `now`: a client
    /// keepalive older than `client_action_timeout`, or an executing action
    /// past its `Action.timeout`. A forward step of the clock larger than
    /// that timeout since the last judgement makes every keepalive and
    /// every running action look old at once, while an attached client
    /// refreshes only every `CLIENT_KEEPALIVE_DURATION`. After such a step
    /// the judgement waits two of those, so attached clients refresh first
    /// and only absent ones are retired, and no action fails for time it
    /// never ran (F2).
    fn may_judge_elapsed(&self, now: SystemTime) -> bool {
        let mut judgement = self.client_judgement.lock();
        let stepped = judgement
            .last
            .and_then(|last| now.duration_since(last).ok())
            .is_some_and(|step| step > self.client_action_timeout.max(CLOCK_STEP_MIN));
        judgement.last = Some(now);
        if stepped {
            judgement.held_until = Some(now + CLIENT_KEEPALIVE_DURATION * 2);
            warn!(
                timeout_secs = self.client_action_timeout.as_secs_f32(),
                "The clock moved forward past the client timeout; holding timeouts until clients refresh"
            );
        }
        judgement.held_until.is_none_or(|until| now >= until)
    }

    pub async fn sweep_abandoned_queued_actions(&self) -> Result<u64, Error> {
        let now = (self.now_fn)().now();
        let may_judge_elapsed = self.may_judge_elapsed(now);
        let stream = self
            .action_db
            .get_range_of_actions(
                SortedAwaitedActionState::Queued,
                Bound::Unbounded,
                Bound::Unbounded,
                true,
            )
            .await
            .err_tip(|| "In sweep_abandoned_queued_actions")?;
        tokio::pin!(stream);

        let mut retired = 0u64;
        while let Some(subscriber) = stream.next().await {
            // The queue listed it but the record is gone (evicted) or cannot
            // be decoded. One such entry must not stop the sweep from
            // retiring everything behind it, which is how a pile of
            // abandoned actions becomes permanent. Anything else, such as
            // the listing's next page failing to load, is a failed sweep:
            // the entries it did not reach are still there.
            let awaited_action = match subscriber {
                Ok(subscriber) => subscriber.borrow().await,
                Err(err) => Err(err),
            };
            let awaited_action = match awaited_action {
                Ok(awaited_action) => awaited_action,
                Err(err) if is_lost_record(&err) => {
                    warn!(
                        ?err,
                        "Queued operation listed but its record cannot be read; skipping"
                    );
                    record_awaited_action_orphan("sweep");
                    continue;
                }
                Err(err) => return Err(err).err_tip(|| "In sweep_abandoned_queued_actions"),
            };

            // Only queued actions belong to this sweep, and only once the
            // client has been gone longer than it is allowed to be.
            if !matches!(awaited_action.state().stage, ActionStage::Queued) {
                continue;
            }
            if !may_judge_elapsed
                || awaited_action.client_lease_end(self.client_action_timeout) >= now
            {
                continue;
            }

            let mut state = awaited_action.state().as_ref().clone();
            state.stage = ActionStage::Completed(ActionResult {
                error: Some(make_err!(
                    Code::DeadlineExceeded,
                    "Operation timed out {} seconds of having no more clients listening",
                    self.client_action_timeout.as_secs_f32(),
                )),
                ..ActionResult::default()
            });
            state.last_transition_timestamp = now;

            let mut new_awaited_action = awaited_action;
            new_awaited_action.worker_set_state(Arc::new(state), now);
            // A conflict means something else is already changing this
            // action, which is the outcome this sweep wants anyway. Leave it
            // for the next pass rather than fighting for it; so too a write
            // whose outcome is unknown, which may have retired it.
            let lease_end = new_awaited_action.client_lease_end(self.client_action_timeout);
            let operation_id = new_awaited_action.operation_id().clone();
            match self
                .action_db
                .update_awaited_action(new_awaited_action)
                .await
            {
                Ok(()) => {
                    retired += 1;
                    self.note_late_client(&operation_id, lease_end, now);
                }
                Err(err) if matches!(err.code, Code::Aborted | Code::Unavailable) => {}
                Err(err) => {
                    return Err(err).err_tip(|| "In sweep_abandoned_queued_actions");
                }
            }
        }

        if retired > 0 {
            warn!(
                retired,
                timeout_secs = self.client_action_timeout.as_secs_f32(),
                "Retired queued operations that had no clients listening"
            );
        }
        record_queue_retired(retired);
        Ok(retired)
    }

    async fn inner_fail_queued_operation(
        &self,
        operation_id: &OperationId,
        err: Error,
    ) -> Result<bool, Error> {
        let Some(subscriber) = self
            .action_db
            .get_by_operation_id(operation_id)
            .await
            .err_tip(|| "In SimpleSchedulerStateManager::fail_queued_operation")?
        else {
            return Ok(false);
        };
        // The action may be racing an assignment or a client update, so on
        // a version conflict reload it and, if it is still queued, try again.
        let mut last_err = None;
        for attempt in 1..=MAX_UPDATE_RETRIES {
            if let Some(pause) = retry_pause(attempt, last_err.as_ref()) {
                tokio::time::sleep(pause).await;
            }
            let awaited_action = match subscriber.borrow().await {
                Ok(awaited_action) => awaited_action,
                // Store-backed dbs hand out a subscriber for any id and only
                // discover the operation is gone on read.
                Err(err) if err.code == Code::NotFound => return Ok(false),
                Err(err) => {
                    return Err(err)
                        .err_tip(|| "In SimpleSchedulerStateManager::fail_queued_operation");
                }
            };
            if !matches!(awaited_action.state().stage, ActionStage::Queued) {
                return Ok(false);
            }

            let now = (self.now_fn)().now();
            let mut state = awaited_action.state().as_ref().clone();
            state.stage = ActionStage::Completed(ActionResult {
                error: Some(err.clone()),
                ..ActionResult::default()
            });
            state.last_transition_timestamp = now;

            let mut new_awaited_action = awaited_action;
            new_awaited_action.worker_set_state(Arc::new(state), now);
            match self
                .action_db
                .update_awaited_action(new_awaited_action.clone())
                .await
            {
                Ok(()) => {
                    info!(%operation_id, ?err, "Failed a queued action no worker can run");
                    record_execution_metrics(&new_awaited_action, false);
                    return Ok(true);
                }
                // A write whose outcome is unknown is read back the same way.
                Err(err) if matches!(err.code, Code::Aborted | Code::Unavailable) => {
                    last_err = Some(err);
                }
                Err(err) => {
                    return Err(err)
                        .err_tip(|| "In SimpleSchedulerStateManager::fail_queued_operation");
                }
            }
        }
        warn!(
            %operation_id,
            ?last_err,
            "Could not fail an unsatisfiable action after repeated version conflicts, will try again on the next matching pass"
        );
        record_retry_outcome("scheduler_state", "exhausted");
        Ok(false)
    }

    pub async fn should_timeout_operation(&self, awaited_action: &AwaitedAction) -> bool {
        self.timeout_cause(awaited_action).await.is_some()
    }

    /// Why the scheduler should time out an executing action, or `None` if
    /// it should not.
    pub async fn timeout_cause(&self, awaited_action: &AwaitedAction) -> Option<TimeoutCause> {
        if !matches!(awaited_action.state().stage, ActionStage::Executing) {
            return None;
        }

        let now = (self.now_fn)().now();

        // A worker that keeps its actions has them held once it goes silent:
        // the hold's end queues them again and a reconnect takes them back.
        // Timing one out here as well would run a copy beside the held one.
        if let (Some(worker_registry), Some(worker_id)) =
            (&self.worker_registry, awaited_action.worker_id())
            && worker_registry
                .is_held(worker_id, self.no_event_action_timeout, now)
                .await
        {
            return None;
        }

        // Honor the per-action `Action.timeout` from the RBE protocol as a
        // backend wall-clock deadline, in every liveness case below. The
        // worker enforces the same timeout, but its clock starts when the
        // command starts, after the inputs are fetched, which the scheduler
        // cannot observe. Enforcing it at `Action.timeout` from assignment
        // would pre-empt every live worker's own DEADLINE_EXCEEDED result, so
        // allow `no_event_action_timeout` more, measured from the later of the
        // assignment and the worker's last update: a live worker then reports
        // first, and a wedged one (hung input fetch, unkillable child, broken
        // external timeout, orphan) is still ended here.
        let action_timeout = awaited_action.action_info().timeout;
        if action_timeout > Duration::ZERO {
            let anchor = awaited_action
                .state()
                .last_transition_timestamp
                .max(awaited_action.last_worker_updated_timestamp());
            if let Ok(elapsed) = now.duration_since(anchor)
                && elapsed > action_timeout.saturating_add(self.no_event_action_timeout)
                && self.may_judge_elapsed(now)
            {
                return Some(TimeoutCause::ActionTimeout {
                    timeout: action_timeout,
                    grace: self.no_event_action_timeout,
                });
            }
        }

        let liveness = match (&self.worker_registry, awaited_action.worker_id()) {
            (Some(worker_registry), Some(worker_id)) => {
                worker_registry
                    .fleet_liveness(worker_id, self.no_event_action_timeout, now)
                    .await
            }
            // No registry, or not assigned yet: fall back to the
            // timestamp-only check.
            _ => WorkerLiveness::Stale,
        };

        let last_update = awaited_action.last_worker_updated_timestamp();
        let silent_for = |ceiling: Duration| {
            now.duration_since(last_update)
                .is_ok_and(|elapsed| elapsed > ceiling)
                .then_some(TimeoutCause::NoWorkerUpdate(ceiling))
        };

        match liveness {
            // Ours and heartbeating: besides Action.timeout above, only the
            // stuck-but-alive ceiling applies, and disabling that leaves an
            // action with no Action.timeout no ceiling on a live worker.
            WorkerLiveness::Alive => {
                let ceiling = self.ceiling_for(action_timeout);
                if ceiling > Duration::ZERO {
                    silent_for(ceiling)
                } else {
                    None
                }
            }

            // Gone quiet, or a worker nothing can be running it on by now.
            WorkerLiveness::Stale => silent_for(self.no_event_action_timeout),
        }
    }

    /// A lookup by client operation id is a client asking for its action,
    /// so the client is alive now: record that before the timeout predicate
    /// judges the action abandoned. Without it, a client that came back
    /// after a gap longer than `client_action_timeout` retired its own
    /// action by asking for it (TRA-2340). The keepalive is persisted, so a
    /// matching pass right after the rejoin sees it too; a finished action is
    /// left as it is. A store that will not take the write leaves the record
    /// unchanged and the predicate decides as before.
    async fn refresh_client_keepalive(
        &self,
        subscriber: &T::Subscriber,
    ) -> Result<AwaitedAction, Error> {
        let mut awaited_action = subscriber.borrow().await?;
        for attempt in 1..=MAX_UPDATE_RETRIES {
            if awaited_action.state().stage.is_finished() {
                return Ok(awaited_action);
            }
            awaited_action.update_client_keep_alive((self.now_fn)().now());
            match self
                .action_db
                .update_awaited_action(awaited_action.clone())
                .await
            {
                Ok(()) => return Ok(awaited_action),
                Err(err) if err.code == Code::Aborted && attempt < MAX_UPDATE_RETRIES => {
                    awaited_action = subscriber.borrow().await?;
                }
                Err(err) => {
                    if err.code == Code::Aborted {
                        record_retry_outcome("scheduler_state", "exhausted");
                    }
                    warn!(
                        operation_id = ?awaited_action.operation_id(),
                        ?err,
                        "Could not record a rejoining client's keepalive; judging the action on its stored keepalive"
                    );
                    break;
                }
            }
        }
        subscriber.borrow().await
    }

    async fn apply_filter_predicate(
        &self,
        awaited_action: &AwaitedAction,
        subscriber: &T::Subscriber,
        filter: &OperationFilter,
    ) -> bool {
        // Note: The caller must filter `client_operation_id`.

        let mut maybe_reloaded_awaited_action: Option<AwaitedAction> = None;
        let now = (self.now_fn)().now();

        // Check if client has timed out
        if awaited_action.client_lease_end(self.client_action_timeout) < now
            && self.may_judge_elapsed(now)
        {
            // This may change if the version is out of date.
            let mut timed_out = true;
            if !awaited_action.state().stage.is_finished() {
                let mut state = awaited_action.state().as_ref().clone();
                warn!(operation_id = ?awaited_action.operation_id(), timeout_secs = self.client_action_timeout.as_secs_f32(), "Operation timed out having no more clients listening");
                state.stage = ActionStage::Completed(ActionResult {
                    error: Some(make_err!(
                        Code::DeadlineExceeded,
                        "Operation timed out {} seconds of having no more clients listening",
                        self.client_action_timeout.as_secs_f32(),
                    )),
                    ..ActionResult::default()
                });
                state.last_transition_timestamp = now;
                let state = Arc::new(state);
                // We may be competing with an client timestamp update, so try
                // this a few times.
                for attempt in 1..=MAX_UPDATE_RETRIES {
                    let mut new_awaited_action = match &maybe_reloaded_awaited_action {
                        None => awaited_action.clone(),
                        Some(reloaded_awaited_action) => reloaded_awaited_action.clone(),
                    };
                    new_awaited_action.worker_set_state(state.clone(), (self.now_fn)().now());
                    let err = match self
                        .action_db
                        .update_awaited_action(new_awaited_action)
                        .await
                    {
                        Ok(()) => break,
                        Err(err) => err,
                    };
                    // Reload from the database if the action was outdated.
                    let maybe_awaited_action =
                        if attempt == MAX_UPDATE_RETRIES || err.code != Code::Aborted {
                            None
                        } else {
                            subscriber.borrow().await.ok()
                        };
                    if let Some(reloaded_awaited_action) = maybe_awaited_action {
                        maybe_reloaded_awaited_action = Some(reloaded_awaited_action);
                    } else {
                        warn!(
                            "Failed to update action to timed out state after client keepalive timeout. This is ok if multiple schedulers tried to set the state at the same time: {err}",
                        );
                        break;
                    }
                    // Re-check the predicate after reload.
                    if maybe_reloaded_awaited_action
                        .as_ref()
                        .is_some_and(|awaited_action| {
                            awaited_action.client_lease_end(self.client_action_timeout)
                                >= (self.now_fn)().now()
                        })
                    {
                        timed_out = false;
                        break;
                    } else if maybe_reloaded_awaited_action
                        .as_ref()
                        .is_some_and(|awaited_action| awaited_action.state().stage.is_finished())
                    {
                        break;
                    }
                }
            }
            if timed_out {
                return false;
            }
        }
        // If the action was reloaded, then use that for the rest of the checks
        // instead of the input parameter.
        let awaited_action = maybe_reloaded_awaited_action
            .as_ref()
            .unwrap_or(awaited_action);

        if let Some(operation_id) = &filter.operation_id
            && operation_id != awaited_action.operation_id()
        {
            return false;
        }

        if filter.worker_id.is_some() && filter.worker_id.as_ref() != awaited_action.worker_id() {
            return false;
        }

        {
            if let Some(filter_unique_key) = &filter.unique_key {
                match &awaited_action.action_info().unique_qualifier {
                    ActionUniqueQualifier::Cacheable(unique_key) => {
                        if filter_unique_key != unique_key {
                            return false;
                        }
                    }
                    ActionUniqueQualifier::Uncacheable(_) => {
                        return false;
                    }
                }
            }
            if let Some(action_digest) = filter.action_digest
                && action_digest != awaited_action.action_info().digest()
            {
                return false;
            }
        }

        {
            let last_worker_update_timestamp = awaited_action.last_worker_updated_timestamp();
            if let Some(worker_update_before) = filter.worker_update_before
                && worker_update_before < last_worker_update_timestamp
            {
                return false;
            }
            if let Some(completed_before) = filter.completed_before
                && awaited_action.state().stage.is_finished()
                && completed_before < last_worker_update_timestamp
            {
                return false;
            }
            if filter.stages != OperationStageFlags::Any {
                let stage_flag = match awaited_action.state().stage {
                    ActionStage::Unknown => OperationStageFlags::Any,
                    ActionStage::CacheCheck => OperationStageFlags::CacheCheck,
                    ActionStage::Queued => OperationStageFlags::Queued,
                    ActionStage::Executing => OperationStageFlags::Executing,
                    ActionStage::Completed(_) | ActionStage::CompletedFromCache(_) => {
                        OperationStageFlags::Completed
                    }
                };
                if !filter.stages.intersects(stage_flag) {
                    return false;
                }
            }
        }

        true
    }

    /// Writes a result the worker sent and the store refused. The record is
    /// still the attempt the result came from, so the result completes it
    /// now as it would have then: `Ok(true)`. A conflict means it has moved
    /// on, and the result with it: `Ok(false)`.
    async fn write_held_result(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
        stage: ActionStage,
    ) -> Result<bool, Error> {
        match self
            .inner_update_operation(
                operation_id,
                Some(worker_id),
                None,
                UpdateOperationType::UpdateWithActionStage(stage),
            )
            .await
        {
            Ok(()) => {
                info!(
                    %operation_id,
                    ?worker_id,
                    "Wrote a result the store had refused; the action is not run again"
                );
                Ok(true)
            }
            Err(err) if err.code == Code::Aborted => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// An overdue action is not queued again while its worker may still be
    /// running it: two copies would run at once. A live worker connected
    /// here that still runs it is told to stop it first, and the action is
    /// queued again once it no longer does, or once the worker is removed
    /// for leaving the kill unanswered.
    async fn overdue_step(
        &self,
        awaited_action: &AwaitedAction,
        running_on_worker: &RunningOnWorker<'_>,
    ) -> Overdue {
        let Some(worker_id) = awaited_action.worker_id() else {
            return Overdue::Requeue;
        };
        let on_worker =
            running_on_worker(worker_id.clone(), awaited_action.operation_id().clone()).await;
        if let Some(OnWorker::ResultHeld(stage)) = on_worker {
            return Overdue::WriteHeld(stage);
        }
        if !self.worker_is_alive(awaited_action).await {
            return Overdue::Requeue;
        }
        match on_worker {
            Some(OnWorker::Running) => Overdue::Kill(worker_id.clone()),
            // A peer's, or ours held: left to whoever holds it.
            None => Overdue::Leave,
            Some(OnWorker::NotRunning | OnWorker::ResultHeld(_)) => Overdue::Requeue,
        }
    }

    /// Whether the worker the record names is alive, connected here and
    /// heartbeating or a peer's with a current lease, and so may still be
    /// running the action.
    async fn worker_is_alive(&self, awaited_action: &AwaitedAction) -> bool {
        let (Some(worker_registry), Some(worker_id)) =
            (&self.worker_registry, awaited_action.worker_id())
        else {
            return false;
        };
        worker_registry
            .fleet_liveness(
                worker_id,
                self.no_event_action_timeout,
                (self.now_fn)().now(),
            )
            .await
            == WorkerLiveness::Alive
    }

    /// Let the scheduler know that an operation has timed out from
    /// the client side (ie: worker has not updated in a while).
    /// Returns whether the operation was timed out; false when the check
    /// under the lock finds it no longer needs to be. With
    /// `running_on_worker`, also false when the step's check of the worker,
    /// run again under the lock, no longer says to queue it again.
    async fn timeout_operation_id(
        &self,
        operation_id: &OperationId,
        running_on_worker: Option<&RunningOnWorker<'_>>,
    ) -> Result<bool, Error> {
        // Ensure that only one timeout operation is running at a time.
        // Failing to do this could result in the same operation being
        // timed out multiple times at the same time.
        // Note: We could implement this on a per-operation_id basis, but it is quite
        // complex to manage the locks.
        // The journal is waited for once the lock is let go, so timeouts in
        // a row do not each wait a store round trip in turn.
        let (timed_out, deferred) = deferring_durability(async {
            let _lock = self.timeout_operation_mux.lock().await;
            self.timeout_operation_id_in_turn(operation_id, running_on_worker)
                .await
        })
        .await;
        deferred.durable().await.and(timed_out)
    }

    /// `timeout_operation_id`, its lock held.
    async fn timeout_operation_id_in_turn(
        &self,
        operation_id: &OperationId,
        running_on_worker: Option<&RunningOnWorker<'_>>,
    ) -> Result<bool, Error> {
        // Outside a deferral its change would wait for the journal here,
        // with every other timeout queued behind the lock.
        debug_assert!(deferring());
        let awaited_action_subscriber = self
            .action_db
            .get_by_operation_id(operation_id)
            .await
            .err_tip(|| "In SimpleSchedulerStateManager::timeout_operation_id")?
            .err_tip(|| {
                format!("Operation id {operation_id} does not exist in SimpleSchedulerStateManager::timeout_operation_id")
            })?;

        let awaited_action = awaited_action_subscriber
            .borrow()
            .await
            .err_tip(|| "In SimpleSchedulerStateManager::timeout_operation_id")?;

        // Re-check under the lock against freshly loaded state, and delegate
        // rather than re-deriving the rule: the two copies had drifted.
        let Some(cause) = self.timeout_cause(&awaited_action).await else {
            trace!(
                %operation_id,
                worker_id = ?awaited_action.worker_id(),
                "Operation no longer needs timing out, skipping"
            );
            return Ok(false);
        };
        // A worker that took the action back since the step looked (a
        // reconnect that kept it) must not have it queued again under it.
        if let Some(running_on_worker) = running_on_worker
            && !matches!(
                self.overdue_step(&awaited_action, running_on_worker).await,
                Overdue::Requeue
            )
        {
            return Ok(false);
        }

        warn!(
            %operation_id,
            worker_id = ?awaited_action.worker_id(),
            %cause,
            "Timing out operation"
        );

        self.assign_operation(
            operation_id,
            Err(make_err!(Code::DeadlineExceeded, "Operation {cause}")),
        )
        .await
        .map(|()| true)
    }

    async fn inner_update_operation(
        &self,
        operation_id: &OperationId,
        maybe_worker_id: Option<&WorkerId>,
        worker_node: Option<&str>,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        self.update_operation_noting_unknown_writes(
            operation_id,
            maybe_worker_id,
            worker_node,
            update,
            None,
            &mut Vec::new(),
        )
        .await
    }

    /// `inner_update_operation`, adding to `unknown_writes` the stamp of
    /// each write of the record that failed other than on its version, and
    /// so may have landed. An assignment stores `start_event_id` with it.
    async fn update_operation_noting_unknown_writes(
        &self,
        operation_id: &OperationId,
        maybe_worker_id: Option<&WorkerId>,
        worker_node: Option<&str>,
        update: UpdateOperationType,
        start_event_id: Option<&str>,
        unknown_writes: &mut Vec<SystemTime>,
    ) -> Result<(), Error> {
        let update_type_str = match &update {
            UpdateOperationType::KeepAlive => "KeepAlive",
            UpdateOperationType::UpdateWithActionStage(stage) => match stage {
                ActionStage::Queued => "Stage:Queued",
                ActionStage::Executing => "Stage:Executing",
                ActionStage::Completed(_) => "Stage:Completed",
                ActionStage::CompletedFromCache(_) => "Stage:CompletedFromCache",
                ActionStage::CacheCheck => "Stage:CacheCheck",
                ActionStage::Unknown => "Stage:Unknown",
            },
            UpdateOperationType::UpdateWithError(_) => "Error",
            UpdateOperationType::UpdateWithDisconnect(_) => "Disconnect",
            UpdateOperationType::ExecutionComplete { .. } => "ExecutionComplete",
            UpdateOperationType::UpdateWithDecline(_) => "Decline",
            UpdateOperationType::UpdateWithEscalation(_) => "Escalation",
        };

        debug!(
            %operation_id,
            ?maybe_worker_id,
            update_type = %update_type_str,
            "inner_update_operation START"
        );

        let mut last_err = None;
        let mut retry_count = 0;
        for _ in 0..MAX_UPDATE_RETRIES {
            retry_count += 1;
            if retry_count > 1 {
                let delay = retry_pause(retry_count, last_err.as_ref());

                warn!(
                    %operation_id,
                    ?maybe_worker_id,
                    retry_count,
                    delay_ms = delay.unwrap_or_default().as_millis(),
                    update_type = %update_type_str,
                    "Retrying operation update after a version conflict or a transient store error"
                );

                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
            }
            let maybe_awaited_action_subscriber = self
                .action_db
                .get_by_operation_id(operation_id)
                .await
                .err_tip(|| "In SimpleSchedulerStateManager::update_operation")?;
            let Some(awaited_action_subscriber) = maybe_awaited_action_subscriber else {
                // No action found. It is ok if the action was not found. It
                // probably means that the action was dropped, but worker was
                // still processing it.
                warn!(
                    %operation_id,
                    "Unable to update action due to it being missing, probably dropped"
                );
                return Ok(());
            };

            let mut awaited_action = awaited_action_subscriber
                .borrow()
                .await
                .err_tip(|| "In SimpleSchedulerStateManager::update_operation")?;

            // Make sure the worker id matches the awaited action worker id.
            // This might happen if the worker sending the update is not the
            // worker that was assigned.
            if awaited_action.worker_id().is_some()
                && maybe_worker_id.is_some()
                && maybe_worker_id != awaited_action.worker_id()
            {
                // If another worker is already assigned to the action, another
                // worker probably picked up the action. We should not update the
                // action in this case and abort this operation.
                let err = make_err!(
                    Code::Aborted,
                    "Worker ids do not match - {:?} != {:?} for {:?}",
                    maybe_worker_id,
                    awaited_action.worker_id(),
                    awaited_action,
                );
                info!(
                    "Worker ids do not match - {:?} != {:?} for {:?}. This is probably due to another worker picking up the action.",
                    maybe_worker_id,
                    awaited_action.worker_id(),
                    awaited_action,
                );
                return Err(err);
            }

            // Make sure we don't update an action that is already completed.
            if awaited_action.state().stage.is_finished() {
                match &update {
                    UpdateOperationType::UpdateWithDisconnect(_)
                    | UpdateOperationType::KeepAlive => {
                        // No need to error a keep-alive when it's completed, it's just
                        // unnecessary log noise.
                        return Ok(());
                    }
                    _ => {
                        return Err(make_err!(
                            Code::Internal,
                            "Action {operation_id} is already completed with state {:?} - maybe_worker_id: {:?}",
                            awaited_action.state().stage,
                            maybe_worker_id,
                        ));
                    }
                }
            }

            // A disconnect for an operation no worker holds any more (the
            // executing sweep requeued it) must not spend a worker loss.
            if matches!(update, UpdateOperationType::UpdateWithDisconnect(_))
                && awaited_action.worker_id().is_none()
            {
                return Ok(());
            }

            let mut is_retry = false;
            let stage = match &update {
                UpdateOperationType::KeepAlive => {
                    awaited_action.worker_keep_alive((self.now_fn)().now());
                    match self
                        .action_db
                        .update_awaited_action(awaited_action)
                        .await
                        .err_tip(|| "Failed to send KeepAlive in SimpleSchedulerStateManager::update_operation") {
                        // Try again if there was a version mismatch.
                        Err(err) if err.code == Code::Aborted => {
                            last_err = Some(err);
                            continue;
                        }
                        result => return result,
                    }
                }
                UpdateOperationType::UpdateWithActionStage(stage) => {
                    if stage == &ActionStage::Executing
                        && awaited_action.state().stage == ActionStage::Executing
                    {
                        // The assignment is this call's own write, whose
                        // reply was lost, when it carries that write's stamp.
                        if awaited_action.worker_id() == maybe_worker_id
                            && unknown_writes
                                .contains(&awaited_action.state().last_transition_timestamp)
                        {
                            return Ok(());
                        }
                        warn!(state = ?awaited_action.state(), "Action already assigned");
                        return Err(make_err!(Code::Aborted, "Action already assigned"));
                    }
                    // A command that ran past its timeout on a worker comes
                    // back as a result. Once, it is queued again for another
                    // worker: a worker whose host has gone slow times out
                    // everything it is given, and only a second worker tells
                    // that from an action that is slow by itself. A timeout
                    // there, or with no budget, is final as before.
                    if let (ActionStage::Completed(result), Some(worker_id)) =
                        (stage, maybe_worker_id)
                        && result
                            .error
                            .as_ref()
                            .is_some_and(|err| err.code == Code::DeadlineExceeded)
                        && awaited_action.timeouts < self.max_timeout_retries
                    {
                        awaited_action.timeouts += 1;
                        awaited_action.avoid_worker(worker_id.clone());
                        if let Some(node) = worker_node {
                            awaited_action.avoid_node(node);
                        }
                        warn!(
                            %operation_id,
                            %worker_id,
                            timeouts = awaited_action.timeouts,
                            max_timeout_retries = self.max_timeout_retries,
                            "Command timed out on the worker; queued again for another worker"
                        );
                        is_retry = true;
                        ActionStage::Queued
                    } else {
                        stage.clone()
                    }
                }
                UpdateOperationType::UpdateWithError(err) => {
                    // Don't count a backpressure failure as an attempt for an action.
                    let due_to_backpressure = err.code == Code::ResourceExhausted;
                    // Nor a store the worker could not reach once its retries
                    // ran out: a CAS pod being replaced is not the action's
                    // doing. The worker marks those; a bare Unavailable is
                    // also what this scheduler raises for a lost result, which
                    // must keep spending max_job_retries. A store that never
                    // comes back is bounded like a lost worker.
                    let store_unreachable =
                        err.message_string().contains(STORE_UNREACHABLE_ERROR_TIP);
                    // A result that never reached the scheduler is not the
                    // worker's doing either: it ran the action. The retry
                    // spends max_job_retries, as before, but may go straight
                    // back to that worker; avoiding it would make a lone
                    // worker wait out the fallback for its own lost result.
                    let lost_result = err.message_string().contains(LOST_RESULT_ERROR_TIP);
                    // Nor a kill at the worker's memory bound within the
                    // reservation, beside other actions: the worker's limit.
                    let bound_kill = err.message_string().contains(BOUND_KILL_ERROR_TIP);
                    let max_bound_kills =
                        RetryLimits::BOUND_KILL_RETRIES.max(self.max_worker_loss_retries);
                    if store_unreachable {
                        awaited_action.store_losses += 1;
                    } else if bound_kill {
                        awaited_action.bound_kills += 1;
                    } else if !due_to_backpressure {
                        awaited_action.attempts += 1;
                    }

                    if store_unreachable
                        && awaited_action.store_losses > self.max_worker_loss_retries
                    {
                        ActionStage::Completed(ActionResult {
                            execution_metadata: ExecutionMetadata {
                                worker: maybe_worker_id.map_or_else(String::default, ToString::to_string),
                                ..ExecutionMetadata::default()
                            },
                            error: Some(make_err!(
                                Code::FailedPrecondition,
                                "The worker running this action could not reach its store {} times, more than max_worker_loss_retries ({}); the store this action's inputs live on is down, not the action. {}",
                                awaited_action.store_losses,
                                self.max_worker_loss_retries,
                                format!("for operation_id: {operation_id}, maybe_worker_id: {maybe_worker_id:?}"),
                            ).merge(err.clone())),
                            ..ActionResult::default()
                        })
                    } else if bound_kill && awaited_action.bound_kills > max_bound_kills {
                        ActionStage::Completed(ActionResult {
                            execution_metadata: ExecutionMetadata {
                                worker: maybe_worker_id.map_or_else(String::default, ToString::to_string),
                                ..ExecutionMetadata::default()
                            },
                            error: Some(make_err!(
                                Code::FailedPrecondition,
                                "This action was killed at its worker's memory bound {} times, more than {}, each time within its reservation while other actions ran beside it; one of them, or this action between samples, keeps outgrowing its reservation. {}",
                                awaited_action.bound_kills,
                                max_bound_kills,
                                format!("for operation_id: {operation_id}, maybe_worker_id: {maybe_worker_id:?}"),
                            ).merge(err.clone())),
                            ..ActionResult::default()
                        })
                    } else if awaited_action.attempts > self.max_job_retries {
                        // FailedPrecondition, not Internal: Bazel resubmits an
                        // Internal execute failure as a fresh operation with a
                        // fresh attempt counter, so the cap never reached the
                        // client and a crashing action cycled through the pool
                        // for as long as the build ran.
                        ActionStage::Completed(ActionResult {
                            execution_metadata: ExecutionMetadata {
                                worker: maybe_worker_id.map_or_else(String::default, ToString::to_string),
                                ..ExecutionMetadata::default()
                            },
                            error: Some(make_err!(
                                Code::FailedPrecondition,
                                "Job cancelled because it attempted to execute too many times {} > {} times {}",
                                awaited_action.attempts,
                                self.max_job_retries,
                                format!("for operation_id: {operation_id}, maybe_worker_id: {maybe_worker_id:?}"),
                            ).merge(err.clone())),
                            ..ActionResult::default()
                        })
                    } else {
                        if let Some(worker_id) = maybe_worker_id
                            && !store_unreachable
                            && !bound_kill
                            && !due_to_backpressure
                            && !lost_result
                        {
                            // The action failed on this worker; a retry
                            // prefers another while one can take it.
                            awaited_action.avoid_worker(worker_id.clone());
                            if let Some(node) = worker_node {
                                awaited_action.avoid_node(node);
                            }
                        }
                        is_retry = true;
                        ActionStage::Queued
                    }
                }
                UpdateOperationType::UpdateWithDisconnect(loss) => {
                    // A lost worker (OOM-killed as a whole, pod evicted,
                    // network drop, timed out) is usually not this action's
                    // doing, so it has its own budget rather than spending
                    // the action's `max_job_retries`. The budget is what
                    // stops an action that takes a worker down every time
                    // it runs from doing so forever.
                    awaited_action.worker_losses += 1;

                    if awaited_action.worker_losses > self.max_worker_loss_retries {
                        ActionStage::Completed(ActionResult {
                            execution_metadata: ExecutionMetadata {
                                worker: maybe_worker_id
                                    .map_or_else(String::default, ToString::to_string),
                                ..ExecutionMetadata::default()
                            },
                            error: Some(make_err!(
                                Code::FailedPrecondition,
                                "The worker running this action was lost {} times, more than max_worker_loss_retries ({}); the action is likely what takes the worker down (OOM-killed pod, eviction). Give it a memory reservation or raise the pool's memory limit before retrying. {}",
                                awaited_action.worker_losses,
                                self.max_worker_loss_retries,
                                format!(
                                    "for operation_id: {operation_id}, maybe_worker_id: {maybe_worker_id:?}"
                                ),
                            )),
                            ..ActionResult::default()
                        })
                    } else {
                        // A loss that may have been this action's memory
                        // (RFC-0018): escalate when the worker saw it over
                        // its reservation, or when this is not the first
                        // worker it took down, while the escalation budget
                        // lasts. Past it, the loss budget ends the action.
                        if let Some(loss) = loss
                            && (loss.sampled_over
                                || (self.escalate_after_worker_losses > 0
                                    && awaited_action.worker_losses
                                        >= self.escalate_after_worker_losses))
                            && (self.max_escalations == 0
                                || awaited_action.escalations < self.max_escalations)
                        {
                            awaited_action.escalations += 1;
                            warn!(
                                %operation_id,
                                ?maybe_worker_id,
                                worker_losses = awaited_action.worker_losses,
                                sampled_over = loss.sampled_over,
                                property = %loss.escalation.property,
                                escalated = loss.escalation.value,
                                "Worker lost under this action; requeuing with a larger reservation"
                            );
                            raise_reservation(&mut awaited_action, &loss.escalation);
                            record_dispatch_requeue("loss_escalation");
                        }
                        is_retry = true;
                        ActionStage::Queued
                    }
                }
                UpdateOperationType::UpdateWithEscalation(escalation)
                    if matches!(
                        escalation.kind,
                        EscalationKind::Disk | EscalationKind::DiskAsIs
                    ) =>
                {
                    // Not the action's failure either, and with a budget of
                    // its own, so one that keeps outgrowing its worker's
                    // disk ends: each requeue reserves at least what it wrote,
                    // or goes back as it was where no worker advertises disk.
                    awaited_action.disk_escalations += 1;
                    if awaited_action.disk_escalations > MAX_DISK_PRESSURE_REQUEUES {
                        ActionStage::Completed(ActionResult {
                            execution_metadata: ExecutionMetadata {
                                worker: maybe_worker_id
                                    .map_or_else(String::default, ToString::to_string),
                                ..ExecutionMetadata::default()
                            },
                            error: Some(
                                make_err!(
                                    Code::FailedPrecondition,
                                    "Job cancelled after being ended for disk pressure {} times, more than {}, each time having written more than its worker could hold; the last figure was {} KiB of {} {}",
                                    awaited_action.disk_escalations,
                                    MAX_DISK_PRESSURE_REQUEUES,
                                    escalation.value,
                                    escalation.property,
                                    format!("for operation_id: {operation_id}, maybe_worker_id: {maybe_worker_id:?}"),
                                )
                                .merge(escalation.reason.clone()),
                            ),
                            ..ActionResult::default()
                        })
                    } else {
                        if escalation.kind == EscalationKind::Disk {
                            raise_reservation(&mut awaited_action, escalation);
                        }
                        is_retry = true;
                        ActionStage::Queued
                    }
                }
                UpdateOperationType::UpdateWithEscalation(escalation) => {
                    // The scheduler's own sizing decision, not a failure of
                    // the action: it has its own budget and does not spend
                    // `max_job_retries`. The fleet's ceiling bounds it
                    // anyway; the budget catches a fleet whose ceiling is
                    // far above where the action started.
                    awaited_action.escalations += 1;
                    if self.max_escalations > 0 && awaited_action.escalations > self.max_escalations
                    {
                        ActionStage::Completed(ActionResult {
                            execution_metadata: ExecutionMetadata {
                                worker: maybe_worker_id
                                    .map_or_else(String::default, ToString::to_string),
                                ..ExecutionMetadata::default()
                            },
                            error: Some(
                                make_err!(
                                    Code::FailedPrecondition,
                                    "Job cancelled after being killed for memory at every reservation tried ({} escalations, more than max_steps {}); the last reservation was {} {} {}",
                                    awaited_action.escalations,
                                    self.max_escalations,
                                    escalation.value,
                                    escalation.property,
                                    format!("for operation_id: {operation_id}, maybe_worker_id: {maybe_worker_id:?}"),
                                )
                                .merge(escalation.reason.clone()),
                            ),
                            ..ActionResult::default()
                        })
                    } else {
                        // The same action, asking for more: the next
                        // dispatch carries the raised reservation and the
                        // worker holds it to that. The last step also asks
                        // for the worker's whole CPU, so it runs alone.
                        raise_reservation(&mut awaited_action, escalation);
                        is_retry = true;
                        ActionStage::Queued
                    }
                }
                // We shouldn't get here, but we just ignore it if we do.
                UpdateOperationType::UpdateWithDecline(decline) => {
                    // Nothing ran, so nothing is charged against the retry
                    // cap and the retry metric does not move; the action
                    // goes back where it was.
                    debug!(reason = %decline.reason, "Dispatch declined, requeuing untried");
                    ActionStage::Queued
                }
                UpdateOperationType::ExecutionComplete { .. } => {
                    warn!("inner_update_operation got an ExecutionComplete, that's unexpected.");
                    return Ok(());
                }
            };
            let now = (self.now_fn)().now();
            if matches!(stage, ActionStage::Queued) {
                // If the action is queued, we need to unset the worker id regardless of
                // which worker sent the update.
                awaited_action.set_worker_id(None, now);
                awaited_action.set_start_event_id(None);
            } else {
                awaited_action.set_worker_id(maybe_worker_id.cloned(), now);
                if let Some(start_event_id) = start_event_id {
                    awaited_action.set_start_event_id(Some(start_event_id.to_string()));
                }
            }
            awaited_action.worker_set_state(
                Arc::new(ActionState {
                    stage,
                    // Client id is not known here, it is the responsibility of
                    // the the subscriber impl to replace this with the
                    // correct client id.
                    client_operation_id: operation_id.clone(),
                    action_digest: awaited_action.action_info().digest(),
                    last_transition_timestamp: now,
                }),
                now,
            );

            let update_action_result = self
                .action_db
                .update_awaited_action(awaited_action.clone())
                .await
                .err_tip(|| "In SimpleSchedulerStateManager::update_operation");
            if let Err(err) = update_action_result {
                // Aborted says the record moved under us: re-read and apply
                // again. A store that is unreachable, slow, full or answering
                // with a server error is transient in the same way, and the
                // cost of not retrying is not symmetric: the worker has
                // already reported this result and will not report it again,
                // so a dropped write parks the action until the executing
                // ceiling (found by the simulation harness, 2026-11-04). The
                // same bounded budget and backoff cover both; a store that
                // stays down fails the update as before.
                // A refusal for the lease is not transient: this process no
                // longer leads, and applying the change again would decide
                // more than its one change.
                if is_not_leader(&err) {
                    return Err(err);
                }
                if is_transient_store_error(err.code) {
                    if err.code != Code::Aborted {
                        unknown_writes.push(now);
                    }
                    debug!(
                        %operation_id,
                        retry_count,
                        update_type = %update_type_str,
                        code = ?err.code,
                        "Store write did not land (transient), will retry"
                    );
                    last_err = Some(err);
                    continue;
                }
                warn!(
                    %operation_id,
                    update_type = %update_type_str,
                    ?err,
                    "inner_update_operation FAILED (non-retryable)"
                );
                return Err(err);
            }

            record_execution_metrics(&awaited_action, is_retry);

            debug!(
                %operation_id,
                retry_count,
                update_type = %update_type_str,
                "inner_update_operation SUCCESS"
            );
            return Ok(());
        }

        warn!(
            %operation_id,
            update_type = %update_type_str,
            retry_count = MAX_UPDATE_RETRIES,
            "inner_update_operation EXHAUSTED all retries"
        );
        record_retry_outcome("scheduler_state", "exhausted");
        Err(last_err.unwrap_or_else(|| {
            make_err!(
                Code::Internal,
                "Failed to update action after {} retries with no error set",
                MAX_UPDATE_RETRIES,
            )
        }))
    }

    /// An assignment to `worker_id` failed after writes that may have
    /// landed, stamped `unknown_writes`: the record may name a worker that
    /// is never sent the action, and nothing else would send it until the
    /// executing sweep gives it up as a lost result. Sends it back to the
    /// queue untried, but only while the record is one of those writes: a
    /// record naming no worker, another worker, or this one by another
    /// scheduler's assignment is left as it is. A store that still fails
    /// leaves it to the sweep.
    async fn undo_unknown_assignment(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
        unknown_writes: &[SystemTime],
        err: &Error,
    ) {
        let mut last_err = None;
        for attempt in 1..=MAX_UPDATE_RETRIES {
            if let Some(pause) = retry_pause(attempt, last_err.as_ref()) {
                tokio::time::sleep(pause).await;
            }
            let read = match self.action_db.get_by_operation_id(operation_id).await {
                Ok(Some(subscriber)) => subscriber.borrow().await,
                Ok(None) => return,
                Err(read_err) => Err(read_err),
            };
            let mut awaited_action = match read {
                Ok(awaited_action) => awaited_action,
                Err(read_err) if is_lost_record(&read_err) => return,
                Err(read_err) => {
                    last_err = Some(read_err);
                    continue;
                }
            };
            if awaited_action.worker_id() != Some(worker_id)
                || awaited_action.state().stage != ActionStage::Executing
                || !unknown_writes.contains(&awaited_action.state().last_transition_timestamp)
            {
                return;
            }
            let now = (self.now_fn)().now();
            awaited_action.set_worker_id(None, now);
            awaited_action.set_start_event_id(None);
            awaited_action.worker_set_state(
                Arc::new(ActionState {
                    stage: ActionStage::Queued,
                    last_transition_timestamp: now,
                    ..awaited_action.state().as_ref().clone()
                }),
                now,
            );
            match self.action_db.update_awaited_action(awaited_action).await {
                Ok(()) => {
                    warn!(%operation_id, %worker_id, ?err, "Assignment outcome unknown; queued again untried");
                    record_dispatch_requeue("assignment_unknown");
                    return;
                }
                Err(undo_err) if is_transient_store_error(undo_err.code) => {
                    last_err = Some(undo_err);
                }
                Err(undo_err) => {
                    warn!(
                        %operation_id,
                        %worker_id,
                        ?err,
                        ?undo_err,
                        "Assignment outcome unknown and the store refused the requeue; the executing sweep requeues it if it landed"
                    );
                    return;
                }
            }
        }
        warn!(
            %operation_id,
            %worker_id,
            ?err,
            ?last_err,
            "Assignment outcome unknown and the store still fails; the executing sweep requeues it if it landed"
        );
        record_retry_outcome("scheduler_assignment", "exhausted");
    }

    async fn inner_add_operation(
        &self,
        new_client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
    ) -> Result<T::Subscriber, Error> {
        self.action_db
            .add_action(
                new_client_operation_id,
                action_info,
                self.no_event_action_timeout,
            )
            .await
            .err_tip(|| "In SimpleSchedulerStateManager::add_operation")
    }

    async fn inner_filter_operations<'a, F>(
        &'a self,
        filter: OperationFilter,
        to_action_state_result: F,
    ) -> Result<ActionStateResultStream<'a>, Error>
    where
        F: Fn(T::Subscriber) -> Box<dyn ActionStateResult> + Send + Sync + 'a,
    {
        const fn sorted_awaited_action_state_for_flags(
            stage: OperationStageFlags,
        ) -> Option<SortedAwaitedActionState> {
            match stage {
                OperationStageFlags::CacheCheck => Some(SortedAwaitedActionState::CacheCheck),
                OperationStageFlags::Queued => Some(SortedAwaitedActionState::Queued),
                OperationStageFlags::Executing => Some(SortedAwaitedActionState::Executing),
                OperationStageFlags::Completed => Some(SortedAwaitedActionState::Completed),
                _ => None,
            }
        }

        if let Some(operation_id) = &filter.operation_id {
            let maybe_subscriber = self
                .action_db
                .get_by_operation_id(operation_id)
                .await
                .err_tip(|| "In SimpleSchedulerStateManager::filter_operations")?;
            let Some(subscriber) = maybe_subscriber else {
                return Ok(Box::pin(stream::empty()));
            };
            let awaited_action = subscriber
                .borrow()
                .await
                .err_tip(|| "In SimpleSchedulerStateManager::filter_operations")?;
            if !self
                .apply_filter_predicate(&awaited_action, &subscriber, &filter)
                .await
            {
                return Ok(Box::pin(stream::empty()));
            }
            return Ok(Box::pin(stream::once(async move {
                to_action_state_result(subscriber)
            })));
        }
        if let Some(client_operation_id) = &filter.client_operation_id {
            let maybe_subscriber = self
                .action_db
                .get_awaited_action_by_id(client_operation_id)
                .await
                .err_tip(|| "In SimpleSchedulerStateManager::filter_operations")?;
            let Some(subscriber) = maybe_subscriber else {
                return Ok(Box::pin(stream::empty()));
            };
            let awaited_action = self
                .refresh_client_keepalive(&subscriber)
                .await
                .err_tip(|| "In SimpleSchedulerStateManager::filter_operations")?;
            if !self
                .apply_filter_predicate(&awaited_action, &subscriber, &filter)
                .await
            {
                return Ok(Box::pin(stream::empty()));
            }
            return Ok(Box::pin(stream::once(async move {
                to_action_state_result(subscriber)
            })));
        }

        let Some(sorted_awaited_action_state) =
            sorted_awaited_action_state_for_flags(filter.stages)
        else {
            let mut all_items: Vec<_> = self
                .action_db
                .get_all_awaited_actions()
                .await
                .err_tip(|| "In SimpleSchedulerStateManager::filter_operations")?
                .filter_map(|listed| async move { listed_or_lost(listed) })
                .try_filter_map(|awaited_action_subscriber| async move {
                    borrow_listed(awaited_action_subscriber).await
                })
                .try_filter_map(|(subscriber, awaited_action)| {
                    let filter = filter.clone();
                    async move {
                        Ok(self
                            .apply_filter_predicate(&awaited_action, &subscriber, &filter)
                            .await
                            .then_some((subscriber, awaited_action.sort_key())))
                    }
                })
                .try_collect()
                .await
                .err_tip(|| "In SimpleSchedulerStateManager::filter_operations")?;

            #[allow(clippy::unnecessary_sort_by)]
            match filter.order_by_priority_direction {
                Some(OrderDirection::Asc) => all_items.sort_unstable_by(|(_, a), (_, b)| a.cmp(b)),
                Some(OrderDirection::Desc) => all_items.sort_unstable_by(|(_, a), (_, b)| b.cmp(a)),
                None => {}
            }
            return Ok(Box::pin(stream::iter(
                all_items
                    .into_iter()
                    .map(move |(subscriber, _)| to_action_state_result(subscriber)),
            )));
        };

        let desc = matches!(
            filter.order_by_priority_direction,
            Some(OrderDirection::Desc)
        );
        let stream = self
            .action_db
            .get_range_of_actions(
                sorted_awaited_action_state,
                Bound::Unbounded,
                Bound::Unbounded,
                desc,
            )
            .await
            .err_tip(|| "In SimpleSchedulerStateManager::filter_operations")?
            .filter_map(|listed| async move { listed_or_lost(listed) })
            .try_filter_map(|awaited_action_subscriber| async move {
                borrow_listed(awaited_action_subscriber).await
            })
            .try_filter_map(move |(subscriber, awaited_action)| {
                let filter = filter.clone();
                async move {
                    Ok(self
                        .apply_filter_predicate(&awaited_action, &subscriber, &filter)
                        .await
                        .then_some(subscriber))
                }
            })
            .map(move |result| -> Box<dyn ActionStateResult> {
                result.map_or_else(
                    |e| -> Box<dyn ActionStateResult> { Box::new(ErrorActionStateResult(e)) },
                    |v| -> Box<dyn ActionStateResult> { to_action_state_result(v) },
                )
            });
        Ok(Box::pin(stream))
    }
}

/// A listed entry the store could not even hand over: the row was gone
/// (`NotFound`) or would not decode (`InvalidArgument`), which the Redis
/// listing reports as an error item before any subscriber exists. Skipped
/// and counted like a record that fails to read below. Anything else is the
/// store failing and stays an error for the reader.
fn listed_or_lost<S>(listed: Result<S, Error>) -> Option<Result<S, Error>> {
    match listed {
        Err(err) if is_lost_record(&err) => {
            warn!(
                ?err,
                "Operation listed but its row cannot be read; skipping it in the listing"
            );
            record_awaited_action_orphan("listing");
            None
        }
        listed => Some(listed),
    }
}

/// Reads the record behind a listed subscriber. A record the index listed
/// but the store no longer has (it expired between the search and the
/// read, or eviction took it) is skipped and counted, not returned as an
/// error: one such row must not end a listing that the provisioner and the
/// admin API read every few seconds. Any other error is the store failing
/// and is passed on. The sweep and the matcher skip the same way.
async fn borrow_listed<S: AwaitedActionSubscriber>(
    subscriber: S,
) -> Result<Option<(S, AwaitedAction)>, Error> {
    match subscriber.borrow().await {
        Ok(awaited_action) => Ok(Some((subscriber, awaited_action))),
        Err(err) if is_lost_record(&err) => {
            warn!(
                ?err,
                "Operation listed but its record cannot be read; skipping it in the listing"
            );
            record_awaited_action_orphan("listing");
            Ok(None)
        }
        // The store itself failed; that is the listing's error to report.
        Err(err) => Err(err).err_tip(|| "In SimpleSchedulerStateManager::filter_operations"),
    }
}

#[async_trait]
impl<T, I, NowFn> ClientStateManager for SimpleSchedulerStateManager<T, I, NowFn>
where
    T: AwaitedActionDb,
    I: InstantWrapper,
    NowFn: Fn() -> I + Clone + Send + Unpin + Sync + 'static,
{
    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
    ) -> Result<Box<dyn ActionStateResult>, Error> {
        let sub = self
            .inner_add_operation(client_operation_id, action_info.clone())
            .await?;

        Ok(Box::new(ClientActionStateResult::new(sub)))
    }

    async fn filter_operations<'a>(
        &'a self,
        filter: OperationFilter,
    ) -> Result<ActionStateResultStream<'a>, Error> {
        self.inner_filter_operations(filter, move |rx| Box::new(ClientActionStateResult::new(rx)))
            .await
    }
}

#[async_trait]
impl<T, I, NowFn> WorkerStateManager for SimpleSchedulerStateManager<T, I, NowFn>
where
    T: AwaitedActionDb,
    I: InstantWrapper,
    NowFn: Fn() -> I + Clone + Send + Unpin + Sync + 'static,
{
    async fn update_operation(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        self.inner_update_operation(operation_id, Some(worker_id), None, update)
            .await
    }

    async fn update_operation_on_node(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
        worker_node: Option<&str>,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        self.inner_update_operation(operation_id, Some(worker_id), worker_node, update)
            .await
    }

    async fn is_executing_on_worker(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        self.executing_action(operation_id, worker_id)
            .await
            .map(|action| action.is_some())
    }

    async fn executing_action(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
    ) -> Result<Option<(Arc<ActionInfo>, Option<OriginMetadata>, Option<String>)>, Error> {
        let Some(subscriber) = self
            .action_db
            .get_by_operation_id(operation_id)
            .await
            .err_tip(|| "In SimpleSchedulerStateManager::executing_action")?
        else {
            return Ok(None);
        };
        let awaited_action = match subscriber.borrow().await {
            Ok(awaited_action) => awaited_action,
            // Store-backed dbs hand out a subscriber for any id and only
            // discover the operation is gone on read.
            Err(err) if err.code == Code::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).err_tip(|| "In SimpleSchedulerStateManager::executing_action");
            }
        };
        Ok(
            (matches!(awaited_action.state().stage, ActionStage::Executing)
                && awaited_action.worker_id() == Some(worker_id))
            .then(|| {
                (
                    awaited_action.action_info().clone(),
                    awaited_action.maybe_origin_metadata().cloned(),
                    awaited_action.start_event_id().map(str::to_string),
                )
            }),
        )
    }

    async fn claim_queued_action(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
    ) -> Result<Option<(Arc<ActionInfo>, Option<OriginMetadata>, Option<String>)>, Error> {
        let Some(subscriber) = self
            .action_db
            .get_by_operation_id(operation_id)
            .await
            .err_tip(|| "In SimpleSchedulerStateManager::claim_queued_action")?
        else {
            return Ok(None);
        };
        match subscriber.borrow().await {
            Ok(awaited_action) if awaited_action.state().stage == ActionStage::Queued => {}
            Ok(_) => return Ok(None),
            Err(err) if err.code == Code::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).err_tip(|| "In SimpleSchedulerStateManager::claim_queued_action");
            }
        }
        match self
            .inner_assign_operation(operation_id, Ok(worker_id), None)
            .await
        {
            Ok(()) => self.executing_action(operation_id, worker_id).await,
            Err(err) if err.code == Code::Aborted => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn executing_by_worker(&self) -> Result<HashMap<WorkerId, Vec<OperationId>>, Error> {
        let stream = self
            .action_db
            .get_range_of_actions(
                SortedAwaitedActionState::Executing,
                Bound::Unbounded,
                Bound::Unbounded,
                true,
            )
            .await
            .err_tip(|| "In SimpleSchedulerStateManager::executing_by_worker")?;
        tokio::pin!(stream);
        let mut by_worker: HashMap<WorkerId, Vec<OperationId>> = HashMap::new();
        while let Some(subscriber) = stream.next().await {
            let awaited_action = match subscriber {
                Ok(subscriber) => subscriber.borrow().await,
                Err(err) => Err(err),
            };
            let awaited_action = match awaited_action {
                Ok(awaited_action) => awaited_action,
                Err(err) if is_lost_record(&err) => continue,
                Err(err) => {
                    return Err(err)
                        .err_tip(|| "In SimpleSchedulerStateManager::executing_by_worker");
                }
            };
            if let (ActionStage::Executing, Some(worker_id)) =
                (&awaited_action.state().stage, awaited_action.worker_id())
            {
                by_worker
                    .entry(worker_id.clone())
                    .or_default()
                    .push(awaited_action.operation_id().clone());
            }
        }
        Ok(by_worker)
    }
}

#[async_trait]
impl<T, I, NowFn> MatchingEngineStateManager for SimpleSchedulerStateManager<T, I, NowFn>
where
    T: AwaitedActionDb,
    I: InstantWrapper,
    NowFn: Fn() -> I + Clone + Send + Unpin + Sync + 'static,
{
    async fn filter_operations<'a>(
        &'a self,
        filter: OperationFilter,
    ) -> Result<ActionStateResultStream<'a>, Error> {
        self.inner_filter_operations(filter, |rx| {
            Box::new(MatchingEngineActionStateResult::new(rx))
        })
        .await
    }

    async fn assign_operation(
        &self,
        operation_id: &OperationId,
        worker_id_or_reason_for_unassign: Result<&WorkerId, Error>,
    ) -> Result<(), Error> {
        self.inner_assign_operation(operation_id, worker_id_or_reason_for_unassign, None)
            .await
    }

    async fn assign_operation_started(
        &self,
        operation_id: &OperationId,
        worker_id: &WorkerId,
        start_event_id: Option<&str>,
    ) -> Result<(), Error> {
        self.inner_assign_operation(operation_id, Ok(worker_id), start_event_id)
            .await
    }

    async fn fail_queued_operation(
        &self,
        operation_id: &OperationId,
        err: Error,
    ) -> Result<bool, Error> {
        self.inner_fail_queued_operation(operation_id, err).await
    }

    async fn withhold_unwatched(&self, operation_id: &OperationId) -> Result<bool, Error> {
        self.inner_withhold_unwatched(operation_id).await
    }
}
