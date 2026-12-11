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

use core::hash::{Hash, Hasher};
use core::sync::atomic::{AtomicU64, Ordering};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nativelink_error::{Code, Error, ResultExt};
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, ConnectionResult, ExecuteResultAccepted, KillOperationRequest,
    StartExecute, UpdateForWorker, WorkerLoad, update_for_worker,
};
use nativelink_util::action_messages::{ActionInfo, OperationId, WorkerId};
use nativelink_util::metrics_utils::{AsyncCounterWrapper, CounterWithTime, FuncCounterWrapper};
use nativelink_util::origin_event::OriginMetadata;
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::TrySendError;

pub type WorkerTimestamp = u64;

#[derive(Debug, Default)]
struct DispatchReservations {
    next_id: u64,
    actions: HashMap<u64, PlatformProperties>,
}

/// Worker capacity held while the matching pass commits an assignment.
/// Dropping a cancelled or rejected assignment returns the capacity without
/// needing an async lock or a cleanup task.
#[derive(Debug)]
pub(crate) struct DispatchReservation {
    reservations: Arc<Mutex<DispatchReservations>>,
    id: u64,
    capacity_generation: Arc<AtomicU64>,
    notify: Arc<Notify>,
    committed: bool,
}

impl DispatchReservation {
    pub(crate) fn belongs_to(&self, worker: &Worker) -> bool {
        Arc::ptr_eq(&self.reservations, &worker.dispatch_reservations)
    }

    /// The running-action ledger now holds the capacity instead.
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DispatchReservation {
    fn drop(&mut self) {
        self.reservations.lock().actions.remove(&self.id);
        if !self.committed {
            self.capacity_generation.fetch_add(1, Ordering::Relaxed);
            self.notify.notify_one();
        }
    }
}

/// Represents the action info and the platform properties of the action.
/// These platform properties have the type of the properties as well as
/// the value of the properties, unlike `ActionInfo`, which only has the
/// string value of the properties.
#[derive(Clone, Debug, MetricsComponent)]
pub struct ActionInfoWithProps {
    /// The action info of the action.
    #[metric(group = "action_info")]
    pub inner: Arc<ActionInfo>,
    /// The platform properties of the action.
    #[metric(group = "platform_properties")]
    pub platform_properties: PlatformProperties,
    /// Origin metadata used when publishing scheduler-side telemetry for this action.
    pub origin_metadata: OriginMetadata,
    /// `OriginEvent` id for the `scheduler_start_execute` request.
    pub scheduler_start_execute_event_id: Option<String>,
}

/// Notifications to send worker about a requested state change.
#[derive(Debug)]
pub enum WorkerUpdate {
    /// Requests that the worker begin executing this action, dispatched at
    /// this scheduler time.
    RunAction(Box<(OperationId, ActionInfoWithProps, WorkerTimestamp)>),

    /// Request that the worker is no longer in the pool and may discard any jobs.
    Disconnect,

    /// Requests that the worker stop executing this operation.
    KillOperation(OperationId),

    /// Tells the worker its result for this operation is settled.
    ResultAccepted(OperationId),
}

/// Who chose a worker's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerIdChosenBy {
    /// The scheduler, on each connection: an older worker.
    Scheduler,
    /// The worker, once for its process. It knows `ExecuteResultAccepted`.
    Worker,
}

#[derive(Debug, MetricsComponent)]
pub struct PendingActionInfoData {
    #[metric]
    pub action_info: ActionInfoWithProps,
    /// When the worker was told to kill this operation, recorded as the
    /// worker's last-seen timestamp at send time; keepalives keep that
    /// within the worker timeout of now, so a deadline computed from it
    /// fires at most one worker timeout late, never early. `None` until a
    /// kill is sent. The operation's later report then only settles the
    /// worker's own bookkeeping.
    #[metric(help = "When the worker was asked to kill this operation.")]
    pub kill_requested_at: Option<WorkerTimestamp>,
    /// The worker's last-seen timestamp when the dispatch was sent.
    #[metric(help = "When this operation was dispatched to the worker.")]
    pub dispatched_at: WorkerTimestamp,
    /// The worker said it took the action. A worker that does not speak
    /// the acknowledgement never sets this, which is why the
    /// unacknowledged sweep is opt-in.
    #[metric(help = "Whether the worker acknowledged the dispatch.")]
    pub accepted: bool,
    /// The last resource usage the worker reported for this operation; it
    /// arrives just before the result and says whether the result is a kill.
    pub last_usage: Option<ActionResourceUsage>,
    /// Keepalive reports in a row that left this operation out. Counted only
    /// once the worker acknowledged the dispatch; a report that names the
    /// operation resets it.
    #[metric(help = "Consecutive keepalive reports that left this operation out.")]
    pub missed_reports: u32,
    /// The most memory the worker's keepalives have reported for this
    /// operation, in KiB; 0 until one does. Read when the worker is lost,
    /// to tell which of its actions grew past its reservation (RFC-0018).
    #[metric(help = "The highest memory the worker reported for this operation, in KiB.")]
    pub reported_peak_memory_kb: u64,
    /// The attempt's end has been published, by the executing sweep or when
    /// the operation was revoked; nothing publishes it again.
    pub end_reported: bool,
}

