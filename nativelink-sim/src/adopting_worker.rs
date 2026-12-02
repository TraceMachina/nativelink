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

//! A stand-in for a worker that keeps its actions running when it loses its
//! scheduler connection, which the production `LocalWorker` does not: it
//! stops them. This one speaks the worker API over the in-process network
//! and nothing more: it names itself once, says what it still runs when it
//! connects, sends a result until it is acknowledged, stops an operation
//! when told, and stops everything when told to disconnect or when no
//! scheduler has adopted it for the window it was given.

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures::StreamExt;
use nativelink_error::{Code, Error, make_err};
use nativelink_proto::build::bazel::remote::execution::v2::platform::Property;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker::Update;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ConnectWorkerRequest, ExecuteAccepted, ExecuteResult, KeepAliveRequest, RunningOperations,
    StartExecute, execute_result,
};
use nativelink_util::action_messages::{ActionStage, OperationId};
use nativelink_util::background_spawn;
use nativelink_worker::running_actions_manager::{RunningAction, RunningActionsManager};
use nativelink_worker::worker_api_client_wrapper::WorkerApiClientTrait;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::actions::SimActionsManager;
use crate::net::{InProcessWorkerClient, Net};
use crate::trace::Event;
use crate::world::WorkerSpec;

/// How a simulated worker that keeps its actions behaves around a lost
/// connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keeps {
    /// How many of the actions it is running survive a lost connection;
    /// the rest it stops on the spot, as a worker that lost them would.
    pub actions: usize,
    /// How long it stays away before it connects again.
    pub away: Duration,
    /// When set, this long after it started the worker connects again
    /// while its connection is still open, and lets go of the old one only
    /// once the new one is up: as a worker that took a live connection for
    /// dead.
    pub overlap_at: Option<Duration>,
    /// After its first connection it reaches a scheduler that does not
    /// adopt, as an older one: it names itself to none and reports nothing,
    /// is told it is not adopted, and stops what it kept.
    pub meets_older_scheduler: bool,
}

impl Keeps {
    /// Keeps everything and reconnects after half a second.
    pub const ALL: Self = Self {
        actions: usize::MAX,
        away: Duration::from_millis(500),
        overlap_at: None,
        meets_older_scheduler: false,
    };
}

impl WorkerSpec {
    /// A worker that keeps its actions running across a lost connection.
    #[must_use]
    pub const fn keeps_actions(mut self, keeps: Keeps) -> Self {
        self.keeps = Some(keeps);
        self
    }
}

/// Starts the worker `name` in the background.
pub(crate) fn spawn(
    name: &str,
    net: &Arc<Net>,
    manager: &Arc<SimActionsManager>,
    spec: &WorkerSpec,
    keeps: Keeps,
    home: Arc<AtomicUsize>,
) -> JoinHandle<Result<(), Error>> {
    let trace = net.trace().clone();
    trace.record(Event::WorkerStarted {
        worker: name.to_string(),
    });
    let worker = name.to_string();
    let run = run(
        name.to_string(),
        net.clone(),
        manager.clone(),
        spec.max_inflight,
        spec.properties.clone(),
        keeps,
        home,
    );
    background_spawn!("sim_adopting_worker", async move {
        let result = run.await;
        trace.record(Event::WorkerStopped { worker });
        result
    })
}

/// How often the worker says it is alive and resends what is unacknowledged.
const KEEPALIVE: Duration = Duration::from_millis(2_500);

/// What the worker holds across connections.
#[derive(Debug, Default)]
struct Held {
    /// Operations it is running.
    running: BTreeSet<String>,
    /// Results the scheduler has not acknowledged, by operation.
    outbox: BTreeMap<String, ExecuteResult>,
    /// Operations it is stopping on its own, which report nothing: the
    /// scheduler requeued them or will.
    stopping: BTreeSet<String>,
}

impl Held {
    /// What the worker reports holding: what it runs, and what it finished
    /// and has not heard is settled. Left out, a finished operation would
    /// be requeued before its result was sent again.
    fn report(&self) -> RunningOperations {
        RunningOperations {
            operation_ids: self
                .running
                .iter()
                .chain(self.outbox.keys())
                .cloned()
                .collect(),
            memory: Vec::new(),
            uploading: Vec::new(),
        }
    }
}

#[derive(Debug)]
struct State {
    held: Mutex<Held>,
    /// Woken when a result lands in the outbox.
    finished: Notify,
}

