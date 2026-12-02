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

//! The network between the simulated clients and workers and the real
//! servers. A worker connects through `InProcessWorkerClient`, which hands
//! its messages to `WorkerApiServer::inner_connect_worker_for_testing` and
//! turns the server's stream back into the `tonic::Streaming` the worker
//! reads, through a `ChannelBody`. Every message crosses the trace on the
//! way, when it is delivered. A link can be cut (the connection closes) or
//! silenced (it stays open and holds what is sent until it is back, as TCP
//! does across a blip), and a scheduler restart cuts them all. With several
//! scheduler replicas each connection is to one of them, and only that
//! replica going down closes it.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use hyper::body::Frame;
use nativelink_error::{Error, ResultExt, make_err};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_scheduler::Update as SchedulerUpdate;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker::Update as WorkerUpdate;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ConnectWorkerRequest, ExecuteAccepted, ExecuteComplete, ExecuteDeclined, ExecuteResult,
    GoingAwayRequest, KeepAliveRequest, StartExecute, UpdateForScheduler, UpdateForWorker,
    execute_result,
};
use nativelink_service::execution_server::ExecutionServer;
use nativelink_service::worker_api_server::WorkerApiServer;
use nativelink_util::channel_body_for_tests::ChannelBody;
use nativelink_util::common::encode_stream_proto;
use nativelink_util::background_spawn;
use nativelink_worker::worker_api_client_wrapper::WorkerApiClientTrait;
use parking_lot::Mutex;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::codec::Codec;
use tonic::{Response, Status, Streaming};
use tonic_prost::ProstCodec;

use crate::actions::{ActionSource, Plan, Registry, start_execute_digest};
use crate::trace::{Event, Trace};

/// What a worker's link carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Link {
    #[default]
    Up,
    /// Open, but nothing gets through in either direction until the link
    /// is up again; then everything held is delivered in order. A new
    /// connection cannot be made meanwhile.
    Silent,
    /// The worker's `ExecuteAccepted` messages are lost.
    DropAccepts,
    /// The worker's results reach the scheduler twice.
    DuplicateResults,
    /// No connection: the open one closes and new ones are refused.
    Down,
    /// A partition with no reset: nothing gets through, not even the end
    /// of a stream, and new connections are refused. The worker's
    /// transport gives the connection up after `TRANSPORT_GIVES_UP`, as
    /// the production worker's HTTP/2 keepalive does; when the link is
    /// back a connection the scheduler ended meanwhile closes.
    Partitioned,
    /// The partition is over for new connections and for what the scheduler
    /// sends, but one open across it still holds what the worker sent on it,
    /// as TCP does until the worker's retransmit timer fires. The next change
    /// of link delivers that to the scheduler, whatever either end did
    /// meanwhile, and closes it.
    Retransmits,
    /// The scheduler on the far side is older: it names the worker itself
    /// and reads no report of what the worker kept.
    OlderScheduler,
    /// The next `StartExecute` is lost with the connection: it is recorded
    /// as sent, and the connection closes before the worker reads it, as
    /// when a stream breaks while a dispatch is on the wire. Up after.
    LosesNextStart,
}

/// The production worker's HTTP/2 keepalive defaults: a ping every 30 s,
/// given up 20 s later.
pub const TRANSPORT_GIVES_UP: core::time::Duration = core::time::Duration::from_secs(50);

/// Whether `link` holds what a connection carries; `across` is the worker's
/// side of one opened before the link began retransmitting.
const fn holds(link: Link, across: bool) -> bool {
    matches!(link, Link::Silent | Link::Partitioned)
        || (across && matches!(link, Link::Retransmits))
}

#[derive(Debug)]
struct LinkState {
    link: watch::Sender<Link>,
    /// Bumped to close the worker's current connection.
    cuts: watch::Sender<u64>,
}

impl Default for LinkState {
    fn default() -> Self {
        Self {
            link: watch::channel(Link::Up).0,
            cuts: watch::channel(0).0,
        }
    }
}

