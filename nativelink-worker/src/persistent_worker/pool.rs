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
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_util::background_spawn;
use nativelink_util::task::JoinHandleDropGuard;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use super::exec_root::ExecRoot;
use super::live_worker::LiveWorker;
use super::protocol::WireFormat;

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

/// How many keys the pool remembers as not being persistent workers.
const MAX_REMEMBERED_NON_WORKERS: usize = 4096;

/// How long a key is remembered as not being a persistent worker.
const NON_WORKER_MEMORY: Duration = Duration::from_mins(15);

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
    /// The `persistentWorkerKey` platform property: Bazel's hash of the
    /// tool's files (by content), its startup arguments and its environment.
    /// The path and arguments above do not change when the tool behind them
    /// does, so without this a process started from an old tool would keep
    /// serving actions built against a new one.
    pub tool_key: String,
}

/// The key is logged on every spawn and completion and quoted in errors the
/// client sees, so the environment shows as its variable names only: an
/// action's environment can carry a token.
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
}

/// Configuration knobs for a `PersistentWorkerPool`. Defaults are sensible for
/// a JVM-heavy workload; operators can override in `nativelink-config`.
#[derive(Clone, Copy, Debug)]
pub struct PoolConfig {
    pub max_workers_per_key: usize,
    pub idle_timeout: Duration,
    pub max_requests_per_worker: u64,
    /// SIGKILL grace when shutting a worker down.
    pub shutdown_grace: Duration,
    /// How long `acquire` waits for a worker to come back when the key is
    /// at `max_workers_per_key` with none idle, before the action runs
    /// one-shot instead. Bazel itself queues on `worker_max_instances`; a
    /// one-shot run of a worker tool pays the tool's startup again.
    pub acquire_timeout: Duration,
    /// Start each worker process in its own user, PID, UTS, IPC and mount
    /// namespaces, with a fresh `/proc`, as one-shot actions are when the
    /// worker runs with `use_namespaces`. Never a masked root or a private
    /// `/tmp`: the process outlives any one action, so neither can apply
    /// to it.
    pub namespaced: bool,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_workers_per_key: DEFAULT_MAX_WORKERS_PER_KEY,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_requests_per_worker: DEFAULT_MAX_REQUESTS_PER_WORKER,
            shutdown_grace: Duration::from_secs(5),
            acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
            namespaced: false,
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
}

#[derive(Debug)]
struct CountSlotGuard {
    pool: Arc<PoolInner>,
    key: WorkerKey,
    active: bool,
}

impl CountSlotGuard {
    const fn new(pool: Arc<PoolInner>, key: WorkerKey) -> Self {
        Self {
            pool,
            key,
            active: true,
        }
    }

    fn disarm(mut self) {
        self.active = false;
    }

    fn decrement_now(mut self) {
        if self.active {
            self.pool.decrement_count(&self.key);
            self.active = false;
        }
    }
}