/// Runs one action to its result, whatever becomes of the connection.
async fn run_action(
    manager: Arc<SimActionsManager>,
    state: Arc<State>,
    worker_id: String,
    start_execute: StartExecute,
) {
    let operation_id = start_execute.operation_id.clone();
    let instance_name = start_execute
        .execute_request
        .as_ref()
        .map(|request| request.instance_name.clone())
        .unwrap_or_default();
    let ran: Result<_, Error> = async {
        let action = manager
            .create_and_add_action(worker_id, start_execute)
            .await?;
        let action = action.prepare_action().await?;
        let action = action.execute().await?;
        let action = action.upload_results().await?;
        let result = action.clone().get_finished_result().await?;
        drop(action.cleanup().await);
        Ok(result)
    }
    .await;
    let aborted = ran.as_ref().is_err_and(|err| err.code == Code::Aborted);
    let result = match ran {
        Ok(result) => {
            execute_result::Result::ExecuteResponse(ActionStage::Completed(result).into())
        }
        Err(err) => execute_result::Result::InternalError(err.into()),
    };
    {
        let mut held = state.held.lock();
        held.running.remove(&operation_id);
        // Stopped by the worker itself. One the scheduler stopped is
        // answered with its error, as the production worker does.
        if held.stopping.remove(&operation_id) && aborted {
            return;
        }
        held.outbox.insert(
            operation_id.clone(),
            ExecuteResult {
                instance_name,
                operation_id,
                result: Some(result),
                resource_usage: None,
            },
        );
    }
    state.finished.notify_one();
}

/// Waits `delay` before the next connection attempt. When the window the
/// scheduler gave ends first, nobody adopted the worker in time: what it
/// runs has been requeued and its results are for nobody, so it stops and
/// forgets them.
async fn stay_away(
    delay: Duration,
    window_ends: &mut Option<Instant>,
    manager: &SimActionsManager,
    state: &State,
) {
    let until = Instant::now() + delay;
    if let Some(ends) = window_ends.filter(|ends| *ends <= until) {
        tokio::time::sleep_until(ends).await;
        stop_everything(manager, state).await;
        *window_ends = None;
    }
    tokio::time::sleep_until(until).await;
}

/// Stops those of `operations` it still runs, on its own account.
async fn stop(manager: &SimActionsManager, state: &State, operations: Vec<String>) {
    let operations: Vec<String> = {
        let mut held = state.held.lock();
        let running: Vec<String> = operations
            .into_iter()
            .filter(|operation_id| held.running.contains(operation_id))
            .collect();
        held.stopping.extend(running.iter().cloned());
        running
    };
    for operation_id in operations {
        drop(
            manager
                .kill_operation(&OperationId::from(operation_id))
                .await,
        );
    }
}

/// Stops everything it runs and forgets its unacknowledged results: they
/// are requeued, or will be, and are for nobody.
async fn stop_everything(manager: &SimActionsManager, state: &State) {
    let running: Vec<String> = {
        let mut held = state.held.lock();
        held.outbox.clear();
        held.running.iter().cloned().collect()
    };
    stop(manager, state, running).await;
}

/// Sends the unacknowledged results this connection has not carried yet;
/// `carried` says which it has.
/// A scheduler that does not adopt acknowledges nothing, so a result sent
/// to it is sent once, as the production worker sends it.
async fn send_new_results(
    client: &mut InProcessWorkerClient,
    state: &State,
    carried: &mut BTreeSet<String>,
    acknowledged: bool,
) -> Result<(), Error> {
    let results: Vec<ExecuteResult> = state
        .held
        .lock()
        .outbox
        .values()
        .filter(|result| !carried.contains(&result.operation_id))
        .cloned()
        .collect();
    for result in results {
        carried.insert(result.operation_id.clone());
        if !acknowledged {
            state.held.lock().outbox.remove(&result.operation_id);
        }
        client.execution_response(result).await?;
    }
    Ok(())
}

/// Sends again the results that were already unacknowledged at the last
/// keepalive (`overdue`) and still are, and notes which are unacknowledged
/// now. One sent since the last keepalive may only be waiting for its
/// answer, and is left alone until the next.
async fn resend_overdue_results(
    client: &mut InProcessWorkerClient,
    state: &State,
    carried: &BTreeSet<String>,
    overdue: &mut BTreeSet<String>,
) -> Result<(), Error> {
    let unacknowledged: Vec<ExecuteResult> = state.held.lock().outbox.values().cloned().collect();
    let was_overdue = core::mem::take(overdue);
    for result in unacknowledged {
        if !carried.contains(&result.operation_id) {
            continue;
        }
        overdue.insert(result.operation_id.clone());
        if was_overdue.contains(&result.operation_id) {
            client.execution_response(result).await?;
        }
    }
    Ok(())
}