/// The servers of one scheduler replica.
struct Replica {
    worker_api: Mutex<Option<Arc<WorkerApiServer>>>,
    execution: Mutex<Option<ExecutionServer>>,
    /// Bumped when the replica goes down; every connection to it closes.
    epoch: watch::Sender<u64>,
}

/// The servers a client or worker reaches, one set per scheduler replica,
/// and the state every connection shares.
pub struct Net {
    replicas: Vec<Replica>,
    links: Mutex<HashMap<String, LinkState>>,
    /// The replicas a worker can reach, when a partition confines it.
    reach: Mutex<HashMap<String, Vec<usize>>>,
    /// Scheduler operation id to the scenario's action label.
    actions: Mutex<HashMap<String, String>>,
    /// Scheduler operation id to a stable key, `<action>#<n>` for the
    /// action's `n`th operation, since the ids themselves can be random.
    keys: Mutex<HashMap<String, String>>,
    /// Operations seen per action.
    per_action: Mutex<HashMap<String, u64>>,
    registry: Arc<Registry>,
    trace: Trace,
    /// Set when connections reach a replica as through a Service; see
    /// `route`. Counts the connections picked.
    routed: Option<AtomicU64>,
}

impl core::fmt::Debug for Net {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Net").finish_non_exhaustive()
    }
}

impl Net {
    pub(crate) fn new(
        registry: Arc<Registry>,
        trace: Trace,
        replicas: usize,
        routed_from: Option<u64>,
    ) -> Arc<Self> {
        Arc::new(Self {
            replicas: (0..replicas)
                .map(|_| Replica {
                    worker_api: Mutex::new(None),
                    execution: Mutex::new(None),
                    epoch: watch::channel(0).0,
                })
                .collect(),
            links: Mutex::new(HashMap::new()),
            reach: Mutex::new(HashMap::new()),
            actions: Mutex::new(HashMap::new()),
            keys: Mutex::new(HashMap::new()),
            per_action: Mutex::new(HashMap::new()),
            registry,
            trace,
            routed: routed_from.map(AtomicU64::new),
        })
    }

