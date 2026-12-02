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

use core::cmp::Reverse;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_lock::Mutex;
use futures::{StreamExt, future};
use lru::LruCache;
use nativelink_config::schedulers::{
    BestFitScore, MemoryEscalationSpec, ReservationHoldSpec, ReservationShape,
    WorkerAllocationStrategy, WorkerOutcomeTripwireSpec,
};
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_metric::{
    MetricFieldData, MetricKind, MetricPublishKnownKindData, MetricsComponent,
    RootMetricsComponent, group,
};
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    Event, OriginEvent, ResponseEvent, event, response_event,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionAttemptEnded, ActionResourceUsage, AttemptEndReason, ResourceOutcome, UpdateForWorker,
    WorkerLoad, update_for_worker,
};
use nativelink_util::action_messages::{
    ActionStage, ActionUniqueQualifier, BOUND_KILL_ERROR_TIP, MISSING_INPUT_ERROR_TIP, OperationId,
    STORE_UNREACHABLE_ERROR_TIP, WorkerId,
};
use nativelink_util::instant_wrapper::sample_steady_clock;
use nativelink_util::leadership::{Leadership, is_not_leader, not_leader};
use nativelink_util::metrics::{
    WorkerDisconnectReason, record_disk_floor_veto, record_dispatch_requeue,
    record_execution_cpu_time, record_execution_peak_memory, record_held_workers,
    record_matching_worker_lock_wait, record_upload_release, record_upload_release_dispatch,
    record_worker_connected, record_worker_disconnected, record_worker_hold,
    record_worker_keepalive, record_worker_keepalive_gap, record_worker_state,
    record_worker_tripwire,
};
use nativelink_util::operation_state_manager::{
    Decline, Escalation, EscalationKind, LossEscalation, UpdateOperationType, WorkerStateManager,
};
use nativelink_util::origin_event::{get_node_id, publish_origin_event};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use nativelink_util::shutdown_guard::ShutdownGuard;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, mpsc};
use tonic::async_trait;
use tracing::{debug, error, info, trace, warn};

/// The memory reservation an action was dispatched with, 0 without one.
fn reservation_of(properties: &PlatformProperties, property: &str) -> u64 {
    match properties.properties.get(property) {
        Some(PlatformPropertyValue::Minimum(kb)) => *kb,
        _ => 0,
    }
}

/// Where a reservation goes next on the escalation ladder.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NextReservation {
    /// No connected worker advertises the property: nothing to grow toward.
    NoCeiling,
    /// The action already reserves the largest worker whole.
    AlreadyWhole { ceiling_kb: u64 },
    /// Nothing to grow from: no reservation and no sample.
    NoBase,
    /// The next reservation, and on the last step the CPU to hold with it.
    Step {
        value: u64,
        cpu: Option<(String, u64)>,
        ceiling_kb: u64,
    },
}

/// The step after `base_kb`: the next ladder class above it, or `percent`
/// of it, capped at the fleet's ceiling; at the ceiling the largest worker
/// is reserved whole, its CPU too. A memory kill and a lost worker
/// (RFC-0018) climb the same ladder through this.
fn next_reservation(
    policy: &MemoryEscalationSpec,
    properties: &PlatformProperties,
    reserved_kb: u64,
    base_kb: u64,
    (fleet_memory_kb, fleet_cpu): (u64, Option<u64>),
) -> NextReservation {
    // `max_kb` caps the fleet's ceiling; it cannot raise it past what a
    // worker declares, or the escalation lands where nothing can run.
    let ceiling_kb = if policy.max_kb > 0 {
        fleet_memory_kb.min(policy.max_kb)
    } else {
        fleet_memory_kb
    };
    if ceiling_kb == 0 {
        return NextReservation::NoCeiling;
    }
    let cpu_held = reservation_of(properties, &policy.cpu_property);
    let whole_worker_cpu = fleet_cpu.filter(|cores| *cores > 0);
    if reserved_kb >= ceiling_kb && whole_worker_cpu.is_none_or(|cores| cpu_held >= cores) {
        return NextReservation::AlreadyWhole { ceiling_kb };
    }
    if base_kb == 0 {
        return NextReservation::NoBase;
    }
    let next = if policy.ladder_kb.is_empty() {
        Some(
            base_kb
                .saturating_mul(policy.percent)
                .checked_div(100)
                .unwrap_or(base_kb)
                .max(base_kb.saturating_add(1)),
        )
    } else {
        policy
            .ladder_kb
            .iter()
            .copied()
            .filter(|kb| *kb > base_kb)
            .min()
    };
    let value = next.map_or(ceiling_kb, |kb| kb.min(ceiling_kb));
    let cpu = if value >= ceiling_kb {
        whole_worker_cpu.map(|cores| (policy.cpu_property.clone(), cores))
    } else {
        None
    };
    NextReservation::Step {
        value,
        cpu,
        ceiling_kb,
    }
}

/// Why an update ends the attempt it is about, and the error behind it;
/// `None` for an update that keeps or completes the attempt.
fn attempt_end_reason(update: &UpdateOperationType) -> Option<(AttemptEndReason, String)> {
    match update {
        UpdateOperationType::UpdateWithDisconnect(_) => {
            Some((AttemptEndReason::WorkerLost, String::new()))
        }
        UpdateOperationType::UpdateWithEscalation(escalation) => Some((
            match escalation.kind {
                EscalationKind::Memory => AttemptEndReason::OutOfMemory,
                EscalationKind::Disk | EscalationKind::DiskAsIs => AttemptEndReason::OutOfDisk,
            },
            escalation.reason.message_string(),
        )),
        UpdateOperationType::UpdateWithDecline(_) => {
            Some((AttemptEndReason::Declined, String::new()))
        }
        UpdateOperationType::UpdateWithError(err) => {
            let reason = match err.code {
                Code::ResourceExhausted => AttemptEndReason::Backpressure,
                // A command past its timeout comes back as a result; an error
                // with this code is the input fetch past max_download_timeout.
                Code::DeadlineExceeded => AttemptEndReason::InputFetchTimeout,
                _ => AttemptEndReason::WorkerError,
            };
            Some((reason, err.message_string()))
        }
        // The worker turns an input missing from the CAS into a result with
        // FAILED_PRECONDITION, which the client answers by uploading it and
        // asking again; a command past its timeout into one with
        // DEADLINE_EXCEEDED.
        UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result)) => {
            match result.error.as_ref() {
                Some(err) if err.code == Code::DeadlineExceeded => {
                    Some((AttemptEndReason::Timeout, err.message_string()))
                }
                Some(err) if err.code == Code::FailedPrecondition => {
                    let message = err.message_string();
                    message
                        .contains(MISSING_INPUT_ERROR_TIP)
                        .then_some((AttemptEndReason::MissingInput, message))
                }
                _ => None,
            }
        }
        UpdateOperationType::UpdateWithActionStage(_)
        | UpdateOperationType::KeepAlive
        | UpdateOperationType::ExecutionComplete { .. } => None,
    }
}

/// Publishes that an attempt ended, as a child of its start event, so the
/// telemetry can say why an action ran more than once. Called once the
/// state manager took the update, so a rejected one reports nothing.
/// Never waited on: this runs under the scheduler's lock, and a full queue
/// must not stall scheduling for a report; a dropped one is counted.
fn publish_attempt_ended(
    tx: Option<&mpsc::Sender<OriginEvent>>,
    action_info: &ActionInfoWithProps,
    worker_id: &WorkerId,
    operation_id: &OperationId,
    reason: AttemptEndReason,
    detail: String,
) {
    let Some(tx) = tx else {
        return;
    };
    let event = Event {
        event: Some(event::Event::Response(ResponseEvent {
            event: Some(response_event::Event::ActionAttemptEnded(
                ActionAttemptEnded {
                    operation_id: operation_id.to_string(),
                    worker_id: worker_id.to_string(),
                    reason: reason.into(),
                    detail,
                },
            )),
        })),
    };
    let origin_event = OriginEvent {
        version: 0,
        event_id: Uuid::now_v6(&get_node_id(Some(&event)))
            .hyphenated()
            .to_string(),
        parent_event_id: action_info
            .scheduler_start_execute_event_id
            .clone()
            .unwrap_or_default(),
        bazel_request_metadata: action_info.origin_metadata.bazel_metadata.clone(),
        identity: action_info.origin_metadata.identity.clone(),
        event: Some(event),
    };
    publish_origin_event(tx, origin_event);
}

/// An operation a lost worker was running, and the update that sends it
/// back to the queue.
struct LostOperation {
    operation_id: OperationId,
    pending: PendingActionInfoData,
    update: UpdateOperationType,
}

/// Sends a lost worker's operations back to the queue, with `detail` as
/// the reason on each attempt's end.
async fn requeue_lost_operations(
    worker_state_manager: &dyn WorkerStateManager,
    attempt_events: Option<&mpsc::Sender<OriginEvent>>,
    worker_id: &WorkerId,
    lost: Vec<LostOperation>,
    detail: &str,
) -> Result<(), Error> {
    let mut result = Ok(());
    for LostOperation {
        operation_id,
        pending,
        update,
    } in lost
    {
        // The worker can still hold an operation the executing sweep
        // already timed out or that finished; that attempt was
        // reported where it ended.
        if matches!(
            worker_state_manager
                .is_executing_on_worker(&operation_id, worker_id)
                .await,
            Ok(false)
        ) {
            continue;
        }
        let update_res = worker_state_manager
            .update_operation(&operation_id, worker_id, update)
            .await;
        // One stopped past the executing ceiling ended as a timeout;
        // its worker's removal for leaving the kill unanswered only
        // let it go back to the queue. Any other operation the
        // worker was told to kill was given up on already.
        let ended = match (pending.overdue_cause, pending.kill_requested_at) {
            (Some(cause), Some(_)) => Some((AttemptEndReason::Timeout, cause)),
            (_, None) => Some((AttemptEndReason::WorkerLost, detail.to_string())),
            (None, Some(_)) => None,
        };
        if let (Ok(()), Some((reason, detail))) = (&update_res, ended) {
            publish_attempt_ended(
                attempt_events,
                &pending.action_info,
                worker_id,
                &operation_id,
                reason,
                detail,
            );
        }
        result = result.merge(update_res);
    }
    result
}

/// A worker that keeps its actions running and lost its connection: out of
/// the pool, its operations still executing, until it reconnects under the
/// same id or `until` passes.
#[derive(Debug)]
struct Detached {
    worker: Worker,
    /// When its operations are requeued, on the clock the timeout sweep is
    /// given.
    until: WorkerTimestamp,
    /// The fleet's ceiling with this worker still in it, which a requeue
    /// of its operations escalates against.
    fleet: Option<(u64, Option<u64>)>,
}

/// How much longer than the worker timeout a worker that named itself has
/// to acknowledge a dispatch: its keepalive outlasts a stall of its main
/// runtime of up to a minute, and its acknowledgement does not.
const ACK_STALL_GRACE: Duration = Duration::from_mins(1);

/// How many store reads check a reconnecting worker's operations at once.
const MAX_CONCURRENT_ADOPTION_CHECKS: usize = 32;

/// How long one listing of the executing operations answers reconnecting
/// workers: a scheduler restart has every worker reconnect at once, and
/// each would otherwise list them all.
const EXECUTING_LISTING_MAX_AGE_S: u64 = 5;

type ExecutingByWorker = HashMap<WorkerId, Vec<OperationId>>;

/// How many refused results `LostResults` keeps; past it the oldest goes, and
/// its requeue is not reported.
const MAX_LOST_RESULTS: usize = 4096;

/// A result the state manager refused: the worker that sent it, its
/// attempt's start, and the result.
#[derive(Debug)]
struct LostResult {
    worker_id: WorkerId,
    action_info: ActionInfoWithProps,
    stage: ActionStage,
}

/// Results the state manager refused, oldest first, so a store that refuses
/// everything cannot grow it without bound. The executing sweep writes each
/// once the store takes writes again; one pushed out by the bound is
/// requeued instead, as before results were kept.
///
/// A result belongs to one attempt, on the worker that sent it. It is only
/// handed back for that worker, and it is dropped when the operation is
/// dispatched again, so it never completes a later attempt.
#[derive(Debug, Default)]
struct LostResults {
    by_operation: HashMap<OperationId, LostResult>,
    order: VecDeque<OperationId>,
}

impl LostResults {
    fn insert(
        &mut self,
        operation_id: OperationId,
        worker_id: WorkerId,
        action_info: ActionInfoWithProps,
        stage: ActionStage,
    ) {
        let lost = LostResult {
            worker_id,
            action_info,
            stage,
        };
        if self
            .by_operation
            .insert(operation_id.clone(), lost)
            .is_none()
        {
            self.order.push_back(operation_id);
        }
        while self.order.len() > MAX_LOST_RESULTS {
            if let Some(oldest) = self.order.pop_front() {
                self.by_operation.remove(&oldest);
            }
        }
    }

    /// The result `worker_id` sent for `operation_id`, if one is held.
    fn stage(&self, worker_id: &WorkerId, operation_id: &OperationId) -> Option<&ActionStage> {
        self.by_operation
            .get(operation_id)
            .filter(|lost| lost.worker_id == *worker_id)
            .map(|lost| &lost.stage)
    }

    /// Removes and returns the result `worker_id` sent for `operation_id`.
    fn take(
        &mut self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Option<(ActionInfoWithProps, ActionStage)> {
        self.stage(worker_id, operation_id)?;
        self.forget(operation_id)
            .map(|lost| (lost.action_info, lost.stage))
    }

    /// Removes whatever is held for `operation_id`, whoever sent it.
    fn forget(&mut self, operation_id: &OperationId) -> Option<LostResult> {
        let lost = self.by_operation.remove(operation_id)?;
        self.order.retain(|id| id != operation_id);
        Some(lost)
    }
}

/// How many state-manager lookups `kill_revoked_operations` has in flight
/// at once while checking which running operations were revoked.
const MAX_CONCURRENT_REVOKED_CHECKS: usize = 32;

/// How many of the action's `priority` properties the worker carries with
/// the same value. A priority property never restricts placement; it says
/// where the action would rather be.
fn priority_matches(action: &PlatformProperties, worker: &Worker) -> usize {
    action
        .properties
        .iter()
        .filter(|(name, value)| {
            matches!(value, PlatformPropertyValue::Priority(_))
                && worker.platform_properties.properties.get(*name) == Some(*value)
        })
        .count()
}

/// How much of the worker's advertised capacity would be left after this
/// action, summed over the action's `minimum` properties, in thousandths.
/// Lower is a tighter fit. An action with no numbers fits every worker
/// equally, and a dimension the worker does not advertise is ignored.
fn fit_leftover_permille(action: &PlatformProperties, worker: &Worker) -> u64 {
    let mut leftover = 0u64;
    for (name, value) in &action.properties {
        let PlatformPropertyValue::Minimum(needed) = value else {
            continue;
        };
        let (
            Some(PlatformPropertyValue::Minimum(available)),
            Some(PlatformPropertyValue::Minimum(total)),
        ) = (
            worker.platform_properties.properties.get(name),
            worker.total_platform_properties.properties.get(name),
        )
        else {
            continue;
        };
        if *total == 0 {
            continue;
        }
        let remaining = available.saturating_sub(*needed);
        leftover += remaining.saturating_mul(1000) / total;
    }
    leftover
}

/// How closely the action's shape matches what the worker has left, in
/// millionths: the cosine of the two vectors over the action's `minimum`
/// properties the worker advertises, each a share of the worker's total.
/// 0 when either vector is empty.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a ranking: shares of a worker's totals need no exact integers"
)]
fn shape_fit_millionths(action: &PlatformProperties, worker: &Worker) -> u64 {
    let (mut dot, mut need, mut left) = (0f64, 0f64, 0f64);
    for (name, value) in &action.properties {
        let PlatformPropertyValue::Minimum(needed) = value else {
            continue;
        };
        let (
            Some(PlatformPropertyValue::Minimum(available)),
            Some(PlatformPropertyValue::Minimum(total)),
        ) = (
            worker.platform_properties.properties.get(name),
            worker.total_platform_properties.properties.get(name),
        )
        else {
            continue;
        };
        if *total == 0 {
            continue;
        }
        let (needed, available) = (
            *needed as f64 / *total as f64,
            *available as f64 / *total as f64,
        );
        dot = needed.mul_add(available, dot);
        need = needed.mul_add(needed, need);
        left = available.mul_add(available, left);
    }
    if need == 0.0 || left == 0.0 {
        return 0;
    }
    (dot / (need.sqrt() * left.sqrt()) * 1e6) as u64
}

/// Whether best fit ranks by shape where sizing goes by dimension and the
/// configuration leaves `best_fit_score` unset: set from the simulator's
/// comparison of the two rules.
pub const SHAPE_FIT_UNDER_DIMENSION: bool = false;

/// How many property shapes `static_verdicts` holds before it is emptied.
const MAX_STATIC_VERDICTS: usize = 4096;

/// No action goes to a worker reporting less free disk than this, in KiB.
const DISK_FLOOR_KB: u64 = 1 << 20;

use uuid::Uuid;

/// Metrics for tracking scheduler performance.
#[derive(Debug, Default)]
pub struct SchedulerMetrics {
    /// Total number of worker additions.
    pub workers_added: AtomicU64,
    /// Total number of worker removals.
    pub workers_removed: AtomicU64,
    /// Total number of `find_worker_for_action` calls.
    pub find_worker_calls: AtomicU64,
    /// Total number of successful worker matches.
    pub find_worker_hits: AtomicU64,
    /// Total number of failed worker matches (no worker found).
    pub find_worker_misses: AtomicU64,
    /// Total time spent in `find_worker_for_action` (nanoseconds).
    pub find_worker_time_ns: AtomicU64,
    /// Total number of workers iterated during find operations.
    pub workers_iterated: AtomicU64,
    /// Total number of action dispatches.
    pub actions_dispatched: AtomicU64,
    /// Total number of keep-alive updates.
    pub keep_alive_updates: AtomicU64,
    /// Total number of worker timeouts.
    pub worker_timeouts: AtomicU64,
    /// Dispatches the worker declined, requeued untried.
    pub dispatches_declined: AtomicU64,
    /// Dispatches that found the worker's channel full, requeued untried.
    pub dispatch_channel_full: AtomicU64,
    /// Dispatches requeued because the worker never acknowledged them.
    pub dispatches_unacknowledged: AtomicU64,
}

use crate::admin::{DRAIN_WAIT, DrainedRegistration, Registration};
use crate::fleet_census::FleetCensus;
use crate::journal::{deferring, deferring_durability};
use crate::leader_lease::LeaseTiming;
use crate::liveness::{BACKSTOP_SLACK, Due, LivenessWheel};
use crate::match_outcome::{MatchOutcome, PropertyShape, UnsatisfiableReason};
use crate::platform_property_manager::PlatformPropertyManager;
use crate::pod_facts::{Drain, DrainSource, PodFacts, pod_of};
use crate::resource_sketch::{Observation, ResourceSketch, SketchKey};
use crate::simple_scheduler_state_manager::OnWorker;
use crate::worker::{
    ADOPTION_WINDOW, ActionInfoWithProps, PendingActionInfoData, TripwireState, Worker,
    WorkerIdChosenBy, WorkerTimestamp, WorkerUpdate,
};
use crate::worker_capability_index::WorkerCapabilityIndex;
use crate::worker_registry::SharedWorkerRegistry;
use crate::worker_scheduler::{WorkerScheduler, WorkerSummary};

#[derive(Debug)]
struct Workers(LruCache<WorkerId, Worker>);

impl Deref for Workers {
    type Target = LruCache<WorkerId, Worker>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Workers {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

// Note: This could not be a derive macro because this derive-macro
// does not support LruCache and nameless field structs.
impl MetricsComponent for Workers {
    fn publish(
        &self,
        _kind: MetricKind,
        _field_metadata: MetricFieldData,
    ) -> Result<MetricPublishKnownKindData, nativelink_metric::Error> {
        let _enter = group!("workers").entered();
        for (worker_id, worker) in self.iter() {
            let _enter = group!(worker_id).entered();
            worker.publish(MetricKind::Component, MetricFieldData::default())?;
        }
        Ok(MetricPublishKnownKindData::Component)
    }
}

/// A worker kept for one queued action that found no room anywhere.
#[derive(Debug, Clone)]
struct Hold {
    /// The action the worker is kept for.
    action: ActionUniqueQualifier,
    /// When the hold is given up.
    until: SystemTime,
    /// The last matching pass that read the action, by `pass_generation`.
    /// A pass that read the whole queue without meeting it means the
    /// action is gone, and so is the reason to hold.
    seen_in: u64,
    /// Whether the action is on its way to a worker, which took it off the
    /// queue: the passes meanwhile do not meet it, and the hold waits for
    /// the worker to take it or send it back.
    dispatched: bool,
}

/// An action whose hold expired: it is not held for again until `until`.
#[derive(Debug, Clone)]
struct HoldCooldown {
    until: SystemTime,
    /// Expiries in a row on a worker that was idle, each doubling the
    /// cooldown, up to `MAX_IDLE_EXPIRY_DOUBLINGS`.
    idle_expiries: u32,
    /// The last matching pass that read the action; see `Hold::seen_in`.
    seen_in: u64,
}

/// The longest a hold lasts whatever `max_hold_s` says, so that the time
/// it ends at can always be computed.
const HOLD_CEILING_S: u64 = 7 * 24 * 60 * 60;

/// How many times in a row an expiry on an idle worker doubles the wait
/// before the action is held for again: sixteen times `max_hold_s` at most.
const MAX_IDLE_EXPIRY_DOUBLINGS: u32 = 4;

fn hold_duration(spec: ReservationHoldSpec) -> Duration {
    Duration::from_secs(spec.max_hold_s.min(HOLD_CEILING_S))
}

/// A queued action a matching pass asks a worker for: which action, so a
/// worker held for it recognises it, and since when it has waited, for
/// whether to hold a worker for it.
/// The platform property a worker advertises its node under (the chart's
/// `advertiseNodeName`). A retry keeps off every worker on the node a
/// failed attempt ran on, where the workers say which that is: a bad host
/// takes every worker on it down with it.
pub const NODE_NAME_PROPERTY: &str = "node_name";

/// The node a worker says it is on, if it says.
fn node_name_of(worker: &Worker) -> Option<&str> {
    match worker
        .total_platform_properties
        .properties
        .get(NODE_NAME_PROPERTY)?
    {
        PlatformPropertyValue::Exact(node)
        | PlatformPropertyValue::Priority(node)
        | PlatformPropertyValue::Ignore(node)
        | PlatformPropertyValue::Unknown(node) => Some(node.as_str()),
        PlatformPropertyValue::Minimum(_) => None,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct QueuedAction<'a> {
    pub unique_qualifier: &'a ActionUniqueQualifier,
    pub insert_timestamp: SystemTime,
    /// With `insert_timestamp`, its place in the queue.
    pub priority: i32,
    /// Workers this action failed or timed out on: any other worker that
    /// can run it is preferred, and these only when none other has taken
    /// it within `AVOID_FALLBACK_AFTER` of its last requeue.
    pub avoid: &'a [WorkerId],
    /// The nodes of those workers, as the record remembers them: the
    /// worker itself may be gone.
    pub avoid_nodes: &'a [String],
    /// When the action was last queued, from its state.
    pub queued_since: SystemTime,
}

/// What a requeued action asks the matcher to keep off: the workers it
/// failed on, their nodes, and whether the wait for another taker is over.
#[derive(Debug, Clone, Copy)]
pub struct Avoidance<'a> {
    pub workers: &'a [WorkerId],
    pub nodes: &'a [String],
    /// The action has waited `AVOID_FALLBACK_AFTER` since its requeue with
    /// no other taker, so the avoided workers may have it.
    pub fallback_ok: bool,
}

impl Avoidance<'_> {
    const NONE: Avoidance<'static> = Avoidance {
        workers: &[],
        nodes: &[],
        fallback_ok: true,
    };

