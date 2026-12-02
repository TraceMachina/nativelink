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

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use nativelink_error::{Code, Error, make_err};
use nativelink_metric::RootMetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, WorkerLoad,
};
use nativelink_util::action_messages::{OperationId, WorkerId};
use nativelink_util::leadership::Leadership;
use nativelink_util::operation_state_manager::UpdateOperationType;
use nativelink_util::shutdown_guard::ShutdownGuard;

use crate::fleet_census::FleetCensus;
use crate::platform_property_manager::PlatformPropertyManager;
use crate::worker::{Worker, WorkerTimestamp};

/// `WorkerScheduler` interface is responsible for interactions between the scheduler
/// and worker related operations.
/// One connected worker, as the admin API reports it. Property values are
/// strings on both maps, the way they were registered.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkerSummary {
    pub id: String,
    pub running_actions: u32,
    pub max_inflight_tasks: u64,
    pub is_paused: bool,
    pub is_draining: bool,
    /// Seconds since the epoch of the worker's last message.
    pub last_update_timestamp: u64,
    /// What the worker registered with.
    pub platform_properties: HashMap<String, String>,
    /// What is left after the running actions' reservations.
    pub available_platform_properties: HashMap<String, String>,
    /// What the worker last reported having to spare, if it reports.
    pub free_memory_kb: Option<u64>,
}

