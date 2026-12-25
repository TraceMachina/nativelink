// Copyright 2024 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Business Source License, Version 1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may request a copy of the License by emailing contact@nativelink.com.
//
// Use of this module requires an enterprise license agreement, which can be
// attained by emailing contact@nativelink.com or signing up for Nativelink
// Cloud at app.nativelink.com.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `PersistentWorkerPool`: per-`LocalWorker` pool of `LiveWorker`s keyed by
//! `WorkerKey`. Mirrors Bazel's notion of `WorkerKey` — two actions whose
//! executable, startup arguments, wire format, environment and tool files (by
//! Bazel's `persistentWorkerKey`) are identical share a worker process.

use core::time::Duration;
use core::{fmt, mem};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_util::background_spawn;
use nativelink_util::task::JoinHandleDropGuard;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::exec_root::{EXEC_ROOTS_DIR, ExecRoot};
use super::live_worker::LiveWorker;
use super::protocol::{WireFormat, WorkRequest, WorkResponse};

/// The program to start for `executable` (an action's `argv[0]`) in
/// `exec_root`: a relative path with a directory in it names a file in the
/// exec root; an absolute path, or a bare name looked up on `PATH`, is used
/// as it is.
fn exec_root_executable(executable: &Path, exec_root: &Path) -> PathBuf {
    if executable.is_relative() && executable.components().count() > 1 {
        exec_root.join(executable)
    } else {
        executable.to_path_buf()
    }
}

/// Default per-key bound on live workers. Matches Bazel's `worker_max_instances`
/// default and keeps memory pressure bounded without operator intervention.
pub const DEFAULT_MAX_WORKERS_PER_KEY: usize = 4;

/// Default idle timeout. A worker that has not handled a request for this
/// duration is shut down by the background sweeper.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_mins(5);

/// Default per-worker request cap. After this many `dispatch` calls a worker is
/// dropped on `release` (helps recycle accumulated JVM state).
pub const DEFAULT_MAX_REQUESTS_PER_WORKER: u64 = 200;

/// How many keys the pool remembers as persistent workers, and as many as
/// not being one.
const MAX_REMEMBERED_KEYS: usize = 4096;

/// How long a key is remembered as not being a persistent worker.
const NON_WORKER_MEMORY: Duration = Duration::from_mins(15);

/// Most a new process's exec root, its spawn, or an idle process's
/// restaging may take. Worker-side work: past it the action runs one-shot.
pub const STARTUP_TIMEOUT: Duration = Duration::from_mins(2);

/// Default wait for a worker to come back when a key is at its cap.
pub const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

/// Identity by which two persistent-worker actions are considered compatible.
/// Same `WorkerKey` => same worker can serve both.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct WorkerKey {
    /// Resolved tool executable. Mirrors `Action.arguments[0]`.
    pub executable: PathBuf,
    /// The arguments the tool is started with: every argument after the
    /// executable that is not a flagfile, as Bazel's `WorkerParser` splits
    /// them. The flagfiles are the per-request part, sent in the
    /// `WorkRequest`.
    pub startup_args: Vec<String>,
    /// Wire format from the action's `requires-worker-protocol`.
    pub wire_format: WireFormat,
    /// The action's environment, sorted by name. A worker process is
    /// started with exactly this environment, the way a one-shot action is,
    /// so two actions that differ in it do not share a process.
    pub env: Vec<(String, String)>,
    /// Name of instance group this action belongs to.
    pub instance_name: String,
    /// The `persistentWorkerKey` platform property: Bazel's hash of the
    /// tool's files (by content), its startup arguments and its environment.
    /// The path and arguments above do not change when the tool behind them
    /// does, so without this a process started from an old tool would keep
    /// serving actions built against a new one.
    pub tool_key: String,
}

/// The key is logged on every spawn and completion and quoted in errors the
/// client sees, so the environment shows as its variable names only: an
/// action's environment can carry a token. The instance group name is also logged.
impl fmt::Debug for WorkerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerKey")
            .field("executable", &self.executable)
            .field("startup_args", &self.startup_args)
            .field("wire_format", &self.wire_format)
            .field(
                "env",
                &self.env.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            )
            .field("instance_name", &self.instance_name)
            .field("tool_key", &self.tool_key)
            .finish()
    }
}

/// Whether `arg` names a flagfile: `@file`, `--flagfile=file` or
/// `-flagfile=file`, but not an `@@`-escaped argument. Bazel's
/// `WorkerParser::isFlagFileArg`.
#[must_use]
pub fn is_flagfile_arg(arg: &str) -> bool {
    if arg.starts_with("@@") {
        return false;
    }
    let path = arg
        .strip_prefix('@')
        .or_else(|| arg.strip_prefix("--flagfile="))
        .or_else(|| arg.strip_prefix("-flagfile="));
    path.is_some_and(|path| !path.is_empty())
}

impl WorkerKey {
    /// Derive a `WorkerKey` from a full action `argv`, the negotiated wire
    /// format and the action's `persistentWorkerKey`.
    ///
    /// `argv[0]` is the executable. Every later argument that is not a
    /// flagfile is a startup argument; the flagfiles are per-request input
    /// and excluded from the key. A command with no flagfile is not a worker
    /// command (Bazel refuses to run one as a worker) and is an error.
    pub fn from_argv(
        argv: &[String],
        wire_format: WireFormat,
        tool_key: &str,
    ) -> Result<Self, Error> {
        let (exe, rest) = argv.split_first().ok_or_else(|| {
            make_err!(
                Code::InvalidArgument,
                "Cannot derive WorkerKey from empty argument list"
            )
        })?;
        if !rest.iter().any(|arg| is_flagfile_arg(arg)) {
            return Err(make_err!(
                Code::InvalidArgument,
                "A persistent worker command needs an @flagfile or --flagfile= argument; {exe} has none"
            ));
        }
        let startup_args: Vec<String> = rest
            .iter()
            .filter(|arg| !is_flagfile_arg(arg))
            .cloned()
            .collect();
        Ok(Self {
            executable: PathBuf::from(exe),
            startup_args,
            wire_format,
            env: Vec::new(),
            instance_name: String::new(),
            tool_key: tool_key.to_string(),
        })
    }

    /// The environment the worker process is started with, part of the key.
    #[must_use]
    pub fn with_env(mut self, mut env: Vec<(String, String)>) -> Self {
        env.sort();
        self.env = env;
        self
    }

    /// The Action `instance_name` the worker process is started with, part of the key.
    #[must_use]
    pub fn with_instance_name(mut self, instance_name: String) -> Self {
        self.instance_name = instance_name;
        self
    }
}

/// The tool an action runs and the instance it belongs to: what tells, before
/// the action has a [`WorkerKey`], which idle processes it could run in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnTool<'a> {
    /// The action's `persistentWorkerKey`. See [`WorkerKey::tool_key`].
    pub tool_key: &'a str,
    /// Only compared when the pool isolates workers by instance name.
    pub instance_name: &'a str,
}

/// Configuration knobs for a `PersistentWorkerPool`. Defaults are sensible for
/// a JVM-heavy workload; operators can override in `nativelink-config`.
#[derive(Clone, Copy, Debug)]
pub struct PoolConfig {
    pub max_workers_per_key: usize,
    /// Processes across every key, counting one being ended until it has
    /// exited. At it, a spawn first ends the least recently used idle
    /// process of any key. `usize::MAX` is no bound.
    pub max_processes: usize,
    /// Most memory the idle processes may hold, by their last samples; 0
    /// is no limit. Above it, idle processes are ended on a release.
    pub max_idle_memory_kb: u64,
    pub idle_timeout: Duration,
    pub max_requests_per_worker: u64,
    /// SIGKILL grace when shutting a worker down.
    pub shutdown_grace: Duration,
    /// How long `acquire` waits for a worker to come back when the key is
    /// at `max_workers_per_key` with none idle, before the action runs
    /// one-shot instead. Bazel itself queues on `worker_max_instances`; a
    /// one-shot run of a worker tool pays the tool's startup again. It
    /// bounds only that wait, not a spawn or its staging.
    pub acquire_timeout: Duration,
    /// Start each worker process in its own user, PID, UTS, IPC and mount
    /// namespaces, with a fresh `/proc`, as one-shot actions are when the
    /// worker runs with `use_namespaces`. Never a masked root or a private
    /// `/tmp`: the process outlives any one action, so neither can apply
    /// to it.
    pub namespaced: bool,
    /// If false, the Action `instance_name` will not be included in `WorkerKey`s
    /// and Actions having separate `instance_name`s may share the same worker (legacy behavior).
    /// If true, worker processes will be separated according to Action `instance_name`.
    pub isolate_by_instance_name: bool,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_workers_per_key: DEFAULT_MAX_WORKERS_PER_KEY,
            max_processes: usize::MAX,
            max_idle_memory_kb: 0,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_requests_per_worker: DEFAULT_MAX_REQUESTS_PER_WORKER,
            shutdown_grace: Duration::from_secs(5),
            acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
            namespaced: false,
            isolate_by_instance_name: false,
        }
    }
}

/// Reservation handle returned by `acquire`. Holding it removes the worker
/// from the pool's idle set; `release` returns it (unless the request marked
/// it as dead). Drop-without-release is treated as "worker is dead": it is
/// shut down rather than re-pooled.
#[derive(Debug)]
pub struct Lease {
    inner: Option<LeaseInner>,
}

#[derive(Debug)]
struct LeaseInner {
    worker: LiveWorker,
    pool: Arc<PoolInner>,
    key: WorkerKey,
    /// This process is the key's probe: no process of the key has answered
    /// a request yet.
    probe: bool,
}

#[derive(Debug)]
struct CountSlotGuard {
    pool: Arc<PoolInner>,
    key: WorkerKey,
    active: bool,
    /// Ending the probe it was reserved for, too.
    probe: bool,
    /// Holding a place in the pool's total as well as the key's count.
    in_total: bool,
}