    /// The replica a new connection reaches: `home`, or, routed, one of
    /// the replicas serving, picked from a fixed sequence so a run repeats.
    pub(crate) fn route(&self, home: usize) -> usize {
        let Some(picked) = &self.routed else {
            return home;
        };
        let serving: Vec<usize> = (0..self.replicas.len())
            .filter(|&replica| self.worker_api(replica).is_some())
            .collect();
        if serving.is_empty() {
            return home;
        }
        // splitmix64 of the connection's number.
        let mut z = picked
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::AcqRel)
            .wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        serving[usize::try_from(z % serving.len() as u64).unwrap_or(0)]
    }

    pub const fn trace(&self) -> &Trace {
        &self.trace
    }

    pub(crate) fn serve(
        &self,
        replica: usize,
        worker_api: Arc<WorkerApiServer>,
        execution: ExecutionServer,
    ) {
        *self.replicas[replica].worker_api.lock() = Some(worker_api);
        *self.replicas[replica].execution.lock() = Some(execution);
    }

    /// Takes the replica's servers away and closes every connection to
    /// them.
    pub(crate) fn unserve(&self, replica: usize) {
        self.replicas[replica].worker_api.lock().take();
        self.replicas[replica].execution.lock().take();
        self.replicas[replica]
            .epoch
            .send_modify(|epoch| *epoch += 1);
    }

    pub(crate) fn execution(&self, replica: usize) -> Option<ExecutionServer> {
        self.replicas[replica].execution.lock().clone()
    }

    pub(crate) fn epoch(&self, replica: usize) -> watch::Receiver<u64> {
        self.replicas[replica].epoch.subscribe()
    }

    fn worker_api(&self, replica: usize) -> Option<Arc<WorkerApiServer>> {
        self.replicas[replica].worker_api.lock().clone()
    }

    pub(crate) fn set_link(&self, worker: &str, link: Link) {
        self.links
            .lock()
            .entry(worker.to_string())
            .or_default()
            .link
            .send_replace(link);
    }

    fn link(&self, worker: &str) -> Link {
        self.links
            .lock()
            .get(worker)
            .map(|l| *l.link.borrow())
            .unwrap_or_default()
    }

    fn links(&self, worker: &str) -> watch::Receiver<Link> {
        self.links
            .lock()
            .entry(worker.to_string())
            .or_default()
            .link
            .subscribe()
    }

    /// Confines `worker` to `replicas`, or lets it reach every one again.
    pub(crate) fn confine(&self, worker: &str, replicas: Option<Vec<usize>>) {
        let mut reach = self.reach.lock();
        match replicas {
            Some(replicas) => reach.insert(worker.to_string(), replicas),
            None => reach.remove(worker),
        };
    }

    fn reaches(&self, worker: &str, replica: usize) -> bool {
        self.reach
            .lock()
            .get(worker)
            .is_none_or(|replicas| replicas.contains(&replica))
    }

    pub(crate) fn cut(&self, worker: &str) {
        self.links
            .lock()
            .entry(worker.to_string())
            .or_default()
            .cuts
            .send_modify(|cuts| *cuts += 1);
    }

    fn cuts(&self, worker: &str) -> watch::Receiver<u64> {
        self.links
            .lock()
            .entry(worker.to_string())
            .or_default()
            .cuts
            .subscribe()
    }

    /// The stable key of a scheduler operation id for `action`, minted on
    /// first sight.
    pub(crate) fn key_of(&self, operation_id: &str, action: &str) -> String {
        self.keys
            .lock()
            .entry(operation_id.to_string())
            .or_insert_with(|| {
                let mut per_action = self.per_action.lock();
                let n = per_action.entry(action.to_string()).or_default();
                *n += 1;
                format!("{action}#{n}")
            })
            .clone()
    }

    fn action_of(&self, operation_id: &str) -> String {
        self.actions
            .lock()
            .get(operation_id)
            .cloned()
            .unwrap_or_else(|| format!("?{operation_id}"))
    }

    /// Records a message from the scheduler to `worker`.
    fn on_update_for_worker(&self, worker: &str, update: &UpdateForWorker) {
        match &update.update {
            Some(WorkerUpdate::ConnectionResult(result)) => {
                self.trace.record(Event::WorkerConnected {
                    worker: worker.to_string(),
                    dispatch_ack: result.dispatch_ack,
                });
            }
            Some(WorkerUpdate::StartAction(start_execute)) => {
                let action = start_execute_digest(start_execute)
                    .and_then(|digest| self.registry.label(&digest))
                    .unwrap_or_else(|| "?".to_string());
                self.actions
                    .lock()
                    .insert(start_execute.operation_id.clone(), action.clone());
                let key = self.key_of(&start_execute.operation_id, &action);
                self.trace.record(Event::Dispatch {
                    worker: worker.to_string(),
                    action,
                    key,
                });
            }
            Some(WorkerUpdate::KillOperationRequest(kill)) => {
                self.trace.record(Event::Kill {
                    worker: worker.to_string(),
                    action: self.action_of(&kill.operation_id),
                });
            }
            Some(
                WorkerUpdate::KeepAlive(())
                | WorkerUpdate::Disconnect(())
                | WorkerUpdate::ExecuteResultAccepted(_),
            )
            | None => {}
        }
    }

    fn on_update_for_scheduler(&self, worker: &str, update: &SchedulerUpdate) {
        let worker = worker.to_string();
        let event = match update {
            SchedulerUpdate::ExecuteAccepted(accepted) => Event::Accept {
                worker,
                action: self.action_of(&accepted.operation_id),
            },
            SchedulerUpdate::ExecuteDeclined(declined) => Event::Decline {
                worker,
                action: self.action_of(&declined.operation_id),
            },
            SchedulerUpdate::ExecuteComplete(complete) => Event::Complete {
                worker,
                action: self.action_of(&complete.operation_id),
            },
            SchedulerUpdate::ExecuteResult(result) => Event::Result {
                worker,
                action: self.action_of(&result.operation_id),
                ok: matches!(
                    result.result,
                    Some(execute_result::Result::ExecuteResponse(_))
                ),
            },
            SchedulerUpdate::ConnectWorkerRequest(_)
            | SchedulerUpdate::KeepAliveRequest(_)
            | SchedulerUpdate::GoingAwayRequest(_) => return,
        };
        self.trace.record(event);
    }
}

