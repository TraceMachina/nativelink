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

use core::hash::BuildHasher;
use core::pin::Pin;
use core::str;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use core::time::Duration;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::env;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use futures::future::{self, BoxFuture, Either};
use futures::stream::{FusedStream, FuturesUnordered};
use futures::{Future, FutureExt, StreamExt, TryFutureExt, select};
use nativelink_config::cas_server::{
    DiskEnforcement, EnvironmentSource, LocalWorkerConfig, MemoryEnforcement,
    ResourceEnforcementConfig, WorkerProperty,
};
use nativelink_error::{Code, Error, ErrorContext, ResultExt, make_err, make_input_err};
use nativelink_metric::{MetricsComponent, RootMetricsComponent};
use nativelink_proto::build::bazel::remote::execution::v2::platform::Property;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker::Update;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::worker_api_client::WorkerApiClient;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, ConnectWorkerRequest, ExecuteAccepted, ExecuteComplete, ExecuteDeclined,
    ExecuteResult, GoingAwayRequest, KeepAliveRequest, OperationMemory, RunningOperations,
    StartExecute, UpdateForWorker, WorkerLoad, execute_declined, execute_result,
};
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId};
use nativelink_util::common::{DigestInfo, fs};
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::health_utils::{HealthStatus, HealthStatusIndicator};
use nativelink_util::metrics_utils::{AsyncCounterWrapper, CounterWithTime};
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::store_trait::Store;
use nativelink_util::{background_spawn, spawn_blocking, tls_utils};
use opentelemetry::context::{Context, FutureExt as _};
use tokio::sync::broadcast;
use tokio::{process, time};
use tonic::{Status, Streaming, async_trait};
use tracing::{Instrument, Level, debug, error, event, info, info_span, instrument, trace, warn};

use crate::capacity::FreeMemory;
use crate::held::Held;
use crate::liveness::{FreeMemoryFn, LivenessRuntime};
use crate::running_actions_manager::{
    DEFAULT_INPUT_DOWNLOADS, DEFAULT_MAX_CAPTURED_OUTPUT_BYTES, ExecutionConfiguration,
    MISSING_INPUT_ERROR_TIP, Metrics as RunningActionManagerMetrics, ResourceEnforcement,
    RunningAction, RunningActionsManager, RunningActionsManagerArgs, RunningActionsManagerImpl,
    with_phases,
};
use crate::worker_api_client_wrapper::{WorkerApiClientTrait, WorkerApiClientWrapper};
use crate::worker_utils::make_connect_worker_request;

/// Amount of time to wait if we have actions in transit before we try to
/// consider an error to have occurred.
const ACTIONS_IN_TRANSIT_TIMEOUT_S: f32 = 10.;

/// Increments `actions_in_transit` on creation and decrements it on drop, so
/// the count stays accurate even when the owning action future is aborted by
/// a disconnect. A stranded count makes the disconnect handler conclude the
/// in-transit actions never drained, turning every disconnect-with-work into
/// a fatal error instead of a reconnect.
struct ActionsInTransitGuard {
    actions_in_transit: Arc<AtomicU64>,
}

impl ActionsInTransitGuard {
    fn new(actions_in_transit: Arc<AtomicU64>) -> Self {
        actions_in_transit.fetch_add(1, Ordering::Release);
        Self { actions_in_transit }
    }
}

impl Drop for ActionsInTransitGuard {
    fn drop(&mut self) {
        self.actions_in_transit.fetch_sub(1, Ordering::Release);
    }
}

/// If we lose connection to the worker api server we will wait this many seconds
/// before trying to connect, doubling on every failed attempt up to
/// `CONNECTION_RETRY_MAX_DELAY_S`, with jitter so a fleet that lost its
/// scheduler together does not redial together.
const CONNECTION_RETRY_DELAY_S: f32 = 0.5;
const CONNECTION_RETRY_MAX_DELAY_S: f32 = 30.0;
/// The most a worker that keeps actions for a scheduler to adopt waits
/// between attempts, so it reconnects well inside the adoption window.
const KEPT_RETRY_MAX_DELAY: Duration = Duration::from_secs(5);
/// The longest adoption window, and silence, a scheduler's answer is taken
/// at: a larger figure is a scheduler's mistake, not a reason to hold slots
/// for hours or overflow a deadline.
const MAX_ADOPTION_WINDOW: Duration = Duration::from_mins(10);
const MAX_SILENCE_TIMEOUT: Duration = Duration::from_mins(10);

/// Delay before the `attempt`th consecutive reconnect (0 = first retry),
/// between half and one and a half times the exponential figure. `jitter`
/// is taken modulo 1000.
fn reconnect_delay(attempt: u32, jitter: u32) -> Duration {
    let exponent = i32::try_from(attempt.min(16)).unwrap_or(16);
    let base = (CONNECTION_RETRY_DELAY_S * 2f32.powi(exponent)).min(CONNECTION_RETRY_MAX_DELAY_S);
    let jitter = 0.5 + (jitter % 1_000) as f32 / 1_000.0;
    Duration::from_secs_f32(base * jitter)
}

/// The metadata a scheduler that does not lead (a standby) answers with.
const NOT_LEADER_KEY: &str = "nativelink-not-leader";
/// What the worker adds to an error that carried it, for the reconnect.
const NOT_LEADER_TIP: &str = "The scheduler does not lead; trying another connection";
/// How many times in a row a not-leader answer is retried at once before
/// a backoff step: behind a Service the next connection may reach the
/// leader.
const NOT_LEADER_RETRIES: u32 = 8;

/// `status` as an error, marked when it is a not-leader answer: that is
/// told by its metadata key alone.
fn from_status(status: Status, tip: &'static str) -> Error {
    let not_leader = status.metadata().get(NOT_LEADER_KEY).is_some();
    let err = Error::from(status).append(tip);
    if not_leader {
        err.append(NOT_LEADER_TIP)
    } else {
        err
    }
}

fn is_not_leader(err: &Error) -> bool {
    err.messages.iter().any(|message| message == NOT_LEADER_TIP)
}

/// How often an unacknowledged result is sent again on one connection, and
/// the most keepalive ticks between two sends. It is dropped only once it
/// has also gone unacknowledged for `RESEND_MIN_AGE` since it first went
/// out.
const RESEND_LIMIT: u32 = 8;
const RESEND_MAX_WAIT_TICKS: u32 = 32;
const RESEND_MIN_AGE: Duration = Duration::from_mins(5);

/// One carried result's resends on its connection: the ticks left before
/// the next, and how many went out.
#[derive(Debug, Default)]
struct Resends {
    wait: u32,
    sent: u32,
}

/// Gives up everything `held` holds: forgets it, so a result that still
/// comes is dropped; stops the actions' processes while their tasks still
/// own them, so the kill reaches each process group; then ends the tasks.
async fn give_up<U: RunningActionsManager>(held: &Held, manager: &U) -> (usize, usize) {
    let given_up = held.forget();
    manager.kill_all().await;
    held.abort();
    given_up
}

/// The reconnect jitter's default source: the wall clock's nanoseconds.
fn wall_clock_jitter() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos())
}

type JitterFn = Box<dyn Fn() -> u32 + Send + Sync>;

/// Default endpoint timeout. If this value gets modified the documentation in
/// `cas_server.rs` must also be updated.
const DEFAULT_ENDPOINT_TIMEOUT_S: f32 = 5.;

/// Keepalive defaults for the scheduler connection, the same as a store's
/// gRPC endpoint (`tls_utils::endpoint`).
const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const DEFAULT_HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const DEFAULT_HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// A configured number of seconds, or the default when unset (0).
const fn seconds_or(configured: u64, default: Duration) -> Duration {
    if configured > 0 {
        Duration::from_secs(configured)
    } else {
        default
    }
}

/// Sends `GoingAway` within `deadline`. Logged rather than fatal: the stream
/// close that follows is what removes the worker, this only says why.
async fn send_going_away<T: WorkerApiClientTrait>(
    grpc_client: &mut T,
    drain: bool,
    deadline: Duration,
) -> Result<(), Error> {
    match time::timeout(deadline, grpc_client.going_away(GoingAwayRequest { drain })).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            error!(?e, drain, "Failed to send GoingAwayRequest");
            Err(e.append("Failed to send GoingAwayRequest"))
        }
        Err(_) => {
            error!(
                drain,
                deadline_s = deadline.as_secs_f32(),
                "GoingAwayRequest did not complete; the scheduler connection is stalled"
            );
            Err(make_err!(
                Code::DeadlineExceeded,
                "GoingAwayRequest did not complete within {}s",
                deadline.as_secs_f32()
            ))
        }
    }
}

/// Default maximum amount of time a task is allowed to run for.
/// If this value gets modified the documentation in `cas_server.rs` must also be updated.
const DEFAULT_MAX_ACTION_TIMEOUT: Duration = Duration::from_mins(20);
const DEFAULT_MAX_UPLOAD_TIMEOUT: Duration = Duration::from_mins(10);
/// Default for `max_download_timeout_s`: an input fetch is quick or wedged.
const DEFAULT_MAX_DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(10);
const DEFAULT_MAX_CLEANUP_WAIT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_CLEANUP_BACKOFF: Duration = Duration::from_millis(500);
/// If this value gets modified the documentation in `cas_server.rs` must also be updated.
const DEFAULT_PRECONDITION_TIMEOUT: Duration = Duration::from_secs(30);
/// If this value gets modified the documentation in `cas_server.rs` must also be updated.
const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(5);
/// How often the work directory is swept for action directories no running
/// action owns. If this value gets modified the documentation in
/// `cas_server.rs` must also be updated.
const ORPHAN_SWEEP_INTERVAL: Duration = Duration::from_mins(5);

struct FinishedActionResult {
    action_result: ActionResult,
    resource_usage: Option<ActionResourceUsage>,
    do_not_cache: bool,
}

/// The slot an operation takes from its dispatch. It is given back with the
/// action's result, or with none if the action never ran to one: its
/// acknowledgement failed, the connection carrying it was lost before it
/// started, or its task ended early.
struct Slot {
    held: Weak<Held>,
    operation_id: String,
    finished: bool,
}

impl Slot {
    fn new(held: &Arc<Held>, operation_id: &str) -> Self {
        Self {
            held: Arc::downgrade(held),
            operation_id: operation_id.to_string(),
            finished: false,
        }
    }