impl CountSlotGuard {
    const fn new(pool: Arc<PoolInner>, key: WorkerKey) -> Self {
        Self {
            pool,
            key,
            active: true,
            probe: false,
            in_total: true,
        }
    }

    fn disarm(mut self) {
        self.active = false;
        self.probe = false;
    }
}

impl Drop for CountSlotGuard {
    fn drop(&mut self) {
        if self.probe {
            self.pool.probe_ended(&self.key);
        }
        if self.active {
            self.pool.decrement_count(&self.key, self.in_total);
        }
    }
}

impl Lease {
    pub const fn worker(&mut self) -> &mut LiveWorker {
        &mut self
            .inner
            .as_mut()
            .expect("lease used after release")
            .worker
    }

    /// Records the process's memory at the end of the request, its final
    /// sample, which it holds while idle.
    pub const fn record_memory(&mut self, memory_kb: u64) {
        if let Some(inner) = self.inner.as_mut() {
            inner.worker.set_memory_kb(memory_kb);
        }
    }

    /// Whether this process is the first of its key to be tried: whether
    /// the tool is a persistent worker at all is not known yet.
    pub fn is_probe(&self) -> bool {
        self.inner.as_ref().is_some_and(|inner| inner.probe)
    }

    /// Send one request and wait up to `timeout` for its response. Any
    /// response proves the key's tool is a persistent worker.
    pub async fn dispatch(
        &mut self,
        request: &WorkRequest,
        timeout: Duration,
    ) -> Result<WorkResponse, Error> {
        let inner = self.inner.as_mut().expect("lease used after release");
        let response = inner.worker.dispatch_with_timeout(request, timeout).await?;
        if inner.probe {
            inner.probe = false;
            inner.pool.prove(&inner.key);
        }
        Ok(response)
    }

    /// Return the worker to the pool. Caller signals whether the worker is
    /// still healthy. Unhealthy workers, and workers past their request
    /// cap, are shut down on a task of their own; this does not wait for
    /// them to exit.
    pub async fn release(mut self, healthy: bool) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        if inner.probe {
            inner.pool.probe_ended(&inner.key);
        }
        inner.pool.return_worker(inner.key, inner.worker, healthy);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // If the caller forgot to call `release`, treat the worker as
        // unhealthy and shut it down on a detached task.
        if let Some(inner) = self.inner.take() {
            if inner.probe {
                inner.pool.probe_ended(&inner.key);
            }
            warn!(
                key = ?inner.key,
                "Lease dropped without release; treating worker as unhealthy"
            );
            drop(inner.pool.retire(inner.key, inner.worker));
        }
    }
}

/// Per-key pool state. Wrapped in a `Mutex` because `acquire` and `release`
/// run on different tokio tasks.
#[derive(Debug)]
struct KeyState {
    /// Idle workers ready to serve. Always size <= `total_count`.
    idle: Vec<LiveWorker>,
    /// Total live workers for this key (idle + leased). Used to enforce
    /// `max_workers_per_key`.
    total_count: usize,
    /// Not proven, and one process is serving the first request. Nothing
    /// else starts for the key until it answers or ends.
    probing: bool,
}

impl KeyState {
    const fn new() -> Self {
        Self {
            idle: Vec::new(),
            total_count: 0,
            probing: false,
        }
    }
}

#[derive(Debug, Default)]
struct PoolState {
    keys: HashMap<WorkerKey, KeyState>,
    /// Keys one of whose processes has answered a request: the tool is a
    /// persistent worker, and a process failing its first request later is
    /// that process's failure, not the tool's. Outlives the key's entry;
    /// bounded, and cleared wholesale when full, which costs one more probe
    /// per key.
    proven: HashSet<WorkerKey>,
    /// Keys whose process failed before its first response, and when:
    /// tools that are not persistent workers. Forgotten after
    /// `NON_WORKER_MEMORY`, so a real worker that crashed on its first
    /// request (an OOM) gets another chance; bounded, and cleared wholesale
    /// when full, which costs one more failed start per key. A proven key
    /// is never in it.
    non_workers: HashMap<WorkerKey, std::time::Instant>,
    /// Set when the worker starts shutting down: nothing is pooled after.
    shutting_down: bool,
    /// The process group of every process started and not yet seen to end,
    /// for the kill on the worker's way out.
    groups: HashSet<u32>,
    /// Processes across every key, idle, leased or being ended, and slots
    /// reserved for a spawn. Never above `max_processes`.
    total: usize,
    /// The idle processes' memory by their last sample, in KiB: memory no
    /// action is using, which ending them gives back.
    idle_memory_kb: u64,
}

impl PoolState {
    /// Takes the idle processes that have exited (an OOM kill while idle),
    /// so their memory stops counting: a peek at each, never a reap.
    fn take_dead_idle(&mut self) -> Vec<(WorkerKey, LiveWorker)> {
        let Self {
            keys,
            idle_memory_kb,
            ..
        } = self;
        let mut dead = Vec::new();
        for (key, entry) in keys.iter_mut() {
            for worker in entry.idle.extract_if(.., LiveWorker::is_dead) {
                *idle_memory_kb = idle_memory_kb.saturating_sub(worker.memory_kb());
                dead.push((key.clone(), worker));
            }
        }
        dead
    }

    /// Idle processes to end, least recently used first, until their
    /// memory is back under `limit_kb`; nothing when it is 0. One promised
    /// to an action is as good as busy: not counted, not ended.
    fn over_idle_memory(&mut self, limit_kb: u64) -> Vec<(WorkerKey, LiveWorker)> {
        core::iter::from_fn(|| {
            (limit_kb > 0 && self.unpromised_idle_kb() > limit_kb)
                .then(|| self.take_lru_idle(|_, worker| !worker.is_promised()))
                .flatten()
        })
        .collect()
    }

    /// The idle processes' memory no admitted action is about to use.
    fn unpromised_idle_kb(&self) -> u64 {
        self.idle_memory_kb.saturating_sub(
            self.keys
                .values()
                .flat_map(|entry| &entry.idle)
                .filter(|worker| worker.is_promised())
                .map(LiveWorker::memory_kb)
                .sum(),
        )
    }

    /// An action of `key` got a process other than one promised, so one
    /// promise made for its tool and instance, if there is any, is over.
    /// `key` is as the pool stores it, see `PersistentWorkerPool::pool_key`.
    fn end_promise(&mut self, key: &WorkerKey) {
        if let Some(worker) = self
            .keys
            .iter_mut()
            .filter(|(other, _)| {
                other.tool_key == key.tool_key && other.instance_name == key.instance_name
            })
            .flat_map(|(_, entry)| &mut entry.idle)
            .find(|worker| worker.is_promised())
        {
            worker.set_promised(false);
        }
    }

    /// Takes the least recently used idle process that `may_end` allows, to
    /// be ended, leaving every count as it is. O(idle processes), at most
    /// `max_processes`.
    fn take_lru_idle(
        &mut self,
        may_end: impl Fn(&WorkerKey, &LiveWorker) -> bool,
    ) -> Option<(WorkerKey, LiveWorker)> {
        let (key, index) = self
            .keys
            .iter()
            .flat_map(|(key, entry)| {
                entry
                    .idle
                    .iter()
                    .enumerate()
                    .filter(|(_, worker)| may_end(key, worker))
                    .map(move |(index, worker)| (worker.last_used(), key, index))
            })
            .min_by_key(|(last_used, _, _)| *last_used)
            .map(|(_, key, index)| (key.clone(), index))?;
        let worker = self.keys.get_mut(&key)?.idle.remove(index);
        self.idle_memory_kb = self.idle_memory_kb.saturating_sub(worker.memory_kb());
        Some((key, worker))
    }
}

#[derive(Debug)]
struct PoolInner {
    config: PoolConfig,
    state: Mutex<PoolState>,
    /// Woken whenever a worker is returned, a slot is freed or a probe
    /// ends, for an `acquire` waiting on its key.
    returned: Notify,
}

impl PoolInner {
    /// A process of `key` is gone, or a place reserved for one is given
    /// back; `in_total`: its place in the pool's total too.
    fn decrement_count(&self, key: &WorkerKey, in_total: bool) {
        {
            let mut state = self.state.lock();
            if let Some(s) = state.keys.get_mut(key) {
                s.total_count = s.total_count.saturating_sub(1);
            }
            if in_total {
                state.total = state.total.saturating_sub(1);
            }
        }
        self.returned.notify_waiters();
    }

    /// A process of `key` answered: the key is proven.
    fn prove(&self, key: &WorkerKey) {
        {
            let mut state = self.state.lock();
            if state.proven.len() >= MAX_REMEMBERED_KEYS {
                state.proven.clear();
            }
            state.proven.insert(key.clone());
            if let Some(entry) = state.keys.get_mut(key) {
                entry.probing = false;
            }
        }
        self.returned.notify_waiters();
    }

    /// The probe for `key` ended without an answer; another may start.
    fn probe_ended(&self, key: &WorkerKey) {
        if let Some(entry) = self.state.lock().keys.get_mut(key) {
            entry.probing = false;
        }
        self.returned.notify_waiters();
    }

    /// Stops pooling and hands back every idle process, still counted.
    fn stop_pooling(&self) -> Vec<(WorkerKey, LiveWorker)> {
        let idle = {
            let mut state = self.state.lock();
            state.shutting_down = true;
            state.idle_memory_kb = 0;
            state
                .keys
                .iter_mut()
                .flat_map(|(key, entry)| {
                    mem::take(&mut entry.idle)
                        .into_iter()
                        .map(|worker| (key.clone(), worker))
                })
                .collect()
        };
        self.returned.notify_waiters();
        idle
    }

    /// Shut `worker` down. Its group is dropped from the exit pass's list
    /// after it has been killed and before its leader is reaped, so the exit
    /// pass never signals a group id that could have been reused.
    async fn end(&self, mut worker: LiveWorker) {
        worker.stop(self.config.shutdown_grace).await;
        if let Some(pid) = worker.pid() {
            self.state.lock().groups.remove(&pid);
        }
        worker.reap(self.config.shutdown_grace).await;
    }