    const fn is_empty(&self) -> bool {
        self.workers.is_empty() && self.nodes.is_empty()
    }
}

/// The fewest workers the outcome tripwire may have drained at once,
/// whatever `max_drained_percent` of the workers comes to. A fleet of a
/// handful of workers would otherwise round a node's pair down to one.
pub const TRIPWIRE_DRAIN_FLOOR: usize = 2;

/// How long a requeued action waits for a worker it did not fail on before
/// the ones it did fail on may take it: only after this long with no other
/// taker (a lone worker, a fleet whose only room is the bad node) does any
/// worker do.
pub const AVOID_FALLBACK_AFTER: Duration = Duration::from_secs(30);

/// The properties an action's processes hold, given back when the worker
/// shows they have all ended: memory under `live_memory_veto`, and CPU by
/// the name the scheduler already reads it by, else the name workers
/// default to. Disk is not among them. `None` without the veto: placement
/// must see the worker's live free memory, which counts the upload's own
/// memory that the held reservation used to absorb.
fn released_at_exit<'a>(
    live_memory_veto: &'a Option<String>,
    memory_escalation: &'a Option<MemoryEscalationSpec>,
) -> Option<[&'a str; 2]> {
    let memory = live_memory_veto.as_deref()?;
    let cpu = memory_escalation
        .as_ref()
        .map_or("cpu_count", |policy| policy.cpu_property.as_str());
    Some([memory, cpu])
}

/// How many of `worker`'s running actions have to finish, the largest
/// reservations first, before `platform_properties` fits it: the most any
/// one `Minimum` it asks needs. `usize::MAX` when all of them would not do.
fn completions_to_fit(platform_properties: &PlatformProperties, worker: &Worker) -> usize {
    platform_properties
        .properties
        .iter()
        .map(|(name, value)| {
            let PlatformPropertyValue::Minimum(needed) = value else {
                return 0;
            };
            let mut room = match worker.platform_properties.properties.get(name) {
                Some(PlatformPropertyValue::Minimum(left)) => *left,
                _ => 0,
            };
            let mut reserved: Vec<u64> = worker
                .running_action_infos
                .values()
                .filter_map(|pending| match pending.holds(name) {
                    Some(PlatformPropertyValue::Minimum(reserved)) => Some(*reserved),
                    _ => None,
                })
                .collect();
            reserved.sort_unstable_by(|a, b| b.cmp(a));
            let mut finished = 0;
            for reserved in reserved {
                if room >= *needed {
                    break;
                }
                room = room.saturating_add(reserved);
                finished += 1;
            }
            if room >= *needed {
                finished
            } else {
                usize::MAX
            }
        })
        .max()
        .unwrap_or(0)
}

/// Whether `worker` runs an action that is behind `asking` in the queue
/// (lower priority, or the same and queued later) and was sent there while
/// `asking` waited: work placed before it was queued again took no room
/// from it.
fn runs_an_action_behind(worker: &Worker, asking: QueuedAction<'_>) -> bool {
    let waiting_since_s = asking
        .queued_since
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    worker.running_action_infos.values().any(|pending| {
        let running = &pending.action_info.inner;
        pending.dispatched_at >= waiting_since_s
            && (running.priority < asking.priority
                || (running.priority == asking.priority
                    && running.insert_timestamp > asking.insert_timestamp))
    })
}

fn as_strings(properties: &PlatformProperties) -> HashMap<String, String> {
    properties
        .properties
        .iter()
        .map(|(name, value)| {
            let value = match value {
                PlatformPropertyValue::Minimum(v) => v.to_string(),
                PlatformPropertyValue::Exact(v)
                | PlatformPropertyValue::Priority(v)
                | PlatformPropertyValue::Ignore(v)
                | PlatformPropertyValue::Unknown(v) => v.clone(),
            };
            (name.clone(), value)
        })
        .collect()
}

/// A worker as the admin API lists it.
fn summary_of(worker: &Worker) -> WorkerSummary {
    WorkerSummary {
        id: worker.id.to_string(),
        running_actions: u32::try_from(worker.running_action_infos.len()).unwrap_or(u32::MAX),
        max_inflight_tasks: worker.max_inflight_tasks,
        is_paused: worker.is_paused,
        is_draining: worker.is_draining,
        last_update_timestamp: worker.last_update_timestamp,
        platform_properties: as_strings(&worker.total_platform_properties),
        available_platform_properties: as_strings(&worker.platform_properties),
        free_memory_kb: worker.last_load.map(|load| load.free_memory_kb),
    }
}

/// A collection of workers that are available to run tasks.
#[derive(MetricsComponent)]
struct ApiWorkerSchedulerImpl {
    /// A `LruCache` of workers available based on `allocation_strategy`.
    #[metric(group = "workers")]
    workers: Workers,

    /// The worker state manager.
    #[metric(group = "worker_state_manager")]
    worker_state_manager: Arc<dyn WorkerStateManager>,
    /// The allocation strategy for workers.
    allocation_strategy: WorkerAllocationStrategy,
    /// The `minimum` property compared against each worker's reported free
    /// memory before placement; unset means no veto.
    live_memory_veto: Option<String>,
    /// The `minimum` property compared against each worker's reported free
    /// disk before placement; unset means no veto.
    live_disk_veto: Option<String>,
    /// How a memory kill is turned into a retry with a larger reservation;
    /// unset means the kill fails the action.
    memory_escalation: Option<MemoryEscalationSpec>,
    /// How a queued action that keeps finding no room gets a worker held
    /// for it; unset means never.
    reservation_hold: Option<ReservationHoldSpec>,
    /// When a worker's own attempt outcomes drain it; unset means never.
    outcome_tripwire: Option<WorkerOutcomeTripwireSpec>,
    /// Where attempt-ended origin events go; unset publishes none.
    attempt_events: Option<mpsc::Sender<OriginEvent>>,
    /// Attempts whose result the state manager refused, by operation, for
    /// the executing sweep to report when it requeues them.
    lost_results: LostResults,
    /// Workers held for one queued action each, by worker, and the same
    /// holds by action. A held worker is offered nothing but its action.
    holds: HashMap<WorkerId, Hold>,
    holds_by_action: HashMap<ActionUniqueQualifier, WorkerId>,
    /// Actions whose hold expired, and until when they are not held for
    /// again, so one that never fits does not keep a worker idle in turns;
    /// and ones whose hold ended on an idle decline, held again at once.
    hold_cooldowns: HashMap<ActionUniqueQualifier, HoldCooldown>,
    /// Counts matching passes, so a hold can record the last pass that
    /// met its action; see `Hold::seen_in`.
    pass_generation: u64,
    /// A channel to notify the matching engine that the worker pool has changed.
    worker_change_notify: Arc<Notify>,
    /// Bumped with every notification, under the same lock as placement, so
    /// a matching pass can tell that room opened while it was walking the
    /// queue and offer that room to the oldest waiting action first.
    capacity_generation: Arc<AtomicU64>,
    /// Worker registry for tracking worker liveness.
    worker_registry: SharedWorkerRegistry,

    /// Workers that lost their connection and may reconnect with what they
    /// run; see `Detached`.
    detached: HashMap<WorkerId, Detached>,
    /// What is kept per worker pod; its lock is taken inside this one.
    pod_facts: Arc<PodFacts>,
    /// How long a detached worker has, from when it was last heard from:
    /// the window it was told, and two worker timeouts. A worker notices a
    /// silent connection a worker timeout after it last heard from here,
    /// and it last heard from here at most one keepalive of its own after
    /// this scheduler last heard from it, which is under a worker timeout;
    /// so it stops what it kept before its operations are requeued.
    detach_for_s: u64,
    /// The silence a named worker is told to take for a lost connection;
    /// see `ApiWorkerScheduler::send_keepalives`.
    silence_timeout_s: u64,
    /// How long a kill may go unanswered; its deadline is armed with it.
    unacknowledged_kill_timeout_s: u64,
    /// The scheduler's timer wheel, once it has one: a worker's lease, its
    /// hold and every kill it is sent are armed there.
    liveness: Arc<OnceLock<Arc<LivenessWheel>>>,

    /// Whether the worker scheduler is shutting down.
    shutting_down: bool,

    /// Index for fast worker capability lookup.
    /// Used to accelerate `find_worker_for_action` by filtering candidates
    /// based on properties before doing linear scan.
    capability_index: WorkerCapabilityIndex,

    /// Incremented when the set of distinct worker shapes changes, here or
    /// on a peer. A worker joining or leaving with a shape the fleet already
    /// has does not count: the unsatisfiable tracker keys its clock on this,
    /// and a pool that scales up and down with identical workers used to
    /// reset that clock every time, so an action no shape could ever run
    /// waited forever behind a fleet that never stopped moving.
    fleet_generation: u64,
    /// The distinct shapes behind `fleet_generation`, local and peer.
    fleet_shape_set: BTreeSet<PropertyShape>,

    /// Whether an action with a given property shape could run on some
    /// connected worker, or a shape in the census, when idle. This depends
    /// only on what workers registered with, so it holds until the fleet or
    /// the census changes, at which point the map is emptied.
    static_verdicts: HashMap<PropertyShape, StaticVerdict>,

    /// The shapes of worker this scheduler has had.
    census: Arc<FleetCensus>,
    /// The census generation `static_verdicts` was judged against.
    census_generation: u64,

    /// Whether the last memory escalation also reserves the largest
    /// worker's whole CPU. Not when sizing goes by dimension: every action
    /// carries a memory reservation there, so the whole memory alone keeps
    /// it alone on the worker.
    escalate_cpu: bool,

    /// Whether best fit ranks by shape before leftover; see `BestFitScore`.
    shape_fit: bool,
}

/// Whether an action could run on an idle worker, and if not, why.
#[derive(Debug, Clone)]
enum StaticVerdict {
    /// A connected worker could run it.
    Runs,
    /// Only a shape in the census could: it waits for one.
    Remembered,
    /// Nothing the fleet has had could.
    Unsatisfiable(Arc<UnsatisfiableReason>),
}

impl core::fmt::Debug for ApiWorkerSchedulerImpl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ApiWorkerSchedulerImpl")
            .field("workers", &self.workers)
            .field("allocation_strategy", &self.allocation_strategy)
            .field("worker_change_notify", &self.worker_change_notify)
            .field(
                "capability_index_size",
                &self.capability_index.worker_count(),
            )
            .field("worker_registry", &self.worker_registry)
            .finish_non_exhaustive()
    }
}

impl ApiWorkerSchedulerImpl {
    /// Refreshes the lifetime of the worker with the given timestamp.
    ///
    /// Instead of sending N keepalive messages (one per operation),
    /// we now send a single worker heartbeat. The worker registry tracks worker liveness,
    /// and timeout detection checks the worker's `last_seen` instead of per-operation timestamps.
    ///
    /// Note: This only updates the local worker state. The worker registry is updated
    /// separately after releasing the inner lock to reduce contention.
    fn refresh_lifetime(
        &mut self,
        worker_id: &WorkerId,
        timestamp: WorkerTimestamp,
        load: Option<WorkerLoad>,
        keepalive: bool,
    ) -> Result<(), Error> {
        let worker = self.workers.0.peek_mut(worker_id).ok_or_else(|| {
            make_input_err!(
                "Worker not found in worker map in refresh_lifetime() {}",
                worker_id
            )
        })?;
        // The scheduler's wall clock can step backwards (NTP, VM time
        // sync). The worker is no less alive for it, so a stale-looking
        // timestamp keeps the newer one instead of failing: an error here
        // propagates up through `touch_liveness` and would discard the
        // message that proved liveness — including a finished
        // `ExecuteResult`, stranding the operation in `Executing`.
        if worker.last_update_timestamp > timestamp {
            warn!(
                %worker_id,
                last_update_timestamp = worker.last_update_timestamp,
                timestamp,
                "Scheduler clock stepped backwards; keeping newer liveness timestamp",
            );
        }
        record_worker_keepalive_gap(timestamp.saturating_sub(worker.last_update_timestamp));
        worker.last_update_timestamp = worker.last_update_timestamp.max(timestamp);
        // Any other message (an acknowledgement, a decline, an execute
        // result) proves the worker is alive and nothing more. A decline in
        // particular is not the worker saying it is ready to be asked
        // again, so the pause it took stands until a real keepalive.
        if !keepalive {
            return Ok(());
        }
        // A keepalive without a load (an older worker) leaves the last
        // report in place. A report with
        // more room than the last one can make a vetoed action eligible
        // again; less room never does.
        let more_room = load.is_some_and(|load| {
            let more = worker.last_load.as_ref().is_none_or(|last| {
                load.free_memory_kb > last.free_memory_kb || load.free_disk_kb > last.free_disk_kb
            });
            worker.last_load = Some(load);
            // The report counts everything sent before it.
            worker.disk_since_load_kb = 0;
            more
        });
        // A keepalive is the worker saying it is ready to be asked again,
        // so a pause from backpressure lasts one keepalive interval. A
        // pause taken for a decline for load is the exception: it waits
        // for a keepalive whose free memory, read above, covers what the
        // declined action wanted. A worker that reports no load is taken
        // at its word. So is a worker that admits when idle and holds
        // nothing here: it declined while something of its own was still
        // finishing, and once idle it admits whatever it is offered, so
        // waiting for free memory it may never report would strand it.
        let idle_and_admitting = worker.admits_when_idle && worker.running_action_infos.is_empty();
        let load_fits = idle_and_admitting
            || match (worker.pause_needs_kb, worker.last_load) {
                (Some(needs_kb), Some(load)) => load.free_memory_kb >= needs_kb,
                _ => true,
            };
        // A keepalive reporting room for what the worker declined while
        // idle makes that size worth offering it again.
        let idle_decline_lifted = match (worker.idle_declined_kb, load) {
            (Some(declined_kb), Some(load)) => load.free_memory_kb >= declined_kb,
            _ => false,
        };
        if idle_decline_lifted {
            worker.idle_declined_kb = None;
        }
        let resumed = worker.is_paused && load_fits;
        if resumed {
            worker.is_paused = false;
            worker.pause_needs_kb = None;
            record_worker_state("paused", false);
        }
        // Either is room the fleet did not have a moment ago, so the
        // capacity generation moves and the matcher is woken, together:
        // a pass in flight offers the room to its parked actions first,
        // and a pass not in flight starts. `capacity_changed` by hand,
        // since `worker` still borrows the map.
        if resumed || more_room || idle_decline_lifted {
            self.capacity_generation.fetch_add(1, Ordering::Relaxed);
            self.worker_change_notify.notify_one();
        }

        trace!(
            ?worker_id,
            running_operations = worker.running_action_infos.len(),
            "Worker keepalive received"
        );
        record_worker_keepalive();

        Ok(())
    }

    /// Puts `key` on the scheduler's timer wheel at `at`, a worker timestamp.
    fn arm(&self, key: Due, at: WorkerTimestamp) {
        if let Some(liveness) = self.liveness.get() {
            liveness.arm(key, UNIX_EPOCH + Duration::from_secs(at));
        }
    }

    /// Adds a worker to the pool.
    /// Note: This function will not do any task matching.
    fn add_worker(&mut self, mut worker: Worker) -> Result<(), Error> {
        let worker_id = worker.id.clone();
        let platform_properties = worker.platform_properties.clone();
        // Before it is in the pool: a registration of a drained pod, a
        // container restarted mid-drain included, is never matchable.
        let connected_at = UNIX_EPOCH + Duration::from_secs(worker.last_update_timestamp);
        if let Some(drain) = self.pod_facts.registered(&worker_id.0, connected_at) {
            worker.is_draining = true;
            worker.drain = Some(drain);
            record_worker_state("draining", true);
        }
        self.census.join(
            &worker_id,
            &worker.total_platform_properties,
            worker.last_update_timestamp.saturating_mul(1000),
        );
        self.arm(
            Due::Lease(worker_id.clone()),
            worker
                .last_update_timestamp
                .saturating_add(self.silence_timeout_s),
        );
        // A replacement is one out and one in, so the gauge only moves for a
        // genuinely new worker.
        let replaced = self.workers.put(worker_id.clone(), worker);
        if replaced.is_some() {
            self.pod_facts
                .unregistered(&worker_id.0, connected_at, false);
        }

        // Add to capability index for fast matching
        self.capability_index
            .add_worker(&worker_id, &platform_properties);
        self.fleet_changed();

        // Worker is not cloneable, and we do not want to send the initial connection results until
        // we have added it to the map, or we might get some strange race conditions due to the way
        // the multi-threaded runtime works.
        let worker = self.workers.peek_mut(&worker_id).unwrap();
        let res = worker
            .send_initial_connection_result(
                self.live_memory_veto.as_deref(),
                self.live_disk_veto.as_deref(),
                self.silence_timeout_s,
            )
            .err_tip(|| "Failed to send initial connection result to worker");
        if let Err(err) = &res {
            error!(
                ?worker_id,
                ?err,
                "Worker connection appears to have been closed while adding to pool"
            );
        }
        if let Some(replaced) = &replaced {
            if replaced.is_draining {
                record_worker_state("draining", false);
            }
            if replaced.is_paused {
                record_worker_state("paused", false);
            }
        } else {
            record_worker_connected();
        }
        self.capacity_changed();
        res
    }

    /// Removes worker from pool.
    /// Note: The caller is responsible for any rescheduling of any tasks that might be
    /// running.
    fn remove_worker(&mut self, worker_id: &WorkerId) -> Option<Worker> {
        self.end_hold(worker_id, "released");
        // Remove from capability index
        self.capability_index.remove_worker(worker_id);
        // Pop before recomputing the shapes, or the departing worker still
        // counts and a cached verdict that only it satisfied survives it.
        let result = self.workers.pop(worker_id);
        if let Some(worker) = &result {
            self.pod_facts.unregistered(
                &worker_id.0,
                UNIX_EPOCH + Duration::from_secs(worker.last_update_timestamp),
                worker.has_actions(),
            );
        }
        self.fleet_changed();

        self.capacity_changed();
        result
    }

    fn fleet_changed(&mut self) {
        let shapes: BTreeSet<PropertyShape> = self
            .workers
            .iter()
            .map(|(_, w)| PropertyShape::from(&w.total_platform_properties))
            .collect();
        if shapes == self.fleet_shape_set {
            return;
        }
        self.fleet_shape_set = shapes;
        self.fleet_generation += 1;
        self.static_verdicts.clear();
    }

    /// Something about the fleet's room to run actions changed: a worker
    /// joined, left, paused, resumed, drained or finished an action.
    fn capacity_changed(&self) {
        self.capacity_generation.fetch_add(1, Ordering::Relaxed);
        self.worker_change_notify.notify_one();
    }

    /// Drains the worker, `drain` saying who and since when, or lifts its
    /// drain with `None`. A worker already draining keeps its first drain,
    /// unless the new one is its own.
    fn set_drain_worker(
        &mut self,
        worker_id: &WorkerId,
        drain: Option<Drain>,
    ) -> Result<(), Error> {
        let is_draining = drain.is_some();
        let worker = self
            .workers
            .get_mut(worker_id)
            .err_tip(|| format!("Worker {worker_id} doesn't exist in the pool"))?;
        if worker.is_draining != is_draining {
            record_worker_state("draining", is_draining);
        }
        worker.is_draining = is_draining;
        // A worker's own drain replaces any other: it is going away, and no
        // undrain of its pod may give it work again.
        worker.drain = match drain {
            Some(own) if own.source == DrainSource::Worker => Some(own),
            Some(_) => worker.drain.or(drain),
            None => None,
        };
        if !is_draining {
            // An operator lifting a tripped worker's drain gives it a clean
            // slate; the tripwire judges it afresh.
            worker.tripwire = TripwireState::Clear;
            worker.recent_outcomes.clear();
        }
        if is_draining {
            // A draining worker takes nothing, its holder included.
            self.end_hold(worker_id, "released");
        }
        self.capacity_changed();
        Ok(())
    }

    /// A drain by `source` from the worker's last word on: the scheduler's
    /// clock as it last heard from it.
    fn drain_now(&self, worker_id: &WorkerId, source: DrainSource) -> Drain {
        Drain {
            since_ms: self.workers.peek(worker_id).map_or(0, |worker| {
                worker.last_update_timestamp.saturating_mul(1000)
            }),
            source,
        }
    }

    /// Records how an attempt on `worker_id` ended, `true` for a failure,
    /// and drains the worker when its recent attempts say so (the outcome
    /// tripwire): its last `min_failures` attempts all failed, or at least
    /// `min_failures` failures among the last `window` attempts that are at
    /// least `failure_percent` of them. At most
    /// `max_drained_percent` of the connected workers, and at least
    /// `TRIPWIRE_DRAIN_FLOOR`, are drained this way at once; past that the
    /// worker is left alone and the hold is logged once.
    fn note_worker_outcome(&mut self, worker_id: &WorkerId, failed: bool) {
        let Some(spec) = self.outcome_tripwire else {
            return;
        };
        let connected = self.workers.len();
        let drained = self
            .workers
            .iter()
            .filter(|(_, w)| w.tripwire == TripwireState::Tripped && w.is_draining)
            .count();
        let Some(worker) = self.workers.peek_mut(worker_id) else {
            return;
        };
        if worker.is_draining {
            return;
        }
        worker.recent_outcomes.push_back(failed);
        while worker.recent_outcomes.len() > spec.window {
            worker.recent_outcomes.pop_front();
        }
        let judged = worker.recent_outcomes.len();
        let failures = worker.recent_outcomes.iter().filter(|f| **f).count();
        // A run of failures trips on its own: a worker that was healthy and
        // went bad carries a window of successes that would otherwise hide
        // the turn until half of it had failed.
        let in_a_row = worker
            .recent_outcomes
            .iter()
            .rev()
            .take_while(|failed| **failed)
            .count();
        let trips = in_a_row >= spec.min_failures
            || (failures >= spec.min_failures && failures * 100 >= spec.failure_percent * judged);
        if !trips {
            return;
        }
        let allowed = (connected * spec.max_drained_percent / 100).max(TRIPWIRE_DRAIN_FLOOR);
        if drained >= allowed {
            if worker.tripwire != TripwireState::Held {
                worker.tripwire = TripwireState::Held;
                warn!(
                    %worker_id,
                    failures,
                    judged,
                    drained,
                    allowed,
                    "Outcome tripwire held: as many workers are already drained as it may drain at once"
                );
                record_worker_tripwire("held");
            }
            return;
        }
        worker.tripwire = TripwireState::Tripped;
        warn!(
            %worker_id,
            failures,
            judged,
            "Worker drained by the outcome tripwire: its recent attempts failed"
        );
        record_worker_tripwire("drained");
        let drain = self.drain_now(worker_id, DrainSource::Scheduler);
        if let Err(err) = self.set_drain_worker(worker_id, Some(drain)) {
            error!(%worker_id, ?err, "Failed to drain the worker the outcome tripwire judged");
        }
    }