/// How many keepalive reports in a row may leave an acknowledged operation
/// out before the worker is taken to have dropped it. One miss is a report
/// sent while the dispatch was still landing; two is a worker that ran the
/// action and whose result never arrived.
pub const LOST_AFTER_MISSED_REPORTS: u32 = 2;

/// What the outcome tripwire has done with a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TripwireState {
    /// Nothing, or an operator lifted its drain since.
    #[default]
    Clear,
    /// It would have drained the worker, but as many workers were already
    /// drained as it may drain at once; logged once.
    Held,
    /// It drained the worker.
    Tripped,
}

/// Represents a connection to a worker and used as the medium to
/// interact with the worker from the client/scheduler.
#[derive(Debug, MetricsComponent)]
pub struct Worker {
    /// Unique identifier of the worker.
    #[metric(help = "The unique identifier of the worker.")]
    pub id: WorkerId,

    /// Properties that describe the capabilities of this worker.
    #[metric(group = "platform_properties")]
    pub platform_properties: PlatformProperties,

    /// The properties the worker registered with. `platform_properties` is
    /// reduced while actions run; this is what the worker offers when idle.
    pub total_platform_properties: PlatformProperties,

    /// Channel to send commands from scheduler to worker.
    pub tx: Sender<UpdateForWorker>,

    /// The action info of the running actions on the worker.
    #[metric(group = "running_action_infos")]
    pub running_action_infos: HashMap<OperationId, PendingActionInfoData>,

    /// Provisional capacity, separate from actions sent to the worker so
    /// acknowledgements and executing sweeps never mistake a write in flight
    /// for an execution. Shared with cancellation-safe reservation guards.
    dispatch_reservations: Arc<Mutex<DispatchReservations>>,

    /// Timestamp of last time this worker had been communicated with.
    // Warning: Do not update this timestamp without updating the placement of the worker in
    // the LRUCache in the Workers struct.
    #[metric(help = "Last time this worker was communicated with.")]
    pub last_update_timestamp: WorkerTimestamp,

    /// Whether the worker rejected the last action due to back pressure.
    #[metric(help = "If the worker is paused.")]
    pub is_paused: bool,

    /// Set when the pause came from a decline for load: it lifts only on a
    /// keepalive whose free memory covers this much, not on any keepalive.
    #[metric(help = "Free memory in KiB the worker must report before it is unpaused.")]
    pub pause_needs_kb: Option<u64>,

    /// The worker said on connection that it admits any action while it
    /// holds nothing else, so a decline for load from it comes from a busy
    /// worker even when this scheduler thinks it idle.
    pub admits_when_idle: bool,

    /// Which of this worker id's connections the entry belongs to. A worker
    /// that names itself keeps its id across reconnects, so the end of an
    /// earlier connection must not remove the entry a later one made.
    pub connection: u64,

    /// Who chose the worker's id, which tells what the worker understands.
    pub id_chosen_by: WorkerIdChosenBy,

    /// The smallest reservation this worker declined for load while it held
    /// nothing else, from a worker that does not admit when idle (an older
    /// one, or one with no cgroup limit). It is not offered that much or
    /// more until a keepalive reports that much free.
    #[metric(help = "Smallest reservation in KiB the worker declined while idle.")]
    pub idle_declined_kb: Option<u64>,

    /// Whether the worker is draining.
    #[metric(help = "If the worker is draining.")]
    pub is_draining: bool,

    /// How the worker's recent attempts ended, oldest first, `true` for a
    /// failure (a command or input fetch timeout, a worker error); a result
    /// of any exit code is a success. Bounded by the outcome tripwire's
    /// window; empty when there is no tripwire.
    pub recent_outcomes: VecDeque<bool>,