    fn return_worker(self: &Arc<Self>, key: WorkerKey, worker: LiveWorker, healthy: bool) {
        let exceeded_cap = worker.request_count() >= self.config.max_requests_per_worker;
        let (worker, over_limit) = {
            let mut state = self.state.lock();
            if healthy && !exceeded_cap && !state.shutting_down {
                state.idle_memory_kb += worker.memory_kb();
                let entry = state.keys.entry(key.clone()).or_insert_with(KeyState::new);
                entry.idle.push(worker);
                (None, state.over_idle_memory(self.config.max_idle_memory_kb))
            } else {
                (Some(worker), Vec::new())
            }
        };
        for (key, worker) in over_limit {
            info!(
                ?key,
                memory_kb = worker.memory_kb(),
                limit_kb = self.config.max_idle_memory_kb,
                "Ending an idle persistent worker: idle workers hold more than max_idle_memory"
            );
            drop(self.retire(key, worker));
        }
        if let Some(worker) = worker {
            debug!(
                ?key,
                request_count = worker.request_count(),
                healthy,
                "Retiring persistent worker"
            );
            drop(self.retire(key, worker));
            return;
        }
        self.returned.notify_waiters();
    }

    /// Ends `victims`; each keeps its place until it has exited. Returns how
    /// many.
    fn retire_all(self: &Arc<Self>, victims: Vec<(WorkerKey, LiveWorker)>) -> usize {
        let ended = victims.len();
        for (key, worker) in victims {
            drop(self.retire(key, worker));
        }
        ended
    }

    /// Ends idle processes found dead; each keeps its place until reaped.
    fn retire_dead(self: &Arc<Self>, dead: Vec<(WorkerKey, LiveWorker)>) {
        for (key, worker) in dead {
            warn!(?key, "An idle persistent worker had exited; removing it");
            drop(self.retire(key, worker));
        }
    }

    /// Ends `worker` on a task of its own. It keeps its place in the
    /// count until it has exited, so a cap is never exceeded by a process
    /// on its way out, and the caller does not wait for it.
    fn retire(self: &Arc<Self>, key: WorkerKey, worker: LiveWorker) -> JoinHandle<()> {
        let count_slot = CountSlotGuard::new(self.clone(), key);
        let pool = self.clone();
        background_spawn!("persistent_worker_retire", async move {
            pool.end(worker).await;
            drop(count_slot);
        })
    }
}

/// Whether `key` is remembered as not a persistent worker; a memory past
/// `NON_WORKER_MEMORY` is forgotten here.
fn known_non_worker(state: &mut PoolState, key: &WorkerKey) -> bool {
    match state.non_workers.get(key) {
        Some(marked) if marked.elapsed() < NON_WORKER_MEMORY => true,
        Some(_) => {
            state.non_workers.remove(key);
            false
        }
        None => false,
    }
}

/// The pool itself.
#[derive(Clone, Debug)]
pub struct PersistentWorkerPool {
    inner: Arc<PoolInner>,
}

impl Default for PersistentWorkerPool {
    fn default() -> Self {
        Self::new(PoolConfig::default())
    }
}