    fn finish(mut self, result: Option<ExecuteResult>) {
        self.finished = true;
        if let Some(held) = self.held.upgrade() {
            held.finished(&self.operation_id, result);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if !self.finished
            && let Some(held) = self.held.upgrade()
        {
            held.finished(&self.operation_id, None);
        }
    }
}

struct LocalWorkerImpl<'a, T: WorkerApiClientTrait + 'static, U: RunningActionsManager> {
    config: &'a LocalWorkerConfig,
    // According to the tonic documentation it is a cheap operation to clone this.
    grpc_client: T,
    worker_id: String,
    running_actions_manager: Arc<U>,
    // Number of actions that have been received in `Update::StartAction`, but
    // not yet processed by running_actions_manager's spawn. This number should
    // always be zero if there are no actions running and no actions being waited
    // on by the scheduler.
    actions_in_transit: Arc<AtomicU64>,
    /// The scheduler said it understands `ExecuteAccepted` and
    /// `ExecuteDeclined`. Without it the worker runs whatever it is sent,
    /// as every earlier release did.
    dispatch_ack: bool,
    /// The scheduler acknowledges each result (it took the worker's own
    /// name): a result is held until it does. Otherwise it is settled once
    /// sent, as every earlier release did.
    acknowledges: bool,
    /// Hearing nothing for this long, the connection is taken for lost.
    silence_timeout: Option<Duration>,
    memory: MemoryAdmission,
    /// What the worker holds across connections.
    held: Arc<Held>,
    /// Where the keepalive runs, apart from the actions.
    liveness: LivenessRuntime,
    metrics: Arc<Metrics>,
}

/// How a wait while disconnected ended.
enum Away<T> {
    Done(T),
    /// The adoption window ended first, and what was kept is stopped.
    WindowEnded,
    /// A shutdown came first, and what was kept is stopped.
    ShutDown,
}

/// What a scheduler answered a registration with.
struct Registered {
    /// The id it knows the worker by.
    worker_id: String,
    dispatch_ack: bool,
    acknowledges: bool,
    /// How long it holds what the worker runs when the connection is lost,
    /// when it adopts the worker; `None` when it requeues at once.
    adoption_window: Option<Duration>,
    /// How long the worker may hear nothing before it takes the connection
    /// for lost; `None` from a scheduler that sends no keepalive.
    silence_timeout: Option<Duration>,
    memory: MemoryAdmission,
}

/// What local admission needs: the limit on actions in flight, and what it
/// takes to refuse one for load.
struct MemoryAdmission {
    /// The most actions this worker holds at once, as it registered:
    /// configured, or derived from what it advertises. Never zero.
    max_inflight_tasks: u64,
    /// The platform property the scheduler reads an action's memory
    /// reservation from, as it told us on connection; empty when it does
    /// not veto on memory. Read from the same property, a refusal for load
    /// here agrees with what the scheduler would have vetoed.
    property: String,
    /// Whether this worker admits any action while it holds nothing else,
    /// decided once at registration and sent to the scheduler then, so the
    /// two never disagree.
    admits_when_idle: bool,
    /// The worker's free memory as last read, off this runtime.
    free: Arc<FreeMemory>,
}

/// Why this worker will not run an action it was just sent.
enum Refusal {
    AtCapacity { in_flight: u64, max: u64 },
    Load { needed_kb: u64, free_kb: u64 },
    ShuttingDown,
}

impl Refusal {
    fn into_declined(self, operation_id: String) -> ExecuteDeclined {
        let (reason, detail, needed_kb, free_kb) = match self {
            Self::AtCapacity { in_flight, max } => (
                execute_declined::Reason::AtCapacity,
                format!("{in_flight} of {max} in flight"),
                0,
                0,
            ),
            Self::Load { needed_kb, free_kb } => (
                execute_declined::Reason::Load,
                format!("needs {needed_kb} KiB, {free_kb} KiB free"),
                needed_kb,
                free_kb,
            ),
            Self::ShuttingDown => (
                execute_declined::Reason::ShuttingDown,
                "worker shutting down".to_string(),
                0,
                0,
            ),
        };
        ExecuteDeclined {
            operation_id,
            reason: reason as i32,
            detail,
            needed_kb,
            free_kb,
        }
    }
}

/// The memory reservation an action carries under `property`, in KiB, if
/// it declares one. An empty property name is a scheduler that does not
/// veto on memory, so nothing is ever read.
fn memory_reservation_kb(start_execute: &StartExecute, property: &str) -> Option<u64> {
    if property.is_empty() {
        return None;
    }
    start_execute
        .platform
        .as_ref()?
        .properties
        .iter()
        .find(|p| p.name == property)
        .and_then(|p| p.value.parse::<u64>().ok())
        .filter(|kb| *kb > 0)
}

pub async fn preconditions_met<H: BuildHasher + Sync>(
    precondition_script: Option<String>,
    extra_envs: &HashMap<String, String, H>,
    timeout: Duration,
) -> Result<(), Error> {
    let Some(precondition_script) = &precondition_script else {
        // No script means we are always ok to proceed.
        return Ok(());
    };
    // TODO: Might want to pass some information about the command to the
    //       script, but at this point it's not even been downloaded yet,
    //       so that's not currently possible.  Perhaps we'll move this in
    //       future to pass useful information through?  Or perhaps we'll
    //       have a pre-condition and a pre-execute script instead, although
    //       arguably entrypoint already gives us that.

    let maybe_split_cmd = shlex::split(precondition_script);
    let (command, args) = match &maybe_split_cmd {
        Some(split_cmd) => (&split_cmd[0], &split_cmd[1..]),
        None => {
            return Err(make_input_err!(
                "Could not parse the value of precondition_script: '{}'",
                precondition_script,
            ));
        }
    };

    let mut precondition_command = process::Command::new(command);
    precondition_command
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .envs(extra_envs);
    // The fork runs on the blocking pool, like an action's.
    let precondition_process = crate::blocking::off_runtime("precondition_spawn", move || {
        crate::blocking::enter();
        precondition_command.spawn()
    })
    .await?
    .err_tip(|| format!("Could not execute precondition command {precondition_script:?}"))?;
    let _owned = crate::reaper::OwnedChild::new(precondition_process.id());
    // Bounded: a script that hangs held the action forever, and
    // `kill_on_drop` ends the script when the timeout drops it.
    let output = match time::timeout(timeout, precondition_process.wait_with_output()).await {
        Ok(output) => output?,
        Err(_) => {
            return Err(make_err!(
                Code::ResourceExhausted,
                "Preconditions script {precondition_script:?} did not finish within {} ms",
                timeout.as_millis()
            ));
        }
    };
    let stdout = str::from_utf8(&output.stdout).unwrap_or("");
    trace!(status = %output.status, %stdout, "Preconditions script returned");
    if output.status.code() == Some(0) {
        Ok(())
    } else {
        Err(make_err!(
            Code::ResourceExhausted,
            "Preconditions script returned status {} - {}",
            output.status,
            stdout
        ))
    }
}

impl<'a, T: WorkerApiClientTrait + 'static, U: RunningActionsManager> LocalWorkerImpl<'a, T, U> {
    fn new(
        config: &'a LocalWorkerConfig,
        grpc_client: T,
        registered: Registered,
        held: Arc<Held>,
        liveness: LivenessRuntime,
        running_actions_manager: Arc<U>,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self {
            config,
            grpc_client,
            worker_id: registered.worker_id,
            dispatch_ack: registered.dispatch_ack,
            acknowledges: registered.acknowledges,
            silence_timeout: registered.silence_timeout,
            memory: registered.memory,
            held,
            liveness,
            running_actions_manager,
            // Number of actions that have been received in `Update::StartAction`, but
            // not yet processed by running_actions_manager's spawn. This number should
            // always be zero if there are no actions running and no actions being waited
            // on by the scheduler.
            actions_in_transit: Arc::new(AtomicU64::new(0)),
            metrics,
        }
    }

    /// Local admission: the worker's own word on whether it can take this
    /// action now. The scheduler's ledger says what it believes the worker
    /// has; this is what the worker has.
    fn admission(&self, start_execute: &StartExecute, in_flight: u64) -> Option<Refusal> {
        let max = self.memory.max_inflight_tasks;
        if in_flight >= max {
            return Some(Refusal::AtCapacity { in_flight, max });
        }
        let needed_kb = memory_reservation_kb(start_execute, &self.memory.property)?;
        // With nothing else in flight under a cgroup limit, waiting frees
        // nothing: what the worker reads free now is the most it will ever
        // read, since its own process, its hot page cache and the kernel
        // always count as used. Declining here would have the scheduler
        // wait for a figure that never comes (the whole-worker escalation
        // step asks for more than any worker reports free), so the action
        // runs, and if it truly does not fit, the memory kill escalates or
        // fails it. Without a limit, free memory is the host's, which other
        // processes can give back, so waiting can help and the check stands.
        if in_flight == 0 && self.memory.admits_when_idle {
            return None;
        }
        if let Some(free_kb) = self.memory.free.get()
            && free_kb < needed_kb
        {
            return Some(Refusal::Load { needed_kb, free_kb });
        }
        None
    }

    /// Tells the scheduler the action is refused; only meaningful when it
    /// understands the message.
    /// The one message bounded by the endpoint timeout: `GoingAway` at
    /// shutdown, so a stalled connection cannot hold a pod past its
    /// termination grace. Everything else the worker sends rides on the
    /// `ConnectWorker` stream unbounded, and the scheduler's liveness
    /// timeout is the clock that evicts a worker it cannot hear.
    fn going_away_deadline(&self) -> Duration {
        Duration::from_secs_f32(
            self.config
                .worker_api_endpoint
                .timeout
                .unwrap_or(DEFAULT_ENDPOINT_TIMEOUT_S),
        )
    }

