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

use core::cell::RefCell;
use core::future::Future;
use core::hash::{Hash, Hasher};
use core::time::Duration;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, ConnectionResult, ExecuteResultAccepted, KillOperationRequest,
    StartExecute, UpdateForWorker, WorkerLoad, update_for_worker,
};
use nativelink_util::action_messages::{ActionInfo, OperationId, WorkerId};
use nativelink_util::metrics_utils::{AsyncCounterWrapper, CounterWithTime, FuncCounterWrapper};
use nativelink_util::origin_event::OriginMetadata;
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{OwnedPermit, Sender};

use crate::pod_facts::Drain;

pub type WorkerTimestamp = u64;

/// How long a worker that keeps its actions across a lost connection has to
/// reconnect before they are requeued. The worker is sent the same number
/// and stops its actions itself once it has passed.
pub const ADOPTION_WINDOW: Duration = Duration::from_mins(1);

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
    /// Why the worker was told to stop it past the executing ceiling, for
    /// how its attempt ends and the error it is queued again with. It
    /// counts only while that kill is outstanding (`kill_requested_at`).
    pub overdue_cause: Option<String>,
    /// What of its reservation the worker's ledger got back when its
    /// processes ended, while its outputs upload. `None` until then.
    pub released: Option<PlatformProperties>,
}

impl PendingActionInfoData {
    /// The reservation's `name`, unless it came back when the action's
    /// processes ended.
    pub fn holds(&self, name: &str) -> Option<&PlatformPropertyValue> {
        if self
            .released
            .as_ref()
            .is_some_and(|released| released.properties.contains_key(name))
        {
            return None;
        }
        self.action_info.platform_properties.properties.get(name)
    }

    /// What the action holds on its worker's ledger.
    fn held(&self) -> PlatformProperties {
        let mut held = self.action_info.platform_properties.clone();
        held.properties.retain(|name, _| self.holds(name).is_some());
        held
    }

    /// The `Minimum` properties among `names` that it reserved.
    pub(crate) fn releasable(&self, names: &[&str]) -> PlatformProperties {
        let mut releasable = self.action_info.platform_properties.clone();
        releasable.properties.retain(|name, value| {
            names.contains(&name.as_str()) && matches!(value, PlatformPropertyValue::Minimum(_))
        });
        releasable
    }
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

    /// From a worker that keeps its actions running when its connection is
    /// lost: the operations it still held when it connected (running, or
    /// finished with a result not yet settled), emptied once the scheduler
    /// has taken them. `None` for a worker that stops its actions with its
    /// connection, whose loss requeues them at once.
    pub running_on_connect: Option<Vec<OperationId>>,

    /// Of `running_on_connect`, those whose processes had all ended and
    /// whose outputs were uploading: adopted without their memory and CPU.
    pub uploading_on_connect: Vec<OperationId>,

    /// The smallest reservation this worker declined for load while it held
    /// nothing else, from a worker that does not admit when idle (an older
    /// one, or one with no cgroup limit). It is not offered that much or
    /// more until a keepalive reports that much free.
    #[metric(help = "Smallest reservation in KiB the worker declined while idle.")]
    pub idle_declined_kb: Option<u64>,

    /// Whether the worker is draining.
    #[metric(help = "If the worker is draining.")]
    pub is_draining: bool,

    /// Who drained the worker and when, while it is draining.
    pub drain: Option<Drain>,

    /// When this registration connected, on the scheduler's clock.
    pub registered_at: WorkerTimestamp,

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