impl PersistentWorkerPool {
    /// `key` as the pool stores it: without its instance name unless workers
    /// are isolated by it. Every public method taking a key goes through
    /// this, so a verdict on a tool is found again by the next instance.
    fn pool_key<'a>(&self, key: &'a WorkerKey) -> Cow<'a, WorkerKey> {
        if self.inner.config.isolate_by_instance_name || key.instance_name.is_empty() {
            Cow::Borrowed(key)
        } else {
            Cow::Owned(key.clone().with_instance_name(String::new()))
        }
    }

    /// Remember that `key`'s tool is not a persistent worker, unless one
    /// of its processes has answered a request. Actions waiting for the
    /// verdict run one-shot. Returns whether the key was marked.
    pub fn mark_non_worker(&self, key: &WorkerKey) -> bool {
        let key = self.pool_key(key);
        {
            let mut state = self.inner.state.lock();
            if state.proven.contains(key.as_ref()) {
                return false;
            }
            if state.non_workers.len() >= MAX_REMEMBERED_KEYS {
                state.non_workers.clear();
            }
            state
                .non_workers
                .insert(key.into_owned(), std::time::Instant::now());
        }
        self.inner.returned.notify_waiters();
        true
    }

    /// Whether `key`'s tool failed to start as a persistent worker before.
    pub fn is_known_non_worker(&self, key: &WorkerKey) -> bool {
        known_non_worker(&mut self.inner.state.lock(), &self.pool_key(key))
    }

    pub fn new(config: PoolConfig) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                config,
                state: Mutex::new(PoolState::default()),
                returned: Notify::new(),
            }),
        }
    }

    /// Acquire a worker for `key`. If an idle worker is available it is
    /// returned. Otherwise a new one is spawned, capped at
    /// `max_workers_per_key`. At the cap with none idle, it waits up to
    /// `acquire_timeout` for one to come back, then returns
    /// `Err(Code::ResourceExhausted)` and the caller runs the action
    /// one-shot. The waits, at a cap and for an evicted process to exit,
    /// share `acquire_timeout`; a spawn or a restaging is bounded by
    /// [`STARTUP_TIMEOUT`]. All of it is the worker's time, not the
    /// action's.
    ///
    /// The worker is handed back with `action_directory` staged into its
    /// exec root (see [`ExecRoot`]): a new process is started in one made
    /// under `root_action_directory`, an idle one has its exec root restaged
    /// for this action. The executable and any relative startup paths are
    /// resolved there, as Bazel resolves them in its worker's exec root.
    pub async fn acquire(
        &self,
        key: WorkerKey,
        root_action_directory: &Path,
        action_directory: &Path,
    ) -> Result<Lease, Error> {
        let key = self.pool_key(&key).into_owned();
        let (mut lease, spawned) = self
            .acquire_process(key, root_action_directory, action_directory)
            .await?;
        // A new process was started in an exec root staged for this action.
        // Staging it again would remove what the tool has written since.
        let staged = match lease.worker().exec_root() {
            Some(exec_root) if !spawned => {
                tokio::time::timeout(STARTUP_TIMEOUT, exec_root.stage(action_directory))
                    .await
                    .unwrap_or_else(|_| {
                        Err(make_err!(
                            Code::DeadlineExceeded,
                            "Restaging a persistent worker took longer than {STARTUP_TIMEOUT:?}"
                        ))
                    })
            }
            _ => Ok(()),
        };
        if let Err(err) = staged {
            lease.release(false).await;
            return Err(err);
        }
        Ok(lease)
    }

    /// A leased process, and whether it was spawned for this call.
    async fn acquire_process(
        &self,
        key: WorkerKey,
        root_action_directory: &Path,
        action_directory: &Path,
    ) -> Result<(Lease, bool), Error> {
        let deadline = tokio::time::Instant::now() + self.inner.config.acquire_timeout;
        let (probe, victim) = loop {
            // Take an idle worker, or reserve a slot to spawn one, without
            // blocking on the spawn itself.
            let notified = {
                let mut state = self.inner.state.lock();
                if state.shutting_down {
                    return Err(make_err!(
                        Code::Unavailable,
                        "The worker is shutting down; not starting a persistent worker for {key:?}"
                    ));
                }
                // The verdict on a probe this acquire was waiting for.
                if known_non_worker(&mut state, &key) {
                    return Err(make_err!(
                        Code::FailedPrecondition,
                        "{key:?} did not start as a persistent worker"
                    ));
                }
                let PoolState {
                    keys,
                    groups,
                    total,
                    idle_memory_kb,
                    ..
                } = &mut *state;
                let entry = keys.entry(key.clone()).or_insert_with(KeyState::new);
                while let Some(mut worker) = entry.idle.pop() {
                    *idle_memory_kb = idle_memory_kb.saturating_sub(worker.memory_kb());
                    if worker.is_dead() {
                        // Process died while idle (e.g. JVM OOM). Drop it.
                        entry.total_count = entry.total_count.saturating_sub(1);
                        *total = total.saturating_sub(1);
                        if let Some(pid) = worker.pid() {
                            groups.remove(&pid);
                        }
                        continue;
                    }
                    if worker.is_promised() {
                        worker.set_promised(false);
                    } else {
                        state.end_promise(&key);
                    }
                    let lease = Lease {
                        inner: Some(LeaseInner {
                            worker,
                            pool: self.inner.clone(),
                            key,
                            probe: false,
                        }),
                    };
                    return Ok((lease, false));
                }
                // An unproven key is tried by one process at a time. The
                // rest wait for its first request to be answered, however
                // long that request is, up to `acquire_timeout`.
                if !entry.probing && entry.total_count < self.inner.config.max_workers_per_key {
                    // The pool is full: the least recently used idle process
                    // of another key makes room, and keeps the place counted
                    // until it has exited.
                    let room = if *total < self.inner.config.max_processes {
                        *total += 1;
                        Some(None)
                    } else {
                        state.take_lru_idle(|_, _| true).map(Some)
                    };
                    if let Some(victim) = room {
                        // Reserve a slot before releasing the lock so a
                        // concurrent acquire can't over-commit.
                        let probe = !state.proven.contains(&key);
                        let entry = state.keys.entry(key.clone()).or_insert_with(KeyState::new);
                        entry.total_count += 1;
                        entry.probing = probe;
                        state.end_promise(&key);
                        break (probe, victim);
                    }
                }
                // At the cap with nothing idle, or a probe running: wait for
                // a worker to come back or the probe's verdict. The waiter is
                // registered under the lock so a return between the check
                // and the wait is not missed.
                let notified = self.inner.returned.notified();
                let mut notified = Box::pin(notified);
                notified.as_mut().enable();
                notified
            };
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(make_err!(
                    Code::ResourceExhausted,
                    "No persistent worker for {key:?} came free within {:?} ({} per key, {} in all)",
                    self.inner.config.acquire_timeout,
                    self.inner.config.max_workers_per_key,
                    self.inner.config.max_processes
                ));
            }
        };

        // Lock released; spawn outside the critical section.
        let mut count_slot = CountSlotGuard::new(self.inner.clone(), key.clone());
        count_slot.probe = probe;
        if let Some((victim_key, victim)) = victim {
            // The slot goes with the victim's ending and comes back once it
            // has exited, or is released there if this acquire is dropped.
            // The victim stays counted against its own key until then.
            let (slot_tx, slot_rx) = tokio::sync::oneshot::channel();
            let pool = self.inner.clone();
            let mut victim_slot = CountSlotGuard::new(self.inner.clone(), victim_key);
            victim_slot.in_total = false;
            drop(background_spawn!("persistent_worker_evict", async move {
                pool.end(victim).await;
                drop(victim_slot);
                drop(slot_tx.send(count_slot));
            }));
            count_slot = match tokio::time::timeout_at(deadline, slot_rx).await {
                Ok(Ok(count_slot)) => count_slot,
                Ok(Err(_)) => {
                    return Err(make_err!(
                        Code::Internal,
                        "Ending a persistent worker to make room for {key:?} failed"
                    ));
                }
                Err(_) => {
                    return Err(make_err!(
                        Code::ResourceExhausted,
                        "The persistent worker ended to make room for {key:?} did not exit within {:?}",
                        self.inner.config.acquire_timeout
                    ));
                }
            };
        }
        let spawn = async {
            let exec_root = ExecRoot::create(root_action_directory)?;
            // Staged before the process starts: a tool reads its own files
            // (a jar named on its command line) as it starts.
            exec_root.stage(action_directory).await?;
            let executable = exec_root_executable(&key.executable, exec_root.path());
            let mut worker = LiveWorker::spawn(
                &executable,
                &key.startup_args,
                key.wire_format,
                exec_root.path(),
                &key.env,
                &key.instance_name,
                self.inner.config.namespaced,
            )?;
            worker.attach_exec_root(exec_root);
            if let Some(pid) = worker.pid() {
                self.inner.state.lock().groups.insert(pid);
            }
            Ok::<_, Error>(worker)
        };
        let spawn_result = tokio::time::timeout(STARTUP_TIMEOUT, spawn)
            .await
            .unwrap_or_else(|_| {
                Err(make_err!(
                    Code::DeadlineExceeded,
                    "Starting a persistent worker took longer than {STARTUP_TIMEOUT:?}"
                ))
            });
        let worker = match spawn_result {
            Ok(w) => w,
            Err(err) => {
                return Err(err).err_tip(|| format!("Spawning persistent worker for {key:?}"));
            }
        };
        count_slot.disarm();
        info!(?key, probe, "Spawned new persistent worker");
        let lease = Lease {
            inner: Some(LeaseInner {
                worker,
                pool: self.inner.clone(),
                key,
                probe,
            }),
        };
        Ok((lease, true))
    }

    /// Runs `sweep_idle` on a timer until the pool is dropped. Without it an
    /// idle worker process, a JVM as a rule, lived as long as the worker did.
    pub fn spawn_sweeper(&self) -> JoinHandleDropGuard<()> {
        let inner = Arc::downgrade(&self.inner);
        let interval = (self.inner.config.idle_timeout / 4).max(Duration::from_secs(1));
        JoinHandleDropGuard::new(background_spawn!("persistent_worker_sweeper", async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                Self { inner }.sweep_idle();
            }
        }))
    }

    /// Finds `want_kb` for an action in the memory [`Self::idle_memory_kb`]
    /// reports. An idle process of `own_tool`, the action's own tool, is
    /// what the action will run in, unless workers are isolated by instance
    /// name and it is another instance's: it is kept, promised to the action, and
    /// its memory counts. For the rest, idle processes are ended, other
    /// tools' first, least recently used first; each keeps its place until
    /// it has exited. When all of it would not cover `want_kb` nothing is
    /// ended or promised: falling short gains nothing. Unless the action is
    /// `admitted` whatever this finds, with nothing else in flight: any room
    /// helps it then, and promises to earlier actions are stale. Returns how
    /// many were ended, and the memory found.
    pub fn reclaim(
        &self,
        want_kb: u64,
        own_tool: Option<OwnTool<'_>>,
        admitted: bool,
    ) -> (usize, u64) {
        let isolated = self.inner.config.isolate_by_instance_name;
        let is_own = |key: &WorkerKey| {
            own_tool.is_some_and(|own| {
                own.tool_key == key.tool_key
                    && (!isolated || own.instance_name == key.instance_name)
            })
        };
        let mut found_kb = 0;
        let (dead, victims): (_, Vec<_>) = {
            let mut state = self.inner.state.lock();
            let dead = state.take_dead_idle();
            let mut victims = Vec::new();
            if admitted {
                for worker in state.keys.values_mut().flat_map(|entry| &mut entry.idle) {
                    worker.set_promised(false);
                }
            }
            if admitted || state.unpromised_idle_kb() >= want_kb {
                // From the end, as an acquire takes them.
                if let Some(own) = state
                    .keys
                    .iter_mut()
                    .filter(|(key, _)| is_own(key))
                    .flat_map(|(_, entry)| entry.idle.iter_mut().rev())
                    .find(|worker| !worker.is_promised())
                {
                    own.set_promised(true);
                    found_kb = own.memory_kb();
                }
                while found_kb < want_kb {
                    let Some(victim) = state
                        .take_lru_idle(|key, worker| !worker.is_promised() && !is_own(key))
                        .or_else(|| state.take_lru_idle(|_, worker| !worker.is_promised()))
                    else {
                        break;
                    };
                    found_kb += victim.1.memory_kb();
                    victims.push(victim);
                }
            }
            (dead, victims)
        };
        self.inner.retire_dead(dead);
        (self.inner.retire_all(victims), found_kb)
    }

    /// Ends every idle process. Returns how many, without those that had
    /// died already and give nothing back.
    pub fn end_idle(&self) -> usize {
        let (dead, victims): (_, Vec<_>) = {
            let mut state = self.inner.state.lock();
            let dead = state.take_dead_idle();
            let victims = core::iter::from_fn(|| state.take_lru_idle(|_, _| true)).collect();
            (dead, victims)
        };
        self.inner.retire_dead(dead);
        self.inner.retire_all(victims)
    }

    /// The idle processes' memory by their last sample, in KiB, after
    /// dropping any that died while idle, and without those promised to an
    /// action: what [`Self::reclaim`] can find.
    pub fn idle_memory_kb(&self) -> u64 {
        let (dead, idle_memory_kb) = {
            let mut state = self.inner.state.lock();
            (state.take_dead_idle(), state.unpromised_idle_kb())
        };
        self.inner.retire_dead(dead);
        idle_memory_kb
    }

    #[cfg(test)]
    fn idle_sums(&self) -> (u64, u64) {
        let state = self.inner.state.lock();
        let actual = state
            .keys
            .values()
            .flat_map(|entry| &entry.idle)
            .map(LiveWorker::memory_kb)
            .sum();
        (state.idle_memory_kb, actual)
    }

    /// How many worker processes the pool holds, idle or leased.
    pub fn live_workers(&self) -> usize {
        self.inner.state.lock().total
    }

    #[cfg(test)]
    fn key_entries(&self) -> usize {
        self.inner.state.lock().keys.len()
    }

    /// Drop all idle workers whose `last_used` is older than `idle_timeout`.
    /// Intended to be called periodically from a background task.
    pub fn sweep_idle(&self) {
        let threshold = std::time::Instant::now()
            .checked_sub(self.inner.config.idle_timeout)
            .unwrap_or_else(std::time::Instant::now);
        let evicted: Vec<(WorkerKey, LiveWorker)> = {
            let mut state = self.inner.state.lock();
            let mut evicted = state.take_dead_idle();
            let PoolState {
                keys,
                idle_memory_kb,
                ..
            } = &mut *state;
            for (key, entry) in keys {
                let (keep, drop_): (Vec<_>, Vec<_>) = mem::take(&mut entry.idle)
                    .into_iter()
                    .partition(|w| w.last_used() >= threshold);
                let dropped_kb: u64 = drop_.iter().map(LiveWorker::memory_kb).sum();
                *idle_memory_kb = idle_memory_kb.saturating_sub(dropped_kb);
                entry.idle = keep;
                evicted.extend(drop_.into_iter().map(|w| (key.clone(), w)));
            }
            // Bounds the map by the live keys and one period's worth more.
            state.keys.retain(|_, entry| entry.total_count > 0);
            evicted
        };
        for (key, w) in evicted {
            drop(self.inner.retire(key, w));
        }
    }

    /// The worker is draining: nothing is pooled from now on, and every
    /// idle process is ended. A process serving an action keeps serving it
    /// and is ended when it is released.
    pub async fn shutdown(&self) {
        let retiring: Vec<_> = self
            .inner
            .stop_pooling()
            .into_iter()
            .map(|(key, worker)| self.inner.retire(key, worker))
            .collect();
        futures::future::join_all(retiring).await;
    }

    /// The worker is exiting, and no destructor runs after this: SIGKILL to
    /// every process group the pool started that is still running, idle,
    /// serving or being ended, and every exec root under
    /// `root_action_directory` removed.
    pub async fn finish_shutdown(&self, root_action_directory: &Path) {
        let retiring: Vec<_> = self
            .inner
            .stop_pooling()
            .into_iter()
            .map(|(key, worker)| self.inner.retire(key, worker))
            .collect();
        {
            // Under the lock `end` takes to forget a group before reaping its
            // leader: every id here is still its group's.
            let mut state = self.inner.state.lock();
            let groups = mem::take(&mut state.groups);
            #[cfg(target_family = "unix")]
            for pgid in groups {
                crate::running_actions_manager::signal_process_group(pgid, libc::SIGKILL);
            }
            #[cfg(not(target_family = "unix"))]
            drop(groups);
        }
        futures::future::join_all(retiring).await;
        let exec_roots = root_action_directory.join(EXEC_ROOTS_DIR);
        if let Err(err) = nativelink_util::fs::remove_dir_all(&exec_roots).await
            && err.code != Code::NotFound
        {
            warn!(path = %exec_roots.display(), ?err, "Could not remove persistent worker exec roots");
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::io::Write as _;

    #[cfg(unix)]
    use nativelink_macro::nativelink_test;

    use super::*;

    const INSTANCE_NAME: &str = "instance_name";

    #[cfg(unix)]
    fn shell_script(working_dir: &Path, body: &str) -> PathBuf {
        let path = working_dir.join("worker.sh");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        file.sync_all().unwrap();
        path
    }

    /// The worker process gets only the environment in its key, so the
    /// scripts need PATH to find `sleep` wherever the tests run.
    #[cfg(unix)]
    fn path_env() -> Vec<(String, String)> {
        vec![(
            "PATH".to_string(),
            std::env::var("PATH").unwrap_or_default(),
        )]
    }

    /// An empty action directory beside the exec roots, for a worker whose
    /// tool lives elsewhere.
    fn action_dir(dir: &Path) -> PathBuf {
        let action = dir.join("action");
        std::fs::create_dir_all(&action).unwrap();
        action
    }

    #[cfg(unix)]
    fn shell_worker_key(script: &Path) -> WorkerKey {
        WorkerKey {
            executable: PathBuf::from("/bin/sh"),
            startup_args: vec![script.display().to_string()],
            wire_format: WireFormat::Json,
            env: path_env(),
            tool_key: String::new(),
            instance_name: INSTANCE_NAME.to_string(),
        }
    }

    #[test]
    fn worker_key_distinguishes_different_instance_names() {
        let instance_name_a: &str = "instance name a";
        let instance_name_b: &str = "instance name b";
        let a = key(&["javac", "@a"], WireFormat::Proto, "k")
            .unwrap()
            .with_instance_name(instance_name_a.to_string());
        let b = key(&["javac", "@a"], WireFormat::Proto, "k")
            .unwrap()
            .with_instance_name(instance_name_b.to_string());
        let c = key(&["javac", "@a"], WireFormat::Proto, "k")
            .unwrap()
            .with_instance_name(instance_name_a.to_string()); // A copy of a
        assert_ne!(a, b);
        assert_eq!(a, c);
    }

    fn key(argv: &[&str], wire_format: WireFormat, tool_key: &str) -> Result<WorkerKey, Error> {
        let argv: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        WorkerKey::from_argv(&argv, wire_format, tool_key)
    }

    #[test]
    fn worker_key_excludes_flagfiles_wherever_they_are() {
        // Bazel's split: every flagfile is per-request, every other argument
        // starts the tool, whatever order they come in.
        let key = key(
            &[
                "javac",
                "-source",
                "21",
                "@args.txt",
                "--flagfile=more.txt",
                "-g",
            ],
            WireFormat::Proto,
            "k",
        )
        .unwrap();
        assert_eq!(key.executable, PathBuf::from("javac"));
        assert_eq!(key.startup_args, vec!["-source", "21", "-g"]);
    }

    #[test]
    fn worker_key_handles_empty_startup_args() {
        let key = key(&["javac", "@args.txt"], WireFormat::Json, "k").unwrap();
        assert_eq!(key.startup_args, Vec::<String>::new());
        assert_eq!(key.wire_format, WireFormat::Json);
    }

    #[test]
    fn worker_key_refuses_a_command_without_a_flagfile() {
        // `/bin/bash -c "..."` from a genrule: not a worker command, whatever
        // its platform says. An `@@` argument is an escaped literal, not a
        // flagfile.
        assert!(
            key(
                &["/bin/bash", "-c", "echo hi > out"],
                WireFormat::Proto,
                "k"
            )
            .is_err()
        );
        assert!(key(&["tool", "@@literal"], WireFormat::Proto, "k").is_err());
        assert!(key(&["tool", "@"], WireFormat::Proto, "k").is_err());
    }

    #[test]
    fn worker_key_rejects_empty_argv() {
        assert!(key(&[], WireFormat::Proto, "k").is_err());
    }

    #[test]
    fn worker_key_equality_collapses_compatible_actions() {
        let a = key(&["javac", "-source", "21", "@a"], WireFormat::Proto, "k").unwrap();
        let b = key(&["javac", "-source", "21", "@b"], WireFormat::Proto, "k").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn worker_key_distinguishes_different_startup_args() {
        let a = key(&["javac", "-source", "21", "@a"], WireFormat::Proto, "k").unwrap();
        let b = key(&["javac", "-source", "17", "@a"], WireFormat::Proto, "k").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn worker_key_distinguishes_wire_formats() {
        let a = key(&["javac", "@a"], WireFormat::Proto, "k").unwrap();
        let b = key(&["javac", "@a"], WireFormat::Json, "k").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn worker_key_distinguishes_tool_content() {
        // The same path and arguments with different tool files behind them:
        // a process started from the old tool must not serve the new one.
        let a = key(&["./worker.py", "@a"], WireFormat::Json, "old-tool-hash").unwrap();
        let b = key(&["./worker.py", "@a"], WireFormat::Json, "new-tool-hash").unwrap();
        assert_ne!(a, b);
        assert!(format!("{b:?}").contains("new-tool-hash"));
    }

    #[test]
    fn worker_key_distinguishes_environments_and_ignores_their_order() {
        let base = || key(&["javac", "@a"], WireFormat::Proto, "k").unwrap();
        let a = base().with_env(vec![
            ("PATH".into(), "/bin".into()),
            ("LANG".into(), "C".into()),
        ]);
        let b = base().with_env(vec![
            ("LANG".into(), "C".into()),
            ("PATH".into(), "/bin".into()),
        ]);
        let c = base().with_env(vec![("PATH".into(), "/usr/bin".into())]);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn flagfile_args_match_bazel() {
        for arg in [
            "@a.params",
            "--flagfile=a",
            "-flagfile=a",
            "@bazel-out/x/y.params",
        ] {
            assert!(is_flagfile_arg(arg), "{arg}");
        }
        for arg in ["@@a", "@", "--flagfile=", "-source", "a@b", "--other=@x"] {
            assert!(!is_flagfile_arg(arg), "{arg}");
        }
    }

    #[nativelink_test]
    #[cfg(unix)]
    async fn sweeper_retires_a_worker_idle_past_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), "exec sleep 60\n");
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            idle_timeout: Duration::from_millis(200),
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let _sweeper = pool.spawn_sweeper();

        let lease = pool
            .acquire(key, dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        lease.release(true).await;
        assert_eq!(pool.live_workers(), 1);

        // The sweeper runs every second at least; by then the worker has
        // been idle far longer than its timeout.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while pool.live_workers() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(pool.live_workers(), 0, "the idle worker was not retired");
    }

    /// Retiring a process does not hold the action that released it: the
    /// release returns at once, and the process keeps its place in the
    /// count until it has exited.
    #[nativelink_test]
    #[cfg(unix)]
    async fn release_does_not_wait_for_exit() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), FORKS_A_HELPER);
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_workers_per_key: 1,
            shutdown_grace: Duration::from_secs(1),
            acquire_timeout: Duration::from_secs(5),
            ..PoolConfig::default()
        });
        let lease = pool
            .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        let released = std::time::Instant::now();
        lease.release(false).await;
        assert!(
            released.elapsed() < Duration::from_millis(500),
            "release waited {:?} for the process to exit",
            released.elapsed()
        );
        assert_eq!(pool.live_workers(), 1, "counted until it has exited");
        let next = tokio::time::timeout(
            Duration::from_secs(5),
            pool.acquire(key, dir.path(), &action_dir(dir.path())),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(released.elapsed() >= Duration::from_secs(1));
        next.release(false).await;
    }

    #[nativelink_test]
    #[cfg(unix)]
    async fn pool_shares_workers_for_different_instance_names_when_isolation_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), "exec sleep 60\n");
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            isolate_by_instance_name: false,
            max_workers_per_key: 1,
            ..Default::default()
        });
        let mut lease_1 = pool
            .acquire(
                key.clone().with_instance_name("instance_a".to_string()),
                dir.path(),
                &action_dir(dir.path()),
            )
            .await
            .unwrap();
        let pid_1 = &lease_1.worker().pid().expect("live worker has a PID");
        lease_1.release(true).await;
        assert_eq!(pool.live_workers(), 1);

        // Different instance_name used but isolate_by_instance_name is false
        // So the same worker should be reused
        let mut lease_2 = pool
            .acquire(
                key.clone().with_instance_name("instance_b".to_string()),
                dir.path(),
                &action_dir(dir.path()),
            )
            .await
            .unwrap();
        assert_eq!(
            pool.live_workers(),
            1,
            "Worker should have been reused across different instance_names but live_workers() != 1"
        );
        let pid_2 = &lease_2.worker().pid().expect("live worker has a PID");
        lease_2.release(true).await;

        assert_eq!(
            pid_1, pid_2,
            "Worker should have been reused across different instance_names but worker PIDs differ"
        );
    }

    #[nativelink_test]
    #[cfg(unix)]
    async fn pool_uses_different_workers_for_different_instance_names_when_isolation_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), "exec sleep 60\n");
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            isolate_by_instance_name: true,
            max_workers_per_key: 1,
            ..Default::default()
        });

        // Fresh worker added to the pool with a task
        let mut lease_1 = pool
            .acquire(
                key.clone().with_instance_name("instance_a".to_string()),
                dir.path(),
                &action_dir(dir.path()),
            )
            .await
            .unwrap();
        let pid_1 = &lease_1.worker().pid().expect("live worker has a PID");
        lease_1.release(true).await;
        assert_eq!(pool.live_workers(), 1);

        // Different instance_name used and isolate_by_instance_name is true
        // so a fresh worker should be used
        let mut lease_2 = pool
            .acquire(
                key.clone().with_instance_name("instance_b".to_string()),
                dir.path(),
                &action_dir(dir.path()),
            )
            .await
            .unwrap();
        assert_eq!(
            pool.live_workers(),
            2,
            "Separate workers should be used for different instance_names but live_workers() != 2"
        );
        let pid_2 = &lease_2.worker().pid().expect("live worker has a PID");
        lease_2.release(true).await;

        assert_ne!(
            pid_1, pid_2,
            "Separate workers should be used for different instance_names but worker PIDs are the same"
        );
    }

    /// A verdict that a tool is not a worker is shared by instances exactly
    /// when its processes are.
    #[nativelink_test]
    #[cfg(unix)]
    async fn non_worker_verdict_follows_instance_name_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), "exec sleep 60\n");
        for isolate_by_instance_name in [false, true] {
            let pool = PersistentWorkerPool::new(PoolConfig {
                isolate_by_instance_name,
                shutdown_grace: Duration::from_millis(100),
                ..Default::default()
            });
            let instance =
                |name: &str| shell_worker_key(&script).with_instance_name(name.to_string());
            assert!(pool.mark_non_worker(&instance("instance_a")));
            assert!(pool.is_known_non_worker(&instance("instance_a")));
            assert_eq!(
                pool.is_known_non_worker(&instance("instance_b")),
                !isolate_by_instance_name
            );
            let refused = pool
                .acquire(instance("instance_a"), dir.path(), &action_dir(dir.path()))
                .await;
            assert_eq!(refused.err().unwrap().code, Code::FailedPrecondition);
        }
    }

    #[nativelink_test]
    #[cfg(unix)]
    async fn acquire_at_the_cap_waits_for_a_returned_worker() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), "exec sleep 60\n");
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_workers_per_key: 1,
            shutdown_grace: Duration::from_millis(100),
            acquire_timeout: Duration::from_secs(5),
            ..PoolConfig::default()
        });

        let lease = pool
            .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        let waiter = {
            let pool = pool.clone();
            let key = key.clone();
            let dir = dir.path().to_path_buf();
            background_spawn!("persistent_worker_acquire_waiter", async move {
                pool.acquire(key, &dir, &action_dir(&dir)).await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !waiter.is_finished(),
            "the second acquire should be waiting at the cap"
        );
        lease.release(true).await;
        let second = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("the waiter got the returned worker")
            .unwrap()
            .unwrap();
        second.release(false).await;
    }

    /// A new process is started in an exec root staged for its action, and
    /// is not staged again before it serves it; a process reused from the
    /// idle set is restaged for the next action.
    #[nativelink_test]
    #[cfg(unix)]
    async fn staged_once() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let mut lease = pool
            .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        assert_eq!(lease.worker().exec_root().unwrap().stages(), 1);
        lease.release(true).await;
        let mut lease = pool
            .acquire(key, dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        assert_eq!(lease.worker().exec_root().unwrap().stages(), 2);
        lease.release(false).await;
    }

    /// The pid a worker started by `FORKS_A_HELPER` wrote for its helper.
    #[cfg(unix)]
    async fn helper_pid(exec_root: &Path) -> i32 {
        for _ in 0..50 {
            if let Some(pid) = std::fs::read_to_string(exec_root.join("helper.pid"))
                .ok()
                .and_then(|pid| pid.trim().parse().ok())
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no helper pid in {}", exec_root.display());
    }

    /// A JSON worker that forks a helper into its group, answers requests,
    /// and stays when its stdin closes.
    #[cfg(unix)]
    const FORKS_A_HELPER: &str = "sleep 60 &\necho $! > helper.pid\nwhile IFS= read -r line; do echo '{\"exitCode\":0}'; done\nexec sleep 60\n";

    /// Whether `pid` has exited; a zombie counts.
    #[cfg(unix)]
    fn gone(pid: i32) -> bool {
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            return stat
                .rsplit(')')
                .next()
                .is_some_and(|rest| rest.trim_start().starts_with('Z'));
        }
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) != 0 }
    }

    #[cfg(unix)]
    async fn exited(pid: i32) -> bool {
        for _ in 0..50 {
            if gone(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// On its way out the worker runs no destructor, so the pool's final
    /// pass ends every process it started, idle, serving or being retired,
    /// and what they forked, and removes their exec roots.
    #[nativelink_test]
    #[cfg(unix)]
    async fn exit_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), FORKS_A_HELPER);
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_secs(30),
            ..PoolConfig::default()
        });
        let mut leases = Vec::new();
        let mut helpers = Vec::new();
        for _ in 0..3 {
            let mut lease = pool
                .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
                .await
                .unwrap();
            helpers.push(helper_pid(lease.worker().working_dir()).await);
            // The first answer proves the tool, so the rest may start.
            lease
                .dispatch(&WorkRequest::default(), Duration::from_secs(5))
                .await
                .unwrap();
            leases.push(lease);
        }
        // Ignores its closed stdin, so it would take the whole grace.
        let retiring = leases.pop().unwrap();
        retiring.release(false).await;
        let idle = leases.pop().unwrap();
        idle.release(true).await;
        let serving = leases.pop().unwrap();

        pool.finish_shutdown(dir.path()).await;
        for helper in helpers {
            assert!(exited(helper).await, "helper {helper} outlived the worker");
        }
        assert!(!dir.path().join(EXEC_ROOTS_DIR).exists());
        drop(serving);
    }

    /// A JSON worker that answers every request.
    #[cfg(unix)]
    const ANSWERS: &str = "while IFS= read -r line; do echo '{\"exitCode\":0}'; done\n";

    /// Six actions arrive at once for a tool never seen: one process is
    /// tried and the rest wait for its answer, then each gets a process.
    /// A verdict of "not a worker" sends the waiters away at once.
    #[nativelink_test]
    #[cfg(unix)]
    async fn one_probe_per_key() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_workers_per_key: 6,
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let waiters = |key: &WorkerKey, count: usize| {
            (0..count)
                .map(|_| {
                    let pool = pool.clone();
                    let key = key.clone();
                    let dir = dir.path().to_path_buf();
                    background_spawn!("persistent_worker_probe_waiter", async move {
                        pool.acquire(key, &dir, &action_dir(&dir)).await
                    })
                })
                .collect::<Vec<_>>()
        };

        let key = shell_worker_key(&script);
        let mut probe = pool
            .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        assert!(probe.is_probe());
        let waiting = waiters(&key, 5);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(waiting.iter().all(|w| !w.is_finished()));
        assert_eq!(pool.live_workers(), 1, "one unanswered process per key");
        probe
            .dispatch(&WorkRequest::default(), Duration::from_secs(5))
            .await
            .unwrap();
        for waiter in waiting {
            let lease = tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(!lease.is_probe());
            lease.release(false).await;
        }
        probe.release(false).await;

        let other = WorkerKey {
            tool_key: "not-a-worker".to_string(),
            ..key
        };
        let probe = pool
            .acquire(other.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        let waiting = waiters(&other, 2);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(pool.mark_non_worker(&other));
        for waiter in waiting {
            let err = tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .expect("the verdict ends the wait")
                .unwrap()
                .unwrap_err();
            assert_eq!(err.code, Code::FailedPrecondition, "{err}");
        }
        probe.release(false).await;
    }

    /// Once a process of a key has answered, another process failing its
    /// first request is that process's failure: the tool is not condemned.
    #[nativelink_test]
    #[cfg(unix)]
    async fn proven_key_is_not_condemned() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let mut first = pool
            .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        first
            .dispatch(&WorkRequest::default(), Duration::from_secs(5))
            .await
            .unwrap();
        let second = pool
            .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        assert!(!second.is_probe());
        assert!(!pool.mark_non_worker(&key));
        assert!(!pool.is_known_non_worker(&key));
        second.release(false).await;
        first.release(false).await;
    }

    /// A JSON worker that answers requests and stays when its stdin
    /// closes, so ending it takes the whole grace.
    #[cfg(unix)]
    const STAYS: &str =
        "while IFS= read -r line; do echo '{\"exitCode\":0}'; done\nexec sleep 60\n";

    #[cfg(unix)]
    fn tool(script: &Path, tool_key: &str) -> WorkerKey {
        WorkerKey {
            tool_key: tool_key.to_string(),
            ..shell_worker_key(script)
        }
    }

    /// What an action of `tool_key` tells `reclaim`, in the instance `tool`
    /// gives its keys.
    #[cfg(unix)]
    const fn own(tool_key: &str) -> OwnTool<'_> {
        own_in(tool_key, INSTANCE_NAME)
    }

    #[cfg(unix)]
    const fn own_in<'a>(tool_key: &'a str, instance_name: &'a str) -> OwnTool<'a> {
        OwnTool {
            tool_key,
            instance_name,
        }
    }

    /// A process of `key` that has answered a request, so the key is proven.
    #[cfg(unix)]
    async fn answered(pool: &PersistentWorkerPool, key: WorkerKey, dir: &Path) -> (Lease, i32) {
        let mut lease = pool.acquire(key, dir, &action_dir(dir)).await.unwrap();
        lease
            .dispatch(&WorkRequest::default(), Duration::from_secs(5))
            .await
            .unwrap();
        let pid = i32::try_from(lease.worker().pid().unwrap()).unwrap();
        (lease, pid)
    }

    /// A spawn that finds the pool full ends the least recently used idle
    /// process, whatever its key.
    #[nativelink_test]
    #[cfg(unix)]
    async fn lru_victim_across_keys() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_processes: 2,
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let (a, a_pid) = answered(&pool, tool(&script, "a"), dir.path()).await;
        a.release(true).await;
        let (b, b_pid) = answered(&pool, tool(&script, "b"), dir.path()).await;
        b.release(true).await;
        let (c, _) = answered(&pool, tool(&script, "c"), dir.path()).await;
        assert!(gone(a_pid), "the oldest idle process makes room");
        assert!(!gone(b_pid));
        assert_eq!(pool.live_workers(), 2);
        c.release(false).await;
    }

    /// Never more processes than `max_processes`, counting one being ended:
    /// a spawn that takes an idle process's place waits until it has exited.
    #[nativelink_test]
    #[cfg(unix)]
    async fn total_bound_holds() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), STAYS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_processes: 3,
            shutdown_grace: Duration::from_millis(200),
            ..PoolConfig::default()
        });
        let pids = Arc::new(Mutex::new(HashSet::new()));
        let tasks: Vec<_> = (0..6)
            .map(|task| {
                let pool = pool.clone();
                let script = script.clone();
                let dir = dir.path().to_path_buf();
                let pids = pids.clone();
                background_spawn!("persistent_worker_bound_test", async move {
                    for round in 0..4 {
                        let key = tool(&script, &format!("k{}", (task + round) % 5));
                        let (lease, pid) = answered(&pool, key, &dir).await;
                        pids.lock().insert(pid);
                        lease.release(round % 2 == 0).await;
                    }
                })
            })
            .collect();
        while !tasks.iter().all(JoinHandle::is_finished) {
            let alive = pids.lock().iter().filter(|pid| !gone(**pid)).count();
            assert!(alive <= 3, "{alive} processes alive");
            assert!(pool.live_workers() <= 3);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert!(pids.lock().len() > 3, "the bound was reached");
        pool.finish_shutdown(dir.path()).await;
    }

    /// A process serving an action is never ended to make room.
    #[nativelink_test]
    #[cfg(unix)]
    async fn busy_process_is_never_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_processes: 2,
            acquire_timeout: Duration::from_millis(300),
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let (a, a_pid) = answered(&pool, tool(&script, "a"), dir.path()).await;
        let (b, b_pid) = answered(&pool, tool(&script, "b"), dir.path()).await;
        let err = pool
            .acquire(tool(&script, "c"), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::ResourceExhausted, "{err}");
        assert_eq!(pool.end_idle(), 0);
        assert_eq!(pool.reclaim(1, None, false), (0, 0));
        assert!(!gone(a_pid) && !gone(b_pid));
        a.release(false).await;
        b.release(false).await;
    }

    /// A key with no process left has no map entry after one sweep.
    #[nativelink_test]
    #[cfg(unix)]
    async fn empty_keys_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        for tool_key in ["a", "b"] {
            let (lease, _) = answered(&pool, tool(&script, tool_key), dir.path()).await;
            lease.release(false).await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while pool.live_workers() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        pool.sweep_idle();
        assert_eq!(pool.key_entries(), 0);
    }

    /// A tool stays proven once its processes have ended and its entry is
    /// swept: a later process failing its first request does not condemn it.
    #[nativelink_test]
    #[cfg(unix)]
    async fn proven_key_outlives_its_processes() {
        let dir = tempfile::tempdir().unwrap();
        let key = shell_worker_key(&shell_script(dir.path(), ANSWERS));
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let (lease, _) = answered(&pool, key.clone(), dir.path()).await;
        lease.release(false).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while pool.live_workers() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        pool.sweep_idle();
        assert_eq!(pool.key_entries(), 0);

        let next = pool
            .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        assert!(!next.is_probe());
        assert!(!pool.mark_non_worker(&key));
        next.release(false).await;
    }

    /// With `max_processes` at the number of slots, an action holding a
    /// slot always gets a process without waiting on another key's: one is
    /// idle, or there is room. Random arrival orders over more keys than
    /// slots.
    #[nativelink_test]
    #[cfg(unix)]
    async fn slot_holder_always_gets_a_process() {
        const SLOTS: usize = 4;
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_processes: SLOTS,
            max_workers_per_key: SLOTS,
            acquire_timeout: Duration::from_millis(500),
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let slots: Vec<_> = (0..SLOTS)
            .map(|slot| {
                let pool = pool.clone();
                let script = script.clone();
                let dir = dir.path().to_path_buf();
                background_spawn!("persistent_worker_slot_test", async move {
                    let mut seed = 0x2545_f491_4f6c_dd1d_u64 ^ slot as u64;
                    for _ in 0..20 {
                        seed = seed
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1_442_695_040_888_963_407);
                        let key = tool(&script, &format!("k{}", (seed >> 33) % 6));
                        let (lease, _) = answered(&pool, key, &dir).await;
                        lease.release(true).await;
                    }
                })
            })
            .collect();
        for slot in slots {
            slot.await.unwrap();
        }
        assert!(pool.live_workers() <= SLOTS);
        pool.finish_shutdown(dir.path()).await;
    }

    /// The idle sum equals the sum of the idle processes' last samples
    /// after every acquire, release, eviction and sweep, in a random order.
    #[nativelink_test]
    #[cfg(unix)]
    async fn idle_sum_matches() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_processes: 3,
            idle_timeout: Duration::ZERO,
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed >> 33
        };
        let mut held = Vec::new();
        for step in 0..60 {
            match next() % 4 {
                0 | 1 if held.len() < 2 => {
                    let key = tool(&script, &format!("k{}", next() % 4));
                    let (mut lease, _) = answered(&pool, key, dir.path()).await;
                    lease.record_memory(next() % 1000 + 1);
                    held.push(lease);
                }
                2 if !held.is_empty() => {
                    let lease: Lease = held.swap_remove(0);
                    lease.release(next() % 3 != 0).await;
                }
                3 if next() % 3 == 0 => pool.sweep_idle(),
                3 => drop(pool.reclaim(next() % 1500, None, false)),
                _ => {}
            }
            let (tracked, actual) = pool.idle_sums();
            assert_eq!(tracked, actual, "step {step}");
        }
        for lease in held {
            lease.release(false).await;
        }
    }

    /// Over `max_idle_memory` on a release, idle processes are ended least
    /// recently used first. A busy process is not counted, however much it
    /// holds, and a release under the limit ends nothing.
    #[nativelink_test]
    #[cfg(unix)]
    async fn max_idle_memory_ends_idle_on_release() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_idle_memory_kb: 100,
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let (mut busy, busy_pid) = answered(&pool, tool(&script, "busy"), dir.path()).await;
        busy.record_memory(500);
        let (mut a, a_pid) = answered(&pool, tool(&script, "a"), dir.path()).await;
        a.record_memory(80);
        a.release(true).await;
        let (mut b, b_pid) = answered(&pool, tool(&script, "b"), dir.path()).await;
        b.record_memory(10);
        b.release(true).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !gone(a_pid) && !gone(b_pid),
            "90 KiB idle is under the limit"
        );
        let (mut c, c_pid) = answered(&pool, tool(&script, "c"), dir.path()).await;
        c.record_memory(30);
        c.release(true).await;
        assert!(exited(a_pid).await, "the oldest idle process goes first");
        assert!(!gone(b_pid) && !gone(c_pid));
        assert!(!gone(busy_pid), "a busy process is never ended for it");
        assert_eq!(pool.idle_memory_kb(), 40);
        busy.release(false).await;
    }

    /// An evicted process stays counted against its own key until it has
    /// exited, so its key never has more live processes than its cap.
    #[nativelink_test]
    #[cfg(unix)]
    async fn eviction_keeps_the_victim_counted_until_it_exits() {
        let dir = tempfile::tempdir().unwrap();
        let slow_dir = tempfile::tempdir().unwrap();
        let fast = shell_script(dir.path(), ANSWERS);
        let slow = shell_script(slow_dir.path(), STAYS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_workers_per_key: 1,
            max_processes: 2,
            shutdown_grace: Duration::from_secs(1),
            ..PoolConfig::default()
        });
        let (a, a_pid) = answered(&pool, tool(&slow, "a"), dir.path()).await;
        a.release(true).await;
        let (b, _) = answered(&pool, tool(&fast, "b"), dir.path()).await;
        b.release(true).await;
        // Ends `a`, which takes its whole grace.
        let evicting = {
            let pool = pool.clone();
            let key = tool(&fast, "c");
            let dir = dir.path().to_path_buf();
            background_spawn!("persistent_worker_evict_test", async move {
                answered(&pool, key, &dir).await
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (again, _) = answered(&pool, tool(&slow, "a"), dir.path()).await;
        assert!(
            gone(a_pid),
            "a second process of `a` started while the first lived"
        );
        again.release(false).await;
        evicting.await.unwrap().0.release(false).await;
    }

    /// Reclaim ends idle processes only when all of their memory would cover
    /// what is wanted.
    #[nativelink_test]
    #[cfg(unix)]
    async fn reclaim_only_when_idle_memory_covers_the_need() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let mut pids = Vec::new();
        for (tool_key, memory_kb) in [("a", 100), ("b", 60)] {
            let (mut lease, pid) = answered(&pool, tool(&script, tool_key), dir.path()).await;
            lease.record_memory(memory_kb);
            lease.release(true).await;
            pids.push(pid);
        }
        assert_eq!(
            pool.reclaim(200, None, false),
            (0, 0),
            "160 KiB cannot cover 200"
        );
        assert!(!gone(pids[0]) && !gone(pids[1]));
        assert_eq!(pool.reclaim(50, Some(own("another tool")), false), (1, 100));
        assert!(exited(pids[0]).await);
        assert!(!gone(pids[1]));
    }

    /// An action whose tool has a warm process runs in it, so that process's
    /// memory counts for the action and is not ended; it counts for one
    /// action at a time, until it has been used.
    #[nativelink_test]
    #[cfg(unix)]
    async fn reclaim_counts_the_tools_own_idle_process_once() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let mut pids = Vec::new();
        for (tool_key, memory_kb) in [("a", 100), ("b", 60)] {
            let (mut lease, pid) = answered(&pool, tool(&script, tool_key), dir.path()).await;
            lease.record_memory(memory_kb);
            lease.release(true).await;
            pids.push(pid);
        }
        assert_eq!(
            pool.reclaim(170, Some(own("a")), false),
            (0, 0),
            "160 KiB in all"
        );
        assert_eq!(pool.reclaim(80, Some(own("a")), false), (0, 100));
        assert_eq!(
            pool.reclaim(80, Some(own("a")), false),
            (0, 0),
            "the first action has it, and `b` is short"
        );
        assert!(!gone(pids[0]) && !gone(pids[1]));

        let (lease, pid) = answered(&pool, tool(&script, "a"), dir.path()).await;
        assert_eq!(pid, pids[0]);
        lease.release(true).await;
        assert_eq!(pool.reclaim(130, Some(own("a")), false), (1, 160));
        assert!(exited(pids[1]).await);
        assert!(!gone(pids[0]));
    }

    /// Reclaim finds all the memory the pool reports idle and no more, or
    /// the scheduler would go on offering an action the worker refuses. An
    /// action that needs more than its own process holds ends others, of its
    /// own tool too; one promised to an action is neither reported nor ended.
    #[nativelink_test]
    #[cfg(unix)]
    async fn reclaim_finds_what_is_reported_idle() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let mut leases = Vec::new();
        for _ in 0..3 {
            let (mut lease, _) = answered(&pool, tool(&script, "a"), dir.path()).await;
            lease.record_memory(100);
            leases.push(lease);
        }
        for lease in leases {
            lease.release(true).await;
        }
        assert_eq!(pool.idle_memory_kb(), 300);
        assert_eq!(pool.reclaim(301, Some(own("a")), false), (0, 0));
        assert_eq!(pool.reclaim(150, Some(own("a")), false), (1, 200));
        assert_eq!(pool.idle_memory_kb(), 100, "one ended, one promised");
        assert_eq!(pool.reclaim(101, Some(own("b")), false), (0, 0));
        assert_eq!(pool.reclaim(100, Some(own("b")), false), (1, 100));
        assert_eq!(pool.idle_memory_kb(), 0);
        assert_eq!(pool.end_idle(), 1, "pressure ends a promised one too");
    }

    /// An action admitted whatever is found gets all the room there is, even
    /// when that falls short. Nothing else is in flight then, so a promise to
    /// an earlier action is stale and keeps nothing.
    #[nativelink_test]
    #[cfg(unix)]
    async fn reclaim_for_an_admitted_action_ends_all_it_can() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let mut pids = Vec::new();
        for tool_key in ["a", "b", "c"] {
            let (mut lease, pid) = answered(&pool, tool(&script, tool_key), dir.path()).await;
            lease.record_memory(100);
            lease.release(true).await;
            pids.push(pid);
        }
        assert_eq!(pool.reclaim(50, Some(own("a")), false), (0, 100));
        assert_eq!(pool.reclaim(1000, Some(own("b")), false), (0, 0));
        assert_eq!(pool.reclaim(1000, Some(own("b")), true), (2, 300));
        assert!(exited(pids[0]).await && exited(pids[2]).await);
        assert!(!gone(pids[1]), "the action runs in its own tool's process");
    }

    /// The action a process is promised to may get another one: one of its
    /// tool released since, or a new one. Its promise ends either way, or the
    /// process would stay out of the idle figure with nobody coming for it.
    #[nativelink_test]
    #[cfg(unix)]
    async fn a_promise_ends_when_its_action_gets_another_process() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig::default());
        let (mut busy, busy_pid) = answered(&pool, tool(&script, "a"), dir.path()).await;
        busy.record_memory(10);
        let (mut idle, _) = answered(&pool, tool(&script, "a"), dir.path()).await;
        idle.record_memory(100);
        idle.release(true).await;

        assert_eq!(pool.reclaim(50, Some(own("a")), false), (0, 100));
        assert_eq!(pool.idle_memory_kb(), 0);
        busy.release(true).await;
        let (lease, pid) = answered(&pool, tool(&script, "a"), dir.path()).await;
        assert_eq!(pid, busy_pid);
        assert_eq!(pool.idle_memory_kb(), 100, "released since");

        assert_eq!(pool.reclaim(50, Some(own("a")), false), (0, 100));
        assert_eq!(pool.idle_memory_kb(), 0);
        let other_env = tool(&script, "a").with_env(vec![("A".to_string(), "1".to_string())]);
        let (new, _) = answered(&pool, other_env, dir.path()).await;
        assert_eq!(pool.idle_memory_kb(), 100, "newly started");
        lease.release(false).await;
        new.release(false).await;
    }

    /// Another instance's idle process of the same tool is the action's own
    /// only when instances share processes. When they do not, the action
    /// cannot run in it, so it is ended for its memory like any other.
    #[nativelink_test]
    #[cfg(unix)]
    async fn reclaim_follows_instance_name_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        for isolate_by_instance_name in [false, true] {
            let pool = PersistentWorkerPool::new(PoolConfig {
                isolate_by_instance_name,
                shutdown_grace: Duration::from_millis(100),
                ..PoolConfig::default()
            });
            let key = tool(&script, "a").with_instance_name("instance_a".to_string());
            let (mut lease, pid) = answered(&pool, key, dir.path()).await;
            lease.record_memory(100);
            lease.release(true).await;

            let found = pool.reclaim(50, Some(own_in("a", "instance_b")), false);
            if isolate_by_instance_name {
                assert_eq!(found, (1, 100), "ended, not promised");
                assert!(exited(pid).await);
            } else {
                assert_eq!(found, (0, 100), "kept and promised");
                assert_eq!(pool.idle_memory_kb(), 0);
                assert!(!gone(pid));
            }
        }
    }

    /// Isolated by instance name, an action still keeps its own instance's
    /// process, and another instance's action starting one of the same tool
    /// leaves that promise alone.
    #[nativelink_test]
    #[cfg(unix)]
    async fn a_promise_outlasts_another_instances_process() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            isolate_by_instance_name: true,
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let key = |instance: &str| tool(&script, "a").with_instance_name(instance.to_string());
        let (mut lease, a_pid) = answered(&pool, key("instance_a"), dir.path()).await;
        lease.record_memory(100);
        lease.release(true).await;
        assert_eq!(
            pool.reclaim(50, Some(own_in("a", "instance_a")), false),
            (0, 100)
        );
        assert_eq!(pool.idle_memory_kb(), 0);

        // Once newly started, and once taken idle: each way a process is had.
        for _ in 0..2 {
            let (lease, b_pid) = answered(&pool, key("instance_b"), dir.path()).await;
            assert_ne!(a_pid, b_pid);
            assert_eq!(pool.idle_memory_kb(), 0, "still promised to instance_a");
            lease.release(true).await;
        }

        let (lease, pid) = answered(&pool, key("instance_a"), dir.path()).await;
        assert_eq!(pid, a_pid);
        lease.release(false).await;
    }

    /// An idle process that had already died gives nothing back, so ending
    /// the idle ones does not count it.
    #[nativelink_test]
    #[cfg(unix)]
    async fn end_idle_counts_only_live_processes() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        for (tool_key, ended) in [("a", 1), ("b", 0)] {
            let (lease, pid) = answered(&pool, tool(&script, tool_key), dir.path()).await;
            lease.release(true).await;
            if ended == 0 {
                // SAFETY: a plain signal to the test's own child.
                assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            assert_eq!(pool.end_idle(), ended, "{tool_key}");
        }
    }

    /// An idle process that died (an OOM kill while idle) stops counting as
    /// idle memory at the next read, and is not reclaimed as if it held it.
    #[nativelink_test]
    #[cfg(unix)]
    async fn dead_idle_memory_is_not_counted() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let (mut lease, pid) = answered(&pool, tool(&script, "a"), dir.path()).await;
        lease.record_memory(100);
        lease.release(true).await;
        assert_eq!(pool.idle_memory_kb(), 100);
        // SAFETY: a plain signal to the test's own child.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while pool.idle_memory_kb() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(pool.idle_memory_kb(), 0);
        assert_eq!(pool.reclaim(50, None, false), (0, 0));
    }

    /// A process promised to an admitted action is about to be busy, so
    /// `max_idle_memory` neither counts it nor ends it.
    #[nativelink_test]
    #[cfg(unix)]
    async fn max_idle_memory_leaves_a_promised_process() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_idle_memory_kb: 100,
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let mut pids = Vec::new();
        for (tool_key, memory_kb) in [("a", 80), ("b", 90), ("c", 30)] {
            let (mut lease, pid) = answered(&pool, tool(&script, tool_key), dir.path()).await;
            lease.record_memory(memory_kb);
            lease.release(true).await;
            pids.push(pid);
            if tool_key == "a" {
                assert_eq!(pool.reclaim(50, Some(own("a")), false), (0, 80));
            }
        }
        assert!(exited(pids[1]).await, "`b` and `c` are over the limit");
        assert!(!gone(pids[0]) && !gone(pids[2]));
        assert_eq!(pool.idle_memory_kb(), 30);
    }

    /// 0 is no limit, as everywhere else in the pool's settings.
    #[nativelink_test]
    #[cfg(unix)]
    async fn zero_max_idle_memory_is_no_limit() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_idle_memory_kb: 0,
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        let (mut lease, pid) = answered(&pool, tool(&script, "a"), dir.path()).await;
        lease.record_memory(1 << 30);
        lease.release(true).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!gone(pid));
        assert_eq!(pool.idle_memory_kb(), 1 << 30);
    }

    /// A limit below one process ends every process on its release: the
    /// pool runs at one-shot speed, and no action fails for it.
    #[nativelink_test]
    #[cfg(unix)]
    async fn limit_below_one_process_degrades() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), ANSWERS);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_idle_memory_kb: 10,
            shutdown_grace: Duration::from_millis(100),
            ..PoolConfig::default()
        });
        for _ in 0..3 {
            let (mut lease, pid) = answered(&pool, tool(&script, "a"), dir.path()).await;
            lease.record_memory(50);
            lease.release(true).await;
            assert!(exited(pid).await);
        }
    }

    #[nativelink_test]
    #[cfg(unix)]
    async fn concurrent_acquire_respects_per_key_cap() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), "exec sleep 60\n");
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_workers_per_key: 1,
            shutdown_grace: Duration::from_millis(100),
            acquire_timeout: Duration::from_millis(200),
            ..PoolConfig::default()
        });

        let lease = pool
            .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        let err = pool
            .acquire(key, dir.path(), &action_dir(dir.path()))
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::ResourceExhausted);
        lease.release(false).await;
    }
}