    /// A message to the scheduler the run loop does not wait for inline:
    /// it rides in the loop's future set, so the loop keeps reading its
    /// stream while the message waits its turn on the one-slot channel
    /// feeding the `ConnectWorker` stream. No deadline on it: a message
    /// waits behind whatever the scheduler is still processing, and a
    /// scheduler that stops hearing this worker closes the stream, which
    /// the loop now sees.
    fn scheduler_send(
        &self,
        what: &'static str,
        send: impl Future<Output = Result<(), Error>> + Send + 'static,
    ) -> BoxFuture<'static, Result<(), Error>> {
        async move { send.await.err_tip(|| format!("Could not send {what}")) }.boxed()
    }

    fn decline(
        &self,
        operation_id: String,
        refusal: Refusal,
    ) -> BoxFuture<'static, Result<(), Error>> {
        self.metrics.actions_declined.inc();
        let mut grpc_client = self.grpc_client.clone();
        self.scheduler_send("ExecuteDeclined", async move {
            grpc_client
                .execute_declined(refusal.into_declined(operation_id))
                .await
        })
    }

    /// Starts a background spawn/thread that will send a message to the server every `timeout / 2`.
    /// Each keepalive carries `running_operations`, what this worker holds
    /// from dispatch to settled result, so the scheduler can tell an
    /// operation still running here from one whose result it never saw.
    async fn start_keep_alive(&self) -> Result<(), Error> {
        // According to tonic's documentation this call should be cheap and is the same stream.
        let mut grpc_client = self.grpc_client.clone();
        let held = self.held.clone();
        let going_away_deadline = self.going_away_deadline();
        let running_actions_manager = self.running_actions_manager.clone();
        let free_memory = self.memory.free.clone();
        let timeout = self
            .config
            .worker_api_endpoint
            .timeout
            .unwrap_or(DEFAULT_ENDPOINT_TIMEOUT_S);

        info!(timeout, "Started KeepAlive");

        // We always send 2 keep alive requests per timeout. Http2 should manage most of our
        // timeout issues, this is a secondary check to ensure we can still send data.
        let period = crate::liveness::keepalive_period(Duration::from_secs_f32(timeout));

        // The keep alive loop runs on the liveness runtime, which the
        // execute commands cannot keep busy; its interval is made there so
        // that runtime's timer drives it.
        // Its failure is this worker's failure: a worker whose keepalives
        // stop reaching the scheduler is evicted `worker_timeout_s` later
        // with every action it holds requeued, so ending the stream now and
        // reconnecting is the cheaper outcome. Before, the task died quietly
        // and the worker ran on without keepalives.
        let liveness = self.liveness.clone();
        let keep_alives = self.liveness.spawn("keep alives", async move {
            let mut stall = liveness.stall_watch();
            let mut interval = time::interval(period);
            interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
            // Skip the first interval as it happens immediately and we don't need a keep alive until timeout/2 has passed
            interval.tick().await;
            let mut gave_up = false;
            loop {
                interval.tick().await;
                // A worker whose runtime is stuck reads no dispatch and
                // finishes nothing; it stops saying it is alive. It also
                // keeps nothing across the loss that follows, and says it is
                // leaving, so the scheduler requeues what it holds at once
                // rather than hold it for an adoption window.
                if stall.stuck(time::Instant::now()) {
                    if !gave_up {
                        gave_up = true;
                        held.forfeit();
                        if let Err(err) =
                            send_going_away(&mut grpc_client, false, going_away_deadline).await
                        {
                            warn!(
                                ?err,
                                "Could not tell the scheduler this stuck worker is leaving"
                            );
                        }
                    }
                    continue;
                }
                gave_up = false;
                // What the worker has to spare rides on the keepalive, so a
                // scheduler with `live_memory_veto` can skip a worker whose
                // actions declared less than they use. The figure is the
                // last one read; a keepalive never waits on a file.
                let load = free_memory.get().map(|free_memory_kb| WorkerLoad {
                    free_memory_kb,
                    free_disk_kb: running_actions_manager.free_disk_kb(),
                    upload_backlog_bytes: running_actions_manager.upload_backlog_bytes(),
                });
                let operation_ids = held.report();
                // Each running action's sampled peak, so a scheduler that
                // loses this worker can tell which action outgrew its
                // reservation (RFC-0018).
                let memory = running_actions_manager
                    .memory_peaks()
                    .into_iter()
                    .map(|(operation_id, peak_memory_kb)| OperationMemory {
                        operation_id,
                        peak_memory_kb,
                    })
                    .collect();
                let request = KeepAliveRequest {
                    load,
                    running_operations: Some(RunningOperations {
                        operation_ids,
                        memory,
                        uploading: held.uploading(),
                    }),
                };
                if let Err(e) = grpc_client.keep_alive(request).await {
                    error!(?e, "Failed to send KeepAlive in LocalWorker");
                    return Err(e.append("KeepAlive failed; reconnecting to the scheduler"));
                }
                debug!("Sent KeepAlive");
            }
        });
        keep_alives
            .await
            .map_err(|e| make_err!(Code::Internal, "KeepAlive task ended: {e:?}"))?
    }

    /// How often the keepalive goes out, and unsettled results are resent.
    fn keepalive_period(&self) -> Duration {
        crate::liveness::keepalive_period(Duration::from_secs_f32(
            self.config
                .worker_api_endpoint
                .timeout
                .unwrap_or(DEFAULT_ENDPOINT_TIMEOUT_S),
        ))
    }

    /// Sends a held result. A scheduler that does not acknowledge results
    /// has it once it is sent; one that does settles it with
    /// `ExecuteResultAccepted`.
    fn send_result(&self, result: ExecuteResult) -> BoxFuture<'static, Result<(), Error>> {
        let mut grpc_client = self.grpc_client.clone();
        let held = self.held.clone();
        let acknowledges = self.acknowledges;
        self.scheduler_send("ExecutionResponse", async move {
            let operation_id = result.operation_id.clone();
            grpc_client.execution_response(result).await?;
            if acknowledges {
                held.sent(&operation_id);
            } else {
                held.settled(&operation_id);
            }
            Ok(())
        })
    }

    /// Sends the held results this connection has not carried yet.
    fn send_results(
        &self,
        futures: &FuturesUnordered<BoxFuture<'_, Result<(), Error>>>,
        carried: &mut HashSet<String>,
    ) {
        let results = self.held.results();
        carried.retain(|operation_id| results.iter().any(|r| &r.operation_id == operation_id));
        for result in results {
            if carried.insert(result.operation_id.clone()) {
                futures.push(self.send_result(result));
            }
        }
    }

    /// Sends again each result this connection carried that is still
    /// unsettled: a scheduler that did not apply it (it lost a write race)
    /// does not acknowledge it, and waits for it again. One sent since the
    /// last tick may only be waiting for its acknowledgement and is left
    /// until the next; after that the wait doubles with each resend, and a
    /// result the scheduler has not settled after `RESEND_LIMIT` of them, and
    /// `RESEND_MIN_AGE` after it first went out, is dropped, counted, so it
    /// neither loads the scheduler for ever nor keeps a single-use worker
    /// alive.
    fn resend_overdue(
        &self,
        futures: &FuturesUnordered<BoxFuture<'_, Result<(), Error>>>,
        carried: &HashSet<String>,
        overdue: &mut HashMap<String, Resends>,
    ) {
        if !self.acknowledges {
            return;
        }
        let results = self.held.results();
        overdue.retain(|operation_id, _| results.iter().any(|r| &r.operation_id == operation_id));
        for result in results {
            if !carried.contains(&result.operation_id) {
                continue;
            }
            let Some(resends) = overdue.get_mut(&result.operation_id) else {
                overdue.insert(result.operation_id.clone(), Resends::default());
                continue;
            };
            if resends.wait > 0 {
                resends.wait -= 1;
                continue;
            }
            // Past the limit, and long enough since it first went out on any
            // connection, so a short keepalive or a reconnect does not cut it.
            if resends.sent >= RESEND_LIMIT
                && self
                    .held
                    .first_sent(&result.operation_id)
                    .is_some_and(|at| at.elapsed() >= RESEND_MIN_AGE)
            {
                overdue.remove(&result.operation_id);
                self.held.settled(&result.operation_id);
                self.metrics.results_dropped.inc();
                warn!(
                    operation_id = %result.operation_id,
                    resends = RESEND_LIMIT,
                    "Dropping a result the scheduler never acknowledged"
                );
                continue;
            }
            resends.sent = (resends.sent + 1).min(RESEND_LIMIT);
            resends.wait = (1 << resends.sent).min(RESEND_MAX_WAIT_TICKS) - 1;
            futures.push(self.send_result(result));
        }
    }

    async fn run(
        &self,
        update_for_worker_stream: Streaming<UpdateForWorker>,
        shutdown_rx: &mut broadcast::Receiver<ShutdownGuard>,
    ) -> Result<(), Error> {
        // This big block of logic is designed to help simplify upstream components. Upstream
        // components can write standard futures that return a `Result<(), Error>` and this block
        // will forward the error up to the client and disconnect from the scheduler.
        // It is a common use case that an item sent through update_for_worker_stream will always
        // have a response but the response will be triggered through a callback to the scheduler.
        // This can be quite tricky to manage, so what we have done here is given access to a
        // `futures` variable which because this is in a single thread as well as a channel that you
        // send a future into that makes it into the `futures` variable.
        // This means that if you want to perform an action based on the result of the future
        // you use the `.map()` method and the new action will always come to live in this spawn,
        // giving mutable access to stuff in this struct.
        // NOTE: If you ever return from this function it will disconnect from the scheduler.
        let mut futures = FuturesUnordered::new();
        futures.push(self.start_keep_alive().boxed());

        let mut update_for_worker_stream = update_for_worker_stream.fuse();
        // Set to true when shutting down, this stops any new StartAction.
        let mut shutting_down = false;
        // The held results this connection has sent, and those of them still
        // unsettled at the last resend tick.
        let mut carried = HashSet::new();
        let mut overdue = HashMap::new();
        let mut held_changes = self.held.subscribe();
        let resend_every = self.keepalive_period();
        let mut resend = time::interval_at(time::Instant::now() + resend_every, resend_every);
        // What an earlier connection left unsettled goes out first.
        self.send_results(&futures, &mut carried);
        // A scheduler that sends keepalives is silent only when the
        // connection is dead underneath, half open, which nothing else here
        // would notice for as long as HTTP/2 keepalive takes.
        let mut heard_at = time::Instant::now();

        loop {
            if self.config.single_use && self.held.spent() && self.held.holds_nothing() {
                // The action, CAS/AC uploads, cleanup, and its result, sent
                // and settled, have all completed. This container is spent.
                // Bounded: a stalled connection must not keep a spent
                // container from exiting.
                let mut grpc_client = self.grpc_client.clone();
                if let Err(err) =
                    send_going_away(&mut grpc_client, false, self.going_away_deadline()).await
                {
                    warn!(?err, "Could not unregister completed single-use worker");
                }
                return Ok(());
            }
            // A stream that ended while draining answers every poll with its
            // end: the drain waits on the rest of the loop instead of
            // spinning on it.
            let next_update = if shutting_down && update_for_worker_stream.is_terminated() {
                Either::Left(future::pending())
            } else {
                Either::Right(crate::liveness::next_unless_silent(
                    &mut update_for_worker_stream,
                    heard_at,
                    self.silence_timeout,
                ))
            };
            select! {
                maybe_update = next_update.fuse() => if !shutting_down || !matches!(maybe_update, Ok(None)) {
                    let maybe_update = maybe_update?;
                    heard_at = time::Instant::now();
                    match maybe_update
                        .err_tip(|| "UpdateForWorker stream closed early")?
                        .map_err(|status| from_status(status, "Got error in UpdateForWorker stream"))?
                        .update
                        .err_tip(|| "Expected update to exist in UpdateForWorker")?
                    {
                        Update::ConnectionResult(_) => {
                            return Err(make_input_err!(
                                "Got ConnectionResult in LocalWorker::run which should never happen"
                            ));
                        }
                        // Removed from the pool: the scheduler has requeued
                        // what this worker holds, so it stops and forgets it.
                        Update::Disconnect(()) => {
                            self.metrics.disconnects_received.inc();
                            // Here, not among `futures`: the stream's close
                            // that follows would drop it unrun.
                            let (actions, results) = give_up(&self.held, &*self.running_actions_manager).await;
                            warn!(actions, results, "Removed by the scheduler; stopped what this worker held");
                        }
                        Update::KeepAlive(()) => {
                            self.metrics.keep_alives_received.inc();
                        }
                        Update::ExecuteResultAccepted(accepted) => {
                            self.held.settled(&accepted.operation_id);
                        }
                        Update::KillOperationRequest(kill_operation_request) => {
                            // A result already produced for it is not wanted.
                            self.held.settled(&kill_operation_request.operation_id);
                            let operation_id = OperationId::from(kill_operation_request.operation_id);
                            if let Err(err) = self.running_actions_manager.kill_operation(&operation_id).await {
                                error!(
                                    %operation_id,
                                    ?err,
                                    "Failed to send kill request for operation"
                                );
                            }
                        }
                        Update::StartAction(start_execute) => {
                            // Don't accept any new requests if we're shutting down.
                            if shutting_down || (self.config.single_use && self.held.spent()) {
                                if self.dispatch_ack {
                                    futures.push(self.decline(start_execute.operation_id, Refusal::ShuttingDown));
                                } else if let Some(instance_name) = start_execute.execute_request.map(|request| request.instance_name) {
                                    let mut grpc_client = self.grpc_client.clone();
                                    let operation_id = start_execute.operation_id;
                                    futures.push(self.scheduler_send("ExecutionResponse", async move {
                                        grpc_client.execution_response(
                                            ExecuteResult{
                                                instance_name,
                                                operation_id,
                                                result: Some(execute_result::Result::InternalError(make_err!(Code::ResourceExhausted, "Worker shutting down").into())),
                                                resource_usage: None,
                                            }
                                        ).await
                                    }));
                                }
                                continue;
                            }
                            // Dispatched again while it runs here (the
                            // scheduler requeued it meanwhile): the run under
                            // way answers it. A second copy would take no
                            // slot and its result would replace the first's;
                            // a decline would have it run elsewhere too.
                            if self.held.is_running(&start_execute.operation_id) {
                                warn!(operation_id = %start_execute.operation_id, "Dispatched an operation this worker already runs; the run under way answers it");
                                if self.dispatch_ack {
                                    let mut grpc_client = self.grpc_client.clone();
                                    let operation_id = start_execute.operation_id;
                                    futures.push(self.scheduler_send("ExecuteAccepted", async move {
                                        grpc_client.execute_accepted(ExecuteAccepted { operation_id }).await
                                    }));
                                }
                                continue;
                            }

                            // Admission, then the acknowledgement: what the
                            // scheduler charged on the send is confirmed or
                            // handed back, and a declined action never runs.
                            // A scheduler that does not speak the
                            // acknowledgement gets the old behaviour, run
                            // whatever arrives. Neither message is awaited
                            // here: this loop is the only reader of the
                            // scheduler's stream, and a send that hangs on a
                            // stalled connection would keep it from ever
                            // seeing that stream close (the worker then sat
                            // evicted and idle until the provisioner retired
                            // it). The action starts once its acknowledgement
                            // has gone out, so the scheduler hears the
                            // acknowledgement before anything the run sends,
                            // and one that fails leaves the action unstarted.
                            let acknowledgement = if self.dispatch_ack {
                                if let Some(refusal) = self.admission(
                                    &start_execute,
                                    self.held.in_flight(),
                                ) {
                                    futures.push(self.decline(start_execute.operation_id, refusal));
                                    continue;
                                }
                                let mut grpc_client = self.grpc_client.clone();
                                let operation_id = start_execute.operation_id.clone();
                                Some(self.scheduler_send("ExecuteAccepted", async move {
                                    grpc_client
                                        .execute_accepted(ExecuteAccepted { operation_id })
                                        .await
                                }))
                            } else {
                                None
                            };
                            // Admitted: a single-use worker is spent by this
                            // action once it is acknowledged. A decline above
                            // must not spend it, or every dispatch it turns
                            // away costs a pod.
                            let spends = self.config.single_use;

                            self.metrics.start_actions_received.inc();

                            let execute_request = start_execute.execute_request.as_ref();
                            let operation_id = start_execute.operation_id.clone();
                            let operation_id_to_log = operation_id.clone();
                            let tracked_operation_id = operation_id.clone();
                            let maybe_instance_name = execute_request.map(|v| v.instance_name.clone());
                            let action_digest = execute_request.and_then(|v| v.action_digest.clone());
                            let digest_hasher = execute_request
                                .ok_or_else(|| make_input_err!("Expected execute_request to be set"))
                                .and_then(|v| DigestHasherFunc::try_from(v.digest_function))
                                .err_tip(|| "In LocalWorkerImpl::new()")?;

                            let start_action_fut = {
                                let precondition_script_cfg = self.config.experimental_precondition_script.clone();
                                let precondition_timeout = if self.config.precondition_timeout_ms == 0 {
                                    DEFAULT_PRECONDITION_TIMEOUT
                                } else {
                                    Duration::from_millis(self.config.precondition_timeout_ms)
                                };
                                let mut extra_envs: HashMap<String, String> = HashMap::new();
                                if let Some(ref additional_environment) = self.config.additional_environment {
                                    for (name, source) in additional_environment {
                                        let value = match source {
                                            EnvironmentSource::Property(property) => start_execute
                                                .platform.as_ref().and_then(|p|p.properties.iter().find(|pr| &pr.name == property))
                                                .map_or_else(|| Cow::Borrowed(""), |v| Cow::Borrowed(v.value.as_str())),
                                            EnvironmentSource::Value(value) => Cow::Borrowed(value.as_str()),
                                            EnvironmentSource::FromEnvironment => Cow::Owned(env::var(name).unwrap_or_default()),
                                            other => {
                                                debug!(?other, "Worker doesn't support this type of additional environment");
                                                continue;
                                            }
                                        };
                                        extra_envs.insert(name.clone(), value.into_owned());
                                    }
                                }
                                let actions_in_transit_guard =
                                    ActionsInTransitGuard::new(self.actions_in_transit.clone());
                                let worker_id = self.worker_id.clone();
                                let running_actions_manager = self.running_actions_manager.clone();
                                let mut grpc_client = self.grpc_client.clone();
                                let complete_id = operation_id.clone();
                                let single_use = self.config.single_use;
                                // Weak: the task lives in what the worker holds,
                                // and a strong count would keep both alive.
                                let held = Arc::downgrade(&self.held);
                                let uploading = held.clone();
                                let held_operation_id = operation_id.clone();
                                self.metrics.clone().wrap(move |metrics| async move {
                                    metrics.preconditions.wrap(preconditions_met(precondition_script_cfg, &extra_envs, precondition_timeout))
                                    .and_then(|()| running_actions_manager.create_and_add_action(worker_id, start_execute))
                                    .map(move |r| {
                                        // Now that we either failed or registered our action, we can
                                        // consider the action to no longer be in transit.
                                        drop(actions_in_transit_guard);
                                        r
                                    })
                                    .and_then(|action| async move {
                                        // Given up while it was being created:
                                        // a kill that ran before it registered
                                        // missed it, so it stops here.
                                        if !held.upgrade().is_some_and(|held| held.is_running(&held_operation_id)) {
                                            action.cleanup().await?;
                                            return Err(make_err!(Code::Aborted, "Given up before it started"));
                                        }
                                        debug!(
                                            operation_id = %action.get_operation_id(),
                                            "Received request to run action"
                                        );
                                        action
                                            .clone()
                                            .prepare_action()
                                            .and_then(RunningAction::execute)
                                            .and_then(|action| async move {
                                                // Reusable workers release their slot during upload.
                                                // A single-use worker must never advertise another slot.
                                                if !single_use {
                                                    let processes_ended = action.processes_ended();
                                                    // Marked first, so a reconnect from here on reports it.
                                                    if processes_ended && let Some(held) = uploading.upgrade() {
                                                        held.mark_uploading(&complete_id);
                                                    }
                                                    drop(grpc_client.execution_complete(ExecuteComplete {
                                                        operation_id: complete_id,
                                                        processes_ended: processes_ended.then_some(()),
                                                    }).await);
                                                }
                                                Ok(action)
                                            })
                                            .and_then(RunningAction::upload_results)
                                            .and_then(|action| async move {
                                                let resource_usage = action.resource_usage();
                                                let do_not_cache = action.do_not_cache();
                                                let action_result = action.get_finished_result().await?;
                                                Ok(FinishedActionResult {
                                                    action_result,
                                                    resource_usage,
                                                    do_not_cache,
                                                })
                                            })
                                            // Note: We need ensure we run cleanup even if one of the other steps fail.
                                            .then(|result| async move {
                                                if let Err(e) = action.cleanup().await {
                                                    return Result::<FinishedActionResult, Error>::Err(e).merge(result);
                                                }
                                                result
                                            })
                                            .await
                                    }).await
                                })
                            };

                            let make_result = {
                                let running_actions_manager = self.running_actions_manager.clone();
                                let ac_saves = Arc::clone(&self.held.ac_saves);
                                let worker_id = self.worker_id.clone();
                                let operation_id = operation_id.clone();
                                move |res: Result<FinishedActionResult, Error>| async move {
                                    let Some(instance_name) = maybe_instance_name else {
                                        error!(%operation_id, "`instance_name` could not be resolved; this is likely an internal error in local_worker");
                                        return None;
                                    };
                                    let (result, resource_usage) = match res {
                                        Ok(FinishedActionResult { mut action_result, resource_usage, do_not_cache }) => {
                                            // Save in the action cache before notifying the scheduler that we've completed.
                                            if let Some(digest_info) = action_digest.clone().and_then(|action_digest| action_digest.try_into().ok()) {
                                                action_result = save_action_result(Arc::clone(&ac_saves), Arc::clone(&running_actions_manager), digest_info, action_result, digest_hasher, do_not_cache).await;
                                            }
                                            let resource_usage = resource_usage.map(|mut resource_usage| {
                                                resource_usage.operation_id.clone_from(&operation_id);
                                                resource_usage.worker_id.clone_from(&worker_id);
                                                with_phases(&mut resource_usage, &action_result);
                                                resource_usage
                                            });
                                            let action_stage = ActionStage::Completed(action_result);
                                            (execute_result::Result::ExecuteResponse(action_stage.into()), resource_usage)
                                        },
                                        Err(e) => {
                                            // The manager tags a NotFound on anything the client
                                            // referenced by digest; no store's wording involved.
                                            let is_cas_blob_missing = e.code == Code::NotFound
                                                && matches!(e.context, ErrorContext::MissingDigest { .. })
                                                && e.messages.iter().any(|m| m == MISSING_INPUT_ERROR_TIP);
                                            if is_cas_blob_missing {
                                                warn!(
                                                    ?e,
                                                    "Missing CAS inputs during prepare_action, returning FAILED_PRECONDITION"
                                                );
                                                // The context names the digest; the
                                                // execute response turns it into the
                                                // PreconditionFailure detail Bazel
                                                // re-uploads and retries on.
                                                // Name the action's own digest function
                                                // in the context: the store only saw the
                                                // task context, which a spawned fetch can
                                                // lose.
                                                let context = match e.context.clone() {
                                                    ErrorContext::MissingDigest { hash, size, .. } => {
                                                        ErrorContext::MissingDigest {
                                                            hash,
                                                            size,
                                                            digest_function: digest_hasher
                                                                .resource_name_segment()
                                                                .map(str::to_string),
                                                        }
                                                    }
                                                    other @ ErrorContext::None => other,
                                                };
                                                let action_result = ActionResult {
                                                    error: Some(
                                                        make_err!(
                                                            Code::FailedPrecondition,
                                                            "{}",
                                                            e.message_string()
                                                        )
                                                        .with_context(context),
                                                    ),
                                                    ..ActionResult::default()
                                                };
                                                let action_stage = ActionStage::Completed(action_result);
                                                (execute_result::Result::ExecuteResponse(action_stage.into()), None)
                                            } else {
                                                (execute_result::Result::InternalError(e.into()), None)
                                            }
                                        },
                                    };
                                    Some(ExecuteResult {
                                        instance_name,
                                        operation_id,
                                        result: Some(result),
                                        resource_usage,
                                    })
                                }
                            };

                            // The action belongs to the worker, not to this
                            // connection: its task outlives a lost connection
                            // and leaves its result with what the worker holds,
                            // for whichever connection carries it.
                            let slot = Slot::new(&self.held, &tracked_operation_id);
                            let action_task = {
                                // Boxed so the task is one erased type, not the
                                // whole action future, and the compiler's Send
                                // check does not overflow.
                                let start_action_fut: BoxFuture<'static, Result<FinishedActionResult, Error>> =
                                    start_action_fut.boxed();
                                let span = info_span!(
                                    "worker_start_action_ctx",
                                    operation_id = operation_id_to_log,
                                    digest_function = %digest_hasher.to_string(),
                                );
                                let context = Context::current_with_value(digest_hasher);
                                async move {
                                    let slot = slot;
                                    let res = start_action_fut.await;
                                    if let Err(err) = &res {
                                        error!(?err, "Error executing action");
                                    }
                                    let result = make_result(res).await;
                                    slot.finish(result);
                                }
                                .instrument(span)
                                .with_context(context)
                            };
                            self.held.dispatched(&tracked_operation_id);
                            let held = self.held.clone();
                            futures.push(
                                async move {
                                    if let Some(acknowledgement) = acknowledgement {
                                        // Unsent, the action never starts and
                                        // its slot is handed back.
                                        acknowledgement.await?;
                                    }
                                    if held.spawn_if_running(&tracked_operation_id, action_task) && spends {
                                        held.spend();
                                    }
                                    Ok(())
                                }
                                .boxed()
                            );
                        }
                    }
                },
                _ = held_changes.changed().fuse() => {
                    self.send_results(&futures, &mut carried);
                },
                _ = resend.tick().fuse() => {
                    self.resend_overdue(&futures, &carried, &mut overdue);
                },
                res = futures.next() => res.err_tip(|| "Keep-alive should always pending. Likely unable to send data to scheduler")??,
                complete_msg = shutdown_rx.recv().fuse() => {
                    warn!("Worker loop received shutdown signal. Shutting down worker...",);
                    let mut grpc_client = self.grpc_client.clone();
                    let shutdown_guard = complete_msg.map_err(|e|
                        Error::from_std_err(Code::Internal, &e).append("Failed to receive shutdown message"))?;
                    let held = self.held.clone();
                    // The GoingAway below is bounded: a stalled
                    // connection must not hold the pod past its grace
                    // period. One that fails or misses is logged and the
                    // shutdown goes on, the in-flight actions still drained;
                    // the scheduler removes this worker when the stream
                    // closes either way.
                    let going_away_deadline = self.going_away_deadline();
                    let drain_deadline = if self.config.max_action_timeout_s == 0 {
                        DEFAULT_MAX_ACTION_TIMEOUT
                    } else {
                        Duration::from_secs(self.config.max_action_timeout_s as u64)
                    };
                    let shutdown_future = async move {
                        // Said first, as a drain, so nothing new is
                        // dispatched here while the running actions finish;
                        // the scheduler removes this worker when the stream
                        // closes.
                        let going_away_result =
                            send_going_away(&mut grpc_client, true, going_away_deadline).await;
                        // Wait for in-flight operations to be fully completed
                        // and their results settled, for as long as one
                        // action is allowed to run.
                        let wait = async {
                            let mut changes = held.subscribe();
                            while !held.holds_nothing() {
                                if changes.changed().await.is_err() {
                                    break;
                                }
                            }
                        };
                        if time::timeout(drain_deadline, wait).await.is_err() {
                            error!(
                                actions_in_flight = held.in_flight(),
                                "Drain deadline passed with actions still in flight; shutting down anyway"
                            );
                        }
                        // Allow shutdown to occur now.
                        drop(shutdown_guard);
                        going_away_result
                    };
                    futures.push(shutdown_future.boxed());
                    shutting_down = true;
                },
            };
        }
        // Unreachable.
    }
}