    /// What the outcome tripwire has done with this worker.
    pub tripwire: TripwireState,

    /// Maximum inflight tasks for this worker (or 0 for unlimited)
    #[metric(help = "Maximum inflight tasks for this worker (or 0 for unlimited)")]
    pub max_inflight_tasks: u64,

    /// What the worker last reported having to spare, from its keepalive;
    /// `None` until it reports, and for workers that never do.
    pub last_load: Option<WorkerLoad>,

    /// Stats about the worker.
    #[metric]
    metrics: Arc<Metrics>,
}

/// Messages the channel holds beyond the worker's own concurrency: kills,
/// keepalives and the disconnect, which arrive alongside the dispatches.
const CHANNEL_HEADROOM: usize = 16;
/// A worker that set no `max_inflight_tasks` gets this much queue.
const DEFAULT_CHANNEL_DISPATCHES: usize = 256;

/// How many messages the worker's channel holds: what its concurrency
/// allows in flight plus the headroom. Bounded so that a worker that has
/// stopped reading cannot be handed work without limit; a full channel is
/// `ResourceExhausted` on the send, and the caller requeues.
pub fn channel_capacity(max_inflight_tasks: u64) -> usize {
    let ceiling = DEFAULT_CHANNEL_DISPATCHES * 4;
    let dispatches = match usize::try_from(max_inflight_tasks) {
        Ok(0) => DEFAULT_CHANNEL_DISPATCHES,
        Ok(n) if n <= ceiling => n,
        _ => ceiling,
    };
    dispatches + CHANNEL_HEADROOM
}

/// Message appended by `send_msg_to_worker` when the worker's channel is closed.
pub(crate) const WORKER_DISCONNECTED_ERR_MSG: &str = "Worker disconnected";

fn send_msg_to_worker(
    tx: &Sender<UpdateForWorker>,
    msg: update_for_worker::Update,
) -> Result<(), Error> {
    match tx.try_send(UpdateForWorker { update: Some(msg) }) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(_)) => Err(Error::new(
            Code::ResourceExhausted,
            "Worker channel full".to_string(),
        )),
        Err(err @ TrySendError::Closed(_)) => {
            Err(Error::from_std_err(Code::Internal, &err).append(WORKER_DISCONNECTED_ERR_MSG))
        }
    }
}

/// Reduces the platform properties available on the worker based on the platform properties provided.
/// This is used because we allow more than 1 job to run on a worker at a time, and this is how the
/// scheduler knows if more jobs can run on a given worker.
fn reduce_platform_properties(
    parent_props: &mut PlatformProperties,
    reduction_props: &PlatformProperties,
) {
    debug_assert!(reduction_props.is_satisfied_by(parent_props, false));
    for (property, prop_value) in &reduction_props.properties {
        if let PlatformPropertyValue::Minimum(value) = prop_value {
            let worker_props = &mut parent_props.properties;
            if let PlatformPropertyValue::Minimum(worker_value) =
                worker_props.get_mut(property).unwrap()
            {
                *worker_value -= value;
            }
        }
    }
}

impl Worker {
    pub fn new(
        id: WorkerId,
        platform_properties: PlatformProperties,
        tx: Sender<UpdateForWorker>,
        timestamp: WorkerTimestamp,
        max_inflight_tasks: u64,
    ) -> Self {
        Self {
            id,
            total_platform_properties: platform_properties.clone(),
            platform_properties,
            tx,
            running_action_infos: HashMap::new(),
            dispatch_reservations: Arc::new(Mutex::new(DispatchReservations::default())),
            last_update_timestamp: timestamp,
            is_paused: false,
            pause_needs_kb: None,
            admits_when_idle: false,
            connection: 0,
            id_chosen_by: WorkerIdChosenBy::Scheduler,
            idle_declined_kb: None,
            is_draining: false,
            recent_outcomes: VecDeque::new(),
            tripwire: TripwireState::Clear,
            max_inflight_tasks,
            last_load: None,
            metrics: Arc::new(Metrics {
                connected_timestamp: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                actions_completed: CounterWithTime::default(),
                run_action: AsyncCounterWrapper::default(),
                keep_alive: FuncCounterWrapper::default(),
                notify_disconnect: CounterWithTime::default(),
                kill_operation: CounterWithTime::default(),
                keep_alives_dropped: CounterWithTime::default(),
            }),
        }
    }