    /// Ends the hold on `worker_id`, if any, for `outcome`. The worker is
    /// room the fleet did not have a moment ago, so the matcher is woken.
    /// An action placed starts over with its cooldown.
    fn end_hold(&mut self, worker_id: &WorkerId, outcome: &'static str) {
        let Some(hold) = self.holds.remove(worker_id) else {
            return;
        };
        self.holds_by_action.remove(&hold.action);
        if outcome == "placed" {
            self.hold_cooldowns.remove(&hold.action);
        }
        info!(?worker_id, action = ?hold.action, outcome, "Worker hold ended");
        record_worker_hold(outcome);
        record_held_workers(self.holds.len());
        self.capacity_changed();
    }

    /// Ends the hold for `action`, if any, for `outcome`.
    fn end_hold_for_action(&mut self, action: &ActionUniqueQualifier, outcome: &'static str) {
        if let Some(worker_id) = self.holds_by_action.get(action).cloned() {
            self.end_hold(&worker_id, outcome);
        }
    }

    /// Records that the held action was sent to a worker (`true`), or came
    /// back from one untried (`false`); see `Hold::dispatched`.
    fn note_hold_dispatched(&mut self, action: &ActionUniqueQualifier, dispatched: bool) {
        if let Some(worker_id) = self.holds_by_action.get(action)
            && let Some(hold) = self.holds.get_mut(worker_id)
        {
            hold.dispatched = dispatched;
        }
    }

    /// A queued action found no room. Once it has waited `hold_after_s`,
    /// if no busy worker will make room for it by itself, and it is this
    /// scheduler's turn to hold for it, a worker is held for it here,
    /// under the lock the match ran under.
    fn consider_hold(
        &mut self,
        asking: Option<QueuedAction<'_>>,
        platform_properties: &PlatformProperties,
        now: SystemTime,
        full_worker_logging: bool,
    ) {
        let (Some(spec), Some(asking)) = (self.reservation_hold, asking) else {
            return;
        };
        let action = asking.unique_qualifier;
        if self.holds_by_action.contains_key(action) {
            return;
        }
        // Waited since it was last queued, which a worker lost under it or
        // an escalation restarts. One held for before waited already.
        let waited = now.duration_since(asking.queued_since).unwrap_or_default();
        if waited < Duration::from_secs(spec.hold_after_s)
            && !self.hold_cooldowns.contains_key(action)
        {
            return;
        }
        if self
            .hold_cooldowns
            .get(action)
            .is_some_and(|cooldown| now < cooldown.until)
        {
            return;
        }
        let cap = if spec.max_held_workers == 0 {
            (self.workers.len() / 10).max(1)
        } else {
            spec.max_held_workers
        };
        if self.holds.len() >= cap {
            return;
        }
        if !self.no_busy_worker_makes_room(asking, platform_properties) {
            if full_worker_logging {
                info!(
                    "No hold: one action finishing on a worker running only actions ahead of this one would make room for it"
                );
            }
            return;
        }
        if !self.owns_hold(platform_properties) {
            if full_worker_logging {
                info!("No hold: no worker here would fit this action idle");
            }
            return;
        }
        self.hold_worker_for(action, platform_properties, now, spec);
    }

    /// Whether no matching busy worker will make room for `asking` by
    /// itself. One will when one of its actions finishing would make room
    /// and it runs nothing behind `asking` in the queue: that room goes to
    /// `asking` in its turn, and a hold would idle slots for nothing. A
    /// worker that runs an action behind it is having the room taken by
    /// newer work as it opens, and under steady arrivals the room never
    /// forms. A worker held for another action gives its room to that one.
    /// False too when no matching worker is busy: the idle ones refuse it
    /// for a reason a hold does not change.
    fn no_busy_worker_makes_room(
        &self,
        asking: QueuedAction<'_>,
        platform_properties: &PlatformProperties,
    ) -> bool {
        let mut any_busy = false;
        for (worker_id, worker) in self.workers.iter() {
            if worker.is_draining
                || worker.running_action_infos.is_empty()
                || !platform_properties.is_satisfied_by(&worker.total_platform_properties, false)
                || self
                    .holds
                    .get(worker_id)
                    .is_some_and(|hold| hold.action != *asking.unique_qualifier)
            {
                continue;
            }
            any_busy = true;
            if !runs_an_action_behind(worker, asking)
                && completions_to_fit(platform_properties, worker) <= 1
            {
                return false;
            }
        }
        any_busy
    }

    /// Whether a worker that would fit `action` idle is connected here, so
    /// holding one for it can help.
    fn owns_hold(&self, platform_properties: &PlatformProperties) -> bool {
        self.workers.iter().any(|(_, worker)| {
            platform_properties.is_satisfied_by(&worker.total_platform_properties, false)
        })
    }

    /// Holds a worker for `action`: of the workers neither draining nor
    /// held that would fit it idle and have not declined that much while
    /// idle, the one it fits after the fewest of its actions finish, then
    /// the one with the fewest running and then the most memory free, as
    /// last reported or else as the ledger has it. Nothing is held when no
    /// connected worker would fit the action even idle, which is not a
    /// matter of waiting.
    fn hold_worker_for(
        &mut self,
        action: &ActionUniqueQualifier,
        platform_properties: &PlatformProperties,
        now: SystemTime,
        spec: ReservationHoldSpec,
    ) {
        let needed_kb = self.live_memory_veto_kb(platform_properties);
        let memory_property = self.live_memory_veto.as_deref();
        let memory_free = |worker: &Worker| {
            worker
                .last_load
                .map(|load| load.free_memory_kb)
                .or_else(|| {
                    match memory_property
                        .and_then(|property| worker.platform_properties.properties.get(property))
                    {
                        Some(PlatformPropertyValue::Minimum(kb)) => Some(*kb),
                        _ => None,
                    }
                })
                .unwrap_or(0)
        };
        let holds = &self.holds;
        let chosen = self
            .workers
            .iter()
            .filter(|(worker_id, worker)| !worker.is_draining && !holds.contains_key(*worker_id))
            .filter(|(_, worker)| {
                platform_properties.is_satisfied_by(&worker.total_platform_properties, false)
            })
            // A worker that declined this much while idle is not offered
            // it again until it reports that much free; a hold on it would
            // wait for the worker, not for its actions.
            .filter(|(_, worker)| {
                !matches!(
                    (needed_kb, worker.idle_declined_kb),
                    (Some(needed_kb), Some(declined_kb)) if needed_kb >= declined_kb
                )
            })
            .min_by_key(|(_, worker)| {
                (
                    completions_to_fit(platform_properties, worker),
                    worker.running_action_infos.len(),
                    Reverse(memory_free(worker)),
                )
            })
            .map(|(worker_id, _)| worker_id.clone());
        let Some(worker_id) = chosen else {
            return;
        };
        info!(
            ?worker_id,
            ?action,
            max_hold_s = spec.max_hold_s,
            "Holding a worker for a queued action no busy worker makes room for"
        );
        self.holds.insert(
            worker_id.clone(),
            Hold {
                action: action.clone(),
                until: now.checked_add(hold_duration(spec)).unwrap_or(now),
                seen_in: self.pass_generation,
                dispatched: false,
            },
        );
        self.holds_by_action.insert(action.clone(), worker_id);
        record_worker_hold("held");
        record_held_workers(self.holds.len());
    }

    /// A matching pass begins; returns its generation, which the holds it
    /// meets record and `end_pass_holds` compares against.
    const fn begin_pass_holds(&mut self) -> u64 {
        self.pass_generation += 1;
        self.pass_generation
    }