/// The enforcement block the worker runs with: the one written, or every
/// default when there is none, so enforcement needs no key to be on.
fn enforcement_config(config: &LocalWorkerConfig) -> ResourceEnforcementConfig {
    config.resource_enforcement.clone().unwrap_or_default()
}

/// The memory the worker keeps for itself, configured or by default.
fn overhead_memory_kb(config: &LocalWorkerConfig) -> u64 {
    config.capacity.as_ref().map_or_else(
        || nativelink_config::cas_server::CapacityConfig::default().overhead_memory_kb,
        |capacity| capacity.overhead_memory_kb,
    )
}

/// The cgroup subtree the worker runs its actions in, when the
/// configuration asks for one and the worker can take its cgroup over.
#[cfg(target_os = "linux")]
async fn take_cgroup_over(
    config: &LocalWorkerConfig,
    observed: Option<crate::capacity::ObservedCapacity>,
) -> Option<crate::cgroup_leaf::Delegated> {
    if !enforcement_config(config).cgroup_leaves {
        return None;
    }
    let overhead_kb = overhead_memory_kb(config);
    match crate::blocking::off_runtime("cgroup_takeover", move || {
        crate::cgroup_leaf::delegate_live(&crate::cgroup_leaf::RealFs, overhead_kb)
    })
    .await
    {
        Ok(Ok(tree)) => {
            info!(
                cgroup = %tree.root.display(),
                bound_kb = ?tree.bound_kb,
                swept = tree.swept,
                "Running each action in a cgroup leaf of its own"
            );
            let headroom = crate::capacity::advertised_memory_headroom_percent(config);
            let advertised_kb = crate::capacity::advertised_memory_kb(
                config.capacity.as_ref(),
                headroom,
                observed
                    .filter(|_| config.capacity.is_some() || !config.advertise_above_cgroup_limits),
                &config.platform_properties,
                &enforcement_config(config).memory_property_name,
            );
            if let (Some(bound_kb), Some(advertised_kb)) = (tree.bound_kb, advertised_kb)
                && advertised_kb.saturating_mul(100 + headroom) / 100 > bound_kb
            {
                warn!(
                    advertised_kb,
                    bound_kb,
                    "The memory advertised, with headroom, is more than the actions' bound: actions that together pass the bound are killed there, and one within its reservation is requeued without a larger one"
                );
            }
            Some(tree)
        }
        Ok(Err(refusal)) => {
            warn!(
                %refusal,
                "cgroup leaves off: {refusal}; measuring actions by the process sampler"
            );
            None
        }
        Err(err) => {
            warn!(
                ?err,
                "cgroup leaves off; measuring actions by the process sampler"
            );
            None
        }
    }
}

/// What the worker holds its actions to. `None` only when the
/// configuration turns both axes off.
fn resource_enforcement(config: &LocalWorkerConfig) -> Option<ResourceEnforcement> {
    ResourceEnforcement::from_config(&enforcement_config(config))
}

/// A removed key's sentence for the startup warning: what it asked for and
/// what the worker does instead.
fn ignored_key(key: &str, asked: &str, instead: &str) -> String {
    format!("{key} {asked}; the worker {instead} (remove the key, a later release rejects it)")
}