    /// Sends the initial connection information to the worker. This generally is just meta info.
    /// This should only be sent once and should always be the first item in the stream.
    /// `memory_property` is the platform property the scheduler vetoes
    /// placement on; the worker declines for load against the same one, so
    /// the two sides cannot disagree. None means the worker never declines
    /// for load.
    pub fn send_initial_connection_result(
        &mut self,
        memory_property: Option<&str>,
    ) -> Result<(), Error> {
        send_msg_to_worker(
            &self.tx,
            update_for_worker::Update::ConnectionResult(ConnectionResult {
                worker_id: self.id.clone().into(),
                dispatch_ack: true,
                memory_property: memory_property.unwrap_or_default().to_string(),
            }),
        )
        .err_tip(|| format!("Failed to send ConnectionResult to worker : {}", self.id))
    }

    /// Notifies the worker of a requested state change.
    pub async fn notify_update(&mut self, worker_update: WorkerUpdate) -> Result<(), Error> {
        match worker_update {
            WorkerUpdate::RunAction(action) => {
                let (operation_id, action_info, dispatched_at) = *action;
                self.run_action(operation_id, action_info, dispatched_at)
                    .await
            }
            WorkerUpdate::Disconnect => {
                self.metrics.notify_disconnect.inc();
                send_msg_to_worker(&self.tx, update_for_worker::Update::Disconnect(()))
            }
            WorkerUpdate::KillOperation(operation_id) => {
                let last_seen = self.last_update_timestamp;
                let pending_action_info = self
                    .running_action_infos
                    .get_mut(&operation_id)
                    .err_tip(|| {
                        format!(
                            "Worker {} asked to kill operation {operation_id} that is not running on it",
                            self.id
                        )
                    })?;
                // Set before the send so a racing update_action cannot slip
                // through in between.
                pending_action_info.kill_requested_at = Some(last_seen);
                self.metrics.kill_operation.inc();
                send_msg_to_worker(
                    &self.tx,
                    update_for_worker::Update::KillOperationRequest(KillOperationRequest {
                        operation_id: operation_id.to_string(),
                    }),
                )
            }
            WorkerUpdate::ResultAccepted(operation_id) => send_msg_to_worker(
                &self.tx,
                update_for_worker::Update::ExecuteResultAccepted(ExecuteResultAccepted {
                    operation_id: operation_id.to_string(),
                }),
            ),
        }
    }

    /// Tells the worker to stop an operation this scheduler no longer holds
    /// for it: a late acknowledgement of a dispatch the sweep already took
    /// back means the worker is about to run an action that now belongs
    /// elsewhere. Nothing to book, since the operation is not on the ledger.
    pub(crate) fn kill_unknown_operation(&self, operation_id: &OperationId) -> Result<(), Error> {
        self.metrics.kill_operation.inc();
        send_msg_to_worker(
            &self.tx,
            update_for_worker::Update::KillOperationRequest(KillOperationRequest {
                operation_id: operation_id.to_string(),
            }),
        )
    }

    /// Forgets a kill request whose message never reached the worker, so
    /// the next revoked-operation sweep sends it again.
    pub(crate) fn clear_kill_request(&mut self, operation_id: &OperationId) {
        if let Some(pending_action_info) = self.running_action_infos.get_mut(operation_id) {
            pending_action_info.kill_requested_at = None;
        }
    }

    /// Whether the worker has been told to kill this operation.
    pub(crate) fn is_kill_requested(&self, operation_id: &OperationId) -> bool {
        self.running_action_infos
            .get(operation_id)
            .is_some_and(|pending_action_info| pending_action_info.kill_requested_at.is_some())
    }

    pub fn keep_alive(&mut self) -> Result<(), Error> {
        let tx = &mut self.tx;
        let id = &self.id;
        let dropped = &self.metrics.keep_alives_dropped;
        self.metrics.keep_alive.wrap(move || {
            match send_msg_to_worker(tx, update_for_worker::Update::KeepAlive(())) {
                // A worker that is not reading has a full queue of work
                // ahead of the keepalive; skipping one costs nothing.
                Err(err) if err.code == Code::ResourceExhausted => {
                    dropped.inc();
                    Ok(())
                }
                other => other.err_tip(|| format!("Failed to send KeepAlive to worker : {id}")),
            }
        })
    }

    /// The worker said it took this operation. False when the operation is
    /// not on this worker, which a late acknowledgement can cause.
    pub fn mark_accepted(&mut self, operation_id: &OperationId) -> bool {
        match self.running_action_infos.get_mut(operation_id) {
            Some(pending) => {
                pending.accepted = true;
                true
            }
            None => false,
        }
    }