    /// Ends the holds past their time, whose action is then not held for
    /// again for as long (twice as long for each such expiry in a row on a
    /// worker that was idle, up to a bound: nothing kept the action off it
    /// but the action itself), and the ones no pass since `pass` began has
    /// met, whose action is gone. A hold whose action is in flight to a
    /// worker is not met by passes either and waits for the worker to
    /// answer. Judged by generation rather than a flag so that two passes
    /// in flight at once (a test entry point beside the matcher's own loop)
    /// cannot clear each other's marks. A cooldown no pass has met since is
    /// dropped the same way.
    fn end_pass_holds(&mut self, pass: u64, now: SystemTime) {
        let ended: Vec<(WorkerId, &'static str)> = self
            .holds
            .iter()
            .filter_map(|(worker_id, hold)| {
                if hold.until <= now {
                    Some((worker_id.clone(), "expired"))
                } else if hold.seen_in < pass && !hold.dispatched {
                    Some((worker_id.clone(), "released"))
                } else {
                    None
                }
            })
            .collect();
        for (worker_id, outcome) in ended {
            if outcome == "expired"
                && let Some(spec) = self.reservation_hold
                && let Some(hold) = self.holds.get(&worker_id)
            {
                let idle = self
                    .workers
                    .peek(&worker_id)
                    .is_some_and(|worker| worker.running_action_infos.is_empty());
                let cooldown =
                    self.hold_cooldowns
                        .entry(hold.action.clone())
                        .or_insert(HoldCooldown {
                            until: now,
                            idle_expiries: 0,
                            seen_in: pass,
                        });
                if idle {
                    cooldown.idle_expiries =
                        (cooldown.idle_expiries + 1).min(MAX_IDLE_EXPIRY_DOUBLINGS);
                }
                cooldown.until = now
                    .checked_add(hold_duration(spec) * (1 << cooldown.idle_expiries))
                    .unwrap_or(now);
            }
            self.end_hold(&worker_id, outcome);
        }
        self.hold_cooldowns
            .retain(|_, cooldown| cooldown.seen_in >= pass);
    }

    /// Marks the hold and the cooldown for `action`, if any, as met by the
    /// pass under way.
    fn note_held_action_seen(&mut self, action: &ActionUniqueQualifier) {
        if let Some(worker_id) = self.holds_by_action.get(action)
            && let Some(hold) = self.holds.get_mut(worker_id)
        {
            hold.seen_in = self.pass_generation;
        }
        if let Some(cooldown) = self.hold_cooldowns.get_mut(action) {
            cooldown.seen_in = self.pass_generation;
        }
    }

    /// Works out whether any of the `candidates` the capability index picked,
    /// or failing them a shape in the census, could run an action with these
    /// properties when idle, and if not, why.
    fn static_verdict(
        &self,
        platform_properties: &PlatformProperties,
        candidates: &HashSet<WorkerId>,
        full_worker_logging: bool,
    ) -> StaticVerdict {
        // The index only checks that Minimum keys are present, so the values
        // are checked here against what each candidate registered with.
        let satisfiable = candidates.iter().any(|worker_id| {
            self.workers.peek(worker_id).is_some_and(|w| {
                platform_properties
                    .is_satisfied_by(&w.total_platform_properties, full_worker_logging)
            })
        });
        if satisfiable {
            return StaticVerdict::Runs;
        }
        let fleet: Vec<_> = self
            .workers
            .iter()
            .map(|(_, w)| &w.total_platform_properties)
            .collect();
        self.census
            .unsatisfiable(platform_properties, &fleet)
            .map_or(StaticVerdict::Remembered, |reason| {
                StaticVerdict::Unsatisfiable(Arc::new(reason))
            })
    }

    /// `static_verdict`, cached per property shape until the fleet or the
    /// census changes.
    fn cached_static_verdict(
        &mut self,
        platform_properties: &PlatformProperties,
        candidates: Option<&HashSet<WorkerId>>,
        full_worker_logging: bool,
    ) -> StaticVerdict {
        let census_generation = self.census.generation();
        if census_generation != self.census_generation {
            self.census_generation = census_generation;
            self.static_verdicts.clear();
        }
        let shape = PropertyShape::from(platform_properties);
        // A cached verdict skips the per-property logging, so recompute when
        // that logging was asked for.
        if !full_worker_logging && let Some(verdict) = self.static_verdicts.get(&shape) {
            return verdict.clone();
        }
        let verdict = if let Some(candidates) = candidates {
            self.static_verdict(platform_properties, candidates, full_worker_logging)
        } else {
            let candidates = self
                .capability_index
                .find_matching_workers(platform_properties, full_worker_logging);
            self.static_verdict(platform_properties, &candidates, full_worker_logging)
        };
        if self.static_verdicts.len() >= MAX_STATIC_VERDICTS {
            self.static_verdicts.clear();
        }
        self.static_verdicts.insert(shape, verdict.clone());
        verdict
    }

    /// The disk the action reserves under the `live_disk_veto` property, if
    /// the veto is on and the action declares it.
    fn live_disk_veto_kb(&self, platform_properties: &PlatformProperties) -> Option<u64> {
        let property = self.live_disk_veto.as_deref()?;
        match platform_properties.properties.get(property) {
            Some(PlatformPropertyValue::Minimum(kb)) => Some(*kb),
            _ => None,
        }
    }

    /// The memory the action reserves under the `live_memory_veto` property,
    /// if the veto is on and the action declares it.
    fn live_memory_veto_kb(&self, platform_properties: &PlatformProperties) -> Option<u64> {
        let property = self.live_memory_veto.as_deref()?;
        match platform_properties.properties.get(property) {
            Some(PlatformPropertyValue::Minimum(kb)) => Some(*kb),
            _ => None,
        }
    }

    /// Finds an idle worker among `candidates` that can run the action now.
    fn find_available_worker(
        &self,
        platform_properties: &PlatformProperties,
        candidates: &HashSet<WorkerId>,
        full_worker_logging: bool,
        asking: Option<&ActionUniqueQualifier>,
        avoidance: Avoidance<'_>,
    ) -> Option<WorkerId> {
        // The workers this action failed or timed out on, and the others on
        // their nodes, are offered it last: only when no other worker has
        // taken it for a while (`fallback_ok`). The nodes come from the
        // record, which every replica reads, and from the workers this
        // replica knows.
        if !avoidance.is_empty() {
            let avoid = avoidance.workers;
            let shunned: HashSet<&str> = avoidance
                .nodes
                .iter()
                .map(String::as_str)
                .chain(
                    avoid
                        .iter()
                        .filter_map(|id| self.workers.peek(id))
                        .filter_map(node_name_of),
                )
                .collect();
            let others: HashSet<WorkerId> = candidates
                .iter()
                .filter(|id| !avoid.contains(id))
                .filter(|id| {
                    shunned.is_empty()
                        || self
                            .workers
                            .peek(id)
                            .and_then(node_name_of)
                            .is_none_or(|node| !shunned.contains(node))
                })
                .cloned()
                .collect();
            if let Some(worker_id) = self.pick_available_worker(
                platform_properties,
                &others,
                full_worker_logging,
                asking,
            ) {
                return Some(worker_id);
            }
            if !avoidance.fallback_ok {
                if full_worker_logging {
                    info!(
                        ?avoid,
                        "Only workers this action failed on, or their nodes, are free; waiting for another"
                    );
                }
                return None;
            }
            if full_worker_logging {
                info!(
                    ?avoid,
                    "Only workers this action failed on, or their nodes, are free; offering it to one of them"
                );
            }
        }
        self.pick_available_worker(platform_properties, candidates, full_worker_logging, asking)
    }

    fn pick_available_worker(
        &self,
        platform_properties: &PlatformProperties,
        candidates: &HashSet<WorkerId>,
        full_worker_logging: bool,
        asking: Option<&ActionUniqueQualifier>,
    ) -> Option<WorkerId> {
        // Check function for availability AND dynamic Minimum property verification.
        // The index only does presence checks for Minimum properties since their
        // values change dynamically as jobs are assigned to workers.
        let needed_kb = self.live_memory_veto_kb(platform_properties);
        let needed_disk_kb = self.live_disk_veto_kb(platform_properties);
        let worker_matches = |(worker_id, w): &(&WorkerId, &Worker)| -> bool {
            if !w.can_accept_work() {
                if full_worker_logging {
                    info!(
                        "Worker {worker_id} cannot accept work: is_paused={}, is_draining={}, inflight={}/{}",
                        w.is_paused,
                        w.is_draining,
                        w.running_action_infos.len(),
                        w.max_inflight_tasks
                    );
                }
                return false;
            }

            // A held worker takes nothing but the action it is held for.
            if let Some(hold) = self.holds.get(*worker_id)
                && asking != Some(&hold.action)
            {
                if full_worker_logging {
                    info!("Worker {worker_id} is held for another action");
                }
                return false;
            }

            if let (Some(needed_kb), Some(declined_kb)) = (needed_kb, w.idle_declined_kb)
                && needed_kb >= declined_kb
            {
                if full_worker_logging {
                    info!(
                        "Worker {worker_id} skipped for this action: it declined {declined_kb} KiB while idle, the action asks {needed_kb} KiB"
                    );
                }
                return false;
            }

            // The ledger only knows what actions declared; the worker's own
            // report of what it has left catches the ones that declared too
            // little. A worker that reports nothing is never vetoed.
            // An action that asks for the worker's whole advertised memory
            // (the last escalation step) is not vetoed: a worker seldom
            // reports that much free, since its own process memory and
            // the cache it cannot drop still count as used, so the veto could
            // hold it back indefinitely, and the ledger already keeps it
            // alone there. Nor is a worker that admits when idle and holds
            // nothing: it accepts whatever it reads free, so the veto would
            // only keep from it the actions it is idle for.
            if let (Some(property), Some(needed_kb), Some(load)) =
                (self.live_memory_veto.as_deref(), needed_kb, w.last_load)
                && !(w.admits_when_idle && w.running_action_infos.is_empty())
                && needed_kb > load.free_memory_kb
                && matches!(
                    w.total_platform_properties.properties.get(property),
                    Some(PlatformPropertyValue::Minimum(advertised_kb)) if needed_kb < *advertised_kb
                )
            {
                if full_worker_logging {
                    info!(
                        "Worker {worker_id} vetoed for this action: it reports {} KiB free, the action asks {needed_kb} KiB ({property})",
                        load.free_memory_kb
                    );
                }
                return false;
            }

            // Disk: the worker's report less what it was sent since, which
            // the report cannot have counted. Below the floor nothing goes
            // there, idle or not: the controller keeps the floor free while
            // the caches can give it. Above it, a busy worker short of the
            // reservation is skipped; an idle one admits alone, and an action
            // asking the whole advertisement is not held to the report, so
            // neither can be vetoed for ever.
            if let (Some(property), Some(free_disk_kb)) = (
                self.live_disk_veto.as_deref(),
                w.last_load.and_then(|load| load.free_disk_kb),
            ) {
                let free_kb = free_disk_kb.saturating_sub(w.disk_since_load_kb);
                if free_kb < DISK_FLOOR_KB {
                    record_disk_floor_veto();
                    if full_worker_logging {
                        info!(
                            "Worker {worker_id} vetoed on the disk floor: it reports {free_kb} KiB free"
                        );
                    }
                    return false;
                }
                if let Some(needed_kb) = needed_disk_kb
                    && needed_kb > free_kb
                    && !w.running_action_infos.is_empty()
                    && match w.total_platform_properties.properties.get(property) {
                        Some(PlatformPropertyValue::Minimum(advertised_kb)) => {
                            needed_kb < *advertised_kb
                        }
                        _ => true,
                    }
                {
                    if full_worker_logging {
                        info!(
                            "Worker {worker_id} vetoed for this action: it reports {free_kb} KiB of disk free, the action asks {needed_kb} KiB ({property})"
                        );
                    }
                    return false;
                }
            }

            // Verify Minimum properties at runtime (their values are dynamic)
            platform_properties.is_satisfied_by(&w.platform_properties, full_worker_logging)
        };

        // Now check constraints on filtered candidates.
        // Iterate in LRU order based on allocation strategy.
        let workers_iter = self.workers.iter();

        match self.allocation_strategy {
            // Use rfind to get the least recently used that satisfies the properties.
            WorkerAllocationStrategy::LeastRecentlyUsed => workers_iter
                .rev()
                .filter(|(worker_id, _)| candidates.contains(worker_id))
                .find(&worker_matches)
                .map(|(_, w)| w.id.clone()),

            // Use find to get the most recently used that satisfies the properties.
            WorkerAllocationStrategy::MostRecentlyUsed => workers_iter
                .filter(|(worker_id, _)| candidates.contains(worker_id))
                .find(&worker_matches)
                .map(|(_, w)| w.id.clone()),

            // Fewest running actions wins; the scan runs from the least
            // recently used end so `min_by_key` keeps that one on a tie.
            WorkerAllocationStrategy::LeastLoaded => workers_iter
                .rev()
                .filter(|(worker_id, _)| candidates.contains(worker_id))
                .filter(&worker_matches)
                .min_by_key(|(_, w)| w.running_action_infos.len())
                .map(|(_, w)| w.id.clone()),

            WorkerAllocationStrategy::BestFit => workers_iter
                .rev()
                .filter(|(worker_id, _)| candidates.contains(worker_id))
                .filter(&worker_matches)
                .min_by_key(|(_, w)| {
                    (
                        // More matching priority properties first.
                        usize::MAX - priority_matches(platform_properties, w),
                        if self.shape_fit {
                            u64::MAX - shape_fit_millionths(platform_properties, w)
                        } else {
                            0
                        },
                        fit_leftover_permille(platform_properties, w),
                        w.running_action_infos.len(),
                    )
                })
                .map(|(_, w)| w.id.clone()),
        }
    }

    fn inner_find_worker_for_action(
        &mut self,
        platform_properties: &PlatformProperties,
        full_worker_logging: bool,
        now: SystemTime,
        asking: Option<QueuedAction<'_>>,
    ) -> MatchOutcome {
        let outcome = self.match_worker_for_action(
            platform_properties,
            full_worker_logging,
            asking.map(|action| action.unique_qualifier),
            asking.map_or(Avoidance::NONE, |action| Avoidance {
                workers: action.avoid,
                nodes: action.avoid_nodes,
                fallback_ok: now
                    .duration_since(action.queued_since)
                    .is_ok_and(|waited| waited >= AVOID_FALLBACK_AFTER),
            }),
        );
        if matches!(outcome, MatchOutcome::WaitingForCapacity) {
            self.consider_hold(asking, platform_properties, now, full_worker_logging);
        }
        outcome
    }

    /// The match itself; `inner_find_worker_for_action` adds the hold.
    fn match_worker_for_action(
        &mut self,
        platform_properties: &PlatformProperties,
        full_worker_logging: bool,
        asking: Option<&ActionUniqueQualifier>,
        avoidance: Avoidance<'_>,
    ) -> MatchOutcome {
        if let Some(action) = asking {
            self.note_held_action_seen(action);
        }
        if self.workers.is_empty() {
            if full_worker_logging {
                info!("No workers available to match!");
            }
            return MatchOutcome::NoWorkersConnected;
        }

        // Do a fast check to see if any workers are available at all for work allocation
        let candidates = if self.workers.iter().any(|(_, w)| w.can_accept_work()) {
            // Use capability index to get candidate workers that match STATIC properties
            // (Exact, Unknown) and have the required property keys (Priority, Minimum).
            // This reduces complexity from O(W × P) to O(P × log(W)) for exact properties.
            let candidates = self
                .capability_index
                .find_matching_workers(platform_properties, full_worker_logging);
            if let Some(worker_id) = self.find_available_worker(
                platform_properties,
                &candidates,
                full_worker_logging,
                asking,
                avoidance,
            ) {
                return MatchOutcome::Matched(worker_id);
            }
            Some(candidates)
        } else {
            if full_worker_logging {
                info!("All workers are fully allocated");
            }
            None
        };

        // Nothing can take the action now. Only then is it worth working out
        // whether anything ever could, so a match pays nothing for this.
        match self.cached_static_verdict(
            platform_properties,
            candidates.as_ref(),
            full_worker_logging,
        ) {
            StaticVerdict::Runs => {}
            StaticVerdict::Remembered => {
                if full_worker_logging {
                    info!(
                        "No connected worker can run this action; it waits for a shape of worker the fleet has had"
                    );
                }
                return MatchOutcome::Remembered;
            }
            StaticVerdict::Unsatisfiable(reason) => {
                if full_worker_logging {
                    info!(%reason, "No connected worker can ever run this action");
                }
                return MatchOutcome::Unsatisfiable(reason);
            }
        }
        if full_worker_logging && candidates.is_some() {
            warn!("No workers matched!");
        }
        MatchOutcome::WaitingForCapacity
    }

    /// The largest memory reservation any connected worker could hold.
    /// The largest memory any connected worker advertises under `property`,
    /// and that worker's whole CPU under `cpu_property` (`None` when the
    /// property is empty or the worker does not advertise it). Reserving
    /// both is what runs an action alone there.
    fn fleet_largest_worker(&self, property: &str, cpu_property: &str) -> (u64, Option<u64>) {
        let minimum = |worker: &Worker, name: &str| match worker
            .total_platform_properties
            .properties
            .get(name)
        {
            Some(PlatformPropertyValue::Minimum(value)) => Some(*value),
            _ => None,
        };
        // A draining worker is leaving: escalating to it would strand the
        // action at a size the remaining fleet cannot serve.
        self.workers
            .iter()
            .filter(|(_, worker)| !worker.is_draining)
            .filter_map(|(_, worker)| {
                minimum(worker, property).map(|memory_kb| {
                    let cpu = if cpu_property.is_empty() {
                        None
                    } else {
                        minimum(worker, cpu_property)
                    };
                    (memory_kb, cpu)
                })
            })
            .max_by_key(|(memory_kb, _)| *memory_kb)
            .unwrap_or((0, None))
    }

    /// The ceiling an escalation grows toward: the largest memory, and that
    /// worker's whole CPU unless escalation leaves CPU alone.
    fn escalation_fleet(&self, policy: &MemoryEscalationSpec) -> (u64, Option<u64>) {
        let cpu = if self.escalate_cpu {
            policy.cpu_property.as_str()
        } else {
            ""
        };
        self.fleet_largest_worker(&policy.property, cpu)
    }

    /// The reservation a lost worker's action would be requeued with, and
    /// whether the worker's own report showed it over its reservation
    /// (RFC-0018). The state manager decides whether to apply it. `None`
    /// without a policy, for an operation the scheduler had asked the worker
    /// to kill, and for one with nowhere left to grow.
    fn loss_escalation(
        &self,
        worker_id: &WorkerId,
        pending: &PendingActionInfoData,
        fleet: (u64, Option<u64>),
    ) -> Option<LossEscalation> {
        let policy = self.memory_escalation.as_ref()?;
        if pending.kill_requested_at.is_some() {
            return None;
        }
        let properties = &pending.action_info.platform_properties;
        let reserved_kb = reservation_of(properties, &policy.property);
        let peak_kb = pending.reported_peak_memory_kb;
        // Any amount over its reservation counts, not only past the worker's
        // kill headroom: headroom spares an action a kill, but an action
        // using more than it asked for is under-sized whatever the margin,
        // and a larger reservation is the cheaper mistake than another
        // lost worker and its co-tenants.
        let sampled_over = reserved_kb > 0 && peak_kb > reserved_kb;
        let (value, cpu) = match next_reservation(
            policy,
            properties,
            reserved_kb,
            reserved_kb.max(peak_kb),
            fleet,
        ) {
            NextReservation::Step { value, cpu, .. } => (value, cpu),
            skipped => {
                // Nothing to grow from (no reservation and no report),
                // nowhere to grow (the whole largest worker), or no fleet
                // to grow into: the loss requeues the action as it was.
                debug!(
                    ?worker_id,
                    property = %policy.property,
                    reserved_kb,
                    peak_kb,
                    ?skipped,
                    "Lost worker's action has no larger reservation to take"
                );
                return None;
            }
        };
        Some(LossEscalation {
            escalation: Escalation {
                kind: EscalationKind::Memory,
                property: policy.property.clone(),
                value,
                reason: make_err!(
                    Code::Unavailable,
                    "Worker {worker_id} was lost while running this action with {reserved_kb} KiB reserved (highest reported {peak_kb} KiB)"
                ),
                cpu,
            },
            sampled_over,
        })
    }

    /// Keeps the highest memory a keepalive reported for each operation the
    /// worker holds; an operation it does not hold is ignored.
    fn operation_memory_reported(&mut self, worker_id: &WorkerId, peaks: Vec<(OperationId, u64)>) {
        let Some(worker) = self.workers.peek_mut(worker_id) else {
            return;
        };
        for (operation_id, peak_kb) in peaks {
            if let Some(pending) = worker.running_action_infos.get_mut(&operation_id) {
                pending.reported_peak_memory_kb = pending.reported_peak_memory_kb.max(peak_kb);
            }
        }
    }

    /// A result the worker says it ended for disk pressure is the worker's
    /// disk running short, not the action failing: it goes back to the queue
    /// reserving what it wrote, through the escalation path and its budget.
    /// One it ended for writing past its own reservation was sized too
    /// small, and goes back the same way, as a memory kill does.
    fn disk_pressure_requeue(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: &UpdateOperationType,
    ) -> Option<UpdateOperationType> {
        let property = self.live_disk_veto.as_ref()?;
        let UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result)) = update
        else {
            return None;
        };
        let pending = self
            .workers
            .peek(worker_id)?
            .running_action_infos
            .get(operation_id)?;
        let usage = pending.last_usage.as_ref()?;
        let over_reservation = usage.outcome == ResourceOutcome::KilledDisk as i32;
        if !over_reservation && usage.outcome != ResourceOutcome::KilledDiskPressure as i32 {
            return None;
        }
        let reserved_kb = usage.reserved.map_or(0, |reserved| reserved.disk_kb);
        let value = usage.peak_disk_kb.max(reserved_kb).max(1);
        let (largest_kb, _) = self.fleet_largest_worker(property, "");
        let reason = result.error.clone().unwrap_or_else(|| {
            make_err!(
                Code::ResourceExhausted,
                "Action was ended for disk at {} KiB written",
                usage.peak_disk_kb
            )
        });
        if over_reservation {
            // With no worker advertising disk yet it waits in the queue for
            // one, as any action reserving disk does.
            if largest_kb > 0 && value > largest_kb {
                warn!(
                    ?worker_id,
                    ?operation_id,
                    reserved_kb,
                    peak_disk_kb = usage.peak_disk_kb,
                    largest_kb,
                    "Action exceeded its disk reservation having written more than any worker advertises; failing it"
                );
                let mut failed = result.clone();
                let no_worker = make_err!(
                    Code::FailedPrecondition,
                    "Action exceeded its disk reservation having written {value} KiB, more than any worker advertises ({largest_kb} KiB of {property}); no worker can run it. It needs a worker with more disk or to write less"
                );
                failed.error = Some(match result.error.clone() {
                    Some(worker_error) => no_worker.merge(worker_error),
                    None => no_worker,
                });
                return Some(UpdateOperationType::UpdateWithActionStage(
                    ActionStage::Completed(failed),
                ));
            }
            warn!(
                ?worker_id,
                ?operation_id,
                reserved_kb,
                peak_disk_kb = usage.peak_disk_kb,
                "Action exceeded its disk reservation; requeuing it reserving what it wrote"
            );
            return Some(UpdateOperationType::UpdateWithEscalation(Escalation {
                kind: EscalationKind::Disk,
                property: property.clone(),
                value,
                reason,
                cpu: None,
            }));
        }
        if largest_kb == 0 {
            // No worker advertises disk, so a reservation would match none:
            // the action goes back as it was, counted against the disk
            // budget so an action that always outgrows its worker ends.
            warn!(
                ?worker_id,
                ?operation_id,
                peak_disk_kb = usage.peak_disk_kb,
                "Action ended for disk pressure on its worker, and no worker advertises disk to reserve it on; requeuing it as it was"
            );
            return Some(UpdateOperationType::UpdateWithEscalation(Escalation {
                kind: EscalationKind::DiskAsIs,
                property: property.clone(),
                value: usage.peak_disk_kb,
                reason,
                cpu: None,
            }));
        }
        // Past what the largest worker advertises, as memory does: first run
        // it alone there, reserving that worker's whole advertisement, since
        // a lone action may use the room the caches give up as well; fail
        // only once it is ended for disk pressure at that size.
        let value = if value > largest_kb && reserved_kb < largest_kb {
            largest_kb
        } else {
            value
        };
        if value > largest_kb {
            warn!(
                ?worker_id,
                ?operation_id,
                peak_disk_kb = usage.peak_disk_kb,
                largest_kb,
                "Action ended for disk pressure with the largest worker's whole disk reserved for it; failing it"
            );
            let mut failed = result.clone();
            let no_worker = make_err!(
                Code::FailedPrecondition,
                "Action was ended for disk pressure having written {value} KiB with the largest worker's whole disk for actions ({largest_kb} KiB of {property}) reserved for it alone; no worker can run it. It needs a worker with more disk or to write less"
            );
            failed.error = Some(match result.error.clone() {
                Some(worker_error) => no_worker.merge(worker_error),
                None => no_worker,
            });
            return Some(UpdateOperationType::UpdateWithActionStage(
                ActionStage::Completed(failed),
            ));
        }
        warn!(
            ?worker_id,
            ?operation_id,
            reserved_kb,
            peak_disk_kb = usage.peak_disk_kb,
            "Action ended for disk pressure on its worker; requeuing it reserving what it wrote"
        );
        Some(UpdateOperationType::UpdateWithEscalation(Escalation {
            kind: EscalationKind::Disk,
            property: property.clone(),
            value,
            reason,
            cpu: None,
        }))
    }

    /// Turns a result that the worker's last usage report says was a memory
    /// kill into a requeue with a larger reservation, when escalation is
    /// configured and there is room to grow. Returns the update to apply
    /// and whether it was escalated.
    fn maybe_escalate(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: UpdateOperationType,
    ) -> (UpdateOperationType, bool) {
        if let Some(update) = self.disk_pressure_requeue(worker_id, operation_id, &update) {
            let requeued = matches!(update, UpdateOperationType::UpdateWithEscalation(_));
            return (update, requeued);
        }
        let Some(policy) = &self.memory_escalation else {
            return (
                self.kill_without_escalation(worker_id, operation_id, update),
                false,
            );
        };
        let UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result)) = &update
        else {
            return (update, false);
        };
        let Some(pending) = self
            .workers
            .peek(worker_id)
            .and_then(|worker| worker.running_action_infos.get(operation_id))
        else {
            return (update, false);
        };
        let Some(usage) = pending.last_usage.as_ref() else {
            return (update, false);
        };
        if usage.outcome != ResourceOutcome::KilledMemory as i32 {
            return (update, false);
        }
        // What it ran under: the worker's echo, else what the scheduler sent.
        let reserved_kb = usage
            .reserved
            .map(|r| r.memory_kb)
            .filter(|kb| *kb > 0)
            .unwrap_or_else(|| {
                reservation_of(&pending.action_info.platform_properties, &policy.property)
            });
        // Grow from what the action was seen to use, not only from what it
        // asked for: a kill sampled well past its reservation would
        // otherwise be given a size it was just observed to exceed.
        let base_kb = reserved_kb.max(usage.peak_memory_kb);
        let fleet = self.escalation_fleet(policy);
        let (value, cpu, ceiling_kb) = match next_reservation(
            policy,
            &pending.action_info.platform_properties,
            reserved_kb,
            base_kb,
            fleet,
        ) {
            NextReservation::NoCeiling => return (update, false),
            NextReservation::AlreadyWhole { ceiling_kb } => {
                // A kill at the whole of the largest worker is the end: no
                // worker in the fleet can run the action, and the client
                // hears exactly that.
                warn!(
                    ?worker_id,
                    ?operation_id,
                    reserved_kb,
                    ceiling_kb,
                    "Action killed for memory with the largest worker reserved whole; no worker in the fleet can run it"
                );
                let mut failed = result.clone();
                let no_worker = make_err!(
                    Code::FailedPrecondition,
                    "Action was killed for memory at {reserved_kb} KiB with the largest worker in the fleet ({ceiling_kb} KiB) reserved for it alone; no worker can run it. It needs a bigger worker or less memory"
                );
                failed.error = Some(match result.error.clone() {
                    Some(worker_error) => no_worker.merge(worker_error),
                    None => no_worker,
                });
                return (
                    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(failed)),
                    false,
                );
            }
            NextReservation::NoBase => {
                // Nothing to grow from: no reservation and an unsampled kill.
                // Scaling zero would hand out the smallest steps the ladder or
                // the percent allow and burn the budget on them.
                warn!(
                    ?worker_id,
                    ?operation_id,
                    "Action killed for memory with no reservation and no sampled peak; not escalating"
                );
                return (update, false);
            }
            NextReservation::Step {
                value,
                cpu,
                ceiling_kb,
            } => (value, cpu, ceiling_kb),
        };
        let reason = result.error.clone().unwrap_or_else(|| {
            make_err!(
                Code::FailedPrecondition,
                "Action was killed for memory at {} KiB",
                usage.peak_memory_kb
            )
        });
        warn!(
            ?worker_id,
            ?operation_id,
            reserved_kb,
            peak_memory_kb = usage.peak_memory_kb,
            escalated_kb = value,
            ceiling_kb,
            property = %policy.property,
            "Action killed for memory; requeuing with a larger reservation"
        );
        (
            UpdateOperationType::UpdateWithEscalation(Escalation {
                kind: EscalationKind::Memory,
                property: policy.property.clone(),
                value,
                reason,
                cpu,
            }),
            true,
        )
    }

    /// A memory kill with no `memory_escalation` configured fails the
    /// action. The client hears that it was the scheduler's configuration,
    /// not the fleet, that made the kill final.
    fn kill_without_escalation(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: UpdateOperationType,
    ) -> UpdateOperationType {
        let UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result)) = &update
        else {
            return update;
        };
        let killed = self
            .workers
            .peek(worker_id)
            .and_then(|worker| worker.running_action_infos.get(operation_id))
            .and_then(|pending| pending.last_usage.as_ref())
            .is_some_and(|usage| usage.outcome == ResourceOutcome::KilledMemory as i32);
        if !killed {
            return update;
        }
        warn!(
            ?worker_id,
            ?operation_id,
            "Action killed for memory and the scheduler has no memory_escalation; failing it"
        );
        let unescalated = make_err!(
            Code::FailedPrecondition,
            "The scheduler has no memory_escalation configured, so a memory kill is not queued again with a larger reservation"
        );
        let mut failed = result.clone();
        failed.error = Some(match result.error.clone() {
            Some(worker_error) => unescalated.merge(worker_error),
            None => unescalated,
        });
        UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(failed))
    }

    async fn update_action(
        &mut self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        debug_assert!(
            deferring(),
            "changed under the worker lock outside a deferral"
        );
        // Any word from the worker about an action it was sent, other than
        // sending it back, is the worker taking it: a hold for it ends as
        // placed. A decline or a disconnect requeues the action, and its
        // hold waits for it in the queue again.
        let held_for = self
            .workers
            .peek(worker_id)
            .and_then(|worker| worker.running_action_infos.get(operation_id))
            .map(|pending| pending.action_info.inner.unique_qualifier.clone())
            .filter(|action| self.holds_by_action.contains_key(action));
        if let Some(action) = held_for {
            if matches!(
                update,
                UpdateOperationType::UpdateWithDecline(_)
                    | UpdateOperationType::UpdateWithDisconnect(_)
            ) {
                self.note_hold_dispatched(&action, false);
            } else {
                self.end_hold_for_action(&action, "placed");
            }
        }

        let worker = self.workers.get_mut(worker_id).err_tip(|| {
            format!("Worker {worker_id} does not exist in SimpleScheduler::update_action")
        })?;
        // The node the worker says it is on, for the record to remember
        // against a failure here.
        let worker_node = node_name_of(worker).map(str::to_owned);

        // Ensure the worker is supposed to be running the operation. A
        // result for something this worker no longer holds is stale, not
        // rogue: the operation was requeued after a timeout or a kill and
        // the worker finished it anyway. Refuse it and keep the worker;
        // evicting it here requeued every other action it held for one
        // late message.
        if !worker.running_action_infos.contains_key(operation_id) {
            warn!(
                %operation_id,
                ?worker_id,
                running_actions = worker.running_action_infos.len(),
                "Dropping update for an operation the worker is not running"
            );
            // The one `FailedPrecondition` this returns: the update is
            // settled, already applied or for an operation that moved on.
            return Err(make_err!(
                Code::FailedPrecondition,
                "Operation {operation_id} should not be running on worker {worker_id} in SimpleScheduler::update_action"
            ));
        }

        // A kill for an operation the record still has executing here came
        // from its executing ceiling, and the worker's answer ends the
        // attempt: a result that raced the kill, or the kill's own error,
        // which queues it again. One the record has moved past was revoked,
        // and its updates are stale.
        let revoked = worker.is_kill_requested(operation_id)
            && !self
                .worker_state_manager
                .is_executing_on_worker(operation_id, worker_id)
                .await
                .unwrap_or(false);

        // How the attempt ended, for the outcome tripwire: a failure the
        // worker is answerable for (its command or input fetch timed out,
        // or it errored), a success (a result, whatever the exit code), or
        // nothing to judge (backpressure, a store down, a disconnect, a
        // memory escalation, a decline, a kill the scheduler asked for).
        let outcome = if worker.is_kill_requested(operation_id) {
            None
        } else {
            match &update {
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(result)) => Some(
                    result
                        .error
                        .as_ref()
                        .is_some_and(|err| err.code == Code::DeadlineExceeded),
                ),
                // Nor a kill by the worker's bound on all its actions: an
                // action within its reservation was chosen to save the rest.
                UpdateOperationType::UpdateWithError(err)
                    if err.code != Code::ResourceExhausted
                        && !err.message_string().contains(STORE_UNREACHABLE_ERROR_TIP)
                        && !err.message_string().contains(BOUND_KILL_ERROR_TIP) =>
                {
                    Some(true)
                }
                _ => None,
            }
        };

        let (is_finished, due_to_backpressure) = match &update {
            UpdateOperationType::UpdateWithActionStage(action_stage) => {
                (action_stage.is_finished(), false)
            }
            UpdateOperationType::KeepAlive => (false, false),
            UpdateOperationType::UpdateWithError(err) => {
                (true, err.code == Code::ResourceExhausted)
            }
            // A decline pauses like backpressure: the worker said it has no
            // room, so it gets nothing more until it says otherwise.
            UpdateOperationType::UpdateWithDecline(_) => (true, true),
            UpdateOperationType::UpdateWithDisconnect(_)
            | UpdateOperationType::UpdateWithEscalation(_) => (true, false),
            UpdateOperationType::ExecutionComplete { processes_ended } => {
                // The process has exited and the outputs upload. Memory and
                // CPU come back now only when the worker saw every process
                // of the action end and placement reads the worker's live
                // free memory; disk and the slot come back with the result,
                // in `complete_action`.
                if *processes_ended
                    && let Some(names) =
                        released_at_exit(&self.live_memory_veto, &self.memory_escalation)
                    && worker.release_at_exit(operation_id, &names)
                {
                    record_upload_release();
                    debug!(%operation_id, ?worker_id, "Processes ended; memory and CPU released while the outputs upload");
                    self.capacity_changed();
                }
                return Ok(());
            }
        };

        // An error the worker answers a ceiling kill with ends the attempt
        // as a timeout, and the action is queued again naming the ceiling.
        let overdue_cause = worker
            .running_action_infos
            .get(operation_id)
            .filter(|pending| pending.kill_requested_at.is_some())
            .and_then(|pending| pending.overdue_cause.clone())
            .filter(|_| !revoked);
        let (update, overdue_end) = match (update, overdue_cause) {
            (UpdateOperationType::UpdateWithError(err), Some(cause)) => (
                UpdateOperationType::UpdateWithError(
                    make_err!(Code::DeadlineExceeded, "{cause}").merge(err),
                ),
                Some((AttemptEndReason::Timeout, cause)),
            ),
            (update, _) => (update, None),
        };
        let attempt_ended = if revoked {
            None
        } else {
            overdue_end.or_else(|| attempt_end_reason(&update)).zip(
                worker
                    .running_action_infos
                    .get(operation_id)
                    .map(|pending| pending.action_info.clone()),
            )
        };
        // A result the store refuses leaves the record Executing, and the
        // executing sweep requeues it once this worker no longer runs it; by
        // then the worker has forgotten the attempt, so its start is kept here.
        // The result itself is kept too, for the sweep to write.
        let lost_result = match &update {
            UpdateOperationType::UpdateWithActionStage(stage @ ActionStage::Completed(_)) => worker
                .running_action_infos
                .get(operation_id)
                .map(|pending| (pending.action_info.clone(), stage.clone())),
            _ => None,
        };

        // Update the operation in the worker state manager.
        let update_operation_res = if revoked {
            debug!(
                %operation_id,
                ?worker_id,
                "Ignoring update for operation the worker was told to kill"
            );
            Ok(())
        } else {
            let update_operation_res = self
                .worker_state_manager
                .update_operation_on_node(operation_id, worker_id, worker_node.as_deref(), update)
                .await
                .err_tip(|| "in update_operation on SimpleScheduler::update_action");
            match &update_operation_res {
                Ok(()) => {
                    if let Some(((reason, detail), action_info)) = attempt_ended {
                        publish_attempt_ended(
                            self.attempt_events.as_ref(),
                            &action_info,
                            worker_id,
                            operation_id,
                            reason,
                            detail,
                        );
                    }
                }
                Err(err) => {
                    error!(
                        %operation_id,
                        ?worker_id,
                        ?err,
                        "Failed to update_operation on update_action"
                    );
                    if let Some((action_info, stage)) = lost_result {
                        self.lost_results.insert(
                            operation_id.clone(),
                            worker_id.clone(),
                            action_info,
                            stage,
                        );
                    }
                }
            }
            update_operation_res
        };

        if !is_finished {
            return update_operation_res;
        }
        // The worker is done with this action even if the state-manager update
        // failed (e.g. the operation was already torn down after its clients
        // timed out). The worker bookkeeping below must still run, or the
        // worker's platform properties leak until it can never match again.
        // A result the store refused (Redis at its memory ceiling, a
        // failover) is kept in `lost_results`; the record stays Executing on
        // a worker that no longer runs it, and the executing sweep writes it.

        // Clear this action from the current worker if finished.
        let complete_action_res = {
            // Note: We need to run this before dealing with backpressure logic.
            let was_paused = worker.is_paused;
            let complete_action_res = worker.complete_action(operation_id);
            if !worker.has_actions() {
                self.pod_facts.went_idle(&worker_id.0, self.pod_facts.now());
            }

            // Backpressure pauses the worker even when it holds nothing
            // else: an idle worker that refuses work and is not paused is
            // offered the same action again at once, and the pair spin
            // until something changes. The next keepalive clears it.
            if due_to_backpressure || (!worker.can_accept_work() && worker.has_actions()) {
                worker.is_paused = true;
            }
            // complete_action clears is_paused on its way through, so compare
            // the state either side of it rather than testing the flag after.
            // Testing afterwards counts a re-pause every time and never
            // unwinds, which leaves the gauge climbing forever.
            if was_paused != worker.is_paused {
                record_worker_state("paused", worker.is_paused);
            }
            complete_action_res
        };

        self.capacity_changed();

        if let Some(failed) = outcome {
            self.note_worker_outcome(worker_id, failed);
        }

        update_operation_res.merge(complete_action_res)
    }

    /// Notifies the specified worker to run the given action and handles errors by evicting
    /// the worker if the notification fails.
    async fn worker_notify_run_action(
        &mut self,
        worker_id: WorkerId,
        operation_id: OperationId,
        action_info: ActionInfoWithProps,
        dispatched_at: WorkerTimestamp,
    ) -> Result<(), Error> {
        debug_assert!(
            deferring(),
            "changed under the worker lock outside a deferral"
        );
        // A dispatch starts a new attempt. A result still held for this
        // operation is an earlier attempt's, and must not complete this one.
        self.lost_results.forget(&operation_id);
        let dispatched_disk_kb = self.live_disk_veto_kb(&action_info.platform_properties);
        if let Some(worker) = self.workers.get_mut(&worker_id) {
            let into_released_room = worker
                .running_action_infos
                .values()
                .any(|pending| pending.released.is_some());
            let notify_worker_result = worker.notify_update(WorkerUpdate::RunAction(Box::new((
                operation_id.clone(),
                action_info.clone(),
                dispatched_at,
            ))));
            if notify_worker_result.is_ok()
                && let Some(disk_kb) = dispatched_disk_kb
            {
                worker.disk_since_load_kb = worker.disk_since_load_kb.saturating_add(disk_kb);
            }
            if notify_worker_result.is_ok() && into_released_room {
                record_upload_release_dispatch();
            }

            if let Err(notify_worker_result) = notify_worker_result {
                if notify_worker_result.code == Code::ResourceExhausted {
                    // The worker's queue is full: it has stopped reading, or
                    // it is far behind. Nothing was charged; the action goes
                    // back untried and the worker waits for its next
                    // keepalive before it is offered anything else.
                    warn!(
                        ?worker_id,
                        %operation_id,
                        "Worker channel full, requeuing dispatch and pausing the worker"
                    );
                    record_dispatch_requeue("channel_full");
                    if !worker.is_paused {
                        worker.is_paused = true;
                        record_worker_state("paused", true);
                    }
                    self.worker_change_notify.notify_one();
                    return self
                        .worker_state_manager
                        .update_operation(
                            &operation_id,
                            &worker_id,
                            UpdateOperationType::UpdateWithDecline(Decline {
                                reason: "channel_full".to_string(),
                            }),
                        )
                        .await
                        .err_tip(|| "requeuing a dispatch the worker's channel refused");
                }
                warn!(
                    ?worker_id,
                    ?action_info,
                    ?notify_worker_result,
                    "Worker command failed, removing worker",
                );

                // The send found the worker's connection gone before its
                // end was seen: the same loss as that end, and handled as it.
                let is_disconnect = worker.tx.is_closed();

                let err = make_err!(
                    Code::Internal,
                    "Worker command failed, removing worker {worker_id} -- {notify_worker_result:?}",
                );

                let reason = if is_disconnect {
                    WorkerDisconnectReason::Disconnected
                } else {
                    WorkerDisconnectReason::Error
                };
                let evicted = self
                    .immediate_evict_worker(&worker_id, err.clone(), is_disconnect, reason)
                    .await;
                // The dispatch was never charged to the worker (the send
                // comes first), so the eviction did not see this operation;
                // send it back to the queue here, untried: nothing ran, so
                // no attempt is counted against it.
                let requeued = self
                    .worker_state_manager
                    .update_operation(
                        &operation_id,
                        &worker_id,
                        UpdateOperationType::UpdateWithDecline(Decline {
                            reason: "worker_disconnected".to_string(),
                        }),
                    )
                    .await;
                return Result::<(), _>::Err(err).merge(evicted).merge(requeued);
            }
            // A worker held for the action keeps its hold until the worker
            // the action went to takes it; a decline sends the action back
            // to the queue, and the hold waits for it there again.
            self.note_hold_dispatched(&action_info.inner.unique_qualifier, true);
            Ok(())
        } else {
            warn!(
                ?worker_id,
                %operation_id,
                ?action_info,
                "Worker not found in worker map in worker_notify_run_action"
            );
            // Ensure the operation is put back to queued state. The worker
            // is already gone, so there is no record to propose a larger
            // reservation from: this loss counts toward the budget but never
            // escalates, even if it is the one that crosses
            // `escalate_after_worker_losses`; the next loss will.
            self.worker_state_manager
                .update_operation(
                    &operation_id,
                    &worker_id,
                    UpdateOperationType::UpdateWithDisconnect(None),
                )
                .await
        }
    }

    /// Tells the worker to kill an operation it is still running but the
    /// state manager no longer has executing on it. A worker that cannot be
    /// reached is evicted, the same as for a failed run request.
    /// The worker acknowledged a dispatch. A late acknowledgement for an
    /// operation no longer on the worker is nothing to act on.
    fn dispatch_accepted(&mut self, worker_id: &WorkerId, operation_id: &OperationId) {
        let Some(worker) = self.workers.get_mut(worker_id) else {
            return;
        };
        if worker.mark_accepted(operation_id) {
            let action = worker
                .running_action_infos
                .get(operation_id)
                .map(|pending| pending.action_info.inner.unique_qualifier.clone());
            if let Some(action) = action {
                self.end_hold_for_action(&action, "placed");
            }
            return;
        }
        // Messages from a worker arrive in order and the acknowledgement
        // comes before the run, so an acknowledgement for an operation not
        // on this worker means the sweep took the dispatch back already: the
        // worker is about to run an action that now belongs elsewhere. Tell
        // it to stop now, not at the next revoked-operation sweep.
        info!(
            ?worker_id,
            %operation_id,
            "Acknowledgement for a dispatch already taken back; telling the worker to stop it"
        );
        if let Err(err) = worker.kill_unknown_operation(operation_id) {
            warn!(?worker_id, %operation_id, ?err, "Could not tell the worker to stop the operation");
        }
    }

    /// The worker declined a dispatch: the ledger is restored, the action
    /// requeued untried, and the worker paused; for a decline for load the
    /// pause holds until the worker reports that much free memory.
    /// Returns whether there was a dispatch to take back. A decline for an
    /// operation the worker no longer holds (it finished, or the sweep
    /// already requeued it) is nothing to act on, like a late
    /// acknowledgement, and must not pause the worker.
    async fn dispatch_declined(
        &mut self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        reason: String,
        needs_kb: Option<u64>,
    ) -> Result<bool, Error> {
        debug_assert!(
            deferring(),
            "changed under the worker lock outside a deferral"
        );
        let holds_it = self
            .workers
            .peek(worker_id)
            .is_some_and(|worker| worker.running_action_infos.contains_key(operation_id));
        if !holds_it {
            debug!(?worker_id, %operation_id, %reason, "Decline for an operation not on this worker");
            return Ok(false);
        }
        info!(?worker_id, %operation_id, %reason, ?needs_kb, "Worker declined dispatch");
        let declined_action = self
            .workers
            .peek(worker_id)
            .and_then(|worker| worker.running_action_infos.get(operation_id))
            .map(|pending| pending.action_info.inner.unique_qualifier.clone());
        self.update_action(
            worker_id,
            operation_id,
            UpdateOperationType::UpdateWithDecline(Decline { reason }),
        )
        .await?;
        if let Some(worker) = self.workers.get_mut(worker_id) {
            if !worker.is_paused {
                worker.is_paused = true;
                record_worker_state("paused", true);
            }
            // A worker that admits when idle declined for load because it
            // holds other work, whatever this scheduler last saw it hold: it
            // waits for room like any busy worker, and if this scheduler sees
            // it holding nothing, its pause lifts on the next keepalive.
            // One that does not (an older worker, or one with no cgroup
            // limit) and declines while holding nothing here may not have
            // more room however long it waits, so a pause until a keepalive
            // with enough free could hold it for good. Its pause lifts on
            // the next keepalive instead, and it is not offered that much
            // again until it reports that much free, or the action would
            // bounce between it and the queue untried.
            if !worker.admits_when_idle && worker.running_action_infos.is_empty() {
                worker.pause_needs_kb = None;
                if let Some(needs_kb) = needs_kb {
                    worker.idle_declined_kb = Some(
                        worker
                            .idle_declined_kb
                            .map_or(needs_kb, |declined_kb| declined_kb.min(needs_kb)),
                    );
                }
            } else {
                worker.pause_needs_kb = needs_kb;
            }
        }
        // A hold on this worker for the declined action outlives the
        // decline: the worker is paused until it reports room, and is
        // offered the action again then. Unless it declined the action
        // idle: it is then not offered that much again until a keepalive
        // says it has it free, which waits on the worker rather than on
        // its actions, so the hold ends and the next pass holds another.
        if let (Some(action), Some(needs_kb)) = (declined_action, needs_kb)
            && self
                .holds
                .get(worker_id)
                .is_some_and(|hold| hold.action == action)
            && self.workers.peek(worker_id).is_some_and(|worker| {
                worker
                    .idle_declined_kb
                    .is_some_and(|declined_kb| needs_kb >= declined_kb)
            })
        {
            self.end_hold(worker_id, "declined");
            let pass = self.pass_generation;
            self.hold_cooldowns.entry(action).or_insert(HoldCooldown {
                until: UNIX_EPOCH,
                idle_expiries: 0,
                seen_in: pass,
            });
        }
        Ok(true)
    }

    /// Dispatches this worker has not acknowledged within the timeout, as
    /// of its latest keepalive.
    /// A keepalive's report of what the worker is running. An acknowledged
    /// operation this scheduler holds for the worker that the report has
    /// left out twice in a row ran without its result reaching here: the
    /// store refused the write, or the worker's report of it was lost. Its
    /// slot is released and it goes back through the error path, so a result
    /// the store keeps refusing spends `max_job_retries` and ends in a
    /// failure the client sees rather than running forever. A requeue the
    /// store refuses is logged, not raised: the keepalive that carried the
    /// report must not fail over it, and the executing sweep tries again.
    /// Whether `connection` is one the worker has since replaced. A
    /// reconnected worker's earlier connection can still deliver what it
    /// queued before the loss; that predates what the worker was given since
    /// and is ignored, `what` naming it for the log.
    fn replaced_connection(&self, worker_id: &WorkerId, connection: u64, what: &str) -> bool {
        let replaced = self
            .workers
            .peek(worker_id)
            .is_some_and(|worker| worker.connection != connection);
        if replaced {
            debug!(
                ?worker_id,
                connection, "Ignoring {what} from a replaced connection"
            );
        }
        replaced
    }

    async fn running_operations_reported(
        &mut self,
        worker_id: &WorkerId,
        connection: u64,
        reported: &HashSet<OperationId>,
    ) {
        debug_assert!(
            deferring(),
            "changed under the worker lock outside a deferral"
        );
        if self.replaced_connection(worker_id, connection, "a running report") {
            return;
        }
        let Some(worker) = self.workers.0.peek_mut(worker_id) else {
            return;
        };
        let lost = worker.unreported_operations(reported);
        for operation_id in lost {
            warn!(
                ?worker_id,
                %operation_id,
                "Worker no longer reports an operation it acknowledged and sent no result for; requeuing"
            );
            record_dispatch_requeue("unreported");
            if let Err(err) = self
                .update_action(
                    worker_id,
                    &operation_id,
                    UpdateOperationType::UpdateWithError(make_err!(
                        Code::Unavailable,
                        "The worker stopped running this operation without its result reaching the scheduler"
                    )),
                )
                .await
            {
                warn!(?worker_id, %operation_id, ?err, "Could not requeue an operation the worker dropped");
            }
        }
    }

    fn unacknowledged_dispatches(
        &self,
        worker_id: &WorkerId,
        timestamp: WorkerTimestamp,
        timeout_s: u64,
    ) -> Vec<OperationId> {
        self.workers
            .peek(worker_id)
            .map(|worker| worker.unacknowledged(timestamp.saturating_sub(timeout_s)))
            .unwrap_or_default()
    }

    async fn worker_notify_kill_operation(
        &mut self,
        worker_id: &WorkerId,
        operation_id: OperationId,
        reason: &'static str,
    ) -> Result<(), Error> {
        debug_assert!(
            deferring(),
            "changed under the worker lock outside a deferral"
        );
        let Some(worker) = self.workers.get_mut(worker_id) else {
            // Gone between the snapshot and now; its actions were requeued.
            return Ok(());
        };
        // Already told, or finished in the meantime; nothing more to send.
        if !worker.running_action_infos.contains_key(&operation_id)
            || worker.is_kill_requested(&operation_id)
        {
            return Ok(());
        }
        info!(?worker_id, %operation_id, reason, "Killing operation on worker");
        if let Err(err) = worker.notify_update(WorkerUpdate::KillOperation(operation_id.clone())) {
            // A full channel is a worker that is behind, not one that is
            // gone. It keeps its place; the request is forgotten so the
            // next sweep sends the kill again.
            if err.code == Code::ResourceExhausted {
                worker.clear_kill_request(&operation_id);
                warn!(
                    ?worker_id,
                    %operation_id,
                    "Worker channel full, kill deferred to the next sweep"
                );
                return Ok(());
            }
            warn!(
                ?worker_id,
                %operation_id,
                ?err,
                "Worker command failed, removing worker"
            );
            let err = make_err!(
                Code::Internal,
                "Worker command failed, removing worker {worker_id} -- {err:?}",
            );
            return Result::<(), _>::Err(err.clone()).merge(
                self.immediate_evict_worker(
                    worker_id,
                    err,
                    true,
                    WorkerDisconnectReason::Disconnected,
                )
                .await,
            );
        }
        if let Some(asked_at) = worker
            .running_action_infos
            .get(&operation_id)
            .and_then(|pending| pending.kill_requested_at)
        {
            let deadline = asked_at
                .saturating_add(self.unacknowledged_kill_timeout_s)
                .saturating_add(1);
            self.arm(Due::Kill(worker_id.clone(), operation_id), deadline);
        }
        Ok(())
    }

    /// What a lost worker was running, as the updates that requeue it. With
    /// `fleet`, the loss may have been an action's memory, and each is given
    /// the escalation the state manager may apply.
    fn lost_operations(
        &self,
        worker_id: &WorkerId,
        running: impl IntoIterator<Item = (OperationId, PendingActionInfoData)>,
        fleet: Option<(u64, Option<u64>)>,
    ) -> Vec<LostOperation> {
        let mut lost: Vec<LostOperation> = running
            .into_iter()
            .map(|(operation_id, pending)| LostOperation {
                update: UpdateOperationType::UpdateWithDisconnect(
                    fleet.and_then(|fleet| self.loss_escalation(worker_id, &pending, fleet)),
                ),
                operation_id,
                pending,
            })
            .collect();
        // Requeued in a stable order, not the ledger's hash order.
        lost.sort_by(|a, b| a.operation_id.cmp(&b.operation_id));
        lost
    }

    /// Takes a worker that keeps its actions running out of the pool
    /// without requeuing them, for it to reconnect with. False, with
    /// nothing done, for a worker that does not keep them or is not here.
    fn detach_worker(&mut self, worker_id: &WorkerId, reason: WorkerDisconnectReason) -> bool {
        if !self
            .workers
            .peek(worker_id)
            .is_some_and(Worker::keeps_actions)
        {
            return false;
        }
        let fleet = self
            .memory_escalation
            .as_ref()
            .map(|policy| self.escalation_fleet(policy));
        let Some(mut worker) = self.remove_worker(worker_id) else {
            return false;
        };
        // Its stream ends, if the loss has not ended it already, so a worker
        // that is only silent learns it is on its own.
        worker.tx = mpsc::channel(1).0;
        let until = worker
            .last_update_timestamp
            .saturating_add(self.detach_for_s);
        self.arm(Due::HoldEnd(worker_id.clone()), until);
        info!(
            ?worker_id,
            running_actions = worker.running_action_infos.len(),
            until,
            "Worker lost its connection; holding its operations for it to reconnect"
        );
        record_worker_disconnected(reason, worker.is_draining, worker.is_paused);
        self.detached.insert(
            worker_id.clone(),
            Detached {
                worker,
                until,
                fleet,
            },
        );
        true
    }

    /// Gives a worker that just connected the operations it says it still
    /// runs and `adoptable` confirmed are its own: from `earlier`, its
    /// entry before the connection was lost, or rebuilt when another
    /// replica dispatched them. An operation it reports that is not its own
    /// any more it is told to stop. Returns what `earlier` held that the
    /// worker no longer runs, to requeue.
    fn adopt(
        &mut self,
        worker_id: &WorkerId,
        earlier: Option<Detached>,
        reported: &[OperationId],
        adoptable: Vec<(OperationId, ActionInfoWithProps)>,
    ) -> Vec<LostOperation> {
        let (mut left, fleet, earlier_draining) = match earlier {
            Some(detached) => (
                detached.worker.running_action_infos,
                detached.fleet,
                detached.worker.is_draining,
            ),
            None => (HashMap::new(), None, false),
        };
        let names = released_at_exit(&self.live_memory_veto, &self.memory_escalation);
        let Some(worker) = self.workers.peek_mut(worker_id) else {
            return self.lost_operations(worker_id, left, fleet.filter(|_| !earlier_draining));
        };
        let uploading = core::mem::take(&mut worker.uploading_on_connect);
        let mut adopted = HashSet::new();
        for (operation_id, action_info) in adoptable {
            // Reported twice, it would be charged twice.
            if adopted.contains(&operation_id) {
                continue;
            }
            let mut pending = left.remove(&operation_id).unwrap_or(PendingActionInfoData {
                action_info,
                kill_requested_at: None,
                dispatched_at: worker.last_update_timestamp,
                accepted: true,
                last_usage: None,
                missed_reports: 0,
                reported_peak_memory_kb: 0,
                overdue_cause: None,
                released: None,
            });
            // The worker runs it, whatever became of its acknowledgement, and
            // the store has it on the worker, whatever kill this replica
            // asked for before.
            pending.accepted = true;
            pending.missed_reports = 0;
            pending.kill_requested_at = None;
            // What the worker reports now, not what the last connection
            // released, decides what it holds.
            pending.released = names
                .filter(|_| uploading.contains(&operation_id))
                .map(|names| pending.releasable(&names));
            match worker.adopt_action(operation_id.clone(), pending) {
                Ok(()) => {
                    adopted.insert(operation_id);
                }
                Err(pending) => {
                    warn!(
                        ?worker_id,
                        %operation_id,
                        "Reconnected worker has no room on its ledger for an operation it runs; requeuing it"
                    );
                    left.insert(operation_id, *pending);
                }
            }
        }
        for operation_id in reported {
            if adopted.contains(operation_id) {
                continue;
            }
            info!(
                ?worker_id,
                %operation_id,
                "Reconnected worker runs an operation that is no longer its own; telling it to stop"
            );
            if let Err(err) = worker.kill_unknown_operation(operation_id) {
                warn!(?worker_id, %operation_id, ?err, "Could not tell the worker to stop the operation");
            }
        }
        info!(
            ?worker_id,
            adopted = adopted.len(),
            reported = reported.len(),
            no_longer_running = left.len(),
            "Worker reconnected with the operations it kept"
        );
        self.capacity_changed();
        self.lost_operations(worker_id, left, fleet.filter(|_| !earlier_draining))
    }

    /// Evicts the worker from the pool and puts items back into the queue if anything was being executed on it.
    /// A worker that keeps its actions running and only lost its connection
    /// is detached instead: nothing is requeued while it may reconnect.
    async fn immediate_evict_worker(
        &mut self,
        worker_id: &WorkerId,
        err: Error,
        is_disconnect: bool,
        reason: WorkerDisconnectReason,
    ) -> Result<(), Error> {
        debug_assert!(
            deferring(),
            "changed under the worker lock outside a deferral"
        );
        // A timeout is held too: the worker was told it has the window,
        // and a silent one may still be running what it holds.
        if matches!(
            reason,
            WorkerDisconnectReason::Disconnected | WorkerDisconnectReason::Timeout
        ) && self.detach_worker(worker_id, reason)
        {
            return Ok(());
        }
        let mut result = Ok(());
        // The fleet's ceiling with the lost worker still in it: the pool
        // that lost it brings up its like, and an action escalated past
        // what remains would otherwise be capped by one worker's absence.
        let fleet = self
            .memory_escalation
            .as_ref()
            .map(|policy| self.escalation_fleet(policy));
        if let Some(mut worker) = self.remove_worker(worker_id) {
            self.census
                .leave(worker_id, worker.last_update_timestamp.saturating_mul(1000));
            // Log every eviction here rather than in each caller, so a worker
            // can never leave the pool unexplained. Without this, a worker that
            // vanished mid-build left nothing on the scheduler side to
            // attribute it to, and the only visible symptom was the worker
            // reconnecting with a fresh id.
            info!(
                ?worker_id,
                is_disconnect,
                running_actions = worker.running_action_infos.len(),
                reason = %err.message_string(),
                "Evicting worker from pool"
            );
            record_worker_disconnected(reason, worker.is_draining, worker.is_paused);
            // We don't care if we fail to send message to worker, this is only a best attempt.
            drop(worker.notify_update(WorkerUpdate::Disconnect));
            // Whatever took the worker away (its stream ended, it timed
            // out, a command to it failed, an operator removed it), the
            // action running on it did nothing wrong: it is a worker loss
            // with its own budget, not an attempt the action spent.
            // A worker that went away on its own may have been OOM-killed as a
            // whole; one removed, drained, shut down or evicted for an
            // unacknowledged kill was not, and escalates nothing.
            let memory_plausible = matches!(
                reason,
                WorkerDisconnectReason::Disconnected
                    | WorkerDisconnectReason::Timeout
                    | WorkerDisconnectReason::Error
            ) && !worker.is_draining;
            let lost = self.lost_operations(
                worker_id,
                worker.running_action_infos.drain(),
                fleet.filter(|_| memory_plausible),
            );
            result = requeue_lost_operations(
                self.worker_state_manager.as_ref(),
                self.attempt_events.as_ref(),
                worker_id,
                lost,
                &err.message_string(),
            )
            .await;
        }
        // Note: Calling this many time is very cheap, it'll only trigger `do_try_match` once.
        // TODO(palfrey) This should be moved to inside the Workers struct.
        self.capacity_changed();
        result
    }
}