/// What this worker does that its configuration does not say: each default
/// a key used to have to turn on, each key whose 0 changed meaning, and
/// each key no longer read, one sentence apiece for the one warning the
/// worker logs at start. An entry also stands when the key is written with
/// the default's own value, which the parsed configuration cannot tell from
/// an absent key. `observed` is the cgroup as read at start; the figures of
/// a `query_cmd` property are only known at registration.
pub fn unstated_defaults(
    config: &LocalWorkerConfig,
    observed: Option<crate::capacity::ObservedCapacity>,
) -> Vec<String> {
    let mut notes = Vec::new();
    match config.drain_on_shutdown {
        Some(true) => notes.push(ignored_key(
            "drain_on_shutdown",
            "is no longer read",
            "always drains on shutdown",
        )),
        Some(false) => notes.push(ignored_key(
            "drain_on_shutdown: false",
            "asked to finish the running actions before telling the scheduler",
            "tells it at once that it is draining, so nothing more is sent to it",
        )),
        None => {}
    }
    match config.experimental_active_input_leases {
        Some(true) => notes.push(ignored_key("experimental_active_input_leases", "is no longer read", "always leases active inputs")),
        Some(false) => notes.push(ignored_key(
            "experimental_active_input_leases: false",
            "asked for no input leases",
            "leases a running action's inputs in its local store, which may exceed its max_bytes while they are held",
        )),
        None => {}
    }
    match config.orphan_sweep_interval_s {
        Some(0) => notes.push(ignored_key(
            "orphan_sweep_interval_s: 0",
            "asked for no periodic sweep",
            "sweeps every 5 minutes, removing only directories named for an operation that no running action owns",
        )),
        Some(seconds) => notes.push(ignored_key(
            &format!("orphan_sweep_interval_s: {seconds}"),
            &format!("asked for a sweep every {seconds} s"),
            "sweeps every 5 minutes",
        )),
        None => {}
    }
    let enforcement = enforcement_config(config);
    if config.resource_enforcement.is_none() {
        notes.push(format!(
            "resource_enforcement is unset: an action is held to its {} reservation plus {} percent and sees the scheduler's platform properties (`memory: \"none\", disk: \"none\"` turns that off)",
            enforcement.memory_property_name, enforcement.memory_headroom_percent
        ));
    }
    if enforcement.disk != DiskEnforcement::None {
        notes.push(format!(
            "the disk guard is on: an action whose {} does not fit the free disk waits while other actions run (`disk: \"none\"` turns it off)",
            enforcement.disk_property_name
        ));
    }
    if enforcement.memory == MemoryEnforcement::Soft && enforcement.memory_pressure_kill_percent > 0
    {
        notes.push(format!(
            "the memory pressure kill is on at {} percent full avg10 for {} s (`memory_pressure_kill_percent: 0` turns it off)",
            enforcement.memory_pressure_kill_percent.min(100),
            enforcement.memory_pressure_kill_after_s.max(1)
        ));
    }
    // The registration this configuration makes, from what is typed.
    let mut properties: HashMap<String, WorkerProperty> = config.platform_properties.clone();
    let headroom = crate::capacity::advertised_memory_headroom_percent(config);
    if let (Some(capacity), Some(observed)) = (&config.capacity, observed) {
        let (cpu, memory_kb) = crate::capacity::advertised(observed, capacity, headroom);
        properties.insert(
            capacity.cpu_property_name.clone(),
            WorkerProperty::Values(vec![cpu.to_string()]),
        );
        properties.insert(
            capacity.memory_property_name.clone(),
            WorkerProperty::Values(vec![memory_kb.to_string()]),
        );
    }
    let mut request = ConnectWorkerRequest {
        properties: properties
            .into_iter()
            .flat_map(|(name, property)| {
                match property {
                    WorkerProperty::Values(values) => values,
                    WorkerProperty::QueryCmd(_) => Vec::new(),
                }
                .into_iter()
                .map(move |value| Property {
                    name: name.clone(),
                    value,
                })
            })
            .collect(),
        max_inflight_tasks: if config.single_use {
            1
        } else {
            config.max_inflight_tasks
        },
        ..Default::default()
    };
    let lowered = crate::capacity::finish_registration(&mut request, observed, config);
    if config.max_inflight_tasks == 0 && !config.single_use {
        notes.push(format!(
            "max_inflight_tasks is unset or 0: at most {} actions at once, one per advertised core and no more than one per GiB of advertised memory; 0 no longer means unlimited (set a number to change it)",
            request.max_inflight_tasks
        ));
    }
    if config.max_concurrent_input_downloads == 0 {
        notes.push(format!(
            "max_concurrent_input_downloads is unset or 0: the actions share {DEFAULT_INPUT_DOWNLOADS} input fetches; 0 no longer means a pool per action (set a larger number to fetch more at once)"
        ));
    }
    if config.max_captured_output_bytes == 0 {
        notes.push(format!(
            "max_captured_output_bytes is unset or 0: {} MiB of each output stream stays in memory and the rest spills to disk; 0 no longer means everything in memory",
            DEFAULT_MAX_CAPTURED_OUTPUT_BYTES / (1024 * 1024)
        ));
    }
    if !config.persistent_workers.is_some_and(|pool| pool.enabled) {
        notes.push(
            "persistent workers are off: an action with supports-workers=1 runs as a one-shot process, so Java and Kotlin builds lose their worker pool (`persistent_workers: { enabled: true }` turns it back on; a pooled process is not held to any reservation)".to_string(),
        );
    }
    for lowered in lowered {
        let limit_kb = observed.map_or(0, |observed| observed.memory_kb);
        notes.push(format!(
            "{} is advertised as {} KiB, not the {} typed: the cgroup allows {limit_kb} KiB, the worker keeps up to 2 GiB of it and leaves {headroom} percent for enforcement headroom, so an action reserving more than {} KiB matches no worker of this size (`advertise_above_cgroup_limits: true` sends what is typed)",
            lowered.property, lowered.advertised, lowered.typed, lowered.advertised
        ));
    }
    notes
}

/// How often the worker reads its work volume, shrinks or regrows its caches
/// and works out the room it reports.
const DISK_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

type ConnectionFactory<T> = Box<dyn Fn() -> BoxFuture<'static, Result<T, Error>> + Send + Sync>;

/// What a registration needs from the cgroup, read once when the worker is
/// built: the limits do not change under a running process, and reading
/// them is blocking file work, which no registration waits on.
#[derive(Debug, Clone)]
struct CgroupFacts {
    /// The properties to advertise, with a `capacity` block's figures
    /// applied, or the error of a block that cannot be met.
    platform_properties: Result<HashMap<String, WorkerProperty>, Error>,
    observed: Option<crate::capacity::ObservedCapacity>,
    /// Whether the worker's own memory is limited; see `admits_when_idle`.
    memory_limited: bool,
}

impl CgroupFacts {
    fn read(config: &LocalWorkerConfig) -> Self {
        let mut platform_properties = config.platform_properties.clone();
        let platform_properties = match &config.capacity {
            Some(capacity) => crate::capacity::apply(
                capacity,
                crate::capacity::advertised_memory_headroom_percent(config),
                &mut platform_properties,
            )
            .err_tip(|| "Advertising capacity from the cgroup")
            .map(|_| platform_properties),
            None => Ok(platform_properties),
        };
        Self {
            platform_properties,
            observed: crate::capacity::observe_cgroup(),
            memory_limited: crate::capacity::memory_is_limited(),
        }
    }
}

/// How long a worker waits for its Action Cache save before it reports the
/// action complete: above a healthy save's few hundred milliseconds, below
/// an object store's retries through an outage.
const AC_SAVE_WAIT: Duration = Duration::from_secs(15);

/// Saves `action_result` to the Action Cache on a task of its own, holding
/// one of `slots` (waiting at most [`AC_SAVE_WAIT`] for one, and not saving
/// when none frees), and waits for it at most [`AC_SAVE_WAIT`]: an object store retrying through an outage must
/// not hold up every completion, and the save carries on past it. The task
/// logs a failure, since it can outlive the wait. Returns the result as the
/// save left it, its message set even when the write failed, or as given
/// while the save is still going.
pub async fn save_action_result<U: RunningActionsManager>(
    slots: Arc<tokio::sync::Semaphore>,
    manager: Arc<U>,
    digest: DigestInfo,
    action_result: ActionResult,
    hasher: DigestHasherFunc,
    do_not_cache: bool,
) -> ActionResult {
    let Ok(slot) = time::timeout(AC_SAVE_WAIT, slots.acquire_owned()).await else {
        warn!(
            ?digest,
            wait_s = AC_SAVE_WAIT.as_secs(),
            "Every Action Cache save slot is taken; reporting completion without saving the result",
        );
        return action_result;
    };
    let mut to_save = action_result.clone();
    let save = background_spawn!("worker_cache_action_result", async move {
        let _slot = slot;
        if let Err(err) = manager
            .cache_action_result(digest, &mut to_save, hasher, do_not_cache)
            .await
        {
            error!(?err, ?digest, "Error saving action in store");
        }
        to_save
    });
    match wait_at_most(AC_SAVE_WAIT, save).await {
        Some(Ok(saved)) => saved,
        Some(Err(err)) => {
            error!(?err, ?digest, "The task saving the action result failed");
            action_result
        }
        None => {
            warn!(
                ?digest,
                wait_s = AC_SAVE_WAIT.as_secs(),
                "Saving the action result is slow; reporting completion while the save carries on",
            );
            action_result
        }
    }
}

/// The task's output if it finishes within `wait`; otherwise `None`, and the
/// task carries on in the background.
pub async fn wait_at_most<T>(
    wait: Duration,
    task: tokio::task::JoinHandle<T>,
) -> Option<Result<T, tokio::task::JoinError>> {
    time::timeout(wait, task).await.ok()
}

pub struct LocalWorker<T: WorkerApiClientTrait + 'static, U: RunningActionsManager> {
    config: Arc<LocalWorkerConfig>,
    running_actions_manager: Arc<U>,
    connection_factory: ConnectionFactory<T>,
    sleep_fn: Option<Box<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>>,
    jitter_fn: JitterFn,
    cgroup: CgroupFacts,
    /// Refreshes `free_memory`; `None` for a figure that never changes.
    free_memory_fn: Option<FreeMemoryFn>,
    free_memory: Arc<FreeMemory>,
    /// The runtime for the keepalive and the scheduler connection; the
    /// one `run` is called on when none was given.
    liveness: Option<LivenessRuntime>,
    metrics: Arc<Metrics>,
    registration: Arc<WorkerRegistration>,
    /// Chosen once per process and sent on every connection, so a scheduler
    /// can tell a reconnect from a new worker.
    worker_id: String,
    /// Locks the file the id is kept in for as long as the worker lives.
    worker_id_lock: Option<std::fs::File>,
    /// What the worker holds across connections.
    held: Arc<Held>,
}

/// Whether the worker currently holds a registration with its scheduler.
/// A worker that has not registered, or lost its connection and is
/// reconnecting, cannot take work; as a health indicator this is what a
/// readiness probe reads.
#[derive(Debug)]
pub struct WorkerRegistration {
    name: String,
    registered: AtomicBool,
    ever_registered: AtomicBool,
}

impl WorkerRegistration {
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_string(),
            registered: AtomicBool::new(false),
            ever_registered: AtomicBool::new(false),
        })
    }

    pub fn is_registered(&self) -> bool {
        self.registered.load(Ordering::Acquire)
    }

    fn set_registered(&self, registered: bool) {
        self.registered.store(registered, Ordering::Release);
        if registered {
            self.ever_registered.store(true, Ordering::Release);
        }
    }
}

#[async_trait]
impl HealthStatusIndicator for WorkerRegistration {
    fn get_name(&self) -> &'static str {
        "WorkerRegistration"
    }

    async fn check_health(&self, _namespace: Cow<'static, str>) -> HealthStatus {
        if self.is_registered() {
            HealthStatus::Ok {
                struct_name: "WorkerRegistration",
                message: Cow::Owned(format!(
                    "worker '{}' registered with the scheduler",
                    self.name
                )),
            }
        } else if self.ever_registered.load(Ordering::Acquire) {
            // Lost after it was there: the worker is reconnecting, and until
            // it does it holds no work. Initializing, not Failed: Failed
            // turns the plain status check red too, and a liveness probe on
            // it would restart every worker during a scheduler roll longer
            // than its threshold, and redden a co-hosted CAS on one worker's
            // blip. This belongs to readiness alone.
            HealthStatus::Initializing {
                struct_name: "WorkerRegistration",
                message: Cow::Owned(format!(
                    "worker '{}' lost its scheduler connection, reconnecting",
                    self.name
                )),
            }
        } else {
            HealthStatus::Initializing {
                struct_name: "WorkerRegistration",
                message: Cow::Owned(format!(
                    "worker '{}' not yet registered with the scheduler",
                    self.name
                )),
            }
        }
    }
}