impl ActionSource for Net {
    fn plan(&self, start_execute: &StartExecute) -> Result<Plan, Error> {
        let digest = start_execute_digest(start_execute)
            .err_tip(|| "StartExecute without an action digest")?;
        let entry = self
            .registry
            .lookup(&digest)
            .err_tip(|| format!("No simulated action for {digest}"))?;
        let attempt = entry.attempts.fetch_add(1, Ordering::AcqRel) as usize;
        let label = entry.action.label();
        Ok(Plan {
            key: self.key_of(&start_execute.operation_id, &label),
            action: label,
            prepare: entry.action.prepare,
            run_for: entry.action.run,
            upload: entry.action.upload,
            run: entry.action.attempts[attempt.min(entry.action.attempts.len() - 1)],
        })
    }

    fn record(&self, event: Event) {
        self.trace.record(event);
    }
}

/// The worker's end of one connection: where its messages go, and what a
/// silent link holds back.
#[derive(Debug, Default)]
struct OutboxState {
    tx: Option<mpsc::UnboundedSender<Result<UpdateForScheduler, Status>>>,
    held: Vec<SchedulerUpdate>,
    across: bool,
}

type Outbox = Arc<Mutex<OutboxState>>;

/// Delivers `update` from `worker` to the scheduler, as many times as the
/// link says.
fn deliver_up(
    net: &Net,
    worker: &str,
    tx: &mpsc::UnboundedSender<Result<UpdateForScheduler, Status>>,
    update: SchedulerUpdate,
) -> Result<(), ()> {
    let copies = match (net.link(worker), &update) {
        (Link::DropAccepts, SchedulerUpdate::ExecuteAccepted(_)) => 0,
        (Link::DuplicateResults, SchedulerUpdate::ExecuteResult(_)) => 2,
        _ => 1,
    };
    // A copy the network made is not the worker's doing: the trace
    // records what the worker sent.
    if copies > 0 {
        net.on_update_for_scheduler(worker, &update);
    }
    let mut update = Some(update);
    for copy in 1..=copies {
        let message = if copy == copies {
            update.take()
        } else {
            update.clone()
        };
        tx.send(Ok(UpdateForScheduler { update: message }))
            .map_err(drop)?;
    }
    Ok(())
}

/// `WorkerApiClientTrait` over the in-process `Net`.
#[derive(Clone, Debug)]
pub struct InProcessWorkerClient {
    worker: String,
    /// The replica this connection is to.
    replica: usize,
    net: Arc<Net>,
    outbox: Outbox,
}

impl InProcessWorkerClient {
    pub(crate) fn connect(worker: &str, replica: usize, net: &Arc<Net>) -> Result<Self, Error> {
        if net.worker_api(replica).is_none() {
            return Err(make_err!(
                nativelink_error::Code::Unavailable,
                "No scheduler is serving"
            ));
        }
        Ok(Self {
            worker: worker.to_string(),
            replica,
            net: net.clone(),
            outbox: Arc::new(Mutex::new(OutboxState::default())),
        })
    }