#[derive(Debug, MetricsComponent)]
pub struct ApiWorkerScheduler {
    #[metric]
    inner: Mutex<ApiWorkerSchedulerImpl>,
    /// See `ApiWorkerSchedulerImpl::capacity_generation`; read here without
    /// the lock.
    capacity_generation: Arc<AtomicU64>,
    #[metric(group = "platform_property_manager")]
    platform_property_manager: Arc<PlatformPropertyManager>,

    #[metric(
        help = "Timeout of how long to evict workers if no response in this given amount of time in seconds."
    )]
    worker_timeout_s: u64,
    #[metric(
        help = "How long a sent kill may go unacknowledged before the worker is evicted, in seconds."
    )]
    unacknowledged_kill_timeout_s: u64,
    #[metric(
        help = "How long a dispatch may go unacknowledged before it is requeued untried, in seconds; 0 is off."
    )]
    dispatch_ack_timeout_s: u64,
    /// Shared worker registry for checking worker liveness.
    worker_registry: SharedWorkerRegistry,

    /// Performance metrics for observability.
    metrics: Arc<SchedulerMetrics>,

    /// Channel for publishing origin events such as worker-observed action
    /// resource usage. `None` when origin events are disabled.
    maybe_origin_event_tx: Option<mpsc::Sender<OriginEvent>>,

    /// Where a `historical_resource` parent keeps what each kind of action
    /// used; every sampled usage report goes in. `None` without one.
    resource_sketch: Option<Arc<ResourceSketch>>,

    /// The memory property the escalation policy reads, so a kill at a
    /// reservation the worker did not echo can still be filed at it.
    memory_property: Option<String>,

    /// The last listing of what the store has executing on each worker,
    /// and when it was taken; see `requeue_unreported`.
    executing_listing: Mutex<Option<(WorkerTimestamp, Arc<ExecutingByWorker>)>>,

    /// See `send_keepalives`.
    keepalives: parking_lot::Mutex<Keepalives>,

    /// See `WorkerScheduler::leadership`.
    leadership: OnceLock<Arc<Leadership>>,

    /// The same as `ApiWorkerSchedulerImpl::pod_facts`, read without the
    /// scheduler lock.
    pod_facts: Arc<PodFacts>,

    /// The scheduler's timer wheel, shared with the inner state that arms it.
    liveness: Arc<OnceLock<Arc<LivenessWheel>>>,

    /// The census the inner state keeps, read here without the lock.
    census: Arc<FleetCensus>,
}