impl<
    T: WorkerApiClientTrait + core::fmt::Debug + 'static,
    U: RunningActionsManager + core::fmt::Debug,
> core::fmt::Debug for LocalWorker<T, U>
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LocalWorker")
            .field("config", &self.config)
            .field("running_actions_manager", &self.running_actions_manager)
            .field("metrics", &self.metrics)
            .finish_non_exhaustive()
    }
}

/// Creates a new `LocalWorker`. The `cas_store` must be an instance of
/// `FastSlowStore` and will be checked at runtime.
pub async fn new_local_worker(
    config: Arc<LocalWorkerConfig>,
    cas_store: Store,
    ac_store: Option<Store>,
    historical_store: Store,
) -> Result<LocalWorker<WorkerApiClientWrapper, RunningActionsManagerImpl>, Error> {
    #[cfg(not(target_os = "linux"))]
    if config.experimental_buck2_file_capture.is_some() {
        return Err(make_input_err!(
            "Buck2 container file capture requires a Linux execution container"
        ));
    }
    let observed = crate::capacity::observe_cgroup();
    #[cfg(target_os = "linux")]
    let cgroup_leaves = take_cgroup_over(&config, observed).await.map(|tree| {
        Arc::new(crate::cgroup_leaf::LeafPool::new(
            crate::cgroup_leaf::RealFs,
            tree.actions,
        ))
    });
    #[cfg(not(target_os = "linux"))]
    let cgroup_leaves = None;
    let notes = unstated_defaults(&config, observed);
    if !notes.is_empty() {
        warn!(
            worker_name = %config.name,
            "This worker runs with defaults its configuration does not state: {}",
            notes.join("; ")
        );
    }
    let fast_slow_store = cas_store
        .downcast_ref::<FastSlowStore>(None)
        .err_tip(|| "Expected store for LocalWorker's store to be a FastSlowStore")?
        .get_arc()
        .err_tip(|| "FastSlowStore's Arc doesn't exist")?;

    // Log warning about CAS configuration for multi-worker setups
    event!(
        Level::INFO,
        worker_name = %config.name,
        "Starting worker '{}'. IMPORTANT: If running multiple workers, all workers \
        must share the same CAS storage path to avoid 'Object not found' errors.",
        config.name
    );

    if let Ok(path) = fs::canonicalize(&config.work_directory).await {
        fs::remove_dir_all(&path).await.err_tip(|| {
            format!(
                "Could not remove work_directory '{}' in LocalWorker",
                path.as_path().to_str().unwrap_or("bad path")
            )
        })?;
    }

    fs::create_dir_all(&config.work_directory)
        .await
        .err_tip(|| format!("Could not make work_directory : {}", config.work_directory))?;
    let entrypoint = if config.entrypoint.is_empty() {
        None
    } else {
        Some(config.entrypoint.clone())
    };
    let max_action_timeout = if config.max_action_timeout_s == 0 {
        DEFAULT_MAX_ACTION_TIMEOUT
    } else {
        Duration::from_secs(config.max_action_timeout_s as u64)
    };
    let max_upload_timeout = if config.max_upload_timeout_s == 0 {
        DEFAULT_MAX_UPLOAD_TIMEOUT
    } else {
        Duration::from_secs(config.max_upload_timeout_s as u64)
    };
    let max_download_timeout = if config.max_download_timeout_s == 0 {
        DEFAULT_MAX_DOWNLOAD_TIMEOUT
    } else {
        Duration::from_secs(config.max_download_timeout_s as u64)
    };
    let max_cleanup_wait = if config.max_cleanup_wait_s == 0 {
        DEFAULT_MAX_CLEANUP_WAIT
    } else {
        Duration::from_secs(config.max_cleanup_wait_s as u64)
    };
    let max_cleanup_backoff = if config.max_cleanup_backoff_ms == 0 {
        DEFAULT_MAX_CLEANUP_BACKOFF
    } else {
        Duration::from_millis(config.max_cleanup_backoff_ms as u64)
    };

    // Initialize directory cache if configured
    let directory_cache = if let Some(cache_config) = &config.directory_cache {
        use std::path::PathBuf;

        use crate::directory_cache::{
            DirectoryCache, DirectoryCacheConfig as WorkerDirCacheConfig,
        };

        let cache_root = if cache_config.cache_root.is_empty() {
            PathBuf::from(&config.work_directory).parent().map_or_else(
                || PathBuf::from("/tmp/nativelink_directory_cache"),
                |p| p.join("directory_cache"),
            )
        } else {
            PathBuf::from(&cache_config.cache_root)
        };

        let worker_cache_config = WorkerDirCacheConfig {
            max_entries: cache_config.max_entries,
            max_size_bytes: cache_config.max_size_bytes,
            cache_root,
            experimental_subtree_caching: cache_config.experimental_subtree_caching,
            max_concurrent_fetches: cache_config.max_concurrent_fetches,
            experimental_get_tree_prefetch: cache_config.experimental_get_tree_prefetch,
            experimental_clone_executables: cache_config.experimental_clone_executables,
        };

        match DirectoryCache::new(worker_cache_config, fast_slow_store.clone()).await {
            Ok(cache) => {
                tracing::info!("Directory cache initialized successfully");
                Some(Arc::new(cache))
            }
            Err(e) => {
                tracing::warn!("Failed to initialize directory cache: {:?}", e);
                None
            }
        }
    } else {
        None
    };

    #[cfg(target_os = "linux")]
    let use_namespaces = {
        let use_mount_namespace = config.use_mount_namespace.unwrap_or_default();
        // The mount namespace only exists when `use_namespaces` is on too;
        // `isolate_tmp` is judged against that, not against the flag alone,
        // or an explicit `true` would be dropped without a word.
        let mount_namespace_on = config.use_namespaces == Some(true) && use_mount_namespace;
        // A private /tmp is part of the mount isolation unless explicitly
        // turned off. A worker without a /tmp, such as a minimal container
        // image, has nothing for actions to collide on, so the default is
        // off there instead of failing to start.
        let isolate_tmp = config.isolate_tmp.unwrap_or_else(|| {
            let has_tmp = Path::new("/tmp").is_dir();
            if mount_namespace_on && !has_tmp {
                warn!("/tmp does not exist on this worker, so actions will not get a private /tmp");
            }
            mount_namespace_on && has_tmp
        });
        if isolate_tmp && !mount_namespace_on {
            return Err(make_err!(
                Code::InvalidArgument,
                "isolate_tmp requires use_namespaces and use_mount_namespace to be true"
            ));
        }
        if let Some(use_namespaces) = &config.use_namespaces {
            if *use_namespaces
                && !crate::namespace_utils::namespaces_supported(use_mount_namespace, isolate_tmp)
            {
                return Err(make_err!(Code::Unavailable, "Namespaces not supported"));
            }
            // Warns when it cannot; the action then sees the host's /proc.
            if *use_namespaces {
                crate::namespace_utils::fresh_proc_supported();
            }
            if !*use_namespaces {
                crate::running_actions_manager::UseNamespaces::No
            } else if use_mount_namespace {
                crate::running_actions_manager::UseNamespaces::YesAndMount { isolate_tmp }
            } else {
                crate::running_actions_manager::UseNamespaces::Yes
            }
        } else if use_mount_namespace {
            return Err(make_err!(
                Code::Unavailable,
                "Mount namespaces not supported"
            ));
        } else {
            crate::running_actions_manager::UseNamespaces::No
        }
    };

    #[cfg(not(target_os = "linux"))]
    if config.use_namespaces.is_some_and(core::convert::identity) {
        return Err(make_err!(
            Code::Unavailable,
            "Namespaces not supported on non-Linux OSes"
        ));
    }
    #[cfg(not(target_os = "linux"))]
    if config
        .use_mount_namespace
        .is_some_and(core::convert::identity)
    {
        return Err(make_err!(
            Code::Unavailable,
            "Mount namespaces not supported on non-Linux OSes"
        ));
    }
    #[cfg(not(target_os = "linux"))]
    if config.isolate_tmp.is_some_and(core::convert::identity) {
        return Err(make_err!(
            Code::Unavailable,
            "isolate_tmp is not supported on non-Linux OSes"
        ));
    }

    // A pooled worker process gets the same PID, user, UTS and IPC
    // namespaces a one-shot action gets, never the mount namespace.
    #[cfg(target_os = "linux")]
    let persistent_workers_namespaced = !matches!(
        use_namespaces,
        crate::running_actions_manager::UseNamespaces::No
    );
    #[cfg(not(target_os = "linux"))]
    let persistent_workers_namespaced = false;

    #[cfg(not(target_os = "linux"))]
    if !config.experimental_readonly_input_mounts.is_empty() {
        return Err(make_err!(
            Code::Unavailable,
            "Read-only input mounts not supported on non-Linux OSes"
        ));
    }

    let running_actions_manager =
        Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
            root_action_directory: config.work_directory.clone(),
            execution_configuration: ExecutionConfiguration {
                cgroup_leaves,
                max_captured_output_bytes: config.max_captured_output_bytes,
                kill_grace: if config.kill_grace_ms == 0 {
                    DEFAULT_KILL_GRACE
                } else {
                    Duration::from_millis(config.kill_grace_ms)
                },
                set_tmpdir: config.set_tmpdir,
                max_concurrent_input_downloads: config.max_concurrent_input_downloads,
                persistent_workers: persistent_worker_settings(
                    config.persistent_workers.as_ref(),
                    persistent_workers_namespaced,
                ),
                buck2_file_capture: config.experimental_buck2_file_capture.clone(),
                entrypoint,
                additional_environment: config.additional_environment.clone(),
                resource_enforcement: resource_enforcement(&config).map(
                    |mut resource_enforcement| {
                        let enforcement = enforcement_config(&config);
                        if let Some(memory) = &mut resource_enforcement.memory {
                            memory.largest_reservation_kb = crate::capacity::advertised_memory_kb(
                                config.capacity.as_ref(),
                                crate::capacity::advertised_memory_headroom_percent(&config),
                                // Read as the registration reads it.
                                observed.filter(|_| {
                                    config.capacity.is_some()
                                        || !config.advertise_above_cgroup_limits
                                }),
                                &config.platform_properties,
                                &enforcement.memory_property_name,
                            );
                            memory.whole_worker_limit_kb = observed.map(|observed| {
                                crate::cgroup_leaf::actions_bound_kb(
                                    observed.memory_kb,
                                    overhead_memory_kb(&config),
                                )
                            });
                        }
                        resource_enforcement
                    },
                ),
                disk: {
                    let enforcement = enforcement_config(&config);
                    crate::disk::DiskSettings {
                        limit_kb: enforcement.disk_limit_kb,
                        ephemeral_limit_kb: enforcement.ephemeral_storage_limit_kb,
                        dedicated: enforcement.disk_dedicated,
                        probe: None,
                    }
                },
            },
            cas_store: fast_slow_store,
            ac_store,
            historical_store,
            upload_action_result_config: &config.upload_action_result,
            max_action_timeout,
            max_upload_timeout,
            max_download_timeout,
            max_cleanup_wait,
            max_cleanup_backoff,
            timeout_handled_externally: config.timeout_handled_externally,
            directory_cache,
            active_input_leases: true,
            #[cfg(target_os = "linux")]
            readonly_input_mounts: config.experimental_readonly_input_mounts.clone(),
            #[cfg(target_os = "linux")]
            use_namespaces,
        })?);
    running_actions_manager.check_volumes().await;
    {
        let manager = Arc::downgrade(&running_actions_manager);
        // Detached: it runs for the worker's whole life, and ends with the
        // manager.
        drop(background_spawn!("disk_refresh", async move {
            loop {
                time::sleep(DISK_REFRESH_INTERVAL).await;
                let Some(manager) = manager.upgrade() else {
                    return;
                };
                manager.refresh_disk().await;
            }
        }));
    }
    // What actions leave behind is reaped here; see `crate::reaper`.
    if let Err(err) = crate::reaper::become_subreaper() {
        warn!(
            ?err,
            "Could not become the subreaper; orphans of actions will not be reaped here"
        );
    }
    drop(background_spawn!("orphan_reaper", async move {
        let mut seen_last = std::collections::BTreeSet::new();
        loop {
            time::sleep(crate::reaper::REAP_INTERVAL).await;
            // The sweep reads /proc for every process; off the runtime.
            let (reaped, seen) = spawn_blocking!("orphan_reaper_sweep", move || {
                crate::reaper::reap_orphaned_zombies(&seen_last)
            })
            .await
            .unwrap_or_default();
            seen_last = seen;
            if reaped > 0 {
                info!(reaped, "Reaped zombies that actions left behind");
            }
        }
    }));
    {
        let manager = running_actions_manager.clone();
        // Detached on purpose: the guarded spawn aborts its task when the
        // handle drops, and this one runs for the worker's whole life.
        drop(background_spawn!("orphan_sweep", async move {
            loop {
                time::sleep(ORPHAN_SWEEP_INTERVAL).await;
                match manager.sweep_orphaned_directories().await {
                    Ok(0) => debug!("Orphan sweep found nothing"),
                    Ok(removed) => info!(removed, "Orphan sweep finished"),
                    Err(err) => warn!(?err, "Orphan sweep failed"),
                }
            }
        }));
    }
    let (worker_id, worker_id_lock) =
        crate::worker_id::kept_beside(Path::new(&config.work_directory), &config.name);
    let mut local_worker = LocalWorker::new_with_connection_factory_and_actions_manager(
        config.clone(),
        running_actions_manager,
        Box::new(move || {
            let config = config.clone();
            Box::pin(async move { connect_to_scheduler(&config).await })
        }),
        Box::new(move |d| Box::pin(time::sleep(d))),
    )
    .with_liveness_runtime(LivenessRuntime::dedicated()?)
    .with_worker_id(worker_id);
    local_worker.worker_id_lock = worker_id_lock;
    Ok(local_worker)
}