impl Drop for CountSlotGuard {
    fn drop(&mut self) {
        if self.active {
            self.pool.decrement_count(&self.key);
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

    /// Return the worker to the pool. Caller signals whether the worker is
    /// still healthy. Unhealthy workers are shut down asynchronously and not
    /// returned to the idle set.
    pub async fn release(mut self, healthy: bool) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        inner
            .pool
            .return_worker(inner.key, inner.worker, healthy)
            .await;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // If the caller forgot to call `release`, treat the worker as
        // unhealthy and shut it down on a detached task.
        if let Some(inner) = self.inner.take() {
            let pool = inner.pool.clone();
            let key = inner.key.clone();
            let worker = inner.worker;
            let grace = pool.config.shutdown_grace;
            background_spawn!("persistent_worker_lease_drop", async move {
                let count_slot = CountSlotGuard::new(pool.clone(), key.clone());
                warn!(
                    ?key,
                    "Lease dropped without release; treating worker as unhealthy"
                );
                worker.shutdown(grace).await;
                count_slot.decrement_now();
            });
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
}

impl KeyState {
    const fn new() -> Self {
        Self {
            idle: Vec::new(),
            total_count: 0,
        }
    }
}

#[derive(Debug)]
struct PoolInner {
    config: PoolConfig,
    state: Mutex<HashMap<WorkerKey, KeyState>>,
    /// Keys whose process failed before its first response, and when:
    /// tools that are not persistent workers. Forgotten after
    /// `NON_WORKER_MEMORY`, so a real worker that crashed on its first
    /// request (an OOM) gets another chance; bounded, and cleared wholesale
    /// when full, which costs one more failed start per key.
    non_workers: Mutex<HashMap<WorkerKey, std::time::Instant>>,
    /// Woken whenever a worker is returned or a slot is freed, for an
    /// `acquire` waiting on a key at its cap.
    returned: Notify,
}

impl PoolInner {
    /// Helper used by Drop on a forgotten Lease.
    fn decrement_count(&self, key: &WorkerKey) {
        {
            let mut state = self.state.lock();
            if let Some(s) = state.get_mut(key) {
                s.total_count = s.total_count.saturating_sub(1);
            }
        }
        self.returned.notify_waiters();
    }

    async fn return_worker(self: Arc<Self>, key: WorkerKey, worker: LiveWorker, healthy: bool) {
        let exceeded_cap = worker.request_count() >= self.config.max_requests_per_worker;
        if !healthy || exceeded_cap {
            let count_slot = CountSlotGuard::new(self.clone(), key.clone());
            debug!(
                ?key,
                request_count = worker.request_count(),
                healthy,
                "Retiring persistent worker"
            );
            worker.shutdown(self.config.shutdown_grace).await;
            count_slot.decrement_now();
            return;
        }
        {
            let mut state = self.state.lock();
            let entry = state.entry(key).or_insert_with(KeyState::new);
            entry.idle.push(worker);
        }
        self.returned.notify_waiters();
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
    /// Remember that `key`'s tool is not a persistent worker.
    pub fn mark_non_worker(&self, key: &WorkerKey) {
        let mut non_workers = self.inner.non_workers.lock();
        if non_workers.len() >= MAX_REMEMBERED_NON_WORKERS {
            non_workers.clear();
        }
        non_workers.insert(key.clone(), std::time::Instant::now());
    }

    /// Whether `key`'s tool failed to start as a persistent worker before.
    pub fn is_known_non_worker(&self, key: &WorkerKey) -> bool {
        let mut non_workers = self.inner.non_workers.lock();
        match non_workers.get(key) {
            Some(marked) if marked.elapsed() < NON_WORKER_MEMORY => true,
            Some(_) => {
                non_workers.remove(key);
                false
            }
            None => false,
        }
    }

    /// How long `acquire` waits at the cap before giving up.
    pub fn acquire_timeout(&self) -> Duration {
        self.inner.config.acquire_timeout
    }

    pub fn new(config: PoolConfig) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                config,
                state: Mutex::new(HashMap::new()),
                non_workers: Mutex::new(HashMap::new()),
                returned: Notify::new(),
            }),
        }
    }