    /// Takes a keepalive's report of what the worker is running and returns
    /// the acknowledged operations it has left out of
    /// [`LOST_AFTER_MISSED_REPORTS`] reports in a row. An operation the
    /// worker was told to kill is on its way off and not counted; one it has
    /// not acknowledged may still be in transit, which the acknowledgement
    /// sweep covers.
    pub fn unreported_operations(&mut self, reported: &HashSet<OperationId>) -> Vec<OperationId> {
        let mut lost = Vec::new();
        for (operation_id, pending) in &mut self.running_action_infos {
            if reported.contains(operation_id) {
                pending.missed_reports = 0;
                continue;
            }
            if !pending.accepted || pending.kill_requested_at.is_some() {
                continue;
            }
            pending.missed_reports += 1;
            if pending.missed_reports >= LOST_AFTER_MISSED_REPORTS {
                lost.push(operation_id.clone());
            }
        }
        lost
    }

    /// Operations dispatched at or before `cutoff` that the worker never
    /// acknowledged.
    pub fn unacknowledged(&self, cutoff: WorkerTimestamp) -> Vec<OperationId> {
        self.running_action_infos
            .iter()
            .filter(|(_, pending)| !pending.accepted && pending.dispatched_at <= cutoff)
            .map(|(operation_id, _)| operation_id.clone())
            .collect()
    }

    async fn run_action(
        &mut self,
        operation_id: OperationId,
        action_info: ActionInfoWithProps,
        dispatched_at: WorkerTimestamp,
    ) -> Result<(), Error> {
        let tx = &mut self.tx;
        let worker_platform_properties = &mut self.platform_properties;
        let running_action_infos = &mut self.running_action_infos;
        let worker_id = self.id.clone().into();
        self.metrics
            .run_action
            .wrap(async move {
                let action_info_clone = action_info.clone();
                let operation_id_string = operation_id.to_string();
                let start_execute = StartExecute {
                    execute_request: Some(action_info_clone.inner.as_ref().into()),
                    operation_id: operation_id_string,
                    queued_timestamp: Some(action_info.inner.insert_timestamp.into()),
                    platform: Some((&action_info.platform_properties).into()),
                    worker_id,
                    request_metadata: action_info.origin_metadata.bazel_metadata.clone(),
                };
                // Send first: a channel that will not take the message
                // leaves the ledger untouched, and the caller requeues.
                send_msg_to_worker(tx, update_for_worker::Update::StartAction(start_execute))?;
                reduce_platform_properties(
                    worker_platform_properties,
                    &action_info.platform_properties,
                );
                running_action_infos.insert(
                    operation_id,
                    PendingActionInfoData {
                        action_info,
                        kill_requested_at: None,
                        missed_reports: 0,
                        dispatched_at,
                        accepted: false,
                        last_usage: None,
                        reported_peak_memory_kb: 0,
                        end_reported: false,
                    },
                );
                Ok(())
            })
            .await
    }

    /// Releases everything the action reserved. This is the only place the
    /// `Minimum` budget comes back: the worker's `ExecuteComplete` used to
    /// restore it when the process exited, but the action is still resident
    /// through output upload, which is where its memory peaks (output buffers,
    /// the upload fan-out), so handing the budget back then admitted new work
    /// onto a worker at its fullest.
    pub(crate) fn complete_action(&mut self, operation_id: &OperationId) -> Result<(), Error> {
        let pending_action_info = self.running_action_infos.remove(operation_id).err_tip(|| {
            format!(
                "Worker {} tried to complete operation {} that was not running",
                self.id, operation_id
            )
        })?;
        self.restore_platform_properties(&pending_action_info.action_info.platform_properties);
        self.is_paused = false;
        self.pause_needs_kb = None;
        self.metrics.actions_completed.inc();
        Ok(())
    }

    pub fn has_actions(&self) -> bool {
        self.inflight_actions() != 0
    }

    pub(crate) fn inflight_actions(&self) -> usize {
        self.running_action_infos.len() + self.dispatch_reservations.lock().actions.len()
    }