/// Connects to the scheduler's worker API the way every worker does: the
/// endpoint, TLS and keepalives from `worker_api_endpoint`.
pub async fn connect_to_scheduler(
    config: &LocalWorkerConfig,
) -> Result<WorkerApiClientWrapper, Error> {
    let timeout = config
        .worker_api_endpoint
        .timeout
        .unwrap_or(DEFAULT_ENDPOINT_TIMEOUT_S);
    let timeout_duration = Duration::from_secs_f32(timeout);
    let tls_config = tls_utils::load_client_config(&config.worker_api_endpoint.tls_config)
        .err_tip(|| "Parsing local worker TLS configuration")?;
    let endpoint = tls_utils::endpoint_from(&config.worker_api_endpoint.uri, tls_config)
        .map_err(|e| {
            Error::from_std_err(Code::InvalidArgument, &e).append("Invalid URI for worker endpoint")
        })?
        .connect_timeout(timeout_duration)
        .timeout(timeout_duration)
        // Probes under and between the messages, so a
        // connection that has gone dead underneath fails
        // here instead of hanging every message on it.
        .tcp_keepalive(Some(seconds_or(
            config.worker_api_endpoint.tcp_keepalive_s,
            DEFAULT_TCP_KEEPALIVE,
        )))
        .http2_keep_alive_interval(seconds_or(
            config.worker_api_endpoint.http2_keepalive_interval_s,
            DEFAULT_HTTP2_KEEPALIVE_INTERVAL,
        ))
        .keep_alive_timeout(seconds_or(
            config.worker_api_endpoint.http2_keepalive_timeout_s,
            DEFAULT_HTTP2_KEEPALIVE_TIMEOUT,
        ))
        .keep_alive_while_idle(true);

    let transport = endpoint.connect().await.map_err(|e| {
        Error::from_std_err(Code::Internal, &e).append(format!(
            "Could not connect to endpoint {}",
            config.worker_api_endpoint.uri
        ))
    })?;
    Ok(WorkerApiClient::new(transport).into())
}

impl<T: WorkerApiClientTrait + 'static, U: RunningActionsManager> LocalWorker<T, U> {
    pub fn new_with_connection_factory_and_actions_manager(
        config: Arc<LocalWorkerConfig>,
        running_actions_manager: Arc<U>,
        connection_factory: ConnectionFactory<T>,
        sleep_fn: Box<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>,
    ) -> Self {
        let metrics = Arc::new(Metrics::new(Arc::downgrade(
            running_actions_manager.metrics(),
        )));
        let registration = WorkerRegistration::new(&config.name);
        // Startup work, before anything depends on the thread: the first
        // admission and registration then wait on no file.
        let free_memory = Arc::new(FreeMemory::default());
        free_memory.set(crate::capacity::free_memory_kb());
        Self {
            cgroup: CgroupFacts::read(&config),
            worker_id: crate::worker_id::sendable(crate::worker_id::fresh(&config.name)),
            worker_id_lock: None,
            held: Arc::default(),
            config,
            running_actions_manager,
            connection_factory,
            sleep_fn: Some(sleep_fn),
            jitter_fn: Box::new(wall_clock_jitter),
            free_memory_fn: Some(Arc::new(crate::capacity::free_memory_kb)),
            free_memory,
            liveness: None,
            metrics,
            registration,
        }
    }

    /// The id this worker gives itself on every connection.
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    /// Names the worker `worker_id` in place of a fresh id, as a process
    /// restarted in place does.
    #[must_use]
    pub fn with_worker_id(mut self, worker_id: String) -> Self {
        self.worker_id = crate::worker_id::sendable(worker_id);
        self
    }

    /// Runs the keepalive and the scheduler connection on `liveness`
    /// instead of the runtime `run` is called on, so that a busy worker
    /// still reports itself alive.
    #[must_use]
    pub fn with_liveness_runtime(mut self, liveness: LivenessRuntime) -> Self {
        self.liveness = Some(liveness);
        self
    }

    /// Takes the worker's free memory from `free_memory_fn` instead of
    /// reading the cgroup, for tests. Read once now and then refreshed on
    /// the blocking pool like the real figure.
    #[must_use]
    pub fn with_free_memory_fn(mut self, free_memory_fn: FreeMemoryFn) -> Self {
        self.free_memory.set(free_memory_fn());
        self.free_memory_fn = Some(free_memory_fn);
        self
    }

    /// A free memory figure that never changes and is never read again,
    /// for the simulator, whose workers must touch neither the host nor a
    /// thread outside its runtime.
    #[must_use]
    pub fn with_fixed_free_memory(mut self, free_memory_kb: Option<u64>) -> Self {
        self.free_memory.set(free_memory_kb);
        self.free_memory_fn = None;
        self
    }

    /// Takes the cgroup's limits as `observed` instead of the ones read,
    /// for tests that must not depend on where they run.
    #[must_use]
    pub const fn with_observed_capacity(
        mut self,
        observed: Option<crate::capacity::ObservedCapacity>,
    ) -> Self {
        self.cgroup.observed = observed;
        self
    }

    /// Whether the worker's memory counts as limited (see
    /// `admits_when_idle`), instead of reading the cgroup, for a run that
    /// must not depend on the host.
    #[must_use]
    pub const fn with_memory_limited(mut self, memory_limited: bool) -> Self {
        self.cgroup.memory_limited = memory_limited;
        self
    }

    /// Takes the reconnect jitter from `jitter_fn` instead of the wall
    /// clock, for tests that need the same backoff every run.
    #[must_use]
    pub fn with_jitter_fn(mut self, jitter_fn: JitterFn) -> Self {
        self.jitter_fn = jitter_fn;
        self
    }

    /// The registration flag this worker flips, for a health registry.
    pub fn registration(&self) -> Arc<WorkerRegistration> {
        self.registration.clone()
    }

    pub fn metrics(&self) -> Arc<Metrics> {
        self.metrics.clone()
    }

    /// The manager that runs this worker's actions.
    pub const fn running_actions_manager(&self) -> &Arc<U> {
        &self.running_actions_manager
    }

    /// Flip a flag that was registered with a health registry before the
    /// worker existed, as the server binary has to.
    #[must_use]
    pub fn with_registration(mut self, registration: Arc<WorkerRegistration>) -> Self {
        self.registration = registration;
        self
    }

    #[allow(
        clippy::missing_const_for_fn,
        reason = "False positive on stable, but not on nightly"
    )]
    pub fn name(&self) -> &String {
        &self.config.name
    }

    async fn register_worker(
        &self,
        client: &mut T,
    ) -> Result<(Registered, Streaming<UpdateForWorker>), Error> {
        let mut extra_envs: HashMap<String, String> = HashMap::new();
        if let Some(ref additional_environment) = self.config.additional_environment {
            for (name, source) in additional_environment {
                let value = match source {
                    EnvironmentSource::Value(value) => Cow::Borrowed(value.as_str()),
                    EnvironmentSource::FromEnvironment => {
                        Cow::Owned(env::var(name).unwrap_or_default())
                    }
                    other => {
                        debug!(
                            ?other,
                            "Worker registration doesn't support this type of additional environment"
                        );
                        continue;
                    }
                };
                extra_envs.insert(name.clone(), value.into_owned());
            }
        }

        // Read when the worker was built. `admits_when_idle` is decided
        // once, so what admission does and what the scheduler is told
        // always agree.
        let mut platform_properties = self.cgroup.platform_properties.clone()?;
        // Disk joins CPU and memory when the worker derives its capacity,
        // unless the pool types it.
        let disk_property = enforcement_config(&self.config).disk_property_name;
        if self.config.capacity.is_some()
            && !platform_properties.contains_key(&disk_property)
            && let Some(disk_kb) = self.running_actions_manager.derived_disk_kb()
        {
            platform_properties.insert(
                disk_property.clone(),
                WorkerProperty::Values(vec![disk_kb.to_string()]),
            );
        }
        let advertised_disk_kb = match platform_properties.get(&disk_property) {
            Some(WorkerProperty::Values(values)) => {
                values.first().and_then(|value| value.parse::<u64>().ok())
            }
            _ => None,
        };
        let observed = self.cgroup.observed;
        let admits_when_idle = self.cgroup.memory_limited;
        let mut connect_worker_request = make_connect_worker_request(
            self.config.name.clone(),
            &platform_properties,
            &extra_envs,
            if self.config.single_use {
                1
            } else {
                self.config.max_inflight_tasks
            },
            admits_when_idle,
        )
        .await?;
        for lowered in crate::capacity::finish_registration(
            &mut connect_worker_request,
            observed,
            &self.config,
        ) {
            debug!(
                property = lowered.property,
                typed = lowered.typed,
                advertised = lowered.advertised,
                "Advertising less than configured: the cgroup allows no more"
            );
        }
        let max_inflight_tasks = connect_worker_request.max_inflight_tasks;
        // The worker's own name, and what it still holds from an earlier
        // connection. Reporting, even nothing, asks the scheduler to adopt
        // what the worker holds when a connection is lost.
        connect_worker_request.worker_id.clone_from(&self.worker_id);
        connect_worker_request.running_operations = Some(RunningOperations {
            operation_ids: self.held.report(),
            memory: Vec::new(),
            uploading: self.held.uploading(),
        });
        let mut update_for_worker_stream = client
            .connect_worker(connect_worker_request)
            .await
            .map_err(|status| from_status(status, "Could not call connect_worker() in worker"))?
            .into_inner();

        // Bounded: a connection that never answers is given up for another.
        let answer_within = Duration::from_secs_f32(
            self.config
                .worker_api_endpoint
                .timeout
                .unwrap_or(DEFAULT_ENDPOINT_TIMEOUT_S),
        );
        let first_msg_update = time::timeout(answer_within, update_for_worker_stream.next())
            .await
            .map_err(|_| {
                make_err!(
                    Code::DeadlineExceeded,
                    "No ConnectionResult within {} s",
                    answer_within.as_secs_f32()
                )
            })?
            .err_tip(|| "Got EOF expected UpdateForWorker")?
            .map_err(|status| from_status(status, "Got error when receiving UpdateForWorker"))?
            .update;

        let Some(Update::ConnectionResult(answer)) = first_msg_update else {
            return Err(make_input_err!(
                "Expected first response from scheduler to be a ConnectionResult got : {:?}",
                first_msg_update
            ));
        };
        self.running_actions_manager
            .registered_disk(advertised_disk_kb, Some(answer.disk_property.as_str()));
        self.running_actions_manager
            .registered_slots(max_inflight_tasks);
        Ok((
            Registered {
                // A scheduler that took the worker's own name acknowledges
                // its results; an older one names it itself, and does not.
                acknowledges: answer.worker_id == self.worker_id,
                adoption_window: answer.adopts.then(|| {
                    Duration::from_secs(answer.adoption_window_s).min(MAX_ADOPTION_WINDOW)
                }),
                silence_timeout: (answer.silence_timeout_s > 0).then(|| {
                    Duration::from_secs(answer.silence_timeout_s).min(MAX_SILENCE_TIMEOUT)
                }),
                worker_id: answer.worker_id,
                dispatch_ack: answer.dispatch_ack,
                memory: MemoryAdmission {
                    max_inflight_tasks,
                    property: answer.memory_property,
                    admits_when_idle,
                    free: self.free_memory.clone(),
                },
            },
            update_for_worker_stream,
        ))
    }

    /// Stops what the worker kept for a scheduler that will not adopt it,
    /// and drops the results it could not deliver.
    async fn stop_kept(&self, why: &'static str) {
        let (actions, results) = give_up(&self.held, &*self.running_actions_manager).await;
        for _ in 0..results {
            self.metrics.results_dropped.inc();
        }
        warn!(
            actions,
            results_dropped = results,
            why,
            "Stopping what this worker kept"
        );
    }

    /// Waits for `work` while the worker keeps what it holds for a scheduler
    /// to adopt: the end of the adoption window stops what it kept, and so
    /// does a shutdown, which also ends the worker. Without anything kept
    /// it is `work` alone.
    async fn while_kept<F: Future>(
        &self,
        work: F,
        kept_until: &mut Option<time::Instant>,
        shutdown_rx: &mut broadcast::Receiver<ShutdownGuard>,
    ) -> Away<F::Output> {
        let Some(until) = *kept_until else {
            return Away::Done(work.await);
        };
        // At the window's end an answer arriving in the same instant is too
        // late: the scheduler may requeue from then on.
        tokio::select! {
            biased;
            () = time::sleep_until(until) => {
                *kept_until = None;
                self.stop_kept("no scheduler adopted this worker within its adoption window")
                    .await;
                Away::WindowEnded
            }
            shutdown_guard = shutdown_rx.recv() => {
                *kept_until = None;
                self.stop_kept("shutting down while disconnected").await;
                drop(shutdown_guard);
                Away::ShutDown
            }
            done = work => Away::Done(done),
        }
    }

    #[instrument(skip(self), level = Level::INFO)]
    pub async fn run(
        mut self,
        mut shutdown_rx: broadcast::Receiver<ShutdownGuard>,
    ) -> Result<(), Error> {
        // Belt-and-suspenders QoS bump: the main binary already calls
        // this before runtime creation so the tokio worker threads
        // inherit P-core preference via pthread QoS inheritance, but
        // any thread that reaches this point should also be tagged in
        // case it was spawned by a path that bypassed `on_thread_start`.
        // No-op on non-macOS.
        let _ = crate::qos::set_user_initiated();

        let liveness = self
            .liveness
            .take()
            .unwrap_or_else(LivenessRuntime::current);
        let _free_memory_refresh = self.free_memory_fn.clone().map(|read| {
            crate::liveness::spawn_free_memory_refresh(&liveness, self.free_memory.clone(), read)
        });

        let sleep_fn = self
            .sleep_fn
            .take()
            .err_tip(|| "Could not unwrap sleep_fn in LocalWorker::run")?;
        let sleep_fn_pin = Pin::new(&sleep_fn);
        let attempts = AtomicU32::new(0);
        let attempts_ref = &attempts;
        let not_leader_retries = AtomicU32::new(0);
        let not_leader_retries_ref = &not_leader_retries;
        let jitter_fn = &self.jitter_fn;
        let registration = &self.registration;
        let error_handler = Box::pin(
            move |err: Error, failure: &'static str, kept: bool| async move {
                if is_not_leader(&err)
                    && not_leader_retries_ref.fetch_add(1, Ordering::AcqRel) < NOT_LEADER_RETRIES
                {
                    info!(
                        ?err,
                        failure, "The scheduler does not lead; connecting again at once"
                    );
                    return;
                }
                not_leader_retries_ref.store(0, Ordering::Release);
                let attempt = attempts_ref.fetch_add(1, Ordering::AcqRel);
                let delay = reconnect_delay(attempt, jitter_fn());
                // Capped too behind standbys: the leader is there, only not
                // yet reached, and may have just taken over.
                let delay = if kept || is_not_leader(&err) {
                    delay.min(KEPT_RETRY_MAX_DELAY)
                } else {
                    delay
                };
                // A worker that comes up before its scheduler is reachable is
                // normal (e.g. pods starting together in Kubernetes), so those
                // startup misses are warnings. Once the worker has registered,
                // losing the scheduler is an error.
                if registration.ever_registered.load(Ordering::Acquire) {
                    error!(
                        ?err,
                        attempt,
                        delay_ms = delay.as_millis(),
                        failure,
                        "Scheduler connection attempt failed, retrying"
                    );
                } else {
                    warn!(
                        ?err,
                        attempt,
                        delay_ms = delay.as_millis(),
                        failure,
                        "Scheduler connection attempt failed, retrying"
                    );
                }
                (sleep_fn_pin)(delay).await;
            },
        );

        // Set while the worker keeps what it holds across a lost connection:
        // until when a scheduler may still adopt it.
        let mut kept_until: Option<time::Instant> = None;
        loop {
            // First connect to our endpoint, on the liveness runtime, so
            // the tasks that drive the connection run where the keepalive
            // does and a keepalive reaches the socket without this runtime.
            // Then register our worker with the scheduler.
            let attempt = async {
                let mut client = liveness
                    .run("connect", (self.connection_factory)())
                    .await
                    .map_err(|e| (e, "connect"))?;
                debug!("Connected to endpoint");
                let (registered, update_for_worker_stream) = self
                    .register_worker(&mut client)
                    .await
                    .map_err(|e| (e, "register"))?;
                Ok::<_, (Error, &'static str)>((client, registered, update_for_worker_stream))
            };
            let attempt = match self
                .while_kept(attempt, &mut kept_until, &mut shutdown_rx)
                .await
            {
                Away::Done(attempt) => attempt,
                Away::WindowEnded => continue,
                Away::ShutDown => return Ok(()),
            };
            let (client, registered, update_for_worker_stream) = match attempt {
                Ok(connected) => connected,
                Err((err, failure)) => {
                    let backoff = (error_handler)(err, failure, kept_until.is_some());
                    if matches!(
                        self.while_kept(backoff, &mut kept_until, &mut shutdown_rx)
                            .await,
                        Away::ShutDown
                    ) {
                        return Ok(());
                    }
                    continue; // Try to connect again.
                }
            };
            // A scheduler that does not adopt does not know, or will not
            // take, what the worker kept: it is stopped, and the worker goes
            // on as a fresh one.
            if kept_until.take().is_some() && registered.adoption_window.is_none() {
                self.stop_kept("the scheduler does not adopt what this worker kept")
                    .await;
            }
            let adoption_window = registered.adoption_window;
            let inner = LocalWorkerImpl::new(
                &self.config,
                client,
                registered,
                self.held.clone(),
                liveness.clone(),
                self.running_actions_manager.clone(),
                self.metrics.clone(),
            );
            info!(
                worker_id = %inner.worker_id,
                adopts = adoption_window.is_some(),
                "Worker registered with scheduler"
            );
            attempts.store(0, Ordering::Release);
            not_leader_retries.store(0, Ordering::Release);
            self.registration.set_registered(true);

            // Now listen for connections and run all other services.
            let run_result = inner.run(update_for_worker_stream, &mut shutdown_rx).await;
            self.registration.set_registered(false);
            if let Err(err) = run_result {
                // A scheduler that adopts holds what this worker runs for the
                // window it named: the actions run on and their results wait
                // for the next connection. A worker whose runtime stopped
                // keeps nothing; it told the scheduler it was leaving.
                if let Some(window) = adoption_window
                    && !self.held.take_forfeit()
                {
                    let now = time::Instant::now();
                    // Past the clock's range the window has ended.
                    kept_until = Some(now.checked_add(window).unwrap_or(now));
                    warn!(
                        ?err,
                        window_s = window.as_secs(),
                        holds = self.held.report().len(),
                        "Lost the scheduler connection; keeping what this worker holds for a scheduler to adopt"
                    );
                } else {
                    // Give in-transit actions a chance to settle before we kill
                    // them, so their results still reach the scheduler.
                    const ITERATIONS: usize = 1_000;

                    let sleep_duration = ACTIONS_IN_TRANSIT_TIMEOUT_S / ITERATIONS as f32;
                    let mut drained = false;
                    for _ in 0..ITERATIONS {
                        if inner.actions_in_transit.load(Ordering::Acquire) == 0 {
                            drained = true;
                            break;
                        }
                        (sleep_fn_pin)(Duration::from_secs_f32(sleep_duration)).await;
                    }
                    if !drained {
                        // Deliberately not fatal. Returning here propagates out of
                        // the worker's main loop and aborts the process, so a
                        // scheduler blip that happened to catch an action in
                        // transit took the whole worker down, and every action it
                        // held then had to run again elsewhere. At fleet scale that
                        // is a restart storm. kill_all() below discards these
                        // actions anyway, so the wait is a courtesy and overrunning
                        // it costs nothing beyond the actions we were already
                        // giving up on.
                        error!(
                            actions_in_transit = inner.actions_in_transit.load(Ordering::Acquire),
                            "Actions in transit did not reach zero before we disconnected from the scheduler"
                        );
                    }

                    // Kill off any existing actions because if we re-connect, we'll
                    // get some more and it might resource lock us. The scheduler
                    // requeues them, so their results are not wanted either.
                    give_up(&self.held, &*self.running_actions_manager).await;

                    if self.config.single_use && self.held.spent() {
                        return Err(
                            err.append("Single-use worker disconnected after accepting its action")
                        );
                    }
                }
                error!(?err, "Worker disconnected from scheduler, reconnecting");
                let backoff = (error_handler)(err, "disconnect", kept_until.is_some());
                if matches!(
                    self.while_kept(backoff, &mut kept_until, &mut shutdown_rx)
                        .await,
                    Away::ShutDown
                ) {
                    return Ok(());
                }
            } else if self.config.single_use {
                return Ok(());
            }
        }
        // Unreachable.
    }
}

