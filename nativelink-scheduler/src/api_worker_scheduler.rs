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
use core::hash::{Hash, Hasher};
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_lock::Mutex;
use futures::{StreamExt, future};
use lru::LruCache;
use nativelink_config::schedulers::{
    MemoryEscalationSpec, ReservationHoldSpec, WorkerAllocationStrategy, WorkerOutcomeTripwireSpec,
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
    ActionAttemptEnded, ActionResourceUsage, AttemptEndReason, ResourceOutcome, WorkerLoad,
};
use nativelink_util::action_messages::{
    ActionStage, ActionUniqueQualifier, MISSING_INPUT_ERROR_TIP, OperationId,
    STORE_UNREACHABLE_ERROR_TIP, WorkerId,
};
use nativelink_util::metrics::{
    AgeBuckets, WorkerDisconnectReason, record_dispatch_requeue, record_execution_cpu_time,
    record_execution_peak_memory, record_held_workers, record_hold_waiting_turn,
    record_worker_affinity, record_worker_connected, record_worker_disconnected,
    record_worker_hold, record_worker_keepalive, record_worker_keepalive_gap, record_worker_state,
    record_worker_tripwire,
};
use nativelink_util::operation_state_manager::{
    Decline, Escalation, LossEscalation, UpdateOperationType, WorkerStateManager,
};
use nativelink_util::origin_event::{get_node_id, publish_origin_event};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use nativelink_util::shutdown_guard::ShutdownGuard;
use tokio::sync::{Notify, Semaphore, mpsc};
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
            AttemptEndReason::OutOfMemory,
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
                    Some((AttemptEndReason::CommandTimeout, err.message_string()))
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
        | UpdateOperationType::ExecutionComplete => None,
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

/// How many refused results `LostResults` keeps; past it the oldest goes, and
/// its requeue is not reported.
const MAX_LOST_RESULTS: usize = 4096;

/// Bound concurrent worker completion writes to the state manager, matching
/// `MAX_CONCURRENT_LEASE_WRITES` (64) and staying well below Redis's default
/// `client_permits` (500). Keeps the worker-pool mutex unlocked during store
/// I/O while sustaining high completion throughput even under elevated store
/// RTT without letting a synchronized burst saturate the connection pool.
const MAX_CONCURRENT_ACTION_UPDATES: usize = 64;

/// A result kept for the executing sweep: the worker that sent it, its
/// attempt's start, the result, and whether its original writer was cancelled.
#[derive(Debug)]
struct LostResult {
    cancelled: Arc<AtomicBool>,
    worker_id: WorkerId,
    action_info: ActionInfoWithProps,
    stage: ActionStage,
}

/// Marks an in-flight completion write as cancelled if the `update_action`
/// future is dropped before `finish_action_update` runs, exposing its held
/// result to the executing sweep only after cancellation or write failure.
#[derive(Debug)]
struct InFlightGuard {
    cancelled: Arc<AtomicBool>,
    disarmed: bool,
}