    pub(crate) fn available_properties(&self) -> Cow<'_, PlatformProperties> {
        let reservations = self.dispatch_reservations.lock();
        if reservations.actions.is_empty() {
            return Cow::Borrowed(&self.platform_properties);
        }
        let mut available = self.platform_properties.clone();
        for properties in reservations.actions.values() {
            reduce_platform_properties(&mut available, properties);
        }
        Cow::Owned(available)
    }

    pub(crate) fn reserve_dispatch(
        &self,
        properties: &PlatformProperties,
        capacity_generation: Arc<AtomicU64>,
        notify: Arc<Notify>,
    ) -> DispatchReservation {
        let mut reservations = self.dispatch_reservations.lock();
        let id = reservations.next_id;
        reservations.next_id += 1;
        reservations.actions.insert(id, properties.clone());
        DispatchReservation {
            reservations: self.dispatch_reservations.clone(),
            id,
            capacity_generation,
            notify,
            committed: false,
        }
    }

    fn restore_platform_properties(&mut self, props: &PlatformProperties) {
        for (property, prop_value) in &props.properties {
            if let PlatformPropertyValue::Minimum(value) = prop_value {
                let worker_props = &mut self.platform_properties.properties;
                if let PlatformPropertyValue::Minimum(worker_value) =
                    worker_props.get_mut(property).unwrap()
                {
                    *worker_value += value;
                }
            }
        }
    }

    pub fn can_accept_work(&self) -> bool {
        !self.is_paused
            && !self.is_draining
            && (self.max_inflight_tasks == 0
                || u64::try_from(self.inflight_actions()).unwrap_or(u64::MAX)
                    < self.max_inflight_tasks)
    }
}

#[cfg(test)]
mod dispatch_reservation_tests {
    use super::*;

    fn worker() -> Worker {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        Worker::new(
            WorkerId("same-id".to_string()),
            PlatformProperties::new(HashMap::from([(
                "cpu".to_string(),
                PlatformPropertyValue::Minimum(4),
            )])),
            tx,
            0,
            2,
        )
    }

    #[nativelink_macro::nativelink_test]
    async fn cancelled_assignment_returns_capacity_and_wakes_matching() {
        let worker = worker();
        let generation = Arc::new(AtomicU64::new(0));
        let notify = Arc::new(Notify::new());
        let properties = PlatformProperties::new(HashMap::from([(
            "cpu".to_string(),
            PlatformPropertyValue::Minimum(2),
        )]));
        let first = worker.reserve_dispatch(&properties, generation.clone(), notify.clone());
        let second = worker.reserve_dispatch(&properties, generation.clone(), notify.clone());
        assert_eq!(worker.inflight_actions(), 2);
        assert!(!worker.can_accept_work());
        assert!(!properties.is_satisfied_by(&worker.available_properties(), false));
        let mut pending = Box::pin(async move {
            let _reservation = first;
            core::future::pending::<()>().await;
        });
        assert!(futures::poll!(&mut pending).is_pending());
        drop(pending);
        assert_eq!(worker.inflight_actions(), 1);
        assert!(worker.can_accept_work());
        assert!(properties.is_satisfied_by(&worker.available_properties(), false));
        assert_eq!(generation.load(Ordering::Relaxed), 1);
        assert!(futures::poll!(Box::pin(notify.notified())).is_ready());
        drop(second);
        assert_eq!(
            worker.available_properties().as_ref(),
            &worker.platform_properties
        );
        assert_eq!(generation.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn reservation_belongs_to_the_connection_not_the_worker_id() {
        let old = worker();
        let reconnected = worker();
        let reservation = old.reserve_dispatch(
            &PlatformProperties::default(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(Notify::new()),
        );
        assert!(reservation.belongs_to(&old));
        assert!(!reservation.belongs_to(&reconnected));
        assert_eq!(old.inflight_actions(), 1);
        assert_eq!(reconnected.inflight_actions(), 0);
        drop(reservation);
        assert_eq!(old.inflight_actions(), 0);
    }
}

impl PartialEq for Worker {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Worker {}

impl Hash for Worker {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

#[derive(Debug, Default, MetricsComponent)]
struct Metrics {
    #[metric(help = "The timestamp of when this worker connected.")]
    connected_timestamp: u64,
    #[metric(help = "The number of actions completed for this worker.")]
    actions_completed: CounterWithTime,
    #[metric(help = "The number of actions started for this worker.")]
    run_action: AsyncCounterWrapper,
    #[metric(help = "The number of keep_alive sent to this worker.")]
    keep_alive: FuncCounterWrapper,
    #[metric(help = "The number of notify_disconnect sent to this worker.")]
    notify_disconnect: CounterWithTime,
    #[metric(help = "The number of kill_operation sent to this worker.")]
    kill_operation: CounterWithTime,
    #[metric(help = "Keepalives not sent because the worker's channel was full.")]
    keep_alives_dropped: CounterWithTime,
}