    async fn send(&self, update: SchedulerUpdate) -> Result<(), Error> {
        let disconnected = || {
            make_err!(
                nativelink_error::Code::Unavailable,
                "worker update with disconnected channel"
            )
        };
        let tx = {
            let mut outbox = self.outbox.lock();
            let tx = outbox.tx.clone().ok_or_else(disconnected)?;
            if holds(self.net.link(&self.worker), outbox.across) {
                outbox.held.push(update);
                return Ok(());
            }
            tx
        };
        deliver_up(&self.net, &self.worker, &tx, update).map_err(|()| {
            self.outbox.lock().tx.take();
            disconnected()
        })
    }
}

impl WorkerApiClientTrait for InProcessWorkerClient {
    async fn connect_worker(
        &mut self,
        mut request: ConnectWorkerRequest,
    ) -> Result<Response<Streaming<UpdateForWorker>>, Status> {
        // A link that carries nothing carries no new connection either.
        if self.net.link(&self.worker) == Link::Silent {
            return Err(Status::unavailable("The worker's link carries nothing"));
        }
        if !self.net.reaches(&self.worker, self.replica) {
            return Err(Status::unavailable(
                "A partition keeps the worker from that replica",
            ));
        }
        match self.net.link(&self.worker) {
            Link::Down | Link::Partitioned => {
                return Err(Status::unavailable("The worker's link is down"));
            }
            Link::OlderScheduler => {
                request.worker_id = String::new();
                request.running_operations = None;
            }
            _ => {}
        }
        let server = self
            .net
            .worker_api(self.replica)
            .ok_or_else(|| Status::unavailable("No scheduler is serving"))?;
        let mut epoch = self.net.epoch(self.replica);
        let start_epoch = *epoch.borrow_and_update();
        let mut cuts = self.net.cuts(&self.worker);
        let start_cuts = *cuts.borrow_and_update();

        let running = request
            .running_operations
            .iter()
            .flat_map(|running| &running.operation_ids)
            .map(|operation_id| self.net.action_of(operation_id))
            .collect();
        self.net.trace.record(Event::WorkerConnecting {
            worker: self.worker.clone(),
            running,
        });
        let across = self.net.link(&self.worker) != Link::Retransmits;
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Ok(UpdateForScheduler {
            update: Some(SchedulerUpdate::ConnectWorkerRequest(request)),
        }))
        .map_err(|_| Status::internal("Could not queue ConnectWorkerRequest"))?;
        *self.outbox.lock() = OutboxState {
            tx: Some(tx.clone()),
            held: Vec::new(),
            across,
        };

        let mut from_server = server
            .inner_connect_worker_for_testing(UnboundedReceiverStream::new(rx))
            .await
            .map_err(Status::from)?
            .into_inner();