#[derive(Debug, MetricsComponent)]
pub struct Metrics {
    #[metric(
        help = "Total number of actions sent to this worker to process. This does not mean it started them, it just means it received a request to execute it."
    )]
    start_actions_received: CounterWithTime,
    #[metric(help = "Total number of disconnects received from the scheduler.")]
    disconnects_received: CounterWithTime,
    #[metric(
        help = "Dispatches this worker declined: at capacity, short of memory, or shutting down."
    )]
    actions_declined: CounterWithTime,
    #[metric(help = "Total number of keep-alives received from the scheduler.")]
    keep_alives_received: CounterWithTime,
    #[metric(
        help = "Results dropped undelivered: no scheduler adopted the worker within its adoption window, it shut down while disconnected, or the scheduler never acknowledged a result sent again and again."
    )]
    results_dropped: CounterWithTime,
    #[metric(
        help = "Stats about the calls to check if an action satisfies the config supplied script."
    )]
    preconditions: AsyncCounterWrapper,
    #[metric]
    #[allow(
        clippy::struct_field_names,
        reason = "TODO Fix this. Triggers on nightly"
    )]
    running_actions_manager_metrics: Weak<RunningActionManagerMetrics>,
}

impl RootMetricsComponent for Metrics {}

impl Metrics {
    /// Results the worker gave up on undelivered.
    pub fn results_dropped(&self) -> u64 {
        self.results_dropped.counter.load(Ordering::Acquire)
    }
}

impl Metrics {
    fn new(running_actions_manager_metrics: Weak<RunningActionManagerMetrics>) -> Self {
        Self {
            start_actions_received: CounterWithTime::default(),
            disconnects_received: CounterWithTime::default(),
            actions_declined: CounterWithTime::default(),
            keep_alives_received: CounterWithTime::default(),
            results_dropped: CounterWithTime::default(),
            preconditions: AsyncCounterWrapper::default(),
            running_actions_manager_metrics,
        }
    }
}

impl Metrics {
    async fn wrap<U, T: Future<Output = U>, F: FnOnce(Arc<Self>) -> T>(
        self: Arc<Self>,
        fut: F,
    ) -> U {
        fut(self).await
    }
}

/// The pool settings from the worker config, defaults for what it leaves at
/// zero or unset.
fn persistent_worker_settings(
    config: Option<&nativelink_config::cas_server::PersistentWorkersConfig>,
    namespaced: bool,
) -> crate::running_actions_manager::PersistentWorkersSettings {
    use crate::persistent_worker::PoolConfig;
    let defaults = PoolConfig::default();
    let pool = config.map_or(defaults, |c| {
        let or_default = |value: u64, default: u64| if value == 0 { default } else { value };
        PoolConfig {
            max_workers_per_key: if c.max_workers_per_key == 0 {
                defaults.max_workers_per_key
            } else {
                c.max_workers_per_key
            },
            idle_timeout: Duration::from_secs(or_default(
                c.idle_timeout_s,
                defaults.idle_timeout.as_secs(),
            )),
            max_requests_per_worker: or_default(
                c.max_requests_per_worker,
                defaults.max_requests_per_worker,
            ),
            shutdown_grace: Duration::from_millis(or_default(
                c.shutdown_grace_ms,
                u64::try_from(defaults.shutdown_grace.as_millis()).unwrap_or(5000),
            )),
            acquire_timeout: Duration::from_secs(or_default(
                c.acquire_timeout_s,
                defaults.acquire_timeout.as_secs(),
            )),
            namespaced,
        }
    });
    crate::running_actions_manager::PersistentWorkersSettings {
        enabled: config.is_some_and(|c| c.enabled),
        pool: PoolConfig { namespaced, ..pool },
    }
}