    /// Acquire a worker for `key`. If an idle worker is available it is
    /// returned. Otherwise a new one is spawned, capped at
    /// `max_workers_per_key`. If the cap is reached and no idle worker exists,
    /// returns `Err(Code::ResourceExhausted)` — the caller should fall back to
    /// the one-shot subprocess path or wait and retry.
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
        let mut lease = self
            .acquire_unstaged(key, root_action_directory, action_directory)
            .await?;
        let staged = match lease.worker().exec_root() {
            Some(exec_root) => exec_root.stage(action_directory).await,
            None => Ok(()),
        };
        if let Err(err) = staged {
            lease.release(false).await;
            return Err(err);
        }
        Ok(lease)
    }

    async fn acquire_unstaged(
        &self,
        key: WorkerKey,
        root_action_directory: &Path,
        action_directory: &Path,
    ) -> Result<Lease, Error> {
        let deadline = tokio::time::Instant::now() + self.inner.config.acquire_timeout;
        loop {
            // Take an idle worker, or reserve a slot to spawn one, without
            // blocking on the spawn itself.
            let notified = {
                let mut state = self.inner.state.lock();
                let entry = state.entry(key.clone()).or_insert_with(KeyState::new);
                while let Some(mut worker) = entry.idle.pop() {
                    if worker.is_dead() {
                        // Process died while idle (e.g. JVM OOM). Drop it.
                        entry.total_count = entry.total_count.saturating_sub(1);
                        continue;
                    }
                    return Ok(Lease {
                        inner: Some(LeaseInner {
                            worker,
                            pool: self.inner.clone(),
                            key,
                        }),
                    });
                }
                if entry.total_count < self.inner.config.max_workers_per_key {
                    // Reserve a slot before releasing the lock so a concurrent
                    // acquire can't over-commit.
                    entry.total_count += 1;
                    break;
                }
                // At the cap with nothing idle: wait for a worker to come
                // back. The waiter is registered under the lock so a return
                // between the check and the wait is not missed.
                let notified = self.inner.returned.notified();
                let mut notified = Box::pin(notified);
                notified.as_mut().enable();
                notified
            };
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(make_err!(
                    Code::ResourceExhausted,
                    "Persistent worker pool for {key:?} is at capacity ({} workers) and none came back within {:?}",
                    self.inner.config.max_workers_per_key,
                    self.inner.config.acquire_timeout
                ));
            }
        }

        // Lock released; spawn outside the critical section.
        let count_slot = CountSlotGuard::new(self.inner.clone(), key.clone());
        let spawn_result = async {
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
                self.inner.config.namespaced,
            )?;
            worker.attach_exec_root(exec_root);
            Ok::<_, Error>(worker)
        }
        .await;
        let worker = match spawn_result {
            Ok(w) => w,
            Err(err) => {
                return Err(err).err_tip(|| format!("Spawning persistent worker for {key:?}"));
            }
        };
        count_slot.disarm();
        info!(?key, "Spawned new persistent worker");
        Ok(Lease {
            inner: Some(LeaseInner {
                worker,
                pool: self.inner.clone(),
                key,
            }),
        })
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
                Self { inner }.sweep_idle().await;
            }
        }))
    }

    /// How many worker processes the pool holds, idle or leased.
    pub fn live_workers(&self) -> usize {
        self.inner
            .state
            .lock()
            .values()
            .map(|entry| entry.total_count)
            .sum()
    }

    /// Drop all idle workers whose `last_used` is older than `idle_timeout`.
    /// Intended to be called periodically from a background task.
    pub async fn sweep_idle(&self) {
        let threshold = std::time::Instant::now()
            .checked_sub(self.inner.config.idle_timeout)
            .unwrap_or_else(std::time::Instant::now);
        let evicted: Vec<LiveWorker> = {
            let mut state = self.inner.state.lock();
            let mut evicted = Vec::new();
            for entry in state.values_mut() {
                let (keep, drop_): (Vec<_>, Vec<_>) = mem::take(&mut entry.idle)
                    .into_iter()
                    .partition(|w| w.last_used() >= threshold);
                entry.total_count = entry.total_count.saturating_sub(drop_.len());
                entry.idle = keep;
                evicted.extend(drop_);
            }
            evicted
        };
        for w in evicted {
            w.shutdown(self.inner.config.shutdown_grace).await;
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
        }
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

    #[nativelink_test]
    #[cfg(unix)]
    async fn dropping_unhealthy_release_frees_pool_slot() {
        let dir = tempfile::tempdir().unwrap();
        let script = shell_script(dir.path(), "exec sleep 60\n");
        let key = shell_worker_key(&script);
        let pool = PersistentWorkerPool::new(PoolConfig {
            max_workers_per_key: 1,
            shutdown_grace: Duration::from_secs(1),
            ..PoolConfig::default()
        });

        let lease = pool
            .acquire(key.clone(), dir.path(), &action_dir(dir.path()))
            .await
            .unwrap();
        let release_handle =
            background_spawn!("persistent_worker_release_test", lease.release(false));
        tokio::time::sleep(Duration::from_millis(50)).await;
        release_handle.abort();
        assert!(release_handle.await.unwrap_err().is_cancelled());

        let next_lease = tokio::time::timeout(
            Duration::from_secs(2),
            pool.acquire(key, dir.path(), &action_dir(dir.path())),
        )
        .await
        .unwrap()
        .unwrap();
        next_lease.release(false).await;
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