        let (frames, body) = ChannelBody::new();
        let net = self.net.clone();
        let worker = self.worker.clone();
        let outbox = self.outbox.clone();
        let mut links = self.net.links(&self.worker);
        // The connection lives in this task: it ends when the server's stream
        // ends, the link is cut or the scheduler goes down, and closing it
        // closes both directions.
        drop(background_spawn!("sim_worker_link", async move {
            let deliver_down = async |update: UpdateForWorker| -> bool {
                net.on_update_for_worker(&worker, &update);
                let Ok(bytes) = encode_stream_proto(&update) else {
                    return false;
                };
                frames.send(Frame::data(bytes)).await.is_ok()
            };
            let mut held_down: Vec<UpdateForWorker> = Vec::new();
            // The scheduler ended the stream while the link was partitioned.
            let mut server_ended = false;
            let mut retransmitting = false;
            let mut gives_up_at = (net.link(&worker) == Link::Partitioned)
                .then(|| tokio::time::Instant::now() + TRANSPORT_GIVES_UP);
            loop {
                tokio::select! {
                    update = from_server.next(), if !server_ended => {
                        let link = net.link(&worker);
                        // Until the change of link is seen, a connection
                        // open across it is still partitioned.
                        let partitioned = link == Link::Partitioned
                            || (across && !retransmitting && link == Link::Retransmits);
                        let Some(Ok(update)) = update else {
                            if partitioned || retransmitting {
                                server_ended = true;
                                continue;
                            }
                            break;
                        };
                        if net.link(&worker) == Link::LosesNextStart
                            && matches!(update.update, Some(WorkerUpdate::StartAction(_)))
                        {
                            net.on_update_for_worker(&worker, &update);
                            net.set_link(&worker, Link::Up);
                            break;
                        }
                        if partitioned || holds(link, false) {
                            held_down.push(update);
                            continue;
                        }
                        // A worker gone from the old connection leaves what
                        // it sent there to be delivered.
                        if !deliver_down(update).await && !retransmitting {
                            break;
                        }
                    }
                    () = async {
                        match gives_up_at {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => core::future::pending().await,
                        }
                    } => break,
                    changed = links.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let link = *links.borrow_and_update();
                        if retransmitting {
                            let held_up = core::mem::take(&mut outbox.lock().held);
                            for update in held_up {
                                if deliver_up(&net, &worker, &tx, update).is_err() {
                                    break;
                                }
                            }
                            break;
                        }
                        if across && link == Link::Retransmits {
                            retransmitting = true;
                            for update in held_down.drain(..) {
                                if !deliver_down(update).await {
                                    break;
                                }
                            }
                            continue;
                        }
                        if link == Link::Partitioned {
                            gives_up_at.get_or_insert_with(|| {
                                tokio::time::Instant::now() + TRANSPORT_GIVES_UP
                            });
                            continue;
                        }
                        gives_up_at = None;
                        if link == Link::Down || server_ended {
                            break;
                        }
                        if link == Link::Silent {
                            continue;
                        }
                        // Back up: what was held goes through, in order.
                        let mut delivered = true;
                        for update in held_down.drain(..) {
                            if !deliver_down(update).await {
                                delivered = false;
                                break;
                            }
                        }
                        let held_up = core::mem::take(&mut outbox.lock().held);
                        for update in held_up {
                            if deliver_up(&net, &worker, &tx, update).is_err() {
                                delivered = false;
                                break;
                            }
                        }
                        if !delivered {
                            break;
                        }
                    }
                    changed = epoch.changed() => {
                        if changed.is_err() || *epoch.borrow() != start_epoch {
                            break;
                        }
                    }
                    changed = cuts.changed() => {
                        if changed.is_err() || *cuts.borrow() != start_cuts {
                            break;
                        }
                    }
                }
            }
            *outbox.lock() = OutboxState::default();
            drop(tx);
            net.trace().record(Event::WorkerDisconnected { worker });
        }));

        let mut codec = ProstCodec::<UpdateForWorker, UpdateForWorker>::default();
        Ok(Response::new(Streaming::new_request(
            codec.decoder(),
            body,
            None,
            None,
        )))
    }

    async fn keep_alive(&mut self, request: KeepAliveRequest) -> Result<(), Error> {
        self.send(SchedulerUpdate::KeepAliveRequest(request)).await
    }

    async fn going_away(&mut self, request: GoingAwayRequest) -> Result<(), Error> {
        self.send(SchedulerUpdate::GoingAwayRequest(request)).await
    }

    async fn execution_response(&mut self, request: ExecuteResult) -> Result<(), Error> {
        self.send(SchedulerUpdate::ExecuteResult(request)).await
    }

    async fn execute_accepted(&mut self, request: ExecuteAccepted) -> Result<(), Error> {
        self.send(SchedulerUpdate::ExecuteAccepted(request)).await
    }

    async fn execute_declined(&mut self, request: ExecuteDeclined) -> Result<(), Error> {
        self.send(SchedulerUpdate::ExecuteDeclined(request)).await
    }

    async fn execution_complete(&mut self, request: ExecuteComplete) -> Result<(), Error> {
        self.send(SchedulerUpdate::ExecuteComplete(request)).await
    }
}