    /// The disk, in KiB, reserved by what was sent to the worker since its
    /// last report of free disk, which that report cannot have counted.
    pub disk_since_load_kb: u64,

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

tokio::task_local! {
    /// Set over a matching pass: its start messages wait, each with its
    /// place in its worker's channel, until the pass's journal batch lands.
    static HELD_STARTS: RefCell<Vec<(OwnedPermit<UpdateForWorker>, UpdateForWorker)>>;
}

/// Start messages a pass holds until its assignments are durable.
#[derive(Default)]
pub(crate) struct HeldStarts(Vec<(OwnedPermit<UpdateForWorker>, UpdateForWorker)>);

impl HeldStarts {
    /// Sends them; a worker gone meanwhile loses its message, and its
    /// eviction requeues what it was charged.
    pub(crate) fn send(self) {
        for (permit, message) in self.0 {
            permit.send(message);
        }
    }
}

/// Runs `pass`, holding the start messages it sends.
pub(crate) async fn holding_starts<F: Future>(pass: F) -> (F::Output, HeldStarts) {
    HELD_STARTS
        .scope(RefCell::new(Vec::new()), async {
            let output = pass.await;
            (output, HeldStarts(HELD_STARTS.with(RefCell::take)))
        })
        .await
}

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
            Err(Error::from_std_err(Code::Internal, &err).append("Worker disconnected"))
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
            last_update_timestamp: timestamp,
            is_paused: false,
            pause_needs_kb: None,
            admits_when_idle: false,
            connection: 0,
            id_chosen_by: WorkerIdChosenBy::Scheduler,
            running_on_connect: None,
            uploading_on_connect: Vec::new(),
            idle_declined_kb: None,
            is_draining: false,
            drain: None,
            registered_at: timestamp,
            recent_outcomes: VecDeque::new(),
            tripwire: TripwireState::Clear,
            max_inflight_tasks,
            last_load: None,
            disk_since_load_kb: 0,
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
    /// `silence_timeout_s` is sent to a worker that named itself, which the
    /// scheduler sends keepalives.
    pub fn send_initial_connection_result(
        &mut self,
        memory_property: Option<&str>,
        disk_property: Option<&str>,
        silence_timeout_s: u64,
    ) -> Result<(), Error> {
        send_msg_to_worker(
            &self.tx,
            update_for_worker::Update::ConnectionResult(ConnectionResult {
                worker_id: self.id.clone().into(),
                dispatch_ack: true,
                memory_property: memory_property.unwrap_or_default().to_string(),
                disk_property: disk_property.unwrap_or_default().to_string(),
                adopts: self.keeps_actions(),
                adoption_window_s: if self.keeps_actions() {
                    ADOPTION_WINDOW.as_secs()
                } else {
                    0
                },
                silence_timeout_s: if self.id_chosen_by == WorkerIdChosenBy::Worker {
                    silence_timeout_s
                } else {
                    0
                },
            }),
        )
        .err_tip(|| format!("Failed to send ConnectionResult to worker : {}", self.id))
    }