impl InFlightGuard {
    fn disarm(mut self) -> Arc<AtomicBool> {
        self.disarmed = true;
        self.cancelled.clone()
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

/// Results held for the executing sweep: completions whose store write is still
/// in flight (hidden from the sweep as `Running` until cancelled so the sweep
/// cannot double-write them), and results the store refused, bounded at
/// `MAX_LOST_RESULTS` oldest-first so a store that refuses everything cannot
/// grow it without bound.
///
/// Keeping in-flight writes separate from refused results ensures a burst of
/// slow completions during a store stall cannot evict results that are already
/// held because their write failed.
///
/// A result belongs to one attempt, on the worker that sent it. It is only
/// handed back for that worker, and it is dropped when the operation is
/// dispatched again, so it never completes a later attempt.
#[derive(Debug, Default)]
struct LostResults {
    in_flight: HashMap<OperationId, LostResult>,
    refused: HashMap<OperationId, LostResult>,
    refused_order: VecDeque<OperationId>,
}

impl LostResults {
    fn insert_in_flight(
        &mut self,
        operation_id: OperationId,
        worker_id: WorkerId,
        action_info: ActionInfoWithProps,
        stage: ActionStage,
    ) -> InFlightGuard {
        let cancelled = Arc::new(AtomicBool::new(false));
        let lost = LostResult {
            cancelled: cancelled.clone(),
            worker_id,
            action_info,
            stage,
        };
        drop(self.forget_refused(&operation_id));
        self.in_flight.insert(operation_id, lost);
        if self.in_flight.len() > MAX_LOST_RESULTS {
            self.prune_cancelled_in_flight();
        }
        InFlightGuard {
            cancelled,
            disarmed: false,
        }
    }

    /// Moves cancelled in-flight entries (dropped writers whose sweep never
    /// claimed them) into the bounded `refused` queue so `in_flight` cannot
    /// grow without bound, without ever letting active writes evict refused
    /// results.
    fn prune_cancelled_in_flight(&mut self) {
        let cancelled_ids: Vec<OperationId> = self
            .in_flight
            .iter()
            .filter(|(_, lost)| lost.cancelled.load(Ordering::Acquire))
            .map(|(id, _)| id.clone())
            .collect();
        for id in cancelled_ids {
            if let Some(lost) = self.in_flight.remove(&id) {
                self.push_refused(id, lost);
            }
        }
    }

    fn push_refused(&mut self, operation_id: OperationId, lost: LostResult) {
        if self.refused.insert(operation_id.clone(), lost).is_none() {
            self.refused_order.push_back(operation_id);
        }
        while self.refused_order.len() > MAX_LOST_RESULTS {
            if let Some(oldest) = self.refused_order.pop_front() {
                self.refused.remove(&oldest);
            }
        }
    }

    /// Moves a still-current in-flight result into the bounded refused queue
    /// after its store write failed.
    fn mark_refused(&mut self, operation_id: &OperationId, guard: InFlightGuard) {
        let token = guard.disarm();
        if !self
            .in_flight
            .get(operation_id)
            .is_some_and(|lost| Arc::ptr_eq(&lost.cancelled, &token))
        {
            return;
        }
        let Some(lost) = self.in_flight.remove(operation_id) else {
            return;
        };
        self.push_refused(operation_id.clone(), lost);
    }

    /// True while `worker_id`'s completion write for `operation_id` is still
    /// actively running (neither finished nor cancelled). The executing sweep
    /// treats this as still running so it neither requeues the operation nor
    /// writes the result concurrently with its own writer.
    fn has_active_in_flight(&self, worker_id: &WorkerId, operation_id: &OperationId) -> bool {
        self.in_flight.get(operation_id).is_some_and(|lost| {
            lost.worker_id == *worker_id && !lost.cancelled.load(Ordering::Acquire)
        })
    }

    /// The result `worker_id` sent for `operation_id`, if held for the sweep
    /// (its write failed or was cancelled).
    fn stage(&self, worker_id: &WorkerId, operation_id: &OperationId) -> Option<&ActionStage> {
        self.in_flight
            .get(operation_id)
            .filter(|lost| lost.cancelled.load(Ordering::Acquire))
            .or_else(|| self.refused.get(operation_id))
            .filter(|lost| lost.worker_id == *worker_id)
            .map(|lost| &lost.stage)
    }

    /// Removes and returns the sweep-visible result `worker_id` sent for
    /// `operation_id`.
    fn take(
        &mut self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Option<(ActionInfoWithProps, ActionStage)> {
        self.stage(worker_id, operation_id)?;
        self.forget(operation_id)
            .map(|lost| (lost.action_info, lost.stage))
    }

    fn forget_refused(&mut self, operation_id: &OperationId) -> Option<LostResult> {
        let lost = self.refused.remove(operation_id)?;
        self.refused_order.retain(|id| id != operation_id);
        Some(lost)
    }

    /// Removes whatever is held for `operation_id`, whoever sent it.
    fn forget(&mut self, operation_id: &OperationId) -> Option<LostResult> {
        self.in_flight
            .remove(operation_id)
            .or_else(|| self.forget_refused(operation_id))
    }

    /// A delayed writer must not remove a later attempt's held result.
    fn forget_if_current(&mut self, operation_id: &OperationId, guard: InFlightGuard) -> bool {
        let token = guard.disarm();
        if self
            .in_flight
            .get(operation_id)
            .is_some_and(|lost| Arc::ptr_eq(&lost.cancelled, &token))
        {
            self.in_flight.remove(operation_id);
            return true;
        }
        if self
            .refused
            .get(operation_id)
            .is_some_and(|lost| Arc::ptr_eq(&lost.cancelled, &token))
        {
            drop(self.forget_refused(operation_id));
            return true;
        }
        false
    }
}

/// Everything the store write needs after the worker ledger has settled.
/// Owns no worker-pool lock, so unrelated completions and placement proceed
/// while the write waits on the store.
struct PreparedActionUpdate {
    update: Option<UpdateOperationType>,
    worker_node: Option<String>,
    attempt_ended: Option<((AttemptEndReason, String), ActionInfoWithProps)>,
    held_result: Option<InFlightGuard>,
    completion_result: Result<(), Error>,
}

impl PreparedActionUpdate {
    const fn has_write(&self) -> bool {
        self.update.is_some()
    }

    async fn write(
        &mut self,
        manager: &dyn WorkerStateManager,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Result<(), Error> {
        match self.update.take() {
            Some(update) => manager
                .update_operation_on_node(
                    operation_id,
                    worker_id,
                    self.worker_node.as_deref(),
                    update,
                )
                .await
                .err_tip(|| "in update_operation on SimpleScheduler::update_action"),
            None => Ok(()),
        }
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
    let available_properties = worker.available_properties();
    for (name, value) in &action.properties {
        let PlatformPropertyValue::Minimum(needed) = value else {
            continue;
        };
        let (
            Some(PlatformPropertyValue::Minimum(available)),
            Some(PlatformPropertyValue::Minimum(total)),
        ) = (
            available_properties.properties.get(name),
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

/// How many property shapes `static_verdicts` holds before it is emptied.
const MAX_STATIC_VERDICTS: usize = 4096;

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

use crate::awaited_action_db::PeerScheduler;
use crate::match_outcome::{
    MatchOutcome, PropertyShape, UnsatisfiableReason, explain_unsatisfiable,
};
use crate::platform_property_manager::PlatformPropertyManager;
use crate::resource_sketch::{FleetCeiling, Observation, ResourceSketch, SketchKey};
use crate::simple_scheduler_state_manager::OnWorker;
use crate::worker::{
    ActionInfoWithProps, DispatchReservation, PendingActionInfoData, TripwireState, Worker,
    WorkerIdChosenBy, WorkerTimestamp, WorkerUpdate,
};
use crate::worker_affinity::{self, AffinityPlan, WorkerAffinity};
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
    /// The operation id of the queued action, when known, so an incomplete
    /// listing pass can check directly whether the action is still queued
    /// instead of holding the worker until `until`.
    operation_id: Option<OperationId>,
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
    pub operation_id: Option<&'a OperationId>,
    pub insert_timestamp: SystemTime,
    /// The action's priority; a higher value runs sooner.
    pub priority: i32,
    /// Workers this action failed or timed out on: any other worker that
    /// can run it is preferred, and these only when none other has taken
    /// it within `AVOID_FALLBACK_AFTER` of its last requeue.
    pub avoid: &'a [WorkerId],
    /// The nodes of those workers, as the record remembers them: the
    /// worker itself may be connected to another replica.
    pub avoid_nodes: &'a [String],
    /// When the action was last queued, from its state.
    pub queued_since: SystemTime,
    /// The matching pass that met the action, from `begin_pass_holds`.
    pub pass: u64,
    /// The action's key for worker affinity, when affinity is configured
    /// (see `worker_affinity`); `None` matches it without affinity.
    pub affinity_key: Option<&'a SketchKey>,
}

/// Snapshot of hold state at the start of a matching pass.
#[derive(Debug)]
pub struct PassHolds {
    /// Pass generation, passed to `end_pass_holds` and `note_held_actions_seen`.
    pub pass: u64,
    /// Actions currently owning an active local reservation hold. Must not be
    /// skipped on shape-level contention so their held worker is not left idle.
    pub active_holds: HashSet<ActionUniqueQualifier>,
    /// Bounded set of actions tracked by either an active hold or a hold
    /// cooldown. Only skipped actions in this set need to be reported back via
    /// `note_held_actions_seen`.
    pub tracked_actions: HashSet<ActionUniqueQualifier>,
}

/// Worker affinity for one match: where the action is preferred, and until
/// when it may wait for one of those workers while another is free.
#[derive(Debug, Clone, Copy)]
struct Affinity<'a> {
    plan: &'a AffinityPlan,
    wait_until: Option<SystemTime>,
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

/// The fewest workers the outcome tripwire may have drained at once on one
/// scheduler replica, whatever `max_drained_percent` of the replica's
/// workers comes to. Each replica brakes on the workers connected to it
/// (the census carries worker shapes, not counts), and a replica with a
/// handful of workers would otherwise round a node's pair down to one.
pub const TRIPWIRE_DRAIN_FLOOR: usize = 2;

/// How long a requeued action waits for a worker it did not fail on before
/// the ones it did fail on may take it. Each scheduler replica matches its
/// own workers only: a replica whose free workers are all avoided leaves
/// the action for a peer with others, and only after this long with no
/// taker (a lone worker, a fleet whose only room is the bad node) does any
/// worker do.
pub const AVOID_FALLBACK_AFTER: Duration = Duration::from_secs(30);

/// Which of `owners`, sorted, distinct and not empty, holds a worker for
/// `action`: the same one on every scheduler that sees the same owners,
/// by a hash of the action. Replicas run one binary, so the hash agrees.
#[must_use]
pub fn hold_owner<'a>(action: &ActionUniqueQualifier, owners: &[&'a str]) -> &'a str {
    let mut hasher = DefaultHasher::new();
    action.hash(&mut hasher);
    let count = u64::try_from(owners.len()).unwrap_or(u64::MAX);
    let index = usize::try_from(hasher.finish() % count).unwrap_or(0);
    owners[index]
}

/// Whether `platform_properties` would fit `worker` once any one of its
/// running actions finished: every `Minimum` it asks is within what the
/// worker has left plus the largest reservation of that property among
/// the actions running on it.
fn fits_after_one_finishes(platform_properties: &PlatformProperties, worker: &Worker) -> bool {
    platform_properties.properties.iter().all(|(name, value)| {
        let PlatformPropertyValue::Minimum(needed) = value else {
            return true;
        };
        let left = match worker.platform_properties.properties.get(name) {
            Some(PlatformPropertyValue::Minimum(left)) => *left,
            _ => 0,
        };
        let largest_running = worker
            .running_action_infos
            .values()
            .filter_map(|pending| {
                match pending.action_info.platform_properties.properties.get(name) {
                    Some(PlatformPropertyValue::Minimum(reserved)) => Some(*reserved),
                    _ => None,
                }
            })
            .max()
            .unwrap_or(0);
        *needed <= left.saturating_add(largest_running)
    })
}

/// A queued action's place in the queue, for telling which running actions
/// were given room ahead of its turn; see
/// `ApiWorkerSchedulerImpl::passed_over`.
#[derive(Debug, Clone, Copy)]
struct Turn {
    /// When the action joined the queue.
    insert_timestamp: SystemTime,
    /// When it had waited `hold_after_s` since it was last queued.
    due: SystemTime,
    priority: i32,
}

impl Turn {
    /// Whether `pending` was given its room ahead of this action's turn: it
    /// is behind the action in the queue (it joined later and is no more
    /// urgent) and was sent to its worker once the action was due a hold.
    /// When it joined does not have to be after that moment: a build queues
    /// thousands of actions within seconds, and the ones still being placed
    /// minutes later pass a large action over as surely as later arrivals.
    ///
    /// The dispatch is recorded in whole seconds, rounded down, so one sent
    /// in the second the action became due is not counted.
    fn passed_by(&self, pending: &PendingActionInfoData) -> bool {
        let action = &pending.action_info.inner;
        action.priority <= self.priority
            && action.insert_timestamp > self.insert_timestamp
            && UNIX_EPOCH
                .checked_add(Duration::from_secs(pending.dispatched_at))
                .is_some_and(|dispatched| dispatched >= self.due)
    }
}

/// Whether `worker` declined as much memory as `needed_kb` while idle and
/// has not reported that much free since. It is not offered that much
/// again until it does, so a hold on it for such an action would wait for
/// the worker, not for its actions.
const fn declined_idle(worker: &Worker, needed_kb: Option<u64>) -> bool {
    matches!(
        (needed_kb, worker.idle_declined_kb),
        (Some(needed_kb), Some(declined_kb)) if needed_kb >= declined_kb
    )
}

/// Whether `worker` lacks room for `platform_properties` now and would
/// have it had it kept the room it has given to actions behind `turn` in
/// the queue since that action was due a hold (`Turn::passed_by`). Some
/// `Minimum` the action asks is more than the worker has available, and
/// every one is within what it has available plus what those actions
/// reserved there. A hold placed on this worker when the action was due
/// one would have run it by now.
///
/// What the worker has available is the ledger less the dispatches in
/// flight to it, which are room already given to an action the pass
/// placed ahead of this one. A worker with room enough as it is keeps the
/// action off for some other reason (its own report of free memory, a
/// pause, its limit of actions), which is not room given away.
fn gave_its_room_to_later_arrivals(
    platform_properties: &PlatformProperties,
    worker: &Worker,
    turn: Turn,
) -> bool {
    let available = worker.available_properties();
    let mut short_as_it_is = false;
    platform_properties.properties.iter().all(|(name, value)| {
        let PlatformPropertyValue::Minimum(needed) = value else {
            return true;
        };
        let left = match available.properties.get(name) {
            Some(PlatformPropertyValue::Minimum(left)) => *left,
            _ => 0,
        };
        if *needed <= left {
            return true;
        }
        short_as_it_is = true;
        let given = worker
            .running_action_infos
            .values()
            .filter(|pending| turn.passed_by(pending))
            .filter_map(|pending| {
                match pending.action_info.platform_properties.properties.get(name) {
                    Some(PlatformPropertyValue::Minimum(reserved)) => Some(*reserved),
                    _ => None,
                }
            })
            .fold(0u64, u64::saturating_add);
        *needed <= left.saturating_add(given)
    }) && short_as_it_is
}

/// Where a queued action that found no room stands with the busy workers
/// that could run it; see `ApiWorkerSchedulerImpl::room_on_busy_workers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusyRoom {
    /// No worker that could run it has an action running.
    NoBusyWorker,
    /// It fits none of them until more than one of the worker's actions
    /// finish: only an idle worker fits it.
    OnlyWhenIdle,
    /// One action finishing on some worker would make room for it.
    AfterOneCompletion,
}

/// The newest of the actions of one priority running on one worker; see
/// `TurnWatch::newest_running`.
#[derive(Debug)]
struct NewestRunning {
    /// When the one that joined the queue last joined it.
    joined: SystemTime,
    /// When the one sent to the worker last was sent.
    dispatched_at: WorkerTimestamp,
    worker_id: WorkerId,
}

/// What a matching pass has worked out about the actions it left waiting
/// their turn; see `ApiWorkerSchedulerImpl::passed_over`.
#[derive(Debug, Default)]
struct TurnWatch {
    /// The pass and the capacity generation `newest_running` was read at.
    /// It is read again when either moves, so a caller that begins no
    /// pass still sees what has finished since; an action placed with
    /// neither moving counts from the next reading.
    read_at: Option<(u64, u64)>,
    /// By priority, then per worker that is neither draining nor paused
    /// and has an action of that priority running: the newest of those,
    /// the one that joined the queue last first. An action is only passed
    /// over by actions no more urgent than it, so it reads the priorities
    /// up to its own and nothing above.
    newest_running: BTreeMap<i32, Vec<NewestRunning>>,
    /// By the shape of what an action asks and its priority: the place in
    /// the queue (when it joined, when it was due a hold) of an action
    /// this reading found was not passed over. Every action of that shape
    /// and priority behind it on both counts has fewer running actions to
    /// be passed over by, so it is not passed over either and the workers
    /// are not read again for it: a deep queue of one size costs one
    /// reading a pass, not one per action. Emptied with `newest_running`.
    not_passed_over: HashMap<(PropertyShape, i32), (SystemTime, SystemTime)>,
    /// The pass `waiting` and `waiting_ages` count for: the last begun.
    counting_for: u64,
    /// The actions that pass left waiting their turn, by a hash of the
    /// action, so one met twice in a pass is counted once.
    waiting: HashSet<u64>,
    /// The same actions by how long they have waited since they were last
    /// queued.
    waiting_ages: AgeBuckets,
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
    /// again, so one that never fits does not keep a worker idle in turns.
    hold_cooldowns: HashMap<ActionUniqueQualifier, HoldCooldown>,
    /// Counts matching passes, so a hold can record the last pass that
    /// met its action; see `Hold::seen_in`.
    pass_generation: u64,
    /// The actions the pass under way left waiting their turn.
    turn_watch: TurnWatch,
    /// A channel to notify the matching engine that the worker pool has changed.
    worker_change_notify: Arc<Notify>,
    /// Bumped with every notification, under the same lock as placement, so
    /// a matching pass can tell that room opened while it was walking the
    /// queue and offer that room to the oldest waiting action first.
    capacity_generation: Arc<AtomicU64>,
    /// Worker registry for tracking worker liveness.
    worker_registry: SharedWorkerRegistry,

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

    /// What the workers connected to other schedulers on the same state
    /// registered with, one entry per distinct shape, sorted by shape so
    /// that an unchanged fleet compares equal. `None` until the peers have
    /// been read, and whenever reading them fails: an action is then never
    /// judged unsatisfiable, since a peer might have a worker for it.
    peer_fleet: Option<Vec<PlatformProperties>>,

    /// The peers as the census last read them, sorted by id, for deciding
    /// which scheduler holds a worker for an action; empty while the census
    /// is unknown.
    peer_schedulers: Vec<PeerScheduler>,

    /// The id this scheduler publishes to its peers under.
    scheduler_id: String,

    /// Whether this scheduler shares its state with peers. A non-shared db is
    /// the whole fleet, so peer-absence is authoritative at once; a shared one
    /// applies the census warm-up / staleness checks below before it trusts
    /// peer-absence to fail an action.
    shared: bool,

    /// One peer-record TTL, used for both the census warm-up and staleness
    /// bounds below.
    record_ttl: Duration,

    /// When the peer census last became known (a `None` -> `Some` exchange).
    /// Peer-absence is only trusted to fail an action once it has been known
    /// for `record_ttl`, so a peer publishing on its own cadence has had time
    /// to appear. Cleared whenever the census goes unknown.
    peer_fleet_known_since: Option<SystemTime>,

    /// When the peer census was last refreshed by a successful exchange. If the
    /// exchange task dies or stalls this stops advancing, and after `record_ttl`
    /// the census is treated as stale and peer-absence is no longer trusted
    /// (fail open). Cleared whenever the census goes unknown.
    peer_fleet_last_refresh: Option<SystemTime>,

    /// Woken when a worker joins or leaves this scheduler, so peers hear
    /// about it without waiting for the next periodic exchange.
    local_fleet_change_notify: Arc<Notify>,

    /// Shared resource sketch (when `HistoricalResourceScheduler` learning is
    /// enabled), kept updated with the fleet's largest worker capacities
    /// whenever the fleet changes.
    resource_sketch: Option<Arc<ResourceSketch>>,

    /// Whether an action with a given property shape could run on some
    /// connected worker when that worker is idle. `None` means it could. This
    /// depends only on what workers registered with, so it holds until the
    /// fleet changes, at which point the map is emptied.
    static_verdicts: HashMap<PropertyShape, Option<Arc<UnsatisfiableReason>>>,

    /// Shapes that could run here but found no room at this capacity
    /// generation. Only shared decisions are cached: holds and retry
    /// avoidance still need an individual decision for each action.
    full_shapes: HashSet<PropertyShape>,
    full_shapes_generation: u64,

    /// Worker affinity: keys (with their shape) an action of which waited
    /// for a preferred worker at this capacity generation. Until a worker
    /// frees, joins or resumes, another action of the key with no retry
    /// avoidance and no hold of its own would wait too, so it is answered
    /// without looking at the workers again. Emptied with `full_shapes`.
    deferred_keys: HashSet<(SketchKey, PropertyShape)>,
}

/// Whether peer-absence can be trusted to fail an action, given the census
/// state and the current time. A free function so its edge cases (warm-up,
/// staleness, clock skew, db kind) can be unit-tested without a scheduler.
fn peer_census_trusted(
    shared: bool,
    peer_fleet_known: bool,
    peer_fleet_known_since: Option<SystemTime>,
    peer_fleet_last_refresh: Option<SystemTime>,
    record_ttl: Duration,
    now: SystemTime,
) -> bool {
    // Unknown (a shared db before its first exchange or after a failed one): a
    // peer we cannot see might run the action. Checked before the non-shared
    // short-circuit so a deliberately-unknown census is never trusted.
    if !peer_fleet_known {
        return false;
    }
    // A non-shared db is the whole fleet; peer-absence is authoritative at
    // once, with no warm-up or staleness delay.
    if !shared {
        return true;
    }
    let (Some(known_since), Some(last_refresh)) = (peer_fleet_known_since, peer_fleet_last_refresh)
    else {
        return false;
    };
    // Warm: the census must have been known for a full record TTL, so a peer
    // publishing on its own ~interval cadence has had time to appear. A clock
    // going backwards (Err) is treated as not-yet-warm: don't fail.
    let warm = now
        .duration_since(known_since)
        .is_ok_and(|elapsed| elapsed >= record_ttl);
    // Fresh: a successful exchange within the last record TTL. If the exchange
    // task died or stalled this goes stale and we stop trusting peer-absence
    // (fail open). A future-dated refresh (clock skew) counts as fresh.
    let fresh = now
        .duration_since(last_refresh)
        .map_or(true, |elapsed| elapsed <= record_ttl);
    warm && fresh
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
            let more = worker
                .last_load
                .as_ref()
                .is_none_or(|last| load.free_memory_kb > last.free_memory_kb);
            worker.last_load = Some(load);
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

    /// Adds a worker to the pool.
    /// Note: This function will not do any task matching.
    fn add_worker(&mut self, worker: Worker) -> Result<(), Error> {
        let worker_id = worker.id.clone();
        let platform_properties = worker.platform_properties.clone();
        // A replacement is one out and one in, so the gauge only moves for a
        // genuinely new worker.
        let replaced = self.workers.put(worker_id.clone(), worker);

        // Add to capability index for fast matching
        self.capability_index
            .add_worker(&worker_id, &platform_properties);
        self.fleet_changed();
        self.local_fleet_change_notify.notify_one();

        // Worker is not cloneable, and we do not want to send the initial connection results until
        // we have added it to the map, or we might get some strange race conditions due to the way
        // the multi-threaded runtime works.
        let worker = self.workers.peek_mut(&worker_id).unwrap();
        let res = worker
            .send_initial_connection_result(self.live_memory_veto.as_deref())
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
        self.fleet_changed();
        self.local_fleet_change_notify.notify_one();

        self.capacity_changed();
        result
    }

    fn sync_fleet_ceiling(&self) {
        let Some(sketch) = self.resource_sketch.as_ref() else {
            return;
        };
        // While peer capabilities are unknown on a shared scheduler, a peer
        // may hold a larger worker than any local one, so clear the ceiling
        // (no clamping) instead of capping to local workers alone.
        let Some(peer_fleet) = self.peer_fleet.as_ref() else {
            sketch.set_fleet_ceiling(FleetCeiling::default());
            return;
        };
        let cpu_prop = sketch.cpu_property_name();
        let memory_prop = sketch.memory_property_name();
        let disk_prop = sketch.disk_property_name();
        let mut ceiling = FleetCeiling::default();
        let all_workers = self
            .workers
            .iter()
            .map(|(_, w)| &w.total_platform_properties)
            .chain(peer_fleet.iter());
        for props in all_workers {
            if let Some(PlatformPropertyValue::Minimum(value)) = props.properties.get(cpu_prop) {
                ceiling.cpu_count = ceiling.cpu_count.max(*value);
            }
            if let Some(PlatformPropertyValue::Minimum(value)) = props.properties.get(memory_prop) {
                ceiling.memory_kb = ceiling.memory_kb.max(*value);
            }
            if let Some(PlatformPropertyValue::Minimum(value)) = props.properties.get(disk_prop) {
                ceiling.disk_kb = ceiling.disk_kb.max(*value);
            }
        }
        sketch.set_fleet_ceiling(ceiling);
    }

    fn fleet_changed(&mut self) {
        self.sync_fleet_ceiling();
        let mut shapes: BTreeSet<PropertyShape> = self
            .workers
            .iter()
            .map(|(_, w)| PropertyShape::from(&w.total_platform_properties))
            .collect();
        if let Some(peer_fleet) = &self.peer_fleet {
            shapes.extend(peer_fleet.iter().map(PropertyShape::from));
        }
        if shapes == self.fleet_shape_set {
            return;
        }
        self.fleet_shape_set = shapes;
        self.fleet_generation += 1;
        self.static_verdicts.clear();
        self.full_shapes.clear();
    }

    /// Something about the fleet's room to run actions changed: a worker
    /// joined, left, paused, resumed, drained or finished an action.
    fn capacity_changed(&self) {
        self.capacity_generation.fetch_add(1, Ordering::Relaxed);
        self.worker_change_notify.notify_one();
    }

    /// The distinct properties this scheduler's workers registered with.
    fn fleet_shapes(&self) -> Vec<PlatformProperties> {
        let mut seen = HashSet::new();
        self.workers
            .iter()
            .map(|(_, w)| &w.total_platform_properties)
            .filter(|totals| seen.insert(PropertyShape::from(*totals)))
            .cloned()
            .collect()
    }

    fn set_peer_fleet(&mut self, peers: Option<Vec<PeerScheduler>>, now: SystemTime) {
        // Peers list their workers in no particular order and may share
        // shapes, so sort and dedup before comparing, or an unchanged fleet
        // would look changed on every exchange and empty `static_verdicts`.
        let peer_fleet = peers.as_ref().map(|peers| {
            let mut keyed: Vec<_> = peers
                .iter()
                .flat_map(|peer| peer.workers.iter())
                .map(|totals| (PropertyShape::from(totals), totals.clone()))
                .collect();
            keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            keyed.dedup_by(|a, b| a.0 == b.0);
            keyed.into_iter().map(|(_, totals)| totals).collect()
        });
        // Which scheduler holds a worker for which action goes by the
        // peers' ids as well as their shapes, so the peers are kept as read
        // even when the union of shapes did not move.
        let mut peer_schedulers = peers.unwrap_or_default();
        peer_schedulers.sort_unstable_by(|a, b| a.scheduler_id.cmp(&b.scheduler_id));
        self.peer_schedulers = peer_schedulers;
        // Freshness bookkeeping: update the warm-up /
        // staleness clocks BEFORE the unchanged-shapes early return, so a
        // successful exchange that happens to return the same shapes still
        // refreshes the staleness clock (otherwise a steady fleet would look
        // like a stalled exchange task).
        if peer_fleet.is_some() {
            self.peer_fleet_last_refresh = Some(now);
            // Start the warm-up only on the unknown -> known transition.
            if self.peer_fleet.is_none() {
                self.peer_fleet_known_since = Some(now);
            }
        } else {
            self.peer_fleet_known_since = None;
            self.peer_fleet_last_refresh = None;
        }
        if self.peer_fleet == peer_fleet {
            return;
        }
        // Unknown peers make every verdict "maybe satisfiable elsewhere",
        // and that verdict is cached. Peers becoming known (or unknown
        // again) changes what a verdict means even when the union of shapes
        // does not move, so the cache goes, though the generation stays:
        // clocks already running were right and keep their start.
        if self.peer_fleet.is_some() != peer_fleet.is_some() {
            self.static_verdicts.clear();
            self.full_shapes.clear();
        }
        self.peer_fleet = peer_fleet;
        self.fleet_changed();
    }

    /// Sets if the worker is draining or not.
    fn set_drain_worker(&mut self, worker_id: &WorkerId, is_draining: bool) -> Result<(), Error> {
        let worker = self
            .workers
            .get_mut(worker_id)
            .err_tip(|| format!("Worker {worker_id} doesn't exist in the pool"))?;
        if worker.is_draining != is_draining {
            record_worker_state("draining", is_draining);
        }
        worker.is_draining = is_draining;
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
        if let Err(err) = self.set_drain_worker(worker_id, true) {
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
    /// if it fits no busy worker until more than one of that worker's
    /// actions finish, or one completion would make room for it but
    /// actions behind it in the queue have been given the room meanwhile
    /// (`passed_over`), and it is this scheduler's turn to hold for it, a
    /// worker is held for it here, under the lock the match ran under.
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
        let hold_after = Duration::from_secs(spec.hold_after_s);
        let waited = now
            .duration_since(asking.insert_timestamp)
            .unwrap_or_default();
        if waited < hold_after {
            return;
        }
        // No hold is to be had for this action in either case, and both
        // are answered without reading a worker: with the cap reached, a
        // deep queue costs a pass nothing more here.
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
        // Set when the hold is for an action passed over.
        let mut passed_over = None;
        match self.room_on_busy_workers(platform_properties) {
            // The idle workers refuse it for a reason a hold does not
            // change.
            BusyRoom::NoBusyWorker => return,
            BusyRoom::OnlyWhenIdle => {}
            BusyRoom::AfterOneCompletion => {
                // A requeued action still keeping off the workers it
                // failed on is waiting for another worker, not for room,
                // and is left to that. The test is the matcher's own.
                let avoids = !asking.avoid.is_empty() || !asking.avoid_nodes.is_empty();
                let fallback_ok = now
                    .duration_since(asking.queued_since)
                    .is_ok_and(|waited| waited >= AVOID_FALLBACK_AFTER);
                if avoids && !fallback_ok {
                    return;
                }
                // An action that ran and came back was not waiting while
                // it ran: its turn is judged, and its wait counted, from
                // when it was queued again.
                let queued_at = asking.insert_timestamp.max(asking.queued_since);
                let waited_here = now.duration_since(queued_at).unwrap_or_default();
                let Some(due) = queued_at.checked_add(hold_after) else {
                    return;
                };
                if waited_here < hold_after {
                    return;
                }
                let turn = Turn {
                    insert_timestamp: asking.insert_timestamp,
                    due,
                    priority: asking.priority,
                };
                if !self.passed_over(turn, platform_properties) {
                    self.note_waiting_turn(&asking, waited_here);
                    if full_worker_logging {
                        info!(
                            "No hold: one action finishing on some worker would make room for this one, and no worker has given its room to actions behind it in the queue"
                        );
                    }
                    return;
                }
                passed_over = Some(turn);
            }
        }
        if !self.owns_hold(action, platform_properties) {
            // The owner holds for an action passed over only when its own
            // workers show it, and the workers giving their room away may
            // all be connected here. The owner has first turn for as long
            // as a hold of its own could have lasted; an action still
            // passed over here after that is held for here.
            let owner_had_its_turn = passed_over.is_some_and(|turn| {
                turn.due
                    .checked_add(hold_duration(spec))
                    .is_some_and(|turn_over| now >= turn_over)
            });
            if !owner_had_its_turn {
                if full_worker_logging {
                    info!("No hold here: this action is a peer scheduler's to hold a worker for");
                }
                return;
            }
        }
        self.hold_worker_for(
            action,
            asking.operation_id,
            platform_properties,
            now,
            spec,
            passed_over,
        );
    }

    /// Where `platform_properties` stands with the matching workers that
    /// have an action running. It fits one of them after one completion
    /// when every `Minimum` it asks is within what the worker has left plus
    /// the most any one of its running actions reserved; an action in that
    /// case is waiting its turn, which the pass order gives it, and a hold
    /// for it would idle slots for nothing unless it is being passed over.
    /// When that is so of none of them, only an idle worker fits it.
    fn room_on_busy_workers(&self, platform_properties: &PlatformProperties) -> BusyRoom {
        let mut any_busy = false;
        for (_, worker) in self.workers.iter() {
            if worker.is_draining
                || worker.running_action_infos.is_empty()
                || !platform_properties.is_satisfied_by(&worker.total_platform_properties, false)
            {
                continue;
            }
            any_busy = true;
            if fits_after_one_finishes(platform_properties, worker) {
                return BusyRoom::AfterOneCompletion;
            }
        }
        if any_busy {
            BusyRoom::OnlyWhenIdle
        } else {
            BusyRoom::NoBusyWorker
        }
    }

    /// Whether an action one completion would make room for is not getting
    /// that turn: some worker that could run it, and is free to, has given
    /// actions behind it in the queue room that would have held it
    /// (`gave_its_room_to_later_arrivals`). Behind it means joined the
    /// queue after it and no more urgent; the room counts when it was
    /// given once the action was due a hold, having waited `hold_after_s`
    /// since it was last queued. An action that ran and came back was not
    /// waiting while it ran, and what was placed then did not pass it
    /// over.
    ///
    /// "One completion would make room" is one turn, on the worker running
    /// that action, however many queued actions it is true for at once:
    /// while one large action runs anywhere it is true for every queued
    /// action of that size, and the rest of the fleet goes on handing its
    /// room out a small action at a time. A queue served in turn never
    /// shows this, since what runs joined the queue before what waits; nor
    /// does a more urgent arrival placed first, which is the queue's
    /// order; nor one small action slipped into a gap, which a hold would
    /// not have turned into room for this one.
    ///
    /// The workers read are the ones the action could be held on
    /// (`hold_worker_for`): not one held for another action, whose room is
    /// spoken for, nor one that declined this much while idle. With none
    /// left, the workers this action could be held on are running actions
    /// it is waiting its turn behind.
    ///
    /// Only this scheduler's workers are read; see `consider_hold` for
    /// what that means with several replicas.
    fn passed_over(&mut self, turn: Turn, platform_properties: &PlatformProperties) -> bool {
        let read_at = (
            self.pass_generation,
            self.capacity_generation.load(Ordering::Relaxed),
        );
        if self.turn_watch.read_at != Some(read_at) {
            let mut newest_running: BTreeMap<i32, Vec<NewestRunning>> = BTreeMap::new();
            for (worker_id, worker) in self.workers.iter() {
                if worker.is_draining || worker.is_paused {
                    continue;
                }
                let mut newest_here: BTreeMap<i32, (SystemTime, WorkerTimestamp)> = BTreeMap::new();
                for pending in worker.running_action_infos.values() {
                    let action = &pending.action_info.inner;
                    newest_here
                        .entry(action.priority)
                        .and_modify(|(joined, dispatched_at)| {
                            *joined = (*joined).max(action.insert_timestamp);
                            *dispatched_at = (*dispatched_at).max(pending.dispatched_at);
                        })
                        .or_insert((action.insert_timestamp, pending.dispatched_at));
                }
                for (priority, (joined, dispatched_at)) in newest_here {
                    newest_running
                        .entry(priority)
                        .or_default()
                        .push(NewestRunning {
                            joined,
                            dispatched_at,
                            worker_id: worker_id.clone(),
                        });
                }
            }
            for workers in newest_running.values_mut() {
                workers.sort_unstable_by_key(|newest| Reverse(newest.joined));
            }
            self.turn_watch.newest_running = newest_running;
            self.turn_watch.not_passed_over.clear();
            self.turn_watch.read_at = Some(read_at);
        }
        let shape = (PropertyShape::from(platform_properties), turn.priority);
        if self
            .turn_watch
            .not_passed_over
            .get(&shape)
            .is_some_and(|(joined, due)| turn.insert_timestamp >= *joined && turn.due >= *due)
        {
            return false;
        }
        // Dispatches are recorded in whole seconds. One at or after `due`
        // is at or after `due` rounded down to the second, so a worker
        // whose latest is before that has none that counts.
        let due_s = turn
            .due
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_secs());
        let needed_kb = self.live_memory_veto_kb(platform_properties);
        // The one that joined last first within each priority, so a queue
        // served in turn ends this at the first worker: nothing running
        // anywhere, of a priority that counts, joined after the action.
        let holds = &self.holds;
        let workers = &self.workers;
        let passed_over = self
            .turn_watch
            .newest_running
            .range(..=turn.priority)
            .flat_map(|(_, newest)| {
                newest
                    .iter()
                    .take_while(|newest| newest.joined > turn.insert_timestamp)
            })
            .filter(|newest| newest.dispatched_at >= due_s)
            .filter(|newest| !holds.contains_key(&newest.worker_id))
            .filter_map(|newest| workers.peek(&newest.worker_id))
            .any(|worker| {
                !worker.is_draining
                    && !worker.is_paused
                    && !declined_idle(worker, needed_kb)
                    && platform_properties.is_satisfied_by(&worker.total_platform_properties, false)
                    && gave_its_room_to_later_arrivals(platform_properties, worker, turn)
            });
        if !passed_over {
            if self.turn_watch.not_passed_over.len() >= MAX_STATIC_VERDICTS {
                self.turn_watch.not_passed_over.clear();
            }
            // It replaces the one there unless that one covers actions
            // this one does not.
            let kept = self
                .turn_watch
                .not_passed_over
                .get(&shape)
                .is_some_and(|(joined, due)| turn.insert_timestamp > *joined || turn.due > *due);
            if !kept {
                self.turn_watch
                    .not_passed_over
                    .insert(shape, (turn.insert_timestamp, turn.due));
            }
        }
        passed_over
    }

    /// Counts `asking`, which has waited `waited` since it was last
    /// queued, among the actions its pass left waiting their turn. Two
    /// passes can be in flight at once (see `end_pass_holds`); the counts
    /// are the later one's, and an action the earlier one meets is not
    /// added to them.
    fn note_waiting_turn(&mut self, asking: &QueuedAction<'_>, waited: Duration) {
        if asking.pass != self.turn_watch.counting_for {
            return;
        }
        let mut hasher = DefaultHasher::new();
        asking.unique_qualifier.hash(&mut hasher);
        if self.turn_watch.waiting.insert(hasher.finish()) {
            self.turn_watch.waiting_ages.observe(waited);
        }
    }

    /// Whether `action`, which found no room, is this scheduler's to hold a
    /// worker for. Every replica reads the same queue in the same order, so
    /// left to themselves they would each drain a worker of their own for
    /// the same action. The schedulers with a worker that would fit it idle
    /// (this one, and the peers as the census last read them) take turns
    /// by a hash of the action; while the census cannot be read, this one
    /// holds. `consider_hold` lets an action passed over on this
    /// scheduler's workers be held for here once the owner has had its
    /// turn.
    fn owns_hold(
        &self,
        action: &ActionUniqueQualifier,
        platform_properties: &PlatformProperties,
    ) -> bool {
        let fits_here = self.workers.iter().any(|(_, worker)| {
            platform_properties.is_satisfied_by(&worker.total_platform_properties, false)
        });
        if !fits_here {
            return false;
        }
        if self.peer_fleet.is_none() {
            return true;
        }
        let mut owners: Vec<&str> = self
            .peer_schedulers
            .iter()
            .filter(|peer| {
                peer.workers
                    .iter()
                    .any(|totals| platform_properties.is_satisfied_by(totals, false))
            })
            .map(|peer| peer.scheduler_id.as_str())
            .collect();
        if owners.is_empty() {
            return true;
        }
        owners.push(self.scheduler_id.as_str());
        owners.sort_unstable();
        owners.dedup();
        hold_owner(action, &owners) == self.scheduler_id
    }

    /// Holds a worker for `action`: of the workers neither draining nor
    /// held that would fit it idle and have not declined that much while
    /// idle, the one with the fewest actions running and then the most
    /// memory free, as last reported or else as the ledger has it. Nothing
    /// is held when no connected worker would fit the action even idle,
    /// which is not a matter of waiting.
    ///
    /// An action passed over (`passed_over` is its place in the queue) is
    /// held for only on a worker that has been giving its room to actions
    /// behind it. That room is known to come free: the worker has turned
    /// over that much since the action was due. The worker with the fewest
    /// actions running is otherwise the one running an action as large as
    /// this one, which holds few and may hold them long; a hold there
    /// waits on that one action, the turn the action already has, and
    /// keeps the rest of the worker idle meanwhile.
    fn hold_worker_for(
        &mut self,
        action: &ActionUniqueQualifier,
        operation_id: Option<&OperationId>,
        platform_properties: &PlatformProperties,
        now: SystemTime,
        spec: ReservationHoldSpec,
        passed_over: Option<Turn>,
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
            .filter(|(_, worker)| !declined_idle(worker, needed_kb))
            .filter(|(_, worker)| {
                passed_over.is_none_or(|turn| {
                    !worker.is_paused
                        && gave_its_room_to_later_arrivals(platform_properties, worker, turn)
                })
            })
            .min_by_key(|(_, worker)| {
                (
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
            "Holding a worker for a queued action that keeps finding no room"
        );
        self.holds.insert(
            worker_id.clone(),
            Hold {
                action: action.clone(),
                operation_id: operation_id.cloned(),
                until: now.checked_add(hold_duration(spec)).unwrap_or(now),
                seen_in: self.pass_generation,
                dispatched: false,
            },
        );
        self.holds_by_action.insert(action.clone(), worker_id);
        record_worker_hold("held");
        record_held_workers(self.holds.len());
    }

    /// A matching pass begins; returns its generation and a bounded snapshot
    /// of active holds and cooldowns so the pass can protect locally held
    /// actions without cloning every skipped queue entry.
    fn begin_pass_holds(&mut self) -> PassHolds {
        self.pass_generation += 1;
        self.turn_watch.counting_for = self.pass_generation;
        self.turn_watch.waiting.clear();
        self.turn_watch.waiting_ages = AgeBuckets::default();
        let active_holds: HashSet<ActionUniqueQualifier> =
            self.holds_by_action.keys().cloned().collect();
        let mut tracked_actions = active_holds.clone();
        tracked_actions.extend(self.hold_cooldowns.keys().cloned());
        PassHolds {
            pass: self.pass_generation,
            active_holds,
            tracked_actions,
        }
    }

    /// Unexpired, non-dispatched holds that no pass since `pass` began has met.
    /// When a listing was incomplete, the caller checks each of these directly
    /// in the store so holds whose action was placed by a peer or cancelled are
    /// released promptly instead of waiting out `max_hold_s`.
    fn unseen_held_actions(
        &self,
        pass: u64,
        now: SystemTime,
    ) -> Vec<(ActionUniqueQualifier, Option<OperationId>)> {
        self.holds
            .values()
            .filter(|hold| hold.until > now && hold.seen_in < pass && !hold.dispatched)
            .map(|hold| (hold.action.clone(), hold.operation_id.clone()))
            .collect()
    }

    /// Ends the holds past their time, whose action is then not held for
    /// again for as long (twice as long for each such expiry in a row on a
    /// worker that was idle, up to a bound: nothing kept the action off it
    /// but the action itself), and the ones no pass since `pass` began has
    /// met, whose action is gone (either because `listing_complete` is true
    /// or because a direct store check placed the action in `confirmed_gone`).
    /// A hold whose action is in flight to a worker is not met by passes
    /// either and waits for the worker to answer. Judged by generation rather
    /// than a flag so that two passes in flight at once (a test entry point
    /// beside the matcher's own loop) cannot clear each other's marks. A
    /// cooldown no pass has met since is dropped the same way.
    fn end_pass_holds(
        &mut self,
        pass: u64,
        now: SystemTime,
        listing_complete: bool,
        confirmed_gone: &HashSet<ActionUniqueQualifier>,
    ) {
        let ended: Vec<(WorkerId, &'static str)> = self
            .holds
            .iter()
            .filter_map(|(worker_id, hold)| {
                if hold.until <= now {
                    Some((worker_id.clone(), "expired"))
                } else if hold.seen_in < pass
                    && !hold.dispatched
                    && (listing_complete || confirmed_gone.contains(&hold.action))
                {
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
        // Two passes can be in flight at once (see above); the counts are
        // the later one's, and only it records them.
        if self.reservation_hold.is_some() && self.turn_watch.counting_for == pass {
            record_hold_waiting_turn(&self.turn_watch.waiting_ages);
        }
        if listing_complete {
            self.hold_cooldowns
                .retain(|_, cooldown| cooldown.seen_in >= pass);
        } else if !confirmed_gone.is_empty() {
            self.hold_cooldowns.retain(|action, cooldown| {
                cooldown.seen_in >= pass || !confirmed_gone.contains(action)
            });
        }
    }

    /// Marks the hold and the cooldown for `action`, if any, as met by `pass`.
    fn note_held_action_seen(
        &mut self,
        action: &ActionUniqueQualifier,
        operation_id: Option<&OperationId>,
        pass: u64,
    ) {
        if let Some(worker_id) = self.holds_by_action.get(action)
            && let Some(hold) = self.holds.get_mut(worker_id)
        {
            hold.seen_in = hold.seen_in.max(pass);
            if let Some(operation_id) = operation_id {
                hold.operation_id = Some(operation_id.clone());
            }
        }
        if let Some(cooldown) = self.hold_cooldowns.get_mut(action) {
            cooldown.seen_in = cooldown.seen_in.max(pass);
        }
    }

    /// Whether peer-absence can be trusted to fail an action right now — a
    /// shared census must be known, warm and fresh; a non-shared db is trusted
    /// as soon as it is known. See the free `peer_census_trusted`.
    fn peer_census_trusted(&self, now: SystemTime) -> bool {
        peer_census_trusted(
            self.shared,
            self.peer_fleet.is_some(),
            self.peer_fleet_known_since,
            self.peer_fleet_last_refresh,
            self.record_ttl,
            now,
        )
    }

    /// Works out whether any of the `candidates` the capability index picked
    /// could run an action with these properties when idle, and if not, why.
    fn static_verdict(
        &self,
        platform_properties: &PlatformProperties,
        candidates: &HashSet<WorkerId>,
        full_worker_logging: bool,
    ) -> Option<Arc<UnsatisfiableReason>> {
        // The index only checks that Minimum keys are present, so the values
        // are checked here against what each candidate registered with.
        let satisfiable = candidates.iter().any(|worker_id| {
            self.workers.peek(worker_id).is_some_and(|w| {
                platform_properties
                    .is_satisfied_by(&w.total_platform_properties, full_worker_logging)
            })
        });
        if satisfiable {
            return None;
        }
        // A peer's worker counts too: the action would run there once that
        // worker has room, and this scheduler cannot see how busy it is.
        // While the peers are unknown, any of them might have one.
        let peer_fleet = self.peer_fleet.as_deref()?;
        if peer_fleet
            .iter()
            .any(|totals| platform_properties.is_satisfied_by(totals, false))
        {
            return None;
        }
        let fleet: Vec<_> = self
            .workers
            .iter()
            .map(|(_, w)| &w.total_platform_properties)
            .chain(peer_fleet.iter())
            .collect();
        Some(Arc::new(explain_unsatisfiable(platform_properties, &fleet)))
    }

    /// `static_verdict`, cached per property shape until the fleet changes.
    fn cached_static_verdict(
        &mut self,
        platform_properties: &PlatformProperties,
        candidates: Option<&HashSet<WorkerId>>,
        full_worker_logging: bool,
    ) -> Option<Arc<UnsatisfiableReason>> {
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
            let shunned = self.shunned_nodes(avoidance);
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
                        "Only workers this action failed on, or their nodes, are free here; leaving it for a peer"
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

    /// The nodes a requeued action keeps off: those the record names and
    /// those of the workers it failed on that this replica knows.
    fn shunned_nodes<'a>(&'a self, avoidance: Avoidance<'a>) -> HashSet<&'a str> {
        avoidance
            .nodes
            .iter()
            .map(String::as_str)
            .chain(
                avoidance
                    .workers
                    .iter()
                    .filter_map(|id| self.workers.peek(id))
                    .filter_map(node_name_of),
            )
            .collect()
    }

    /// Worker affinity: the workers `plan` prefers the action on. Only
    /// those of `candidates` that could take it when idle (not draining or
    /// paused, and large enough: the capability index only checks that a
    /// worker has the property), and never one the action failed on or one
    /// on such a worker's node, so a preferred worker is never a way back
    /// to a bad host.
    fn affinity_pool(
        &self,
        plan: &AffinityPlan,
        platform_properties: &PlatformProperties,
        candidates: &HashSet<WorkerId>,
        avoidance: Avoidance<'_>,
    ) -> Vec<WorkerId> {
        let shunned = self.shunned_nodes(avoidance);
        let usable: HashSet<WorkerId> = candidates
            .iter()
            .filter(|id| {
                self.workers.peek(id).is_some_and(|worker| {
                    !worker.is_draining
                        && !worker.is_paused
                        && platform_properties
                            .is_satisfied_by(&worker.total_platform_properties, false)
                        && node_name_of(worker).is_none_or(|node| !shunned.contains(node))
                })
            })
            .cloned()
            .collect();
        plan.pool(&usable, avoidance.workers)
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
            // active page cache still count as used, so the veto could
            // hold it back indefinitely, and the ledger already keeps it
            // alone there. Nor is a worker that admits when idle and holds
            // nothing: it accepts whatever it reads free, so the veto would
            // only keep from it the actions it is idle for.
            if let (Some(property), Some(needed_kb), Some(load)) =
                (self.live_memory_veto.as_deref(), needed_kb, w.last_load)
                && (!w.admits_when_idle || w.has_actions())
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

            // Verify Minimum properties at runtime (their values are dynamic)
            platform_properties.is_satisfied_by(&w.available_properties(), full_worker_logging)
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
                .min_by_key(|(_, w)| w.inflight_actions())
                .map(|(_, w)| w.id.clone()),

            WorkerAllocationStrategy::BestFit => workers_iter
                .rev()
                .filter(|(worker_id, _)| candidates.contains(worker_id))
                .filter(&worker_matches)
                .min_by_key(|(_, w)| {
                    (
                        // More matching priority properties first.
                        usize::MAX - priority_matches(platform_properties, w),
                        fit_leftover_permille(platform_properties, w),
                        w.inflight_actions(),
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
        affinity_plan: Option<&AffinityPlan>,
    ) -> MatchOutcome {
        if let Some(action) = asking {
            self.note_held_action_seen(action.unique_qualifier, action.operation_id, action.pass);
        }
        let affinity = affinity_plan.map(|plan| Affinity {
            plan,
            wait_until: asking.and_then(|action| plan.wait_until(action.queued_since)),
        });
        let outcome = self.match_worker_for_action(
            platform_properties,
            full_worker_logging,
            now,
            asking.map(|action| action.unique_qualifier),
            asking.map_or(Avoidance::NONE, |action| Avoidance {
                workers: action.avoid,
                nodes: action.avoid_nodes,
                fallback_ok: now
                    .duration_since(action.queued_since)
                    .is_ok_and(|waited| waited >= AVOID_FALLBACK_AFTER),
            }),
            affinity,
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
        now: SystemTime,
        asking: Option<&ActionUniqueQualifier>,
        avoidance: Avoidance<'_>,
        affinity: Option<Affinity<'_>>,
    ) -> MatchOutcome {
        if let Some(action) = asking {
            self.note_held_action_seen(action, None, self.pass_generation);
        }
        if self.workers.is_empty() {
            if full_worker_logging {
                info!("No workers available to match!");
            }
            return MatchOutcome::NoWorkersConnected;
        }

        let generation = self.capacity_generation.load(Ordering::Relaxed);
        if generation != self.full_shapes_generation {
            self.full_shapes.clear();
            self.deferred_keys.clear();
            self.full_shapes_generation = generation;
        }
        // Only an action that owns a hold can match a worker other actions
        // cannot. Unrelated actions still share the full-shape cache while
        // holds exist (ending any hold bumps `capacity_generation`), and an
        // action with an avoid list can still hit the cache because avoiding
        // workers cannot create capacity where none exists. Do not populate
        // the cache when `avoidance` blocked free avoided workers without
        // fallback, since another action of the same shape could use them.
        let has_own_hold = asking.is_some_and(|action| self.holds_by_action.contains_key(action));
        let cache_shape = (!full_worker_logging && !has_own_hold)
            .then(|| PropertyShape::from(platform_properties));
        if cache_shape
            .as_ref()
            .is_some_and(|shape| self.full_shapes.contains(shape))
        {
            return MatchOutcome::WaitingForCapacity;
        }
        let cache_on_miss = cache_shape.filter(|_| avoidance.is_empty() || avoidance.fallback_ok);

        // Worker affinity: an action of a key that already waited for its
        // workers at this capacity generation waits too, unless its own
        // deadline has passed, or a retry avoidance or a hold of its own
        // makes its case different.
        let deferral_key = affinity
            .filter(|_| avoidance.is_empty() && !has_own_hold)
            .map(|affinity| {
                (
                    affinity.plan.key().clone(),
                    PropertyShape::from(platform_properties),
                )
            });
        if let (Some(deferral_key), Some(until)) = (
            deferral_key.as_ref(),
            affinity.and_then(|affinity| affinity.wait_until),
        ) && now < until
            && self.deferred_keys.contains(deferral_key)
        {
            record_worker_affinity("deferred");
            return MatchOutcome::AwaitingPreferredWorker { until };
        }

        // Do a fast check to see if any workers are available at all for work allocation
        let candidates = if self.workers.iter().any(|(_, w)| w.can_accept_work()) {
            // Use capability index to get candidate workers that match STATIC properties
            // (Exact, Unknown) and have the required property keys (Priority, Minimum).
            // This reduces complexity from O(W × P) to O(P × log(W)) for exact properties.
            let candidates = self
                .capability_index
                .find_matching_workers(platform_properties, full_worker_logging);
            // Worker affinity (Business Source License; worker_affinity.rs):
            // an action with large inputs tries the few workers that hold
            // them, best first, before any other.
            let wait_until = if let Some(affinity) = affinity {
                let pool =
                    self.affinity_pool(affinity.plan, platform_properties, &candidates, avoidance);
                for preferred in &pool {
                    let one = HashSet::from([preferred.clone()]);
                    if let Some(worker_id) = self.pick_available_worker(
                        platform_properties,
                        &one,
                        full_worker_logging,
                        asking,
                    ) {
                        record_worker_affinity(if affinity.plan.is_warm(&worker_id) {
                            "warm"
                        } else {
                            "filled"
                        });
                        return MatchOutcome::Matched(worker_id);
                    }
                }
                // No preferred worker is free. Wait for one only while the
                // deadline has not passed, only if one of them holds the
                // inputs (waiting for a cold worker saves nothing), and not
                // when a worker is held for this action: it would sit idle,
                // refusing everything else, until the deadline.
                affinity.wait_until.filter(|until| {
                    now < *until && !has_own_hold && pool.iter().any(|id| affinity.plan.is_warm(id))
                })
            } else {
                None
            };
            if let Some(worker_id) = self.find_available_worker(
                platform_properties,
                &candidates,
                full_worker_logging,
                asking,
                avoidance,
            ) {
                if let Some(until) = wait_until {
                    // Another worker is free, but downloading the inputs
                    // there costs more than waiting a little for a worker
                    // that has them. Not cached as a full shape and not a
                    // reason to hold a worker: the shape has room.
                    if full_worker_logging {
                        info!(
                            ?until,
                            "Action with large inputs waiting for a worker that already holds them"
                        );
                    }
                    record_worker_affinity("deferred");
                    if let Some(deferral_key) = deferral_key {
                        if self.deferred_keys.len() >= MAX_STATIC_VERDICTS {
                            self.deferred_keys.clear();
                        }
                        self.deferred_keys.insert(deferral_key);
                    }
                    return MatchOutcome::AwaitingPreferredWorker { until };
                }
                if affinity.is_some() {
                    record_worker_affinity("fell_back");
                }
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
        if let Some(reason) = self.cached_static_verdict(
            platform_properties,
            candidates.as_ref(),
            full_worker_logging,
        ) {
            // The intrinsic verdict (nobody could run it) is cached by shape;
            // the census freshness check is applied live here, OUTSIDE the
            // cache, so a verdict computed while the census was trusted can
            // never outlive a staleness transition (nor a warm-up one). On a
            // shared db, trust peer-absence to fail only once the census is
            // warm and fresh; otherwise a peer we cannot fully account for
            // might run it, so wait rather than fail.
            if !self.peer_census_trusted(now) {
                if full_worker_logging {
                    info!("No idle worker matched; peer census not yet trusted, waiting");
                }
                return MatchOutcome::WaitingForCapacity;
            }
            if full_worker_logging {
                info!(%reason, "No connected worker can ever run this action");
            }
            return MatchOutcome::Unsatisfiable(reason);
        }
        if full_worker_logging && candidates.is_some() {
            warn!("No workers matched!");
        }
        if let Some(shape) = cache_on_miss {
            if self.full_shapes.len() >= MAX_STATIC_VERDICTS {
                self.full_shapes.clear();
            }
            self.full_shapes.insert(shape);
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
        let Some(policy) = &self.memory_escalation else {
            return (update, false);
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
        let fleet = self.fleet_largest_worker(&policy.property, &policy.cpu_property);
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
                property: policy.property.clone(),
                value,
                reason,
                cpu,
            }),
            true,
        )
    }

    fn prepare_action_update(
        &mut self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: UpdateOperationType,
    ) -> Result<Option<PreparedActionUpdate>, Error> {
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
                UpdateOperationType::UpdateWithError(err)
                    if err.code != Code::ResourceExhausted
                        && !err.message_string().contains(STORE_UNREACHABLE_ERROR_TIP) =>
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
            UpdateOperationType::ExecutionComplete => {
                // The process has exited but the action is still resident on
                // the worker until its result arrives, so nothing is released
                // here; `complete_action` returns the budget and the slot
                // together.
                return Ok(None);
            }
        };

        let attempt_ended = if worker.is_kill_requested(operation_id) {
            None
        } else {
            attempt_end_reason(&update).zip(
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

        let ignore_update = worker.is_kill_requested(operation_id);
        let completion_result = if is_finished {
            // Physical completion returns the slot before the store write.
            // Eviction now sees only actions still resident on this worker.
            let was_paused = worker.is_paused;
            let result = worker.complete_action(operation_id);
            if due_to_backpressure || (!worker.can_accept_work() && worker.has_actions()) {
                worker.is_paused = true;
            }
            if was_paused != worker.is_paused {
                record_worker_state("paused", worker.is_paused);
            }
            self.capacity_changed();
            if let Some(failed) = outcome {
                self.note_worker_outcome(worker_id, failed);
            }
            result
        } else {
            Ok(())
        };
        // Keep the result before awaiting anything. Cancellation, eviction,
        // or a refused write leaves it available to the executing sweep.
        let held_result = if ignore_update {
            None
        } else {
            lost_result.map(|(action_info, stage)| {
                self.lost_results.insert_in_flight(
                    operation_id.clone(),
                    worker_id.clone(),
                    action_info,
                    stage,
                )
            })
        };
        Ok(Some(PreparedActionUpdate {
            update: (!ignore_update).then_some(update),
            worker_node,
            attempt_ended,
            held_result,
            completion_result,
        }))
    }

    fn finish_action_update(
        &mut self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        prepared: PreparedActionUpdate,
        written: Result<(), Error>,
    ) -> Result<(), Error> {
        match &written {
            Ok(()) => {
                // Active in-flight entries are hidden from the executing sweep
                // until cancelled or refused, so the sweep could not have
                // settled this attempt while this writer was alive. Drop only
                // our own entry (a later dispatch may already have replaced
                // it) and always report this attempt's end.
                if let Some(guard) = prepared.held_result {
                    let _ = self.lost_results.forget_if_current(operation_id, guard);
                }
                if let Some(((reason, detail), action_info)) = prepared.attempt_ended {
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
                if let Some(guard) = prepared.held_result {
                    self.lost_results.mark_refused(operation_id, guard);
                }
                error!(
                    %operation_id, ?worker_id, ?err, "Failed to update_operation on update_action"
                );
            }
        }
        written.merge(prepared.completion_result)
    }

    async fn update_action(
        &mut self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        let Some(mut prepared) = self.prepare_action_update(worker_id, operation_id, update)?
        else {
            return Ok(());
        };
        let written = prepared
            .write(self.worker_state_manager.as_ref(), worker_id, operation_id)
            .await;
        self.finish_action_update(worker_id, operation_id, prepared, written)
    }

    /// Notifies the specified worker to run the given action and handles errors by evicting
    /// the worker if the notification fails. Returns `Ok(true)` when the run request was
    /// actually sent to the worker, and `Ok(false)` when it was requeued without sending
    /// (for example because the worker's channel was full or the worker was no longer present).
    async fn worker_notify_run_action(
        &mut self,
        worker_id: WorkerId,
        operation_id: OperationId,
        action_info: ActionInfoWithProps,
        dispatched_at: WorkerTimestamp,
    ) -> Result<bool, Error> {
        // A dispatch starts a new attempt. A result still held for this
        // operation is an earlier attempt's, and must not complete this one.
        self.lost_results.forget(&operation_id);
        if let Some(worker) = self.workers.get_mut(&worker_id) {
            let notify_worker_result = worker
                .notify_update(WorkerUpdate::RunAction(Box::new((
                    operation_id.clone(),
                    action_info.clone(),
                    dispatched_at,
                ))))
                .await;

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
                        .err_tip(|| "requeuing a dispatch the worker's channel refused")
                        .map(|()| false);
                }
                warn!(
                    ?worker_id,
                    ?action_info,
                    ?notify_worker_result,
                    "Worker command failed, removing worker",
                );

                let is_disconnect = notify_worker_result.code == Code::Internal
                    && notify_worker_result
                        .messages
                        .iter()
                        .any(|msg| msg == crate::worker::WORKER_DISCONNECTED_ERR_MSG);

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
                if is_disconnect {
                    return evicted.merge(requeued).map(|()| false);
                }
                return Result::<(), _>::Err(err)
                    .merge(evicted)
                    .merge(requeued)
                    .map(|()| false);
            }
            // A worker held for the action keeps its hold until the worker
            // the action went to takes it; a decline sends the action back
            // to the queue, and the hold waits for it there again.
            self.note_hold_dispatched(&action_info.inner.unique_qualifier, true);
            Ok(true)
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
                .map(|()| false)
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
    async fn running_operations_reported(
        &mut self,
        worker_id: &WorkerId,
        reported: &HashSet<OperationId>,
    ) {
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
    ) -> Result<(), Error> {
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
        info!(
            ?worker_id,
            %operation_id,
            "Killing operation the state manager no longer has executing on this worker"
        );
        if let Err(err) = worker
            .notify_update(WorkerUpdate::KillOperation(operation_id.clone()))
            .await
        {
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
        Ok(())
    }

    /// Evicts the worker from the pool and puts items back into the queue if anything was being executed on it.
    async fn immediate_evict_worker(
        &mut self,
        worker_id: &WorkerId,
        err: Error,
        is_disconnect: bool,
        reason: WorkerDisconnectReason,
    ) -> Result<(), Error> {
        let mut result = Ok(());
        // The fleet's ceiling with the lost worker still in it: the pool
        // that lost it brings up its like, and an action escalated past
        // what remains would otherwise be capped by one worker's absence.
        let fleet = self
            .memory_escalation
            .as_ref()
            .map(|policy| self.fleet_largest_worker(&policy.property, &policy.cpu_property));
        if let Some(mut worker) = self.remove_worker(worker_id) {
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
            drop(worker.notify_update(WorkerUpdate::Disconnect).await);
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
            for (operation_id, pending) in worker.running_action_infos.drain() {
                let update = UpdateOperationType::UpdateWithDisconnect(
                    fleet
                        .filter(|_| memory_plausible)
                        .and_then(|fleet| self.loss_escalation(worker_id, &pending, fleet)),
                );
                // The worker can still hold an operation the executing sweep
                // already timed out or that finished; that attempt was
                // reported where it ended.
                if matches!(
                    self.worker_state_manager
                        .is_executing_on_worker(&operation_id, worker_id)
                        .await,
                    Ok(false)
                ) {
                    continue;
                }
                let update_res = self
                    .worker_state_manager
                    .update_operation(&operation_id, worker_id, update)
                    .await;
                // An operation the worker was told to kill was already
                // given up on; its loss is not a lost attempt.
                if update_res.is_ok() && pending.kill_requested_at.is_none() {
                    publish_attempt_ended(
                        self.attempt_events.as_ref(),
                        &pending.action_info,
                        worker_id,
                        &operation_id,
                        AttemptEndReason::WorkerLost,
                        err.message_string(),
                    );
                }
                result = result.merge(update_res);
            }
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
    /// See `ApiWorkerSchedulerImpl::scheduler_id`; read here without the lock.
    scheduler_id: String,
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

    /// Woken when a worker joins or leaves this scheduler.
    local_fleet_change_notify: Arc<Notify>,

    /// Bounds concurrent worker completion store writes without holding the
    /// worker-pool mutex across store I/O.
    action_update_permits: Arc<Semaphore>,
}

impl ApiWorkerScheduler {
    /// Whether `worker_id`, connected to this scheduler, still holds
    /// `operation_id`. `None` when the worker is not connected here.
    pub async fn running_on_worker(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Option<OnWorker> {
        let inner = self.inner.lock().await;
        // A completion write that is actively running owns the store write:
        // report it as still running so the executing sweep neither requeues
        // the operation nor writes the same result concurrently.
        if inner
            .lost_results
            .has_active_in_flight(worker_id, operation_id)
        {
            return Some(OnWorker::Running);
        }
        // Held (failed or cancelled write) whether or not the worker is still
        // connected: its result is the attempt's outcome either way. Only for
        // the worker that sent it, though: once the record is another worker's,
        // that is a new attempt and the result is not its outcome.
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
    /// no longer known, as for a peer's worker.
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
        has_peers: bool,
        record_ttl: Duration,
        scheduler_id: String,
    ) -> Arc<Self> {
        debug_assert!(
            !record_ttl.is_zero(),
            "record_ttl must be non-zero; a zero TTL degenerates the census warm-up/staleness checks"
        );
        debug_assert!(
            reservation_hold.is_none_or(|hold| hold.hold_after_s > 0 && hold.max_hold_s > 0),
            "reservation_hold.hold_after_s and max_hold_s must be above zero; the factory refuses them"
        );
        let local_fleet_change_notify = Arc::new(Notify::new());
        let capacity_generation = Arc::new(AtomicU64::new(0));
        let memory_property = memory_escalation
            .as_ref()
            .map(|policy| policy.property.clone());
        Arc::new(Self {
            inner: Mutex::new(ApiWorkerSchedulerImpl {
                workers: Workers(LruCache::unbounded()),
                worker_state_manager,
                allocation_strategy,
                live_memory_veto,
                memory_escalation,
                reservation_hold,
                outcome_tripwire,
                attempt_events: maybe_origin_event_tx.clone(),
                lost_results: LostResults::default(),
                holds: HashMap::new(),
                holds_by_action: HashMap::new(),
                turn_watch: TurnWatch::default(),
                hold_cooldowns: HashMap::new(),
                pass_generation: 0,
                worker_change_notify,
                capacity_generation: capacity_generation.clone(),
                worker_registry: worker_registry.clone(),
                shutting_down: false,
                capability_index: WorkerCapabilityIndex::new(),
                fleet_generation: 0,
                fleet_shape_set: BTreeSet::new(),
                // Without peers there is nothing to wait for.
                peer_fleet: (!has_peers).then(Vec::new),
                peer_schedulers: Vec::new(),
                scheduler_id: scheduler_id.clone(),
                shared: has_peers,
                record_ttl,
                peer_fleet_known_since: None,
                peer_fleet_last_refresh: None,
                local_fleet_change_notify: local_fleet_change_notify.clone(),
                resource_sketch: resource_sketch.clone(),
                static_verdicts: HashMap::new(),
                full_shapes: HashSet::new(),
                full_shapes_generation: 0,
                deferred_keys: HashSet::new(),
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
            local_fleet_change_notify,
            action_update_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_ACTION_UPDATES)),
            capacity_generation,
            scheduler_id,
        })
    }

    /// The id this scheduler publishes to its peers under.
    #[must_use]
    pub fn scheduler_id(&self) -> &str {
        &self.scheduler_id
    }

    /// Whether at least one connected worker can currently accept another task.
    pub async fn any_worker_can_accept_work(&self) -> bool {
        self.inner
            .lock()
            .await
            .workers
            .iter()
            .any(|(_, w)| w.can_accept_work())
    }

    /// Whether no worker is connected here and, as far as a trusted census
    /// says, to any peer either. False while the census cannot be trusted,
    /// so a peer we cannot see is assumed to have workers.
    pub async fn no_worker_anywhere(&self, now: SystemTime) -> bool {
        let inner = self.inner.lock().await;
        inner.workers.is_empty()
            && inner.peer_census_trusted(now)
            && inner.peer_fleet.as_ref().is_some_and(Vec::is_empty)
    }

    /// Why no worker here or on a peer could run an action with these
    /// properties even when idle; `None` when one could, or while the peer
    /// census cannot be trusted, as when matching.
    pub async fn unsatisfiable_reason(
        &self,
        platform_properties: &PlatformProperties,
        now: SystemTime,
    ) -> Option<Arc<UnsatisfiableReason>> {
        let mut inner = self.inner.lock().await;
        let reason = inner.cached_static_verdict(platform_properties, None, false)?;
        inner.peer_census_trusted(now).then_some(reason)
    }

    /// The capacity generation as of now; see `find_worker_for_action_observed`.
    pub fn capacity_generation(&self) -> u64 {
        self.capacity_generation.load(Ordering::Relaxed)
    }

    /// Returns a reference to the worker registry.
    pub const fn worker_registry(&self) -> &SharedWorkerRegistry {
        &self.worker_registry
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
        let mut inner = self.inner.lock().await;
        let sent = inner
            .worker_notify_run_action(worker_id, operation_id, action_info, dispatched_at)
            .await?;
        if sent {
            self.metrics
                .actions_dispatched
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Commits the local capacity reservation only after sending to the
    /// same worker connection that was matched. A reconnect must be matched
    /// again against its own advertised capacity. Returns `Ok(true)` when the
    /// worker was actually told to run the action, and `Ok(false)` when it was
    /// cleanly requeued without sending (worker left/reconnected or channel
    /// full).
    pub(crate) async fn worker_notify_reserved_action(
        &self,
        worker_id: WorkerId,
        operation_id: OperationId,
        action_info: ActionInfoWithProps,
        dispatched_at: WorkerTimestamp,
        reservation: DispatchReservation,
    ) -> Result<bool, Error> {
        let mut inner = self.inner.lock().await;
        if !inner
            .workers
            .peek(&worker_id)
            .is_some_and(|worker| reservation.belongs_to(worker))
        {
            let reason = if inner.workers.peek(&worker_id).is_some() {
                "worker_reconnected"
            } else {
                "worker_disconnected"
            };
            let manager = inner.worker_state_manager.clone();
            drop(inner);
            return manager
                .update_operation(
                    &operation_id,
                    &worker_id,
                    UpdateOperationType::UpdateWithDecline(Decline {
                        reason: reason.to_string(),
                    }),
                )
                .await
                .map(|()| false);
        }
        let sent = inner
            .worker_notify_run_action(worker_id, operation_id, action_info, dispatched_at)
            .await?;
        if sent {
            reservation.commit();
            self.metrics
                .actions_dispatched
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(sent)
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
        {
            let mut inner = self.inner.lock().await;
            inner
                .refresh_lifetime(worker_id, timestamp, load, keepalive)
                .err_tip(|| "Error refreshing lifetime in worker_keep_alive_received()")?;
            if self.dispatch_ack_timeout_s > 0 {
                let stale = inner.unacknowledged_dispatches(
                    worker_id,
                    timestamp,
                    self.dispatch_ack_timeout_s,
                );
                for operation_id in stale {
                    warn!(
                        ?worker_id,
                        %operation_id,
                        timeout_s = self.dispatch_ack_timeout_s,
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
                            warn!(?worker_id, %operation_id, ?err, "Could not requeue unacknowledged dispatch");
                        }
                    }
                }
            }
        }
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

    /// The distinct properties this scheduler's workers registered with.
    pub async fn fleet_shapes(&self) -> Vec<PlatformProperties> {
        self.inner.lock().await.fleet_shapes()
    }

    /// Records what the workers connected to peer schedulers can run, or
    /// `None` when that is not known.
    pub async fn set_peer_fleet(&self, peers: Option<Vec<PeerScheduler>>, now: SystemTime) {
        self.inner.lock().await.set_peer_fleet(peers, now);
    }

    /// The workers held for a queued action right now.
    pub async fn held_workers_for_test(&self) -> Vec<WorkerId> {
        self.inner.lock().await.holds.keys().cloned().collect()
    }

    /// The actions the last pass begun has left waiting their turn so far,
    /// by how long they have waited since they were last queued.
    pub async fn waiting_turn_for_test(&self) -> AgeBuckets {
        self.inner.lock().await.turn_watch.waiting_ages
    }

    /// Woken when a worker joins or leaves this scheduler.
    #[must_use]
    pub const fn local_fleet_change_notify(&self) -> &Arc<Notify> {
        &self.local_fleet_change_notify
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

    /// Number of active hold cooldown entries tracked for expired holds.
    pub async fn hold_cooldown_count_for_test(&self) -> usize {
        self.inner.lock().await.hold_cooldowns.len()
    }

    /// A matching pass is about to read the queue; returns its pass generation
    /// and a bounded snapshot of active holds and cooldowns.
    pub async fn begin_pass_holds(&self) -> PassHolds {
        self.inner.lock().await.begin_pass_holds()
    }

    /// Records that queued actions were read in `pass` even though placement
    /// skipped them (for example after shape-level contention backoff),
    /// keeping their holds and cooldowns alive in `end_pass_holds` without
    /// marking the listing incomplete.
    pub async fn note_held_actions_seen(
        &self,
        pass: u64,
        actions: impl IntoIterator<Item = (ActionUniqueQualifier, Option<OperationId>)>,
    ) {
        let mut inner = self.inner.lock().await;
        for (action, operation_id) in actions {
            inner.note_held_action_seen(&action, operation_id.as_ref(), pass);
        }
    }

    /// Unexpired, non-dispatched holds that no pass since `pass` began has met.
    pub async fn unseen_held_actions(
        &self,
        pass: u64,
        now: SystemTime,
    ) -> Vec<(ActionUniqueQualifier, Option<OperationId>)> {
        self.inner.lock().await.unseen_held_actions(pass, now)
    }

    /// Releases holds past their expiry, and releases holds that no pass since
    /// `pass` began met when `listing_complete` is true or a direct store check
    /// placed the action in `confirmed_gone`.
    pub async fn end_pass_holds(
        &self,
        pass: u64,
        now: SystemTime,
        listing_complete: bool,
        confirmed_gone: &HashSet<ActionUniqueQualifier>,
    ) {
        self.inner
            .lock()
            .await
            .end_pass_holds(pass, now, listing_complete, confirmed_gone);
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
        let (outcome, generation, _) = self
            .find_worker_and_reserve(platform_properties, full_worker_logging, now, asking, false)
            .await;
        (outcome, generation)
    }

    pub(crate) async fn reserve_worker_for_action(
        &self,
        platform_properties: &PlatformProperties,
        full_worker_logging: bool,
        now: SystemTime,
        asking: Option<QueuedAction<'_>>,
    ) -> (MatchOutcome, u64, Option<DispatchReservation>) {
        self.find_worker_and_reserve(platform_properties, full_worker_logging, now, asking, true)
            .await
    }

    /// Worker affinity configured under the `historical_resource` parent.
    fn worker_affinity(&self) -> Option<&Arc<WorkerAffinity>> {
        self.resource_sketch
            .as_ref()
            .and_then(|sketch| sketch.worker_affinity())
    }

    /// Whether worker affinity is configured, so a matching pass knows to
    /// key the actions it reads.
    #[must_use]
    pub fn worker_affinity_enabled(&self) -> bool {
        self.worker_affinity().is_some()
    }

    /// The affinity plan for the action being matched, if it gets one.
    fn affinity_plan(
        &self,
        asking: Option<&QueuedAction<'_>>,
        now: SystemTime,
    ) -> Option<AffinityPlan> {
        let key = asking?.affinity_key?;
        let now_s = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.worker_affinity()?.plan(key, now_s)
    }

    async fn find_worker_and_reserve(
        &self,
        platform_properties: &PlatformProperties,
        full_worker_logging: bool,
        now: SystemTime,
        asking: Option<QueuedAction<'_>>,
        reserve: bool,
    ) -> (MatchOutcome, u64, Option<DispatchReservation>) {
        let start = Instant::now();
        self.metrics
            .find_worker_calls
            .fetch_add(1, Ordering::Relaxed);

        // Read outside the worker lock; the affinity table has its own.
        let affinity_plan = self.affinity_plan(asking.as_ref(), now);
        let mut inner = self.inner.lock().await;
        let worker_count = inner.workers.len() as u64;
        let result = inner.inner_find_worker_for_action(
            platform_properties,
            full_worker_logging,
            now,
            asking,
            affinity_plan.as_ref(),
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
        let reservation = if reserve && let MatchOutcome::Matched(worker_id) = &result {
            inner.workers.peek(worker_id).map(|worker| {
                worker.reserve_dispatch(
                    platform_properties,
                    inner.capacity_generation.clone(),
                    inner.worker_change_notify.clone(),
                )
            })
        } else {
            None
        };
        (result, generation, reservation)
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
        // The worker API talks to this `ApiWorkerScheduler` (it is the
        // `WorkerScheduler` returned by `SimpleScheduler::new`), so the
        // resource-usage origin event must be published here. Previously the
        // only override lived on `SimpleScheduler`, which this path never
        // reaches, so the event was silently dropped by the trait's no-op
        // default and `observed_worker_peak_memory_mib` was never recorded.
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

        // Where an action with large inputs ran, for worker affinity
        // (Business Source License; worker_affinity.rs). Every report counts,
        // sampled or not: the inputs were fetched either way.
        if let (Some(affinity), Some(action_info)) =
            (self.worker_affinity(), maybe_action_info.as_ref())
        {
            affinity.observe(
                &worker_affinity::key_for(action_info),
                worker_id,
                // Fetched, not merely present: a toolchain every worker's
                // local store already holds saves nothing by going back.
                resource_usage
                    .input_bytes
                    .saturating_sub(resource_usage.input_cached_bytes),
                resource_usage.input_fetch_ms,
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
            );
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
                cpu_millicores: (resource_usage.wall_time_ms > 0).then(|| {
                    resource_usage.cpu_time_ms.saturating_mul(1000) / resource_usage.wall_time_ms
                }),
                peak_disk_kb: resource_usage.peak_disk_kb,
                peak_gpu_memory_kb: resource_usage.peak_gpu_memory_kb,
                killed_at_kb,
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
        // store. A report dropped here is counted under its own kind.
        publish_origin_event(origin_event_tx, origin_event);
        Ok(())
    }

    async fn add_worker(&self, worker: Worker) -> Result<(), Error> {
        let worker_id = worker.id.clone();
        let worker_timestamp = worker.last_update_timestamp;
        let mut inner = self.inner.lock().await;
        if inner.shutting_down {
            warn!("Rejected worker add during shutdown: {}", worker_id);
            return Err(make_err!(
                Code::Unavailable,
                "Received request to add worker while shutting down"
            ));
        }
        // A worker that names itself reconnects under the same id, possibly
        // before this scheduler has seen its earlier stream end. That
        // connection is gone either way: its actions requeue as its
        // disconnect would have requeued them.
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
        let result = inner
            .add_worker(worker)
            .err_tip(|| "Error while adding worker, removing from pool");
        if let Err(err) = result {
            return Result::<(), _>::Err(err.clone()).merge(
                inner
                    .immediate_evict_worker(&worker_id, err, false, WorkerDisconnectReason::Error)
                    .await,
            );
        }

        let now = UNIX_EPOCH + Duration::from_secs(worker_timestamp);
        self.worker_registry.register_worker(&worker_id, now).await;

        self.metrics.workers_added.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn update_action(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        let (mut prepared, manager) = {
            let mut inner = self.inner.lock().await;
            let (update, escalated) = inner.maybe_escalate(worker_id, operation_id, update);
            if escalated {
                record_dispatch_requeue("memory_escalation");
            }
            let Some(prepared) = inner.prepare_action_update(worker_id, operation_id, update)?
            else {
                return Ok(());
            };
            (prepared, inner.worker_state_manager.clone())
        };
        let written = if prepared.has_write() {
            let _permit = self.action_update_permits.acquire().await.map_err(|err| {
                make_err!(Code::Internal, "action update semaphore closed: {err}")
            })?;
            prepared
                .write(manager.as_ref(), worker_id, operation_id)
                .await
        } else {
            Ok(())
        };
        self.inner
            .lock()
            .await
            .finish_action_update(worker_id, operation_id, prepared, written)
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
        operation_id: &OperationId,
        reason: String,
        needs_kb: Option<u64>,
    ) -> Result<(), Error> {
        let mut inner = self.inner.lock().await;
        // Counted once the action is back in the queue, not per message.
        if inner
            .dispatch_declined(worker_id, operation_id, reason, needs_kb)
            .await?
        {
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
        operation_ids: Vec<OperationId>,
    ) -> Result<(), Error> {
        let reported: HashSet<OperationId> = operation_ids.into_iter().collect();
        let mut inner = self.inner.lock().await;
        inner
            .running_operations_reported(worker_id, &reported)
            .await;
        Ok(())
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
        self.worker_registry.remove_worker(worker_id).await;

        let mut inner = self.inner.lock().await;
        inner
            .immediate_evict_worker(
                worker_id,
                make_err!(Code::Internal, "Received request to remove worker"),
                false,
                WorkerDisconnectReason::Removed,
            )
            .await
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
        if let Err(err) = worker
            .notify_update(WorkerUpdate::ResultAccepted(operation_id.clone()))
            .await
        {
            debug!(?worker_id, %operation_id, ?err, "Could not acknowledge a result");
        }
        Ok(())
    }

    async fn worker_disconnected(
        &self,
        worker_id: &WorkerId,
        connection: u64,
    ) -> Result<(), Error> {
        let mut inner = self.inner.lock().await;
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
        self.worker_registry.remove_worker(worker_id).await;
        inner
            .immediate_evict_worker(
                worker_id,
                make_err!(Code::Unavailable, "Worker stream ended without going away"),
                true,
                WorkerDisconnectReason::Disconnected,
            )
            .await
    }

    async fn shutdown(&self, shutdown_guard: ShutdownGuard) {
        let mut inner = self.inner.lock().await;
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
        drop(shutdown_guard);
    }

    async fn remove_timedout_workers(&self, now_timestamp: WorkerTimestamp) -> Result<(), Error> {
        // Check worker liveness using both the local timestamp (from LRU)
        // and the worker registry. A worker is alive if either source says it's alive.
        let timeout = Duration::from_secs(self.worker_timeout_s);
        let now = UNIX_EPOCH + Duration::from_secs(now_timestamp);
        let timeout_threshold = now_timestamp.saturating_sub(self.worker_timeout_s);
        // Runs every second; the leases are renewed every third of the
        // worker timeout.
        self.worker_registry
            .renew_leases(&self.scheduler_id, timeout, now)
            .await;

        let workers_to_check: Vec<(WorkerId, bool, bool)> = {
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
                    (worker_id.clone(), local_alive, kill_overdue)
                })
                .collect()
        };

        let mut worker_ids_to_remove = Vec::new();
        for (worker_id, local_alive, kill_overdue) in workers_to_check {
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
                worker_ids_to_remove.push((worker_id, false));
            }
        }

        if worker_ids_to_remove.is_empty() {
            return Ok(());
        }

        let mut inner = self.inner.lock().await;
        let mut result = Ok(());

        for (worker_id, kill_overdue) in &worker_ids_to_remove {
            let err = if *kill_overdue {
                make_err!(
                    Code::Internal,
                    "Worker {worker_id} did not acknowledge a kill within {}s, removing from pool",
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
        }

        result
    }

    async fn worker_snapshot(&self) -> Vec<WorkerSummary> {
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
        let inner = self.inner.lock().await;
        inner
            .workers
            .iter()
            .map(|(_, worker)| WorkerSummary {
                id: worker.id.to_string(),
                running_actions: u32::try_from(worker.running_action_infos.len())
                    .unwrap_or(u32::MAX),
                max_inflight_tasks: worker.max_inflight_tasks,
                is_paused: worker.is_paused,
                is_draining: worker.is_draining,
                last_update_timestamp: worker.last_update_timestamp,
                platform_properties: as_strings(&worker.total_platform_properties),
                available_platform_properties: as_strings(&worker.platform_properties),
                free_memory_kb: worker.last_load.map(|load| load.free_memory_kb),
            })
            .collect()
    }

    async fn set_drain_worker(&self, worker_id: &WorkerId, is_draining: bool) -> Result<(), Error> {
        let mut inner = self.inner.lock().await;
        inner.set_drain_worker(worker_id, is_draining)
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

        let mut inner = self.inner.lock().await;
        let mut result = Ok(());
        for (worker_id, operation_id) in confirmed {
            result = result.merge(
                inner
                    .worker_notify_kill_operation(&worker_id, operation_id)
                    .await,
            );
        }
        result
    }
}

impl RootMetricsComponent for ApiWorkerScheduler {}

#[cfg(test)]
mod peer_census_trusted_tests {
    use super::{Duration, SystemTime, UNIX_EPOCH, peer_census_trusted};

    const TTL: Duration = Duration::from_secs(15);
    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1000 + secs)
    }

    #[test]
    fn unknown_census_is_never_trusted() {
        // Even a non-shared db, if explicitly unknown, is not trusted.
        assert!(!peer_census_trusted(false, false, None, None, TTL, at(0)));
        assert!(!peer_census_trusted(
            true,
            false,
            Some(at(0)),
            Some(at(0)),
            TTL,
            at(100)
        ));
    }

    #[test]
    fn non_shared_known_is_trusted_immediately() {
        // The whole fleet is local; no warm-up or staleness applies.
        assert!(peer_census_trusted(false, true, None, None, TTL, at(0)));
    }

    #[test]
    fn shared_known_needs_both_timestamps() {
        assert!(!peer_census_trusted(true, true, None, None, TTL, at(100)));
        assert!(!peer_census_trusted(
            true,
            true,
            Some(at(0)),
            None,
            TTL,
            at(100)
        ));
    }

    #[test]
    fn shared_trusts_only_when_warm_and_fresh() {
        // Known at 0, refreshed at 100, evaluated at 100: warm and fresh.
        assert!(peer_census_trusted(
            true,
            true,
            Some(at(0)),
            Some(at(100)),
            TTL,
            at(100)
        ));
        // Exactly one TTL since known counts as warm.
        assert!(peer_census_trusted(
            true,
            true,
            Some(at(0)),
            Some(at(15)),
            TTL,
            at(15)
        ));
    }

    #[test]
    fn shared_not_warm_is_not_trusted() {
        // Known only half a TTL ago: a peer may not have published yet.
        assert!(!peer_census_trusted(
            true,
            true,
            Some(at(0)),
            Some(at(7)),
            TTL,
            at(7)
        ));
    }

    #[test]
    fn shared_stale_refresh_is_not_trusted() {
        // Warm, but the last successful exchange was more than a TTL ago (the
        // exchange task died/stalled): fail open.
        assert!(!peer_census_trusted(
            true,
            true,
            Some(at(0)),
            Some(at(50)),
            TTL,
            at(100)
        ));
    }

    #[test]
    fn future_dated_refresh_counts_as_fresh() {
        // Clock skew: a refresh timestamped ahead of `now` is treated as fresh
        // (the safe direction). Still requires warm.
        assert!(peer_census_trusted(
            true,
            true,
            Some(at(0)),
            Some(at(120)),
            TTL,
            at(100)
        ));
    }

    #[nativelink_macro::nativelink_test]
    async fn full_shapes_cache_stays_active_with_holds_and_avoidance() {
        use std::collections::HashMap;
        use std::sync::Arc;

        use async_trait::async_trait;
        use nativelink_config::schedulers::{PropertyType, WorkerAllocationStrategy};
        use nativelink_error::Error;
        use nativelink_metric::MetricsComponent;
        use nativelink_util::action_messages::{
            ActionUniqueKey, ActionUniqueQualifier, OperationId, WorkerId,
        };
        use nativelink_util::common::DigestInfo;
        use nativelink_util::digest_hasher::DigestHasherFunc;
        use nativelink_util::operation_state_manager::{UpdateOperationType, WorkerStateManager};
        use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
        use tokio::sync::{Notify, mpsc};

        use super::{
            ApiWorkerScheduler, Avoidance, Hold, MatchOutcome, PlatformPropertyManager,
            PropertyShape, Worker,
        };
        use crate::worker_registry::WorkerRegistry;

        #[derive(MetricsComponent)]
        struct NoopWorkerStateManager {}

        #[async_trait]
        impl WorkerStateManager for NoopWorkerStateManager {
            async fn update_operation(
                &self,
                _operation_id: &OperationId,
                _worker_id: &WorkerId,
                _update: UpdateOperationType,
            ) -> Result<(), Error> {
                Ok(())
            }

            async fn is_executing_on_worker(
                &self,
                _operation_id: &OperationId,
                _worker_id: &WorkerId,
            ) -> Result<bool, Error> {
                Ok(true)
            }
        }

        let scheduler = ApiWorkerScheduler::new(
            Arc::new(NoopWorkerStateManager {}),
            Arc::new(PlatformPropertyManager::new(HashMap::from([(
                "cpu_count".into(),
                PropertyType::Minimum,
            )]))),
            WorkerAllocationStrategy::default(),
            None,
            None,
            None,
            None,
            Arc::new(Notify::new()),
            10,
            3,
            0,
            Arc::new(WorkerRegistry::new()),
            None,
            None,
            false,
            Duration::from_secs(15),
            "scheduler".into(),
        );

        let make_props = |cpu: u64| {
            PlatformProperties::new(HashMap::from([(
                "cpu_count".into(),
                PlatformPropertyValue::Minimum(cpu),
            )]))
        };
        let make_qualifier = |byte: u8| {
            ActionUniqueQualifier::Cacheable(ActionUniqueKey {
                execution_scope: None,
                instance_name: "default".into(),
                digest_function: DigestHasherFunc::Sha256,
                digest: DigestInfo::new([byte; 32], 1),
            })
        };

        let w1 = WorkerId::from(String::from("w1"));
        let (tx1, _rx1) = mpsc::channel(8);
        let worker1 = Worker::new(w1.clone(), make_props(4), tx1, 0, 1);

        let mut inner = scheduler.inner.lock().await;
        inner
            .capability_index
            .add_worker(&w1, &worker1.platform_properties);
        inner.workers.put(w1.clone(), worker1);
        inner.fleet_changed();

        let held_action = make_qualifier(1);
        let other_action = make_qualifier(2);
        let small_shape = make_props(1);
        let now = at(100);

        // Hold w1 for `held_action`.
        inner.holds.insert(
            w1.clone(),
            Hold {
                action: held_action.clone(),
                operation_id: None,
                until: at(200),
                seen_in: 1,
                dispatched: false,
            },
        );
        inner
            .holds_by_action
            .insert(held_action.clone(), w1.clone());

        // 1. An unrelated action cannot match w1 and populates `full_shapes`
        //    even though a hold exists.
        assert_eq!(
            inner.match_worker_for_action(
                &small_shape,
                false,
                now,
                Some(&other_action),
                Avoidance::NONE,
                None,
            ),
            MatchOutcome::WaitingForCapacity
        );
        assert!(
            inner
                .full_shapes
                .contains(&PropertyShape::from(&small_shape)),
            "unrelated actions must still populate full_shapes while another action holds a worker"
        );

        // 2. The action that owns the hold bypasses `full_shapes` and matches w1.
        assert_eq!(
            inner.match_worker_for_action(
                &small_shape,
                false,
                now,
                Some(&held_action),
                Avoidance::NONE,
                None,
            ),
            MatchOutcome::Matched(w1.clone())
        );

        // 3. Ending the hold bumps `capacity_generation` and invalidates `full_shapes`.
        inner.end_hold(&w1, "released");
        assert_eq!(
            inner.match_worker_for_action(
                &small_shape,
                false,
                now,
                Some(&other_action),
                Avoidance::NONE,
                None,
            ),
            MatchOutcome::Matched(w1.clone())
        );

        // 4. Avoiding w1 without fallback must NOT populate `full_shapes`, so a
        //    non-avoiding action of the same shape still matches w1 immediately.
        let avoid = [w1.clone()];
        assert_eq!(
            inner.match_worker_for_action(
                &small_shape,
                false,
                now,
                Some(&other_action),
                Avoidance {
                    workers: &avoid,
                    nodes: &[],
                    fallback_ok: false,
                },
                None,
            ),
            MatchOutcome::WaitingForCapacity
        );
        assert!(
            !inner
                .full_shapes
                .contains(&PropertyShape::from(&small_shape)),
            "avoidance without fallback must not pollute full_shapes"
        );
        assert_eq!(
            inner.match_worker_for_action(
                &small_shape,
                false,
                now,
                Some(&other_action),
                Avoidance::NONE,
                None,
            ),
            MatchOutcome::Matched(w1)
        );
    }
}

/// Worker affinity in the matcher (the policy itself is in
/// `worker_affinity.rs`, Business Source License).
#[cfg(test)]
mod worker_affinity_tests {
    use core::time::Duration;
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use async_trait::async_trait;
    use nativelink_config::schedulers::{
        PropertyType, WorkerAffinitySpec, WorkerAllocationStrategy,
    };
    use nativelink_error::Error;
    use nativelink_metric::MetricsComponent;
    use nativelink_util::action_messages::{
        ActionUniqueKey, ActionUniqueQualifier, OperationId, WorkerId,
    };
    use nativelink_util::common::DigestInfo;
    use nativelink_util::digest_hasher::DigestHasherFunc;
    use nativelink_util::operation_state_manager::{UpdateOperationType, WorkerStateManager};
    use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
    use tokio::sync::{Notify, mpsc};

    use super::{
        Affinity, ApiWorkerScheduler, Avoidance, MatchOutcome, PlatformPropertyManager,
        PropertyShape, Worker,
    };
    use crate::resource_sketch::SketchKey;
    use crate::worker::DispatchReservation;
    use crate::worker_affinity::{AffinityPlan, WorkerAffinity};
    use crate::worker_registry::WorkerRegistry;

    const GIB: u64 = 1 << 30;

    #[derive(MetricsComponent)]
    struct NoopWorkerStateManager {}

    #[async_trait]
    impl WorkerStateManager for NoopWorkerStateManager {
        async fn update_operation(
            &self,
            _operation_id: &OperationId,
            _worker_id: &WorkerId,
            _update: UpdateOperationType,
        ) -> Result<(), Error> {
            Ok(())
        }

        async fn is_executing_on_worker(
            &self,
            _operation_id: &OperationId,
            _worker_id: &WorkerId,
        ) -> Result<bool, Error> {
            Ok(true)
        }
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn props(cpu: u64) -> PlatformProperties {
        PlatformProperties::new(HashMap::from([(
            "cpu_count".into(),
            PlatformPropertyValue::Minimum(cpu),
        )]))
    }

    fn qualifier(byte: u8) -> ActionUniqueQualifier {
        ActionUniqueQualifier::Cacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: "default".into(),
            digest_function: DigestHasherFunc::Sha256,
            digest: DigestInfo::new([byte; 32], 1),
        })
    }

    fn key() -> SketchKey {
        SketchKey::for_attempt(Some("//big:test"), Some("TestRunner"), "c-1")
    }

    fn worker_ids(count: usize) -> Vec<WorkerId> {
        (1..=count)
            .map(|n| WorkerId::from(format!("w{n}")))
            .collect()
    }

    /// A scheduler with `ids` connected, each with 4 CPUs.
    fn scheduler_with(ids: &[WorkerId]) -> Arc<ApiWorkerScheduler> {
        scheduler_of(
            &ids.iter()
                .map(|id| (id.clone(), props(4)))
                .collect::<Vec<_>>(),
        )
    }

    /// 4 CPUs on the node `node`.
    fn on_node(node: &str) -> PlatformProperties {
        let mut properties = props(4);
        properties.properties.insert(
            super::NODE_NAME_PROPERTY.into(),
            PlatformPropertyValue::Exact(node.into()),
        );
        properties
    }

    /// Keeps `id` busy, one action in flight on a one-action worker, for as
    /// long as the returned reservation lives.
    fn occupy(inner: &super::ApiWorkerSchedulerImpl, id: &WorkerId) -> DispatchReservation {
        inner.workers.peek(id).expect("connected").reserve_dispatch(
            &props(1),
            inner.capacity_generation.clone(),
            Arc::new(Notify::new()),
        )
    }

    /// Keeps `id` from every action but `action`, as a hold does, without
    /// the capacity change a reservation's end makes.
    fn hold(inner: &mut super::ApiWorkerSchedulerImpl, id: &WorkerId, action: u8) {
        inner.holds.insert(
            id.clone(),
            super::Hold {
                action: qualifier(action),
                operation_id: None,
                until: at(10_000),
                seen_in: 1,
                dispatched: false,
            },
        );
        inner.holds_by_action.insert(qualifier(action), id.clone());
    }

    /// A scheduler with each worker connected with its properties.
    fn scheduler_of(workers: &[(WorkerId, PlatformProperties)]) -> Arc<ApiWorkerScheduler> {
        let scheduler = ApiWorkerScheduler::new(
            Arc::new(NoopWorkerStateManager {}),
            Arc::new(PlatformPropertyManager::new(HashMap::from([(
                "cpu_count".into(),
                PropertyType::Minimum,
            )]))),
            WorkerAllocationStrategy::LeastRecentlyUsed,
            None,
            None,
            None,
            None,
            Arc::new(Notify::new()),
            10,
            3,
            0,
            Arc::new(WorkerRegistry::new()),
            None,
            None,
            false,
            Duration::from_secs(15),
            "scheduler".into(),
        );
        {
            let mut inner = scheduler
                .inner
                .try_lock()
                .expect("nothing else holds the lock yet");
            for (id, properties) in workers {
                let (tx, _rx) = mpsc::channel(8);
                let worker = Worker::new(id.clone(), properties.clone(), tx, 0, 1);
                inner
                    .capability_index
                    .add_worker(id, &worker.platform_properties);
                inner.workers.put(id.clone(), worker);
            }
            inner.fleet_changed();
        }
        scheduler
    }

    /// A plan in which `warm` ran the key, last first, with `max_wait_s`.
    fn plan_for(warm: &[&WorkerId], max_wait_s: u64) -> AffinityPlan {
        let affinity = WorkerAffinity::new(
            &WorkerAffinitySpec {
                max_wait_s,
                ..WorkerAffinitySpec::default()
            },
            Duration::from_hours(7 * 24),
        );
        for (n, id) in warm.iter().rev().enumerate() {
            affinity.observe(&key(), id, 2 * GIB, 0, 100 + n as u64);
        }
        affinity.plan(&key(), 200).expect("the key fetched 2 GiB")
    }

    #[nativelink_macro::nativelink_test]
    async fn warm_worker_is_chosen_over_the_strategy_pick() {
        let ids = worker_ids(5);
        let scheduler = scheduler_with(&ids);
        let mut inner = scheduler.inner.lock().await;
        // Least recently used would take w1; w4 ran the key and holds its inputs.
        let plan = plan_for(&[&ids[3]], 60);
        let outcome = inner.match_worker_for_action(
            &props(1),
            false,
            at(200),
            Some(&qualifier(1)),
            Avoidance::NONE,
            Some(Affinity {
                plan: &plan,
                wait_until: plan.wait_until(at(200)),
            }),
        );
        assert_eq!(outcome, MatchOutcome::Matched(ids[3].clone()));
    }

    #[nativelink_macro::nativelink_test]
    async fn waits_while_every_preferred_worker_is_busy_then_falls_back() {
        let ids = worker_ids(6);
        let scheduler = scheduler_with(&ids);
        let mut inner = scheduler.inner.lock().await;
        let plan = plan_for(&[&ids[4]], 60);
        let eligible: HashSet<WorkerId> = ids.iter().cloned().collect();
        let pool = plan.pool(&eligible, &[]);
        assert_eq!(pool.len(), 3, "the pool is capped at the configured three");
        assert_eq!(pool[0], ids[4], "the warm worker leads the pool");
        let _busy: Vec<_> = pool.iter().map(|id| occupy(&inner, id)).collect();
        let queued_since = at(200);
        let affinity = Affinity {
            plan: &plan,
            wait_until: plan.wait_until(queued_since),
        };
        let until = at(260);

        // Inside the wait: another worker is free, the action waits for its own.
        let outcome = inner.match_worker_for_action(
            &props(1),
            false,
            at(230),
            Some(&qualifier(1)),
            Avoidance::NONE,
            Some(affinity),
        );
        assert_eq!(outcome, MatchOutcome::AwaitingPreferredWorker { until });
        // The wait is not a full shape: another action of the shape still runs.
        assert!(!inner.full_shapes.contains(&PropertyShape::from(&props(1))));
        let other = inner.match_worker_for_action(
            &props(1),
            false,
            at(230),
            Some(&qualifier(2)),
            Avoidance::NONE,
            None,
        );
        assert!(matches!(other, MatchOutcome::Matched(ref id) if !pool.contains(id)));

        // At the deadline any free worker takes it.
        let outcome = inner.match_worker_for_action(
            &props(1),
            false,
            until,
            Some(&qualifier(1)),
            Avoidance::NONE,
            Some(affinity),
        );
        assert!(matches!(outcome, MatchOutcome::Matched(ref id) if !pool.contains(id)));
    }

    #[nativelink_macro::nativelink_test]
    async fn a_free_preferred_worker_is_taken_before_waiting() {
        let ids = worker_ids(6);
        let scheduler = scheduler_with(&ids);
        let mut inner = scheduler.inner.lock().await;
        let plan = plan_for(&[&ids[4]], 60);
        let eligible: HashSet<WorkerId> = ids.iter().cloned().collect();
        let pool = plan.pool(&eligible, &[]);
        // The warm worker is busy; a filled member of the pool is free.
        let _busy = occupy(&inner, &pool[0]);
        let outcome = inner.match_worker_for_action(
            &props(1),
            false,
            at(230),
            Some(&qualifier(1)),
            Avoidance::NONE,
            Some(Affinity {
                plan: &plan,
                wait_until: plan.wait_until(at(200)),
            }),
        );
        assert_eq!(outcome, MatchOutcome::Matched(pool[1].clone()));
    }

    #[nativelink_macro::nativelink_test]
    async fn an_avoided_warm_worker_is_not_preferred() {
        let ids = worker_ids(5);
        let scheduler = scheduler_with(&ids);
        let mut inner = scheduler.inner.lock().await;
        let plan = plan_for(&[&ids[3]], 60);
        let avoid = [ids[3].clone()];
        let outcome = inner.match_worker_for_action(
            &props(1),
            false,
            at(230),
            Some(&qualifier(1)),
            Avoidance {
                workers: &avoid,
                nodes: &[],
                fallback_ok: false,
            },
            Some(Affinity {
                plan: &plan,
                wait_until: plan.wait_until(at(200)),
            }),
        );
        assert!(matches!(outcome, MatchOutcome::Matched(ref id) if *id != ids[3]));
    }

    #[nativelink_macro::nativelink_test]
    async fn zero_wait_never_defers() {
        let ids = worker_ids(6);
        let scheduler = scheduler_with(&ids);
        let mut inner = scheduler.inner.lock().await;
        let plan = plan_for(&[&ids[4]], 0);
        let eligible: HashSet<WorkerId> = ids.iter().cloned().collect();
        let _busy: Vec<_> = plan
            .pool(&eligible, &[])
            .iter()
            .map(|id| occupy(&inner, id))
            .collect();
        let outcome = inner.match_worker_for_action(
            &props(1),
            false,
            at(201),
            Some(&qualifier(1)),
            Avoidance::NONE,
            Some(Affinity {
                plan: &plan,
                wait_until: plan.wait_until(at(200)),
            }),
        );
        assert!(matches!(outcome, MatchOutcome::Matched(_)));
    }

    /// Matches `action` (queued at 200 s) under `plan` at `now`.
    fn match_at(
        inner: &mut super::ApiWorkerSchedulerImpl,
        plan: &AffinityPlan,
        action: u8,
        queued_s: u64,
        now: u64,
        avoidance: Avoidance<'_>,
        action_props: &PlatformProperties,
    ) -> MatchOutcome {
        inner.match_worker_for_action(
            action_props,
            false,
            at(now),
            Some(&qualifier(action)),
            avoidance,
            Some(Affinity {
                plan,
                wait_until: plan.wait_until(at(queued_s)),
            }),
        )
    }

    #[nativelink_macro::nativelink_test]
    async fn a_retry_is_not_sent_back_to_the_node_it_failed_on() {
        // The action failed on w1. w2 shares w1's node and ran the key, so
        // it leads the pool. Past the avoidance fallback, a free worker on
        // another node must still be chosen before w2.
        let ids = worker_ids(5);
        let nodes = ["bad", "bad", "good", "good", "good"];
        let scheduler = scheduler_of(
            &ids.iter()
                .zip(nodes)
                .map(|(id, node)| (id.clone(), on_node(node)))
                .collect::<Vec<_>>(),
        );
        let mut inner = scheduler.inner.lock().await;
        let plan = plan_for(&[&ids[1]], 60);
        let avoid = [ids[0].clone()];
        let avoid_nodes = ["bad".to_string()];
        let outcome = match_at(
            &mut inner,
            &plan,
            1,
            200,
            260,
            Avoidance {
                workers: &avoid,
                nodes: &avoid_nodes,
                fallback_ok: true,
            },
            &props(1),
        );
        assert!(
            matches!(outcome, MatchOutcome::Matched(ref id) if ids[2..].contains(id)),
            "a worker on a healthy node takes the retry: {outcome:?}"
        );
    }

    #[nativelink_macro::nativelink_test]
    async fn an_action_takes_the_worker_held_for_it_rather_than_wait() {
        // Every preferred worker is busy and the one free worker is held for
        // this very action, so no other action may have it. Waiting would
        // leave it idle until the deadline.
        let ids = worker_ids(4);
        let scheduler = scheduler_with(&ids);
        let mut inner = scheduler.inner.lock().await;
        let plan = plan_for(&[&ids[0]], 60);
        let eligible: HashSet<WorkerId> = ids.iter().cloned().collect();
        let pool = plan.pool(&eligible, &[]);
        let _busy: Vec<_> = pool.iter().map(|id| occupy(&inner, id)).collect();
        let held = ids
            .iter()
            .find(|id| !pool.contains(id))
            .expect("one worker is outside the pool")
            .clone();
        hold(&mut inner, &held, 1);
        let outcome = match_at(&mut inner, &plan, 1, 200, 230, Avoidance::NONE, &props(1));
        assert_eq!(outcome, MatchOutcome::Matched(held));
    }

    #[nativelink_macro::nativelink_test]
    async fn a_warm_worker_that_cannot_take_the_action_is_not_waited_for() {
        // The warm worker is draining, or too small for the action. Neither
        // will ever take it, so it must not be what the action waits for;
        // the rest of the old pool is busy and a free worker exists.
        for unusable in ["draining", "too small"] {
            let ids = worker_ids(6);
            let scheduler = scheduler_of(
                &ids.iter()
                    .enumerate()
                    .map(|(n, id)| {
                        let cpus = if n == 0 && unusable == "too small" {
                            1
                        } else {
                            4
                        };
                        (id.clone(), props(cpus))
                    })
                    .collect::<Vec<_>>(),
            );
            let mut inner = scheduler.inner.lock().await;
            if unusable == "draining" {
                inner
                    .workers
                    .get_mut(&ids[0])
                    .expect("connected")
                    .is_draining = true;
            }
            let plan = plan_for(&[&ids[0]], 60);
            let eligible: HashSet<WorkerId> = ids.iter().cloned().collect();
            let old_pool = plan.pool(&eligible, &[]);
            assert_eq!(
                old_pool[0], ids[0],
                "{unusable}: the warm worker led the pool"
            );
            let _busy: Vec<_> = old_pool[1..].iter().map(|id| occupy(&inner, id)).collect();
            let outcome = match_at(&mut inner, &plan, 1, 200, 230, Avoidance::NONE, &props(2));
            assert!(
                matches!(outcome, MatchOutcome::Matched(ref id) if *id != ids[0]),
                "{unusable}: a free worker takes it: {outcome:?}"
            );
        }
    }

    #[nativelink_macro::nativelink_test]
    async fn an_action_does_not_wait_for_cold_workers() {
        // The worker that ran the key is gone (as after a scale-down), so
        // the pool is all workers chosen by hash, none of which holds the
        // inputs. Waiting for one of them saves nothing.
        let ids = worker_ids(6);
        let scheduler = scheduler_with(&ids);
        let mut inner = scheduler.inner.lock().await;
        let plan = plan_for(&[&WorkerId::from("gone".to_string())], 60);
        let eligible: HashSet<WorkerId> = ids.iter().cloned().collect();
        let pool = plan.pool(&eligible, &[]);
        let _busy: Vec<_> = pool.iter().map(|id| occupy(&inner, id)).collect();
        let outcome = match_at(&mut inner, &plan, 1, 200, 230, Avoidance::NONE, &props(1));
        assert!(
            matches!(outcome, MatchOutcome::Matched(ref id) if !pool.contains(id)),
            "{outcome:?}"
        );
    }

    #[nativelink_macro::nativelink_test]
    async fn a_deferred_key_is_not_matched_again_until_capacity_changes() {
        // The pool is kept from these actions by holds for another, so one
        // can be freed below without a capacity change, which no real
        // worker does: it shows the second action is answered without
        // looking at the workers again.
        let ids = worker_ids(6);
        let scheduler = scheduler_with(&ids);
        let mut inner = scheduler.inner.lock().await;
        let plan = plan_for(&[&ids[4]], 60);
        let eligible: HashSet<WorkerId> = ids.iter().cloned().collect();
        let pool = plan.pool(&eligible, &[]);
        for id in &pool {
            hold(&mut inner, id, 99);
        }
        assert_eq!(
            match_at(&mut inner, &plan, 1, 200, 230, Avoidance::NONE, &props(1)),
            MatchOutcome::AwaitingPreferredWorker { until: at(260) }
        );
        inner.holds.remove(&pool[0]);
        assert_eq!(
            match_at(&mut inner, &plan, 2, 210, 230, Avoidance::NONE, &props(1)),
            MatchOutcome::AwaitingPreferredWorker { until: at(270) },
            "the same key in the same generation is not matched again"
        );
        // A retry is matched for itself: it avoids workers the others do not.
        let avoid = [ids[5].clone()];
        assert_eq!(
            match_at(
                &mut inner,
                &plan,
                3,
                210,
                230,
                Avoidance {
                    workers: &avoid,
                    nodes: &[],
                    fallback_ok: false,
                },
                &props(1),
            ),
            MatchOutcome::Matched(pool[0].clone())
        );
        // Past its own deadline an action is matched, whatever the others did.
        assert!(matches!(
            match_at(&mut inner, &plan, 4, 100, 230, Avoidance::NONE, &props(1)),
            MatchOutcome::Matched(_)
        ));
        inner.capacity_changed();
        assert_eq!(
            match_at(&mut inner, &plan, 2, 210, 230, Avoidance::NONE, &props(1)),
            MatchOutcome::Matched(pool[0].clone())
        );
    }
}