/// The worker `name`, taking `max_inflight` actions at a time, until its
/// task is aborted.
async fn run(
    name: String,
    net: Arc<Net>,
    manager: Arc<SimActionsManager>,
    max_inflight: u64,
    properties: Vec<(String, String)>,
    keeps: Keeps,
    home: Arc<AtomicUsize>,
) -> Result<(), Error> {
    // Chosen once, as a process would.
    let worker_id = format!("{name}-keeps");
    let state = Arc::new(State {
        held: Mutex::new(Held::default()),
        finished: Notify::new(),
    });
    // Owned here, not by a connection: dropped only with the worker.
    let mut actions = JoinSet::new();
    // Until when an adopting scheduler may still take what the worker runs.
    let mut window_ends: Option<Instant> = None;
    let mut overlap_at = keeps.overlap_at.map(|after| Instant::now() + after);
    // A connection kept open until the next one is up.
    let mut previous = None;
    let mut connected_before = false;
    loop {
        let older = keeps.meets_older_scheduler && connected_before;
        let connected = async {
            let mut client = InProcessWorkerClient::connect(
                &name,
                net.route(home.load(Ordering::Acquire)),
                &net,
            )?;
            let holds = state.held.lock().report();
            let stream = client
                .connect_worker(ConnectWorkerRequest {
                    properties: properties
                        .iter()
                        .map(|(name, value)| Property {
                            name: name.clone(),
                            value: value.clone(),
                        })
                        .collect(),
                    worker_id_prefix: name.clone(),
                    max_inflight_tasks: max_inflight,
                    admits_when_idle: false,
                    worker_id: if older {
                        String::new()
                    } else {
                        worker_id.clone()
                    },
                    running_operations: (!older).then_some(holds),
                })
                .await
                .map_err(Error::from)?
                .into_inner();
            Ok::<_, Error>((client, stream))
        }
        .await;
        let Ok((mut client, mut stream)) = connected else {
            stay_away(keeps.away, &mut window_ends, &manager, &state).await;
            continue;
        };
        let Some(Ok(first)) = stream.next().await else {
            stay_away(keeps.away, &mut window_ends, &manager, &state).await;
            continue;
        };
        let Some(Update::ConnectionResult(told)) = first.update else {
            return Err(make_err!(
                Code::Internal,
                "Expected a ConnectionResult first"
            ));
        };
        connected_before = true;
        // Not adopted: what it kept runs elsewhere, so it stops it, and it
        // goes on as a worker that stops its actions with its connection.
        if !told.adopts {
            stop_everything(&manager, &state).await;
            window_ends = None;
        }
        drop(previous.take());
        // Results this connection has carried, by operation.
        let mut carried = BTreeSet::new();
        let mut overdue = BTreeSet::new();
        let mut sent = send_new_results(&mut client, &state, &mut carried, told.adopts).await;
        let mut keepalive = tokio::time::interval(KEEPALIVE);
        while sent.is_ok() {
            sent = tokio::select! {
                message = stream.next() => {
                    let Some(Ok(message)) = message else { break };
                    match message.update {
                        Some(Update::StartAction(start_execute)) => {
                            let operation_id = start_execute.operation_id.clone();
                            state.held.lock().running.insert(operation_id.clone());
                            actions.spawn(run_action(
                                manager.clone(),
                                state.clone(),
                                worker_id.clone(),
                                start_execute,
                            ));
                            client.execute_accepted(ExecuteAccepted { operation_id }).await
                        }
                        // No result is wanted for it either.
                        Some(Update::KillOperationRequest(kill)) => {
                            state.held.lock().outbox.remove(&kill.operation_id);
                            manager
                                .kill_operation(&OperationId::from(kill.operation_id))
                                .await
                        }
                        Some(Update::ExecuteResultAccepted(accepted)) => {
                            state.held.lock().outbox.remove(&accepted.operation_id);
                            Ok(())
                        }
                        // Removed from the pool: everything was requeued.
                        Some(Update::Disconnect(())) => {
                            stop_everything(&manager, &state).await;
                            Ok(())
                        }
                        Some(Update::ConnectionResult(_) | Update::KeepAlive(())) | None => Ok(()),
                    }
                }
                () = state.finished.notified() => {
                    send_new_results(&mut client, &state, &mut carried, told.adopts).await
                }
                _ = keepalive.tick() => {
                    let holds = state.held.lock().report();
                    let alive = client
                        .keep_alive(KeepAliveRequest {
                            load: None,
                            running_operations: Some(holds),
                        })
                        .await;
                    match alive {
                        Ok(()) => {
                            resend_overdue_results(&mut client, &state, &carried, &mut overdue)
                                .await
                        }
                        failed => failed,
                    }
                }
                // Reaps finished action tasks; none is ever expected to fail.
                Some(_) = actions.join_next() => Ok(()),
                () = tokio::time::sleep_until(overlap_at.unwrap_or_else(Instant::now)),
                    if overlap_at.is_some() => {
                    overlap_at = None;
                    previous = Some((client, stream));
                    break;
                }
            };
        }
        if previous.is_some() {
            continue;
        }
        if !told.adopts {
            stop_everything(&manager, &state).await;
            stay_away(keeps.away, &mut window_ends, &manager, &state).await;
            continue;
        }
        // The connection is gone. The worker runs on with what survives
        // it, for as long as the scheduler said it would wait.
        let lost: Vec<String> = state
            .held
            .lock()
            .running
            .iter()
            .skip(keeps.actions)
            .cloned()
            .collect();
        stop(&manager, &state, lost).await;
        window_ends = Some(Instant::now() + Duration::from_secs(told.adoption_window_s));
        stay_away(keeps.away, &mut window_ends, &manager, &state).await;
    }
}