    /// Notifies the worker of a requested state change.
    pub fn notify_update(&mut self, worker_update: WorkerUpdate) -> Result<(), Error> {
        match worker_update {
            WorkerUpdate::RunAction(action) => {
                let (operation_id, action_info, dispatched_at) = *action;
                self.run_action(operation_id, action_info, dispatched_at)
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
    /// sweep covers. One the report lists is acknowledged by it.
    pub fn unreported_operations(&mut self, reported: &HashSet<OperationId>) -> Vec<OperationId> {
        let mut lost = Vec::new();
        for (operation_id, pending) in &mut self.running_action_infos {
            if reported.contains(operation_id) {
                pending.missed_reports = 0;
                // Its acknowledgement may have been lost; the worker runs it.
                pending.accepted = true;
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

    fn run_action(
        &mut self,
        operation_id: OperationId,
        action_info: ActionInfoWithProps,
        dispatched_at: WorkerTimestamp,
    ) -> Result<(), Error> {
        let tx = &mut self.tx;
        let worker_platform_properties = &mut self.platform_properties;
        let running_action_infos = &mut self.running_action_infos;
        let worker_id = self.id.clone().into();
        self.metrics.run_action.wrap_fn(move || {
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
            // A place in the channel first: a channel that will not take
            // the message leaves the ledger untouched, and the caller
            // requeues. Within a matching pass the message waits there.
            let permit = tx.clone().try_reserve_owned().map_err(|err| match err {
                TrySendError::Full(_) => {
                    Error::new(Code::ResourceExhausted, "Worker channel full".to_string())
                }
                TrySendError::Closed(_) => {
                    make_err!(Code::Internal, "Worker disconnected")
                }
            })?;
            let mut start = Some((
                permit,
                UpdateForWorker {
                    update: Some(update_for_worker::Update::StartAction(start_execute)),
                },
            ));
            if HELD_STARTS
                .try_with(|held| held.borrow_mut().extend(start.take()))
                .is_err()
                && let Some((permit, message)) = start
            {
                permit.send(message);
            }
            // Dispatched here again while on the ledger, as a requeue on
            // another replica crossing an adoption here can do: the run
            // keeps its entry and the reservation charged for it, and
            // the latest word to the worker is to run it.
            if let Some(pending) = running_action_infos.get_mut(&operation_id) {
                pending.kill_requested_at = None;
                return Ok(());
            }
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
                    overdue_cause: None,
                    released: None,
                },
            );
            Ok(())
        })
    }

    /// Whether the worker keeps its actions running when its connection is
    /// lost, and reports them when it reconnects.
    pub const fn keeps_actions(&self) -> bool {
        self.running_on_connect.is_some()
    }

    /// Takes over an operation the worker was already running when it
    /// connected, charging its reservation. Hands the operation back, with
    /// nothing charged, when the worker's ledger has no room for it.
    pub(crate) fn adopt_action(
        &mut self,
        operation_id: OperationId,
        pending: PendingActionInfoData,
    ) -> Result<(), Box<PendingActionInfoData>> {
        // On the ledger already: charged, so it fits; the adoption's word
        // on the run is taken, the reservation charged is kept.
        if let Some(existing) = self.running_action_infos.get_mut(&operation_id) {
            existing.accepted = pending.accepted;
            existing.missed_reports = pending.missed_reports;
            existing.kill_requested_at = pending.kill_requested_at;
            return Ok(());
        }
        let properties = pending.held();
        if !properties.is_satisfied_by(&self.platform_properties, false) {
            return Err(Box::new(pending));
        }
        reduce_platform_properties(&mut self.platform_properties, &properties);
        self.running_action_infos.insert(operation_id, pending);
        Ok(())
    }

    /// Releases everything the action still holds, whatever ends it. An
    /// action's `Minimum` budget otherwise comes back only in
    /// [`Self::release_at_exit`]: the action is resident through output
    /// upload, so its memory comes back early only once the worker shows its
    /// processes have all ended; the upload's own memory is the worker's.
    pub(crate) fn complete_action(&mut self, operation_id: &OperationId) -> Result<(), Error> {
        let pending_action_info = self.running_action_infos.remove(operation_id).err_tip(|| {
            format!(
                "Worker {} tried to complete operation {} that was not running",
                self.id, operation_id
            )
        })?;
        self.restore_platform_properties(&pending_action_info.held());
        self.is_paused = false;
        self.pause_needs_kb = None;
        self.metrics.actions_completed.inc();
        Ok(())
    }

    /// Gives back the `names` properties of the operation's reservation,
    /// its memory and CPU, when the worker says its processes have all
    /// ended; disk and the slot stay until its result. Only for an operation
    /// on this worker whose dispatch it acknowledged, which a message from
    /// an earlier attempt precedes, and only once. Returns whether anything
    /// came back.
    pub(crate) fn release_at_exit(&mut self, operation_id: &OperationId, names: &[&str]) -> bool {
        let Some(pending) = self.running_action_infos.get_mut(operation_id) else {
            return false;
        };
        if !pending.accepted || pending.released.is_some() {
            return false;
        }
        let released = pending.releasable(names);
        pending.released = Some(released.clone());
        self.restore_platform_properties(&released);
        !released.properties.is_empty()
    }

    pub fn has_actions(&self) -> bool {
        !self.running_action_infos.is_empty()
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
                || u64::try_from(self.running_action_infos.len()).unwrap_or(u64::MAX)
                    < self.max_inflight_tasks)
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

#[cfg(test)]
mod tests {
    use nativelink_macro::nativelink_test;
    use nativelink_util::action_messages::{ActionUniqueKey, ActionUniqueQualifier};
    use nativelink_util::common::DigestInfo;
    use nativelink_util::digest_hasher::DigestHasherFunc;
    use tokio::sync::mpsc;

    use super::*;

    const MEMORY: &str = "memory_kb";

    fn memory(kb: u64) -> PlatformProperties {
        PlatformProperties::new(HashMap::from([(
            MEMORY.to_string(),
            PlatformPropertyValue::Minimum(kb),
        )]))
    }

    fn free_kb(worker: &Worker) -> Option<&PlatformPropertyValue> {
        worker.platform_properties.properties.get(MEMORY)
    }

    fn needing(kb: u64) -> ActionInfoWithProps {
        ActionInfoWithProps {
            inner: Arc::new(ActionInfo {
                command_digest: DigestInfo::new([0; 32], 0),
                input_root_digest: DigestInfo::new([0; 32], 0),
                timeout: Duration::MAX,
                platform_properties: HashMap::new(),
                priority: 0,
                load_timestamp: UNIX_EPOCH,
                insert_timestamp: UNIX_EPOCH,
                unique_qualifier: ActionUniqueQualifier::Cacheable(ActionUniqueKey {
                    execution_scope: None,
                    instance_name: String::new(),
                    digest_function: DigestHasherFunc::Sha256,
                    digest: DigestInfo::new([1; 32], 1),
                }),
            }),
            platform_properties: memory(kb),
            origin_metadata: OriginMetadata::default(),
            scheduler_start_execute_event_id: None,
        }
    }

    fn dispatch(operation_id: &OperationId, kb: u64) -> WorkerUpdate {
        WorkerUpdate::RunAction(Box::new((operation_id.clone(), needing(kb), 1)))
    }

    /// The same operation dispatched to the worker twice is charged once,
    /// and its completion gives back all it took. A kill asked of the run
    /// before the second dispatch no longer stands.
    #[nativelink_test]
    async fn a_second_dispatch_of_an_operation_on_the_ledger_charges_once() -> Result<(), Error> {
        let (tx, _rx) = mpsc::channel(8);
        let mut worker = Worker::new(WorkerId("worker".to_string()), memory(1_000), tx, 0, 0);
        let operation_id = OperationId::from("operation");
        worker.notify_update(dispatch(&operation_id, 400))?;
        worker.notify_update(WorkerUpdate::KillOperation(operation_id.clone()))?;
        worker.notify_update(dispatch(&operation_id, 400))?;
        assert_eq!(free_kb(&worker), Some(&PlatformPropertyValue::Minimum(600)));
        assert!(!worker.is_kill_requested(&operation_id));
        worker.complete_action(&operation_id)?;
        assert_eq!(
            free_kb(&worker),
            Some(&PlatformPropertyValue::Minimum(1_000))
        );
        Ok(())
    }

    /// The same operation adopted twice is charged once, even with no room
    /// left beside it, and its completion gives back all it took.
    #[nativelink_test]
    async fn a_second_adoption_of_an_operation_on_the_ledger_charges_once() -> Result<(), Error> {
        let (tx, _rx) = mpsc::channel(8);
        let mut worker = Worker::new(WorkerId("worker".to_string()), memory(400), tx, 0, 0);
        let operation_id = OperationId::from("operation");
        for _ in 0..2 {
            let adopted = worker.adopt_action(
                operation_id.clone(),
                PendingActionInfoData {
                    action_info: needing(400),
                    kill_requested_at: None,
                    dispatched_at: 1,
                    accepted: true,
                    last_usage: None,
                    missed_reports: 0,
                    reported_peak_memory_kb: 0,
                    overdue_cause: None,
                    released: None,
                },
            );
            assert!(adopted.is_ok(), "an operation it runs was handed back");
        }
        assert_eq!(free_kb(&worker), Some(&PlatformPropertyValue::Minimum(0)));
        worker.complete_action(&operation_id)?;
        assert_eq!(free_kb(&worker), Some(&PlatformPropertyValue::Minimum(400)));
        Ok(())
    }
}