#[async_trait]
pub trait WorkerScheduler: Sync + Send + Unpin + RootMetricsComponent + 'static {
    /// Returns the platform property manager.
    fn get_platform_property_manager(&self) -> &PlatformPropertyManager;

    /// Adds a worker to the scheduler and begin using it to execute actions (when able).
    /// A worker that reports what it kept running (`Worker::running_on_connect`)
    /// goes on with the operations still executing on it and is told to
    /// stop the rest; what it held before and no longer reports is requeued.
    async fn add_worker(&self, worker: Worker) -> Result<(), Error>;

    /// The worker took the dispatched operation.
    async fn worker_dispatch_accepted(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Result<(), Error>;

    /// The worker will not run the dispatched operation; `reason` is the
    /// worker's word for why, `needs_kb` what it said the action wanted
    /// when the reason was load. One that came on a connection the worker
    /// has since replaced is ignored.
    async fn worker_dispatch_declined(
        &self,
        worker_id: &WorkerId,
        connection: u64,
        operation_id: &OperationId,
        reason: String,
        needs_kb: Option<u64>,
    ) -> Result<(), Error>;

    /// Updates the status of an action to the scheduler from the worker.
    async fn update_action(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
        update: UpdateOperationType,
    ) -> Result<(), Error>;

    /// Records worker-observed resource usage for a running action.
    async fn record_action_resource_usage(
        &self,
        _worker_id: &WorkerId,
        _operation_id: &OperationId,
        _resource_usage: ActionResourceUsage,
    ) -> Result<(), Error> {
        Ok(())
    }

    /// Event for when the keep alive message was received from the worker,
    /// with what the worker reported having to spare, if it did.
    async fn worker_keep_alive_received(
        &self,
        worker_id: &WorkerId,
        timestamp: WorkerTimestamp,
        load: Option<WorkerLoad>,
    ) -> Result<(), Error>;

    /// The result the worker sent for `operation_id` is settled: applied, or
    /// for an operation the worker no longer holds. A worker that named
    /// itself is told, so it need not send it again; an older one is not.
    async fn worker_result_settled(
        &self,
        worker_id: &WorkerId,
        operation_id: &OperationId,
    ) -> Result<(), Error>;

    /// A keepalive said which operations the worker is running. An
    /// acknowledged operation the worker leaves out of two reports in a row
    /// finished without its result reaching the scheduler; it is released
    /// and requeued. Ignored unless the scheduler tracks what it dispatched.
    /// `connection` is the connection the keepalive came on; a report from
    /// one the worker has since replaced was written before what it now runs
    /// and is ignored.
    async fn worker_running_operations_reported(
        &self,
        _worker_id: &WorkerId,
        _connection: u64,
        _operation_ids: Vec<OperationId>,
    ) -> Result<(), Error> {
        Ok(())
    }

    /// A keepalive said how much memory the worker has sampled so far for
    /// each running operation, as `(operation, peak KiB)`. Kept against the
    /// dispatch so a lost worker's actions can be judged by it (RFC-0018).
    async fn worker_operation_memory_reported(
        &self,
        _worker_id: &WorkerId,
        _peaks: Vec<(OperationId, u64)>,
    ) -> Result<(), Error> {
        Ok(())
    }

    /// Any other message from the worker (an acknowledgement, a decline, an
    /// execute result) proves it is alive. Unlike a keepalive it lifts no
    /// pause: a decline is not the worker saying it is ready to be asked
    /// again.
    async fn worker_liveness_refreshed(
        &self,
        worker_id: &WorkerId,
        timestamp: WorkerTimestamp,
    ) -> Result<(), Error>;

    /// A message from the worker reached this scheduler at `timestamp`. It
    /// is called as the message arrives, before it is processed: processing
    /// can wait a long time behind a slow store, and a worker whose messages
    /// keep arriving is alive for all of that time. Timing it out then would
    /// evict it for the scheduler's own delay.
    async fn worker_message_received(&self, worker_id: &WorkerId, timestamp: WorkerTimestamp);

    /// Removes worker from pool and reschedule any tasks that might be running on it.
    async fn remove_worker(&self, worker_id: &WorkerId) -> Result<(), Error>;

    /// The worker said on `connection` that it is going away: it is drained
    /// when `drain`, removed otherwise. Said on a connection the worker has
    /// since replaced, it is ignored.
    async fn worker_going_away(
        &self,
        worker_id: &WorkerId,
        connection: u64,
        drain: bool,
    ) -> Result<(), Error>;

    /// The worker's stream ended without a `GoingAway`: it crashed, was
    /// OOM-killed or lost its connection. Its actions requeue as a
    /// disconnect, so the retry cap names the worker rather than the job.
    /// A worker that keeps its actions running (`Worker::keeps_actions`) is
    /// held instead: its operations stay executing for it to reconnect
    /// with, and requeue only if it has not after `ADOPTION_WINDOW`.
    /// `connection` is the entry's `Worker::connection`; when the worker has
    /// since reconnected under the same id, the entry is the new
    /// connection's and is left alone.
    async fn worker_disconnected(&self, worker_id: &WorkerId, connection: u64)
    -> Result<(), Error>;

    /// Evict all workers from the scheduler, setting their actions back to
    /// queued. Under the lease, a worker that keeps its actions running
    /// leaves with them still executing, for the next leader.
    async fn shutdown(&self, shutdown_guard: ShutdownGuard);

    /// Removes timed out workers from the pool. This is called periodically by an
    /// external source.
    async fn remove_timedout_workers(&self, now_timestamp: WorkerTimestamp) -> Result<(), Error>;

    /// Sends the workers that take a silent connection for lost their
    /// keepalives when due. Called every second by an external source, on
    /// its own timer: the sweep above can wait on the store.
    async fn send_keepalives(&self, _now_timestamp: WorkerTimestamp) {}

    /// Whether this scheduler leads, for what serves its workers: a stream
    /// yields nothing once the gate has closed. `None` where it always
    /// leads.
    fn leadership(&self) -> Option<Arc<Leadership>> {
        None
    }

    /// The shapes of worker this scheduler has had, where it keeps them.
    fn census(&self) -> Option<Arc<FleetCensus>> {
        None
    }

    /// Sets if the worker is draining or not: the worker's own drain as it
    /// goes away, for this registration only.
    async fn set_drain_worker(&self, worker_id: &WorkerId, is_draining: bool) -> Result<(), Error>;

    /// The admin API's per-worker drain. Lifting it also lifts the drain
    /// of the worker's pod.
    async fn admin_set_drain_worker(
        &self,
        worker_id: &WorkerId,
        is_draining: bool,
    ) -> Result<(), Error> {
        self.set_drain_worker(worker_id, is_draining).await
    }

    /// Every connected worker as the scheduler sees it right now, for the
    /// admin API: what it advertised, what it has left, what it runs.
    async fn worker_snapshot(&self) -> Vec<WorkerSummary>;

    /// The admin API v2 view as JSON; `Unimplemented` where there is none.
    async fn admin_view(&self) -> Result<Bytes, Error> {
        Err(make_err!(
            Code::Unimplemented,
            "This scheduler has no admin API v2"
        ))
    }

    /// The admin API v2 drain of `pod`, answered as JSON once it is
    /// durable; `Unavailable` while it is held in memory only.
    async fn admin_drain_pod(&self, _pod: &str, _draining: bool) -> Result<String, Error> {
        Err(make_err!(
            Code::Unimplemented,
            "This scheduler has no admin API v2"
        ))
    }

    /// Tells workers to kill operations they are still running but the
    /// scheduler has finished, requeued or dropped without them (client
    /// timeouts and cancellations, execution deadlines, retries elsewhere).
    async fn kill_revoked_operations(&self) -> Result<(), Error>;
}