/// The connections of the workers that named themselves, which keepalives
/// reach without the scheduler lock, and when they were last sent one.
#[derive(Debug, Default)]
struct Keepalives {
    sent_at: WorkerTimestamp,
    to: HashMap<WorkerId, mpsc::WeakSender<UpdateForWorker>>,
}

impl ApiWorkerScheduler {
    /// Removes the worker, unless `connection` is one it has since replaced.
    async fn remove_worker_unless_replaced(
        &self,
        worker_id: &WorkerId,
        connection: Option<u64>,
    ) -> Result<(), Error> {
        let (result, durable) = self
            .decide_under_lock(async |inner| {
                if connection.is_some_and(|connection| {
                    inner.replaced_connection(worker_id, connection, "a going away")
                }) {
                    return Ok(());
                }
                self.worker_registry.remove_worker(worker_id).await;
                inner
                    .immediate_evict_worker(
                        worker_id,
                        make_err!(Code::Internal, "Received request to remove worker"),
                        false,
                        WorkerDisconnectReason::Removed,
                    )
                    .await
            })
            .await;
        durable.and(result)
    }

    /// Whether `worker_id`, connected to this scheduler, still holds
    /// `operation_id`. `None` when the worker is not connected here.
    pub async fn running_on_worker(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Option<OnWorker> {
        let inner = self.inner.lock().await;
        // Held whether or not the worker is still connected: its result is
        // the attempt's outcome either way. Only for the worker that sent
        // it, though: once the record is another worker's, that is a new
        // attempt and the result is not its outcome.
        if let Some(stage) = inner.lost_results.stage(worker_id, operation_id) {
            return Some(OnWorker::ResultHeld(Box::new(stage.clone())));
        }
        inner.workers.peek(worker_id).map(|worker| {
            if worker.running_action_infos.contains_key(operation_id) {
                OnWorker::Running
            } else {
                OnWorker::NotRunning
            }
        })
    }

    /// Tells the worker to stop an operation it still runs past the
    /// executing ceiling. The operation is queued again once the worker no
    /// longer runs it; a worker that does not answer is removed after
    /// `unacknowledged_kill_timeout_s`, which queues it as well.
    /// Tells a worker to stop an operation no client waits on any more; the
    /// operation is complete already.
    pub async fn kill_abandoned_operation(
        &self,
        worker_id: &WorkerId,
        operation_id: OperationId,
    ) -> Result<(), Error> {
        let (result, durable) = self
            .decide_under_lock(async |inner| {
                inner
                    .worker_notify_kill_operation(
                        worker_id,
                        operation_id,
                        "no client waits on it any more",
                    )
                    .await
            })
            .await;
        durable.and(result)
    }

    pub async fn kill_overdue_operation(
        &self,
        worker_id: &WorkerId,
        operation_id: OperationId,
        cause: String,
    ) -> Result<(), Error> {
        let (result, durable) = self
            .decide_under_lock(async |inner| {
                if let Some(pending) = inner
                    .workers
                    .peek_mut(worker_id)
                    .and_then(|worker| worker.running_action_infos.get_mut(&operation_id))
                {
                    pending.overdue_cause = Some(cause);
                }
                inner
                    .worker_notify_kill_operation(
                        worker_id,
                        operation_id,
                        "past the executing ceiling",
                    )
                    .await
            })
            .await;
        durable.and(result)
    }

    /// Forgets a result the sweep held: written, it reports the attempt's
    /// end as the worker's own update would have; stale, it is dropped.
    pub async fn settle_held_result(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        written: bool,
    ) {
        let mut inner = self.inner.lock().await;
        let Some((action_info, stage)) = inner.lost_results.take(worker_id, operation_id) else {
            return;
        };
        let Some((reason, detail)) = written
            .then(|| attempt_end_reason(&UpdateOperationType::UpdateWithActionStage(stage)))
            .flatten()
        else {
            return;
        };
        publish_attempt_ended(
            inner.attempt_events.as_ref(),
            &action_info,
            worker_id,
            operation_id,
            reason,
            detail,
        );
    }

    /// Reports an attempt the executing sweep ended on `worker_id`: timed out
    /// while the worker still held it, or requeued after the state manager
    /// refused its result. Nothing is published when the attempt's start is
    /// no longer known, as for the last leader's worker.
    pub async fn report_swept_attempt(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        reason: AttemptEndReason,
        detail: String,
    ) {
        let mut inner = self.inner.lock().await;
        let held = inner
            .workers
            .peek(worker_id)
            .and_then(|worker| worker.running_action_infos.get(operation_id))
            .map(|pending| pending.action_info.clone());
        let Some(action_info) = held.or_else(|| {
            inner
                .lost_results
                .take(worker_id, operation_id)
                .map(|(action_info, _)| action_info)
        }) else {
            return;
        };
        publish_attempt_ended(
            inner.attempt_events.as_ref(),
            &action_info,
            worker_id,
            operation_id,
            reason,
            detail,
        );
    }

    #[expect(clippy::too_many_arguments)]
    pub fn new(
        worker_state_manager: Arc<dyn WorkerStateManager>,
        platform_property_manager: Arc<PlatformPropertyManager>,
        allocation_strategy: WorkerAllocationStrategy,
        live_memory_veto: Option<String>,
        live_disk_veto: Option<String>,
        memory_escalation: Option<MemoryEscalationSpec>,
        reservation_hold: Option<ReservationHoldSpec>,
        outcome_tripwire: Option<WorkerOutcomeTripwireSpec>,
        worker_change_notify: Arc<Notify>,
        worker_timeout_s: u64,
        unacknowledged_kill_timeout_s: u64,
        dispatch_ack_timeout_s: u64,
        worker_registry: SharedWorkerRegistry,
        maybe_origin_event_tx: Option<mpsc::Sender<OriginEvent>>,
        resource_sketch: Option<Arc<ResourceSketch>>,
    ) -> Arc<Self> {
        debug_assert!(
            reservation_hold.is_none_or(|hold| hold.hold_after_s > 0 && hold.max_hold_s > 0),
            "reservation_hold.hold_after_s and max_hold_s must be above zero; the factory refuses them"
        );
        let capacity_generation = Arc::new(AtomicU64::new(0));
        let pod_facts = Arc::new(PodFacts::default());
        let liveness = Arc::new(OnceLock::new());
        let census = Arc::new(FleetCensus::new(platform_property_manager.clone()));
        let memory_property = memory_escalation
            .as_ref()
            .map(|policy| policy.property.clone());
        Arc::new(Self {
            inner: Mutex::new(ApiWorkerSchedulerImpl {
                workers: Workers(LruCache::unbounded()),
                worker_state_manager,
                allocation_strategy,
                live_memory_veto,
                live_disk_veto,
                memory_escalation,
                reservation_hold,
                outcome_tripwire,
                attempt_events: maybe_origin_event_tx.clone(),
                lost_results: LostResults::default(),
                holds: HashMap::new(),
                holds_by_action: HashMap::new(),
                hold_cooldowns: HashMap::new(),
                pass_generation: 0,
                worker_change_notify,
                capacity_generation: capacity_generation.clone(),
                worker_registry: worker_registry.clone(),
                detached: HashMap::new(),
                pod_facts: pod_facts.clone(),
                detach_for_s: worker_timeout_s
                    .saturating_mul(2)
                    .saturating_add(ADOPTION_WINDOW.as_secs()),
                silence_timeout_s: worker_timeout_s,
                unacknowledged_kill_timeout_s,
                liveness: liveness.clone(),
                shutting_down: false,
                capability_index: WorkerCapabilityIndex::new(),
                fleet_generation: 0,
                fleet_shape_set: BTreeSet::new(),
                static_verdicts: HashMap::new(),
                census: census.clone(),
                census_generation: 0,
                escalate_cpu: resource_sketch
                    .as_ref()
                    .is_none_or(|sketch| sketch.policy().shape != ReservationShape::Dimension),
                shape_fit: false,
            }),
            platform_property_manager,
            worker_timeout_s,
            unacknowledged_kill_timeout_s,
            dispatch_ack_timeout_s,
            worker_registry,
            metrics: Arc::new(SchedulerMetrics::default()),
            maybe_origin_event_tx,
            resource_sketch,
            memory_property,
            capacity_generation,
            executing_listing: Mutex::new(None),
            keepalives: parking_lot::Mutex::default(),
            leadership: OnceLock::new(),
            pod_facts,
            liveness,
            census,
        })
    }

    /// How best fit ranks, from the scheduler's `best_fit_score`: unset is
    /// leftover, or shape where sizing goes by dimension and
    /// `SHAPE_FIT_UNDER_DIMENSION` says so. Called once, at construction.
    pub fn set_best_fit_score(&self, score: Option<BestFitScore>) {
        let by_dimension = self
            .resource_sketch
            .as_ref()
            .is_some_and(|sketch| sketch.policy().shape == ReservationShape::Dimension);
        let shape_fit = match score {
            Some(BestFitScore::Shape) => true,
            Some(BestFitScore::Leftover) => false,
            None => by_dimension && SHAPE_FIT_UNDER_DIMENSION,
        };
        // Nothing else holds the lock before the scheduler is handed out.
        if let Some(mut inner) = self.inner.try_lock() {
            inner.shape_fit = shape_fit;
        }
    }

    /// Every registration, connected or detached, for the admin view, with
    /// what lists the operations and how long the lock was held. Copies
    /// only: nothing else is done under the lock.
    pub async fn view_registrations(
        &self,
    ) -> (Vec<Registration>, Arc<dyn WorkerStateManager>, Duration) {
        let inner = self.inner.lock().await;
        let held_since = Instant::now();
        let row = |worker: &Worker, connected: bool| {
            let held = inner.holds.contains_key(&worker.id);
            Registration {
                summary: summary_of(worker),
                connected,
                registered_at_ms: worker.registered_at.saturating_mul(1000),
                drain: worker.drain,
                // The dispatch predicate's own terms; memory is per action,
                // in `free_memory_kb`.
                free_slots: if !connected || held || !worker.can_accept_work() {
                    Some(0)
                } else {
                    (worker.max_inflight_tasks > 0).then(|| {
                        u32::try_from(
                            worker
                                .max_inflight_tasks
                                .saturating_sub(worker.running_action_infos.len() as u64),
                        )
                        .unwrap_or(u32::MAX)
                    })
                },
            }
        };
        let registrations = inner
            .workers
            .iter()
            .map(|(_, worker)| row(worker, true))
            .chain(
                inner
                    .detached
                    .values()
                    .map(|detached| row(&detached.worker, false)),
            )
            .collect();
        let worker_state_manager = inner.worker_state_manager.clone();
        let held = held_since.elapsed();
        drop(inner);
        (registrations, worker_state_manager, held)
    }

    /// What this scheduler keeps per worker pod.
    pub const fn pod_facts(&self) -> &Arc<PodFacts> {
        &self.pod_facts
    }

    /// Drains every registration of `pod`, connected or held, and every
    /// later one; or lifts that, leaving a worker's own drain. Decided under
    /// the lock and waited for outside it: the registrations, and whether
    /// the record landed within `within` (always, without a journal).
    pub async fn drain_pod(
        &self,
        pod: &str,
        draining: bool,
        now: SystemTime,
        within: Duration,
    ) -> Result<(Vec<DrainedRegistration>, bool), Error> {
        let (registrations, ticket) = {
            let mut inner = self.inner.lock().await;
            let (drain, ticket) = self.pod_facts.set_drain(pod, draining, now);
            let liftable = |worker: &Worker| {
                draining
                    || worker
                        .drain
                        .is_none_or(|drain| drain.source != DrainSource::Worker)
            };
            let mine: Vec<WorkerId> = inner
                .workers
                .iter()
                .filter(|(worker_id, worker)| pod_of(&worker_id.0) == Some(pod) && liftable(worker))
                .map(|(worker_id, _)| worker_id.clone())
                .collect();
            for worker_id in &mine {
                inner.set_drain_worker(worker_id, drain)?;
            }
            for (worker_id, detached) in &mut inner.detached {
                if pod_of(&worker_id.0) == Some(pod) && liftable(&detached.worker) {
                    detached.worker.is_draining = draining;
                    detached.worker.drain = drain.filter(|_| draining);
                }
            }
            let row = |worker: &Worker, connected: bool| DrainedRegistration {
                id: worker.id.0.clone(),
                connected,
                running_actions: u32::try_from(worker.running_action_infos.len())
                    .unwrap_or(u32::MAX),
                is_draining: worker.is_draining,
            };
            let registrations = inner
                .workers
                .iter()
                .filter(|(worker_id, _)| pod_of(&worker_id.0) == Some(pod))
                .map(|(_, worker)| row(worker, true))
                .chain(
                    inner
                        .detached
                        .iter()
                        .filter(|(worker_id, _)| pod_of(&worker_id.0) == Some(pod))
                        .map(|(_, detached)| row(&detached.worker, false)),
                )
                .collect();
            (registrations, ticket)
        };
        let landed = match (ticket, self.pod_facts.journal()) {
            (Some(ticket), Some(journal)) => journal.landed(ticket, within).await?,
            _ => true,
        };
        Ok((registrations, landed))
    }

    /// How long a dispatch to `worker` may go unacknowledged: the configured
    /// window, for every worker; else, for a worker that named itself (it
    /// acknowledges every dispatch), the worker timeout and the minute its
    /// keepalive is built to outlast a stalled runtime by, which an
    /// acknowledgement is not. An older worker gets none.
    fn ack_window(&self, worker: &Worker) -> Option<u64> {
        if self.dispatch_ack_timeout_s > 0 {
            return Some(self.dispatch_ack_timeout_s);
        }
        (worker.id_chosen_by == WorkerIdChosenBy::Worker).then(|| {
            self.worker_timeout_s
                .saturating_add(ACK_STALL_GRACE.as_secs())
        })
    }

    /// Gives the worker scheduler its scheduler's timer wheel.
    pub fn set_liveness(&self, liveness: Arc<LivenessWheel>) {
        drop(self.liveness.set(liveness));
    }

    /// Whether a backstop scan found `key` more than two seconds past its
    /// `deadline` with no current turn on the wheel: the wheel's miss.
    fn missed(&self, key: &Due, deadline: WorkerTimestamp, now: WorkerTimestamp) -> bool {
        let Some(liveness) = self.liveness.get() else {
            return false;
        };
        let slack = BACKSTOP_SLACK.as_secs();
        deadline.saturating_add(slack) < now
            && liveness.deadline(key).is_none_or(|at| {
                at.duration_since(UNIX_EPOCH)
                    .is_ok_and(|at| at.as_secs().saturating_add(slack) < now)
            })
    }

    /// A connected worker's lease came due: timed out as the timeout scan
    /// does, or armed again for when it could be.
    pub async fn fire_lease(
        &self,
        worker_id: &WorkerId,
        now_timestamp: WorkerTimestamp,
    ) -> Result<(), Error> {
        let (result, durable) = self
            .decide_under_lock(async |inner| {
                let Some(worker) = inner.workers.peek(worker_id) else {
                    return Ok(());
                };
                let local = worker.last_update_timestamp;
                let registry = self
                    .worker_registry
                    .get_worker_last_seen(worker_id)
                    .await
                    .and_then(|seen| seen.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |seen| seen.as_secs());
                let deadline = local.max(registry).saturating_add(self.worker_timeout_s);
                if deadline > now_timestamp {
                    inner.arm(Due::Lease(worker_id.clone()), deadline);
                    return Ok(());
                }
                warn!(?worker_id, "Worker timed out, removing from pool");
                let err = make_err!(
                    Code::Internal,
                    "Worker {worker_id} timed out, removing from pool"
                );
                let result = inner
                    .immediate_evict_worker(worker_id, err, false, WorkerDisconnectReason::Timeout)
                    .await;
                if let Some(detached) = inner.detached.get(worker_id) {
                    self.worker_registry
                        .detach_worker(worker_id, UNIX_EPOCH + Duration::from_secs(detached.until))
                        .await;
                }
                result
            })
            .await;
        durable.and(result)
    }

    /// A kill's answer came due: a worker that has not answered it is
    /// removed, as the timeout scan does.
    pub async fn fire_kill(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        now_timestamp: WorkerTimestamp,
    ) -> Result<(), Error> {
        let (result, durable) = self
            .decide_under_lock(async |inner| {
                let Some(asked_at) = inner
                    .workers
                    .peek(worker_id)
                    .and_then(|worker| worker.running_action_infos.get(operation_id))
                    .and_then(|pending| pending.kill_requested_at)
                else {
                    return Ok(());
                };
                let deadline = asked_at.saturating_add(self.unacknowledged_kill_timeout_s);
                if deadline >= now_timestamp {
                    inner.arm(
                        Due::Kill(worker_id.clone(), operation_id.clone()),
                        deadline.saturating_add(1),
                    );
                    return Ok(());
                }
                warn!(
                    ?worker_id,
                    unacknowledged_kill_timeout_s = self.unacknowledged_kill_timeout_s,
                    "Worker did not acknowledge a kill in time, removing from pool"
                );
                let err = make_err!(
                    Code::Internal,
                    "Worker {worker_id} did not acknowledge a kill within {}s, removing from pool",
                    self.unacknowledged_kill_timeout_s
                );
                let result = inner
                    .immediate_evict_worker(
                        worker_id,
                        err,
                        false,
                        WorkerDisconnectReason::KillUnacknowledged,
                    )
                    .await;
                if let Some(detached) = inner.detached.get(worker_id) {
                    self.worker_registry
                        .detach_worker(worker_id, UNIX_EPOCH + Duration::from_secs(detached.until))
                        .await;
                }
                result
            })
            .await;
        durable.and(result)
    }

    /// A hold came due: what the workers whose holds have ended held is
    /// queued again, as the timeout scan does. A refusal for the lease
    /// comes back, so the wheel stops firing.
    pub async fn fire_hold_ends(&self, now_timestamp: WorkerTimestamp) -> Result<(), Error> {
        self.requeue_unadopted_workers(now_timestamp).await
    }

    /// The leadership of the scheduler this serves; set once.
    pub fn set_leadership(&self, leadership: Arc<Leadership>) {
        drop(self.leadership.set(leadership));
    }

    /// This process leads now: workers the last leader had are held for
    /// `hold` (see `WorkerRegistry::hold_after_takeover`), and what is
    /// queued is matched at once.
    pub async fn take_over(&self, hold: Duration) {
        self.worker_registry.hold_after_takeover(hold);
        self.inner.lock().await.worker_change_notify.notify_one();
    }

    /// This process no longer leads: every worker's stream ends, with no
    /// `Disconnect` and nothing written. A worker that keeps its actions
    /// goes on with them and reconnects to the leader, whose hold covers
    /// what the others ran. What was held here goes too.
    pub async fn step_down(&self) {
        let mut inner = self.inner.lock().await;
        let connected: Vec<WorkerId> = inner
            .workers
            .iter()
            .map(|(worker_id, _)| worker_id.clone())
            .collect();
        let held: Vec<WorkerId> = inner
            .detached
            .drain()
            .map(|(worker_id, _)| worker_id)
            .collect();
        for worker_id in &connected {
            drop(inner.remove_worker(worker_id));
        }
        inner.census.forget_workers();
        drop(inner);
        self.keepalives.lock().to.clear();
        for worker_id in connected.iter().chain(&held) {
            self.worker_registry.remove_worker(worker_id).await;
        }
        info!(
            connected = connected.len(),
            held = held.len(),
            "No longer leading; every worker stream ended"
        );
    }

    /// Whether no worker is connected: the leader has the whole fleet.
    pub async fn no_worker_anywhere(&self) -> bool {
        self.inner.lock().await.workers.is_empty()
    }

    /// The capacity generation as of now; see `find_worker_for_action_observed`.
    pub fn capacity_generation(&self) -> u64 {
        self.capacity_generation.load(Ordering::Relaxed)
    }

    /// Returns a reference to the worker registry.
    pub const fn worker_registry(&self) -> &SharedWorkerRegistry {
        &self.worker_registry
    }

    /// Runs `decide` under the worker lock. The operations it changes are
    /// changed in memory there; their journal batch is waited for once the
    /// lock is let go, so nobody queues behind a store round trip. Returns
    /// what `decide` returned and the outcome of that wait, `not_leader`
    /// when the store refused the batch, which goes before any other answer
    /// and is never tried again. Inside an enclosing deferral (a
    /// matching pass) that one waits and this wait is `Ok(())`, which then
    /// proves nothing: only the outermost caller may answer anyone.
    async fn decide_under_lock<T>(
        &self,
        decide: impl AsyncFnOnce(&mut ApiWorkerSchedulerImpl) -> T,
    ) -> (T, Result<(), Error>) {
        let (decided, deferred) = deferring_durability(async {
            let mut inner = self.inner.lock().await;
            decide(&mut inner).await
        })
        .await;
        (decided, deferred.durable().await)
    }

    /// `dispatched_at` is the scheduler's clock at the send; the
    /// acknowledgement timeout counts from it.
    pub async fn worker_notify_run_action(
        &self,
        worker_id: WorkerId,
        operation_id: OperationId,
        action_info: ActionInfoWithProps,
        dispatched_at: WorkerTimestamp,
    ) -> Result<(), Error> {
        self.metrics
            .actions_dispatched
            .fetch_add(1, Ordering::Relaxed);
        let (result, durable) = self
            .decide_under_lock(async |inner| {
                inner
                    .worker_notify_run_action(worker_id, operation_id, action_info, dispatched_at)
                    .await
            })
            .await;
        durable.and(result)
    }

    /// Which of the operations a reconnecting worker says it still runs are
    /// executing on it, or within the takeover hold still queued and now
    /// assigned to it, each with its action, and when the worker's hold
    /// here ended as the reads began, if it was held. A store that cannot be
    /// read is an error, not an answer: the worker connects again rather
    /// than be told to stop work that may still be its own.
    async fn adoptable_operations(
        &self,
        worker_id: &WorkerId,
        reported: &[OperationId],
    ) -> Result<
        (
            Vec<(OperationId, ActionInfoWithProps)>,
            Option<WorkerTimestamp>,
        ),
        Error,
    > {
        let (worker_state_manager, held_until) = {
            let inner = self.inner.lock().await;
            let held_until = inner
                .detached
                .get(worker_id)
                .filter(|_| !reported.is_empty())
                .map(|detached| detached.until);
            (inner.worker_state_manager.clone(), held_until)
        };
        // Only then can a leader before this one have dispatched what the
        // store still has queued.
        let after_takeover = self.worker_registry.within_takeover_hold();
        // Owned, so the checks are not tied to the borrow of `reported`.
        let checks = reported.iter().cloned().map(|operation_id| {
            let worker_state_manager = worker_state_manager.clone();
            let platform_property_manager = self.platform_property_manager.clone();
            let worker_id = worker_id.clone();
            async move {
                let mut found = worker_state_manager
                    .executing_action(&operation_id, &worker_id)
                    .await?;
                if found.is_none() && after_takeover {
                    found = worker_state_manager
                        .claim_queued_action(&operation_id, &worker_id)
                        .await?;
                }
                let Some((action_info, origin_metadata, start_event_id)) = found else {
                    return Ok(None);
                };
                let platform_properties = platform_property_manager
                    .make_platform_properties(action_info.platform_properties.clone())?;
                Ok(Some((
                    operation_id,
                    ActionInfoWithProps {
                        inner: action_info,
                        platform_properties,
                        origin_metadata: origin_metadata.unwrap_or_default(),
                        scheduler_start_execute_event_id: start_event_id,
                    },
                )))
            }
        });
        let checked: Vec<Result<Option<(OperationId, ActionInfoWithProps)>, Error>> =
            futures::stream::iter(checks.collect::<Vec<_>>())
                .buffer_unordered(MAX_CONCURRENT_ADOPTION_CHECKS)
                .collect()
                .await;
        let mut adoptable = Vec::with_capacity(checked.len());
        for found in checked {
            adoptable.extend(found?);
        }
        Ok((adoptable, held_until))
    }

    /// Requeues what the store has executing on `worker_id`, reconnecting
    /// with `reported`, that it neither reports nor is held here for. Such
    /// an operation was dispatched over a connection the worker had to the
    /// leader before this one: its process restarted in place and lost it,
    /// or the dispatch never reached it. Read only while the hold after
    /// taking the lease runs, since only then can such a connection have
    /// been, and before the worker joins the pool, so nothing requeued here
    /// can have been sent to it since.
    async fn requeue_unreported(
        &self,
        worker_id: &WorkerId,
        reported: &[OperationId],
        now: WorkerTimestamp,
    ) -> Result<(), Error> {
        if !self.worker_registry.within_takeover_hold() {
            return Ok(());
        }
        // What this replica holds goes through its own hold, which keeps
        // its loss evidence.
        let (worker_state_manager, attempt_events, accounted) = {
            let inner = self.inner.lock().await;
            let mut accounted: HashSet<OperationId> = reported.iter().cloned().collect();
            if let Some(worker) = inner.workers.peek(worker_id) {
                accounted.extend(worker.running_action_infos.keys().cloned());
            }
            if let Some(detached) = inner.detached.get(worker_id) {
                accounted.extend(detached.worker.running_action_infos.keys().cloned());
            }
            (
                inner.worker_state_manager.clone(),
                inner.attempt_events.clone(),
                accounted,
            )
        };
        let listing = {
            let mut listing = self.executing_listing.lock().await;
            match &*listing {
                Some((taken_at, by_worker))
                    if now.saturating_sub(*taken_at) < EXECUTING_LISTING_MAX_AGE_S =>
                {
                    by_worker.clone()
                }
                _ => {
                    let by_worker = Arc::new(worker_state_manager.executing_by_worker().await?);
                    *listing = Some((now, by_worker.clone()));
                    by_worker
                }
            }
        };
        let mut lost = Vec::new();
        for operation_id in listing.get(worker_id).into_iter().flatten() {
            if accounted.contains(operation_id) {
                continue;
            }
            // The listing can be a few seconds old.
            let Some((action_info, origin_metadata, start_event_id)) = worker_state_manager
                .executing_action(operation_id, worker_id)
                .await?
            else {
                continue;
            };
            let platform_properties = self
                .platform_property_manager
                .make_platform_properties(action_info.platform_properties.clone())?;
            lost.push(LostOperation {
                operation_id: operation_id.clone(),
                pending: PendingActionInfoData {
                    action_info: ActionInfoWithProps {
                        inner: action_info,
                        platform_properties,
                        origin_metadata: origin_metadata.unwrap_or_default(),
                        scheduler_start_execute_event_id: start_event_id,
                    },
                    kill_requested_at: None,
                    dispatched_at: now,
                    accepted: true,
                    last_usage: None,
                    missed_reports: 0,
                    reported_peak_memory_kb: 0,
                    overdue_cause: None,
                    released: None,
                },
                update: UpdateOperationType::UpdateWithDisconnect(None),
            });
        }
        if !lost.is_empty() {
            info!(
                ?worker_id,
                requeued = lost.len(),
                "Reconnected worker does not run what another connection was given; requeuing it"
            );
        }
        requeue_lost_operations(
            worker_state_manager.as_ref(),
            attempt_events.as_ref(),
            worker_id,
            lost,
            "The worker reconnected without this operation",
        )
        .await
    }

    /// Requeues what detached workers were running once their time to
    /// reconnect has passed, all in one batch waited for once. A refusal for
    /// the lease stops the rest and comes back.
    async fn requeue_unadopted_workers(&self, now_timestamp: WorkerTimestamp) -> Result<(), Error> {
        let (requeued, durable) = self
            .decide_under_lock(async |inner| {
                let mut expired: Vec<WorkerId> = inner
                    .detached
                    .iter()
                    .filter(|(_, detached)| detached.until <= now_timestamp)
                    .map(|(worker_id, _)| worker_id.clone())
                    .collect();
                expired.sort_by(|a, b| a.0.cmp(&b.0));
                for worker_id in expired {
                    let Some(detached) = inner.detached.remove(&worker_id) else {
                        continue;
                    };
                    inner.census.leave(
                        &worker_id,
                        detached.worker.last_update_timestamp.saturating_mul(1000),
                    );
                    warn!(
                        ?worker_id,
                        running_actions = detached.worker.running_action_infos.len(),
                        "Detached worker did not reconnect in time; requeuing its operations"
                    );
                    let lost = inner.lost_operations(
                        &worker_id,
                        detached.worker.running_action_infos,
                        detached.fleet.filter(|_| !detached.worker.is_draining),
                    );
                    self.worker_registry.remove_worker(&worker_id).await;
                    if lost.is_empty() {
                        continue;
                    }
                    // Under the lock, so a reconnect that read the store before
                    // these changes finds the hold gone, and is refused.
                    if let Err(err) = requeue_lost_operations(
                        inner.worker_state_manager.as_ref(),
                        inner.attempt_events.as_ref(),
                        &worker_id,
                        lost,
                        "The worker lost its connection and did not reconnect in time",
                    )
                    .await
                    {
                        warn!(
                            ?worker_id,
                            ?err,
                            "Could not requeue a detached worker's operations"
                        );
                        // The lease is another's: it would refuse the rest too.
                        if is_not_leader(&err) {
                            return Err(err);
                        }
                    }
                }
                Ok(())
            })
            .await;
        if let Err(err) = &durable {
            warn!(
                ?err,
                "The requeue of detached workers' operations did not reach the journal"
            );
        }
        durable.and(requeued)
    }

    /// A keepalive, or another message standing in for one. Only a
    /// keepalive carries a load and lifts a pause; anything else refreshes
    /// the timestamp and runs the acknowledgement sweep.
    async fn refresh_worker(
        &self,
        worker_id: &WorkerId,
        timestamp: WorkerTimestamp,
        load: Option<WorkerLoad>,
        keepalive: bool,
    ) -> Result<(), Error> {
        let (refreshed, durable) = self
            .decide_under_lock(async |inner| {
                inner
                    .refresh_lifetime(worker_id, timestamp, load, keepalive)
                    .err_tip(|| "Error refreshing lifetime in worker_keep_alive_received()")?;
                let window = inner
                    .workers
                    .peek(worker_id)
                    .and_then(|worker| self.ack_window(worker));
                if let Some(window_s) = window {
                    let was_paused = inner
                        .workers
                        .peek(worker_id)
                        .is_some_and(|worker| worker.is_paused);
                    let stale = inner.unacknowledged_dispatches(worker_id, timestamp, window_s);
                    for operation_id in stale {
                        warn!(
                            ?worker_id,
                            %operation_id,
                            timeout_s = window_s,
                            "Dispatch never acknowledged, requeuing untried"
                        );
                        match inner
                            .dispatch_declined(
                                worker_id,
                                &operation_id,
                                "unacknowledged".to_string(),
                                None,
                            )
                            .await
                        {
                            Ok(true) => {
                                self.metrics
                                    .dispatches_unacknowledged
                                    .fetch_add(1, Ordering::Relaxed);
                                record_dispatch_requeue("unacknowledged");
                            }
                            Ok(false) => {}
                            Err(err) => {
                                warn!(
                                    ?worker_id,
                                    %operation_id,
                                    ?err,
                                    "Could not requeue unacknowledged dispatch"
                                );
                            }
                        }
                    }
                    // Under the derived window the worker stays in the pool: its
                    // lease judges it, and a pause would wait on a keepalive.
                    if self.dispatch_ack_timeout_s == 0
                        && !was_paused
                        && let Some(worker) = inner.workers.get_mut(worker_id)
                        && worker.is_paused
                    {
                        worker.is_paused = false;
                        worker.pause_needs_kb = None;
                        record_worker_state("paused", false);
                    }
                }
                Ok(())
            })
            .await;
        durable.and(refreshed)?;
        let now = UNIX_EPOCH + Duration::from_secs(timestamp);
        self.worker_registry
            .update_worker_heartbeat(worker_id, now)
            .await;
        Ok(())
    }

    pub async fn running_action_info(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Option<ActionInfoWithProps> {
        let inner = self.inner.lock().await;
        inner
            .workers
            .peek(worker_id)
            .and_then(|worker| worker.running_action_infos.get(operation_id))
            .map(|pending_action_info| pending_action_info.action_info.clone())
    }

    /// Returns the scheduler metrics for observability.
    #[must_use]
    pub const fn get_metrics(&self) -> &Arc<SchedulerMetrics> {
        &self.metrics
    }

    /// A counter that changes every time a worker joins or leaves.
    pub async fn fleet_generation(&self) -> u64 {
        self.inner.lock().await.fleet_generation
    }

    /// The workers held for a queued action right now.
    pub async fn held_workers_for_test(&self) -> Vec<WorkerId> {
        self.inner.lock().await.holds.keys().cloned().collect()
    }

    /// Attempts to find a worker that is capable of running this action.
    // TODO(palfrey) This algorithm is not very efficient. Simple testing using a tree-like
    // structure showed worse performance on a 10_000 worker * 7 properties * 1000 queued tasks
    // simulation of worst cases in a single threaded environment.
    pub async fn find_worker_for_action(
        &self,
        platform_properties: &PlatformProperties,
        full_worker_logging: bool,
        now: SystemTime,
        asking: Option<QueuedAction<'_>>,
    ) -> MatchOutcome {
        self.find_worker_for_action_observed(platform_properties, full_worker_logging, now, asking)
            .await
            .0
    }

    /// A matching pass is about to read the queue; returns the pass, for
    /// `end_pass_holds`.
    pub async fn begin_pass_holds(&self) -> u64 {
        self.inner.lock().await.begin_pass_holds()
    }

    /// The pass read the whole queue: release the holds no pass since it
    /// began has met, and the ones past their time.
    pub async fn end_pass_holds(&self, pass: u64, now: SystemTime) {
        self.inner.lock().await.end_pass_holds(pass, now);
    }

    /// `find_worker_for_action`, also returning the capacity generation read
    /// under the same lock as the placement. A pass compares it with the one
    /// it saw last: a change means a worker gained room since, and an older
    /// action that found none earlier in the pass should be offered that room
    /// before this one takes it.
    pub async fn find_worker_for_action_observed(
        &self,
        platform_properties: &PlatformProperties,
        full_worker_logging: bool,
        now: SystemTime,
        asking: Option<QueuedAction<'_>>,
    ) -> (MatchOutcome, u64) {
        let start = Instant::now();
        self.metrics
            .find_worker_calls
            .fetch_add(1, Ordering::Relaxed);

        let mut inner = self.inner.lock().await;
        record_matching_worker_lock_wait(start.elapsed().as_secs_f64());
        let worker_count = inner.workers.len() as u64;
        let result = inner.inner_find_worker_for_action(
            platform_properties,
            full_worker_logging,
            now,
            asking,
        );
        let generation = inner.capacity_generation.load(Ordering::Relaxed);

        // Track workers iterated (worst case is all workers)
        self.metrics
            .workers_iterated
            .fetch_add(worker_count, Ordering::Relaxed);

        if matches!(result, MatchOutcome::Matched(_)) {
            self.metrics
                .find_worker_hits
                .fetch_add(1, Ordering::Relaxed);
        } else {
            self.metrics
                .find_worker_misses
                .fetch_add(1, Ordering::Relaxed);
        }

        #[allow(clippy::cast_possible_truncation)]
        self.metrics
            .find_worker_time_ns
            .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        (result, generation)
    }

    /// Checks to see if the worker exists in the worker pool. Should only be used in unit tests.
    #[must_use]
    pub async fn contains_worker_for_test(&self, worker_id: &WorkerId) -> bool {
        let inner = self.inner.lock().await;
        inner.workers.contains(worker_id)
    }

    /// A unit test function used to send the keep alive message to the worker from the server.
    pub async fn send_keep_alive_to_worker_for_test(
        &self,
        worker_id: &WorkerId,
    ) -> Result<(), Error> {
        let mut inner = self.inner.lock().await;
        let worker = inner.workers.get_mut(worker_id).ok_or_else(|| {
            make_input_err!("WorkerId '{}' does not exist in workers map", worker_id)
        })?;
        worker.keep_alive()
    }
}

#[async_trait]
impl WorkerScheduler for ApiWorkerScheduler {
    fn get_platform_property_manager(&self) -> &PlatformPropertyManager {
        self.platform_property_manager.as_ref()
    }

    async fn record_action_resource_usage(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        mut resource_usage: ActionResourceUsage,
    ) -> Result<(), Error> {
        // The resource-usage origin event is published here, whichever of
        // this and the `SimpleScheduler` around it the worker API holds.
        // Sampling is optional, so only record when the worker actually took a
        // reading. A zero here means "not sampled", not "used no memory".
        {
            // The result follows this report; what it says decides whether
            // that result is a kill to escalate.
            let mut inner = self.inner.lock().await;
            if let Some(pending) = inner
                .workers
                .get_mut(worker_id)
                .and_then(|worker| worker.running_action_infos.get_mut(operation_id))
            {
                pending.last_usage = Some(resource_usage.clone());
            }
        }
        let maybe_action_info = self.running_action_info(worker_id, operation_id).await;
        let action_mnemonic = maybe_action_info
            .as_ref()
            .and_then(|action_info| action_info.origin_metadata.bazel_metadata.as_ref())
            .map_or_else(String::new, |bazel_metadata| {
                bazel_metadata.action_mnemonic.clone()
            });

        let outcome =
            ResourceOutcome::try_from(resource_usage.outcome).unwrap_or(ResourceOutcome::Unknown);
        if !matches!(
            outcome,
            ResourceOutcome::Unknown | ResourceOutcome::Completed
        ) {
            warn!(
                ?worker_id,
                ?operation_id,
                outcome = outcome.as_str_name(),
                enforced = resource_usage.enforced,
                action_mnemonic,
                peak_memory_kb = resource_usage.peak_memory_kb,
                wall_time_ms = resource_usage.wall_time_ms,
                reserved = ?resource_usage.reserved,
                "Action ended by a kill"
            );
        }

        if resource_usage.sampled {
            if resource_usage.peak_memory_kb > 0 {
                record_execution_peak_memory(
                    resource_usage.peak_memory_kb,
                    "",
                    &action_mnemonic,
                    outcome.as_str_name(),
                );
            }
            if resource_usage.cpu_time_ms > 0 {
                record_execution_cpu_time(
                    resource_usage.cpu_time_ms,
                    "",
                    &action_mnemonic,
                    outcome.as_str_name(),
                );
            }
        }

        // What the scheduler learns from: outside the `inner` lock, the
        // sketch has its own.
        if let (Some(sketch), Some(action_info), true) = (
            self.resource_sketch.as_ref(),
            maybe_action_info.as_ref(),
            resource_usage.sampled,
        ) {
            let metadata = action_info.origin_metadata.bazel_metadata.as_ref();
            let key = SketchKey::for_attempt(
                metadata.map(|m| m.target_id.as_str()),
                metadata.map(|m| m.action_mnemonic.as_str()),
                &action_info.inner.command_digest.to_string(),
            );
            let killed = outcome == ResourceOutcome::KilledMemory;
            // What it ran under: the worker's echo, else what the scheduler
            // sent, the same two sources the escalation reads.
            let killed_at_kb = killed
                .then(|| {
                    resource_usage
                        .reserved
                        .map(|r| r.memory_kb)
                        .filter(|kb| *kb > 0)
                        .or_else(|| {
                            let property = self.memory_property.as_deref()?;
                            match action_info.platform_properties.properties.get(property) {
                                Some(PlatformPropertyValue::Minimum(kb)) => Some(*kb),
                                _ => None,
                            }
                        })
                })
                .flatten();
            let observation = Observation {
                peak_memory_kb: resource_usage.peak_memory_kb,
                // A kill for memory or disk, or from outside, ends the attempt
                // partway, often in the fill that got it killed, so its CPU
                // over that span is not the action's.
                cpu_millicores: (resource_usage.wall_time_ms > 0
                    && matches!(
                        outcome,
                        ResourceOutcome::Unknown
                            | ResourceOutcome::Completed
                            | ResourceOutcome::KilledTimeout
                    ))
                .then(|| {
                    resource_usage.cpu_time_ms.saturating_mul(1000) / resource_usage.wall_time_ms
                }),
                peak_disk_kb: resource_usage.peak_disk_kb,
                peak_gpu_memory_kb: resource_usage.peak_gpu_memory_kb,
                killed_at_kb,
                disk_killed_at_kb: matches!(
                    outcome,
                    ResourceOutcome::KilledDisk | ResourceOutcome::KilledDiskPressure
                )
                .then(|| {
                    resource_usage
                        .reserved
                        .map_or(0, |reserved| reserved.disk_kb)
                        .max(resource_usage.peak_disk_kb)
                })
                .filter(|kb| *kb > 0),
                killed: !matches!(
                    outcome,
                    ResourceOutcome::Unknown | ResourceOutcome::Completed
                ),
                now_s: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
            };
            sketch.observe(key, &observation);
        }

        let Some(origin_event_tx) = self.maybe_origin_event_tx.as_ref() else {
            return Ok(());
        };
        let Some(action_info) = maybe_action_info else {
            return Ok(());
        };

        if resource_usage.operation_id.is_empty() {
            resource_usage.operation_id = operation_id.to_string();
        }
        if resource_usage.worker_id.is_empty() {
            resource_usage.worker_id = worker_id.to_string();
        }

        let event = Event {
            event: Some(event::Event::Response(ResponseEvent {
                event: Some(response_event::Event::ActionResourceUsage(resource_usage)),
            })),
        };
        let origin_event = OriginEvent {
            version: 0,
            event_id: Uuid::now_v6(&get_node_id(Some(&event)))
                .hyphenated()
                .to_string(),
            parent_event_id: action_info
                .scheduler_start_execute_event_id
                .clone()
                .unwrap_or_default(),
            bazel_request_metadata: action_info.origin_metadata.bazel_metadata.clone(),
            identity: action_info.origin_metadata.identity,
            event: Some(event),
        };
        // Never waited on: a worker's report must not stall behind the event
        // store. A report dropped here is lost to every reader of origin
        // events. The sketch above has it only when one is configured and
        // the report was sampled; where sizing is computed outside the
        // scheduler this event was the only copy, so the drop is counted
        // under its own kind.
        publish_origin_event(origin_event_tx, origin_event);
        Ok(())
    }

    async fn add_worker(&self, mut worker: Worker) -> Result<(), Error> {
        // Checked here too for what holds this object directly.
        if self
            .leadership
            .get()
            .is_some_and(|leadership| !leadership.is_leading())
        {
            return Err(not_leader());
        }
        let worker_id = worker.id.clone();
        let worker_timestamp = worker.last_update_timestamp;
        let now = UNIX_EPOCH + Duration::from_secs(worker_timestamp);
        // What a worker that kept its actions says it still runs, and which
        // of it is still its own. Read before the lock is taken.
        let reported = worker.running_on_connect.as_mut().map(core::mem::take);
        let (adoptable, held_until) = match &reported {
            Some(reported) => self
                .adoptable_operations(&worker_id, reported)
                .await
                .err_tip(|| "Checking the operations a reconnecting worker runs")?,
            None => (Vec::new(), None),
        };
        if let Some(reported) = &reported
            && let Err(err) = self
                .requeue_unreported(&worker_id, reported, worker_timestamp)
                .await
        {
            if is_not_leader(&err) {
                return Err(err);
            }
            warn!(
                ?worker_id,
                ?err,
                "Could not requeue what the last leader gave a reconnected worker"
            );
        }
        let keepalive_to =
            (worker.id_chosen_by == WorkerIdChosenBy::Worker).then(|| worker.tx.downgrade());
        let (added, durable) = self
            .decide_under_lock(async |inner| {
                if inner.shutting_down {
                    warn!("Rejected worker add during shutdown: {}", worker_id);
                    return Err(make_err!(
                        Code::Unavailable,
                        "Received request to add worker while shutting down"
                    ));
                }
                // Its hold ended while its operations were read: the reads are older
                // than the requeue that ended it.
                if held_until.is_some()
                    && inner
                        .detached
                        .get(&worker_id)
                        .map(|detached| detached.until)
                        != held_until
                {
                    return Err(make_err!(
                        Code::Unavailable,
                        "The hold of reconnecting worker {worker_id} ended while its operations \
                         were checked; connect again"
                    ));
                }
                // A worker that names itself reconnects under the same id, possibly
                // before this scheduler has seen its earlier stream end. That
                // connection is gone either way: its actions requeue as its
                // disconnect would have requeued them, or are held as its
                // disconnect would have held them.
                if inner
                    .workers
                    .peek(&worker_id)
                    .is_some_and(|existing| existing.connection != worker.connection)
                {
                    info!(
                        ?worker_id,
                        "Worker reconnected; ending its earlier connection"
                    );
                    drop(
                        inner
                            .immediate_evict_worker(
                                &worker_id,
                                make_err!(Code::Unavailable, "Worker reconnected"),
                                true,
                                WorkerDisconnectReason::Disconnected,
                            )
                            .await,
                    );
                }
                let earlier = inner.detached.remove(&worker_id);
                let result = inner
                    .add_worker(worker)
                    .err_tip(|| "Error while adding worker, removing from pool");
                if let Err(err) = result {
                    // The worker tries again; what it held waits out its window.
                    if let Some(earlier) = earlier {
                        inner.detached.insert(worker_id.clone(), earlier);
                    }
                    let evicted = inner
                        .immediate_evict_worker(
                            &worker_id,
                            err.clone(),
                            false,
                            WorkerDisconnectReason::Error,
                        )
                        .await;
                    return Err(match evicted {
                        Ok(()) => err,
                        Err(evict_err) => err.merge(evict_err),
                    });
                }
                let lost = if reported.is_some() || earlier.is_some() {
                    inner.adopt(
                        &worker_id,
                        earlier,
                        reported.as_deref().unwrap_or_default(),
                        adoptable,
                    )
                } else {
                    Vec::new()
                };
                if let Some(keepalive_to) = keepalive_to {
                    self.keepalives
                        .lock()
                        .to
                        .insert(worker_id.clone(), keepalive_to);
                }
                // Under the lock, so the end of this connection, should it come at
                // once, finds the worker registered.
                self.worker_registry.register_worker(&worker_id, now).await;
                if reported.is_some() {
                    self.worker_registry.keeps_actions(&worker_id);
                }
                Ok((
                    lost,
                    inner.worker_state_manager.clone(),
                    inner.attempt_events.clone(),
                ))
            })
            .await;
        let (lost, worker_state_manager, attempt_events) = durable.and(added)?;

        self.metrics.workers_added.fetch_add(1, Ordering::Relaxed);
        // The connection stands whatever becomes of these; a requeue the
        // store refuses is logged and not retried, as on any reconnect.
        if let Err(err) = requeue_lost_operations(
            worker_state_manager.as_ref(),
            attempt_events.as_ref(),
            &worker_id,
            lost,
            "The worker reconnected without this operation",
        )
        .await
        {
            if is_not_leader(&err) {
                return Err(err);
            }
            warn!(
                ?worker_id,
                ?err,
                "Could not requeue what a reconnected worker no longer runs"
            );
        }
        Ok(())
    }

    async fn update_action(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        let (result, durable) = self
            .decide_under_lock(async |inner| {
                let (update, escalated) = inner.maybe_escalate(worker_id, operation_id, update);
                if escalated {
                    record_dispatch_requeue(match &update {
                        UpdateOperationType::UpdateWithEscalation(Escalation {
                            kind: EscalationKind::Disk | EscalationKind::DiskAsIs,
                            ..
                        }) => "disk_pressure",
                        _ => "memory_escalation",
                    });
                }
                inner.update_action(worker_id, operation_id, update).await
            })
            .await;
        durable.and(result)
    }

    async fn worker_dispatch_accepted(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Result<(), Error> {
        let mut inner = self.inner.lock().await;
        inner.dispatch_accepted(worker_id, operation_id);
        Ok(())
    }

    async fn worker_dispatch_declined(
        &self,
        worker_id: &WorkerId,
        connection: u64,
        operation_id: &OperationId,
        reason: String,
        needs_kb: Option<u64>,
    ) -> Result<(), Error> {
        let (declined, durable) = self
            .decide_under_lock(async |inner| {
                // The operation may have been dispatched to it again since.
                if inner.replaced_connection(worker_id, connection, "a decline") {
                    return Ok(false);
                }
                inner
                    .dispatch_declined(worker_id, operation_id, reason, needs_kb)
                    .await
            })
            .await;
        // Counted once the action is back in the queue, not per message.
        if durable.and(declined)? {
            self.metrics
                .dispatches_declined
                .fetch_add(1, Ordering::Relaxed);
            record_dispatch_requeue("declined");
        }
        Ok(())
    }

    async fn worker_keep_alive_received(
        &self,
        worker_id: &WorkerId,
        timestamp: WorkerTimestamp,
        load: Option<WorkerLoad>,
    ) -> Result<(), Error> {
        self.refresh_worker(worker_id, timestamp, load, true).await
    }

    async fn worker_running_operations_reported(
        &self,
        worker_id: &WorkerId,
        connection: u64,
        operation_ids: Vec<OperationId>,
    ) -> Result<(), Error> {
        let reported: HashSet<OperationId> = operation_ids.into_iter().collect();
        let ((), durable) = self
            .decide_under_lock(async |inner| {
                inner
                    .running_operations_reported(worker_id, connection, &reported)
                    .await;
            })
            .await;
        durable
    }

    async fn worker_operation_memory_reported(
        &self,
        worker_id: &WorkerId,
        peaks: Vec<(OperationId, u64)>,
    ) -> Result<(), Error> {
        if peaks.is_empty() {
            return Ok(());
        }
        self.inner
            .lock()
            .await
            .operation_memory_reported(worker_id, peaks);
        Ok(())
    }

    async fn worker_liveness_refreshed(
        &self,
        worker_id: &WorkerId,
        timestamp: WorkerTimestamp,
    ) -> Result<(), Error> {
        self.refresh_worker(worker_id, timestamp, None, false).await
    }

    async fn worker_message_received(&self, worker_id: &WorkerId, timestamp: WorkerTimestamp) {
        // The registry has a lock of its own, so this does not wait behind
        // whatever the scheduler's lock is held for. The timeout sweep
        // reads it before it evicts.
        self.worker_registry
            .worker_heard_from(worker_id, UNIX_EPOCH + Duration::from_secs(timestamp))
            .await;
    }

    async fn remove_worker(&self, worker_id: &WorkerId) -> Result<(), Error> {
        self.remove_worker_unless_replaced(worker_id, None).await
    }

    async fn worker_going_away(
        &self,
        worker_id: &WorkerId,
        connection: u64,
        drain: bool,
    ) -> Result<(), Error> {
        if !drain {
            return self
                .remove_worker_unless_replaced(worker_id, Some(connection))
                .await;
        }
        let mut inner = self.inner.lock().await;
        if inner.replaced_connection(worker_id, connection, "a drain") {
            return Ok(());
        }
        let drain = inner.drain_now(worker_id, DrainSource::Worker);
        inner.set_drain_worker(worker_id, Some(drain))
    }

    async fn worker_result_settled(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Result<(), Error> {
        let mut inner = self.inner.lock().await;
        let Some(worker) = inner.workers.peek_mut(worker_id) else {
            return Ok(());
        };
        if worker.id_chosen_by != WorkerIdChosenBy::Worker {
            return Ok(());
        }
        // A worker that does not hear it sends the result again later, and
        // is acknowledged then.
        if let Err(err) = worker.notify_update(WorkerUpdate::ResultAccepted(operation_id.clone())) {
            debug!(?worker_id, %operation_id, ?err, "Could not acknowledge a result");
        }
        Ok(())
    }

    async fn worker_disconnected(
        &self,
        worker_id: &WorkerId,
        connection: u64,
    ) -> Result<(), Error> {
        let (result, durable) = self
            .decide_under_lock(async |inner| {
                if inner
                    .workers
                    .peek(worker_id)
                    .is_some_and(|worker| worker.connection != connection)
                {
                    debug!(
                        ?worker_id,
                        connection, "An earlier connection of a reconnected worker ended"
                    );
                    return Ok(());
                }
                let result = inner
                    .immediate_evict_worker(
                        worker_id,
                        make_err!(Code::Unavailable, "Worker stream ended without going away"),
                        true,
                        WorkerDisconnectReason::Disconnected,
                    )
                    .await;
                // Detached just now, or already by a send that found the connection
                // gone before its end was seen here.
                let until = inner
                    .detached
                    .get(worker_id)
                    .filter(|detached| detached.worker.connection == connection)
                    .map(|detached| detached.until);
                let Some(until) = until else {
                    self.worker_registry.remove_worker(worker_id).await;
                    return result;
                };
                self.worker_registry
                    .detach_worker(worker_id, UNIX_EPOCH + Duration::from_secs(until))
                    .await;
                result
            })
            .await;
        durable.and(result)
    }

    async fn shutdown(&self, shutdown_guard: ShutdownGuard) {
        if let Some(leadership) = self
            .leadership
            .get()
            .filter(|leadership| !leadership.is_alone())
        {
            // A worker that stops what it runs when its stream ends has its
            // operations requeued now, while this leader may still write,
            // rather than held by the next leader for a hold.
            let ((), durable) = self
                .decide_under_lock(async |inner| {
                    inner.shutting_down = true;
                    let stopping: Vec<WorkerId> = inner
                        .workers
                        .iter()
                        .filter(|(_, worker)| !worker.keeps_actions())
                        .map(|(worker_id, _)| worker_id.clone())
                        .collect();
                    for worker_id in stopping {
                        if let Err(err) = inner
                            .immediate_evict_worker(
                                &worker_id,
                                make_err!(Code::Internal, "Scheduler shutdown"),
                                true,
                                WorkerDisconnectReason::Shutdown,
                            )
                            .await
                        {
                            error!(?err, "Error evicting worker on shutdown.");
                        }
                    }
                })
                .await;
            if let Err(err) = durable {
                error!(?err, "Workers evicted on shutdown were not journaled.");
            }
            // Then it steps down: the streams of the workers that keep what
            // they run end with nothing written, the next leader holds that,
            // and the lease is released so it takes over within a renewal.
            leadership.stop();
            let renew =
                LeaseTiming::for_worker_timeout(Duration::from_secs(self.worker_timeout_s)).renew;
            if tokio::time::timeout(renew * 2, leadership.wait_lease_ended())
                .await
                .is_err()
            {
                warn!("Shutting down before the scheduler lease was given up");
            }
            self.inner.lock().await.shutting_down = true;
            drop(shutdown_guard);
            return;
        }
        let ((), durable) = self
            .decide_under_lock(async |inner| {
                inner.shutting_down = true; // should reject further worker registration
                while let Some(worker_id) = inner
                    .workers
                    .peek_lru()
                    .map(|(worker_id, _worker)| worker_id.clone())
                {
                    if let Err(err) = inner
                        .immediate_evict_worker(
                            &worker_id,
                            make_err!(Code::Internal, "Scheduler shutdown"),
                            true,
                            WorkerDisconnectReason::Shutdown,
                        )
                        .await
                    {
                        error!(?err, "Error evicting worker on shutdown.");
                    }
                }
            })
            .await;
        if let Err(err) = durable {
            error!(?err, "Workers evicted on shutdown were not journaled.");
        }
        drop(shutdown_guard);
    }

    /// Sends each worker that named itself a keepalive, a third of the
    /// worker timeout apart, so a connection that works never looks silent
    /// to it. It takes neither the scheduler lock nor the store, which a
    /// slow store would hold it behind: writes to the store are made under
    /// the lock.
    async fn send_keepalives(&self, now: WorkerTimestamp) {
        let mut keepalives = self.keepalives.lock();
        if now.saturating_sub(keepalives.sent_at) < (self.worker_timeout_s / 3).max(1) {
            return;
        }
        keepalives.sent_at = now;
        keepalives.to.retain(|_, connection| {
            let Some(tx) = connection.upgrade() else {
                return false;
            };
            // A full queue has messages ahead of the keepalive anyway.
            !matches!(
                tx.try_send(UpdateForWorker {
                    update: Some(update_for_worker::Update::KeepAlive(())),
                }),
                Err(TrySendError::Closed(_))
            )
        });
    }

    fn leadership(&self) -> Option<Arc<Leadership>> {
        self.leadership.get().cloned()
    }

    async fn remove_timedout_workers(&self, now_timestamp: WorkerTimestamp) -> Result<(), Error> {
        // Check worker liveness using both the local timestamp (from LRU)
        // and the worker registry. A worker is alive if either source says it's alive.
        let timeout = Duration::from_secs(self.worker_timeout_s);
        let now = UNIX_EPOCH + Duration::from_secs(now_timestamp);
        let timeout_threshold = now_timestamp.saturating_sub(self.worker_timeout_s);
        sample_steady_clock();
        self.census.expire(now_timestamp.saturating_mul(1000));
        {
            let inner = self.inner.lock().await;
            for (worker_id, detached) in &inner.detached {
                if self.missed(
                    &Due::HoldEnd(worker_id.clone()),
                    detached.until,
                    now_timestamp,
                ) && let Some(liveness) = self.liveness.get()
                {
                    liveness.note_backstop("hold_end");
                }
            }
        }
        // Each failure is logged where it happens; the scan goes on.
        drop(self.requeue_unadopted_workers(now_timestamp).await);

        let workers_to_check: Vec<(WorkerId, bool, bool, bool)> = {
            let inner = self.inner.lock().await;
            inner
                .workers
                .iter()
                .map(|(worker_id, worker)| {
                    let local_alive = worker.last_update_timestamp > timeout_threshold;
                    let kill_overdue = worker.running_action_infos.values().any(|info| {
                        info.kill_requested_at.is_some_and(|at| {
                            now_timestamp.saturating_sub(at) > self.unacknowledged_kill_timeout_s
                        })
                    });
                    let missed = if kill_overdue {
                        worker
                            .running_action_infos
                            .iter()
                            .any(|(operation_id, info)| {
                                info.kill_requested_at.is_some_and(|at| {
                                    self.missed(
                                        &Due::Kill(worker_id.clone(), operation_id.clone()),
                                        at.saturating_add(self.unacknowledged_kill_timeout_s),
                                        now_timestamp,
                                    )
                                })
                            })
                    } else {
                        self.missed(
                            &Due::Lease(worker_id.clone()),
                            worker
                                .last_update_timestamp
                                .saturating_add(self.worker_timeout_s),
                            now_timestamp,
                        )
                    };
                    (worker_id.clone(), local_alive, kill_overdue, missed)
                })
                .collect()
        };

        let mut worker_ids_to_remove = Vec::new();
        let note_missed = |kind| {
            if let Some(liveness) = self.liveness.get() {
                liveness.note_backstop(kind);
            }
        };
        for (worker_id, local_alive, kill_overdue, missed) in workers_to_check {
            // A healthy worker acknowledges a kill in moments; one that
            // cannot is wedged, and its keepalives keep the liveness checks
            // below from ever firing while the dead operation holds its
            // slot (the nativelink#2672 symptom). Evicting requeues its
            // other operations.
            if kill_overdue {
                warn!(
                    ?worker_id,
                    unacknowledged_kill_timeout_s = self.unacknowledged_kill_timeout_s,
                    "Worker did not acknowledge a kill in time, removing from pool"
                );
                if missed {
                    note_missed("kill");
                }
                worker_ids_to_remove.push((worker_id, true));
                continue;
            }

            if local_alive {
                continue;
            }

            let registry_alive = self
                .worker_registry
                .is_worker_alive(&worker_id, timeout, now)
                .await;

            if !registry_alive {
                trace!(
                    ?worker_id,
                    local_alive,
                    registry_alive,
                    timeout_threshold,
                    "Worker timed out - neither local nor registry shows alive"
                );
                if missed {
                    note_missed("lease");
                }
                worker_ids_to_remove.push((worker_id, false));
            }
        }

        if worker_ids_to_remove.is_empty() {
            return Ok(());
        }

        let (result, durable) = self
            .decide_under_lock(async |inner| {
                let mut result = Ok(());
                for (worker_id, kill_overdue) in &worker_ids_to_remove {
                    let err = if *kill_overdue {
                        make_err!(
                            Code::Internal,
                            "Worker {worker_id} did not acknowledge a kill within {}s, \
                             removing from pool",
                            self.unacknowledged_kill_timeout_s
                        )
                    } else {
                        warn!(?worker_id, "Worker timed out, removing from pool");
                        make_err!(
                            Code::Internal,
                            "Worker {worker_id} timed out, removing from pool"
                        )
                    };
                    let reason = if *kill_overdue {
                        WorkerDisconnectReason::KillUnacknowledged
                    } else {
                        WorkerDisconnectReason::Timeout
                    };
                    result = result.merge(
                        inner
                            .immediate_evict_worker(worker_id, err, false, reason)
                            .await,
                    );
                    if let Some(detached) = inner.detached.get(worker_id) {
                        self.worker_registry
                            .detach_worker(
                                worker_id,
                                UNIX_EPOCH + Duration::from_secs(detached.until),
                            )
                            .await;
                    }
                }
                result
            })
            .await;
        durable.and(result)
    }

    fn census(&self) -> Option<Arc<FleetCensus>> {
        Some(self.census.clone())
    }

    async fn worker_snapshot(&self) -> Vec<WorkerSummary> {
        let inner = self.inner.lock().await;
        inner
            .workers
            .iter()
            .map(|(_, worker)| summary_of(worker))
            .collect()
    }

    async fn set_drain_worker(&self, worker_id: &WorkerId, is_draining: bool) -> Result<(), Error> {
        let mut inner = self.inner.lock().await;
        let drain = is_draining.then(|| inner.drain_now(worker_id, DrainSource::Worker));
        inner.set_drain_worker(worker_id, drain)
    }

    async fn admin_set_drain_worker(
        &self,
        worker_id: &WorkerId,
        is_draining: bool,
    ) -> Result<(), Error> {
        let since_ms = {
            let mut inner = self.inner.lock().await;
            let drain = inner.drain_now(worker_id, DrainSource::Admin);
            inner.set_drain_worker(worker_id, is_draining.then_some(drain))?;
            drain.since_ms
        };
        // Lifting it lifts its pod's drain, durably and on every registration
        // of the pod, since the pod's record goes: an operator undoes a pod
        // drain with the route they already use.
        if let Some(pod) = pod_of(&worker_id.0)
            .filter(|pod| !is_draining && self.pod_facts.drain_of(pod).is_some())
        {
            self.drain_pod(
                pod,
                false,
                UNIX_EPOCH + Duration::from_millis(since_ms),
                DRAIN_WAIT,
            )
            .await?;
        }
        Ok(())
    }

    async fn kill_revoked_operations(&self) -> Result<(), Error> {
        let (worker_state_manager, running) = {
            let inner = self.inner.lock().await;
            let running: Vec<(WorkerId, OperationId)> = inner
                .workers
                .iter()
                .flat_map(|(worker_id, worker)| {
                    worker
                        .running_action_infos
                        .iter()
                        // An operation already told to die is never swept
                        // again; the kill itself is not re-sent. A worker
                        // that received the kill but never reports back is
                        // evicted by remove_timedout_workers once the kill
                        // has gone unacknowledged longer than
                        // `unacknowledged_kill_timeout_s`; a dead worker by
                        // the ordinary keepalive timeout.
                        .filter(|(_, pending_action_info)| {
                            pending_action_info.kill_requested_at.is_none()
                        })
                        .map(|(operation_id, _)| (worker_id.clone(), operation_id.clone()))
                })
                .collect();
            (inner.worker_state_manager.clone(), running)
        };

        // On store-backed deployments each check is a network round-trip,
        // so run them lock-free with bounded concurrency.
        let revoked: Vec<(WorkerId, OperationId)> = futures::stream::iter(running)
            .map(|(worker_id, operation_id)| {
                let worker_state_manager = worker_state_manager.clone();
                async move {
                    match worker_state_manager
                        .is_executing_on_worker(&operation_id, &worker_id)
                        .await
                    {
                        Ok(true) => None,
                        Ok(false) => Some((worker_id, operation_id)),
                        // Only kill on positive evidence; try again next pass.
                        Err(err) => {
                            warn!(
                                ?worker_id,
                                %operation_id,
                                ?err,
                                "Could not check whether operation is still executing on worker"
                            );
                            None
                        }
                    }
                }
            })
            .buffer_unordered(MAX_CONCURRENT_REVOKED_CHECKS)
            .filter_map(future::ready)
            .collect()
            .await;

        if revoked.is_empty() {
            return Ok(());
        }

        // Re-check lock-free so the scheduler mutex is never held across
        // store I/O; the checks above may be stale by the time we get here.
        // The remaining TOCTOU window is fine: worker_notify_kill_operation
        // re-guards with contains_key + is_kill_requested under the lock.
        let mut confirmed = Vec::new();
        for (worker_id, operation_id) in revoked {
            // A result of Ok(true) or Err(_) means the operation was
            // reassigned to this worker after the first check, or the state
            // manager went quiet: nothing to kill on this pass.
            let revoked = worker_state_manager
                .is_executing_on_worker(&operation_id, &worker_id)
                .await
                .is_ok_and(|executing| !executing);
            if revoked {
                confirmed.push((worker_id, operation_id));
            }
        }

        if confirmed.is_empty() {
            return Ok(());
        }

        let (result, durable) = self
            .decide_under_lock(async |inner| {
                let mut result = Ok(());
                for (worker_id, operation_id) in confirmed {
                    result = result.merge(
                        inner
                            .worker_notify_kill_operation(
                                &worker_id,
                                operation_id,
                                "the state manager no longer has it executing on this worker",
                            )
                            .await,
                    );
                }
                result
            })
            .await;
        durable.and(result)
    }
}

impl RootMetricsComponent for ApiWorkerScheduler {}
