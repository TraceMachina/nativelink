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

use core::cmp::min;
use core::convert::Into;
use core::fmt::Debug;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::borrow::Cow;
use std::collections::vec_deque::VecDeque;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
#[cfg(target_family = "unix")]
use std::fs::Permissions;
#[cfg(target_family = "unix")]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
#[cfg(target_family = "unix")]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use bytes::{Bytes, BytesMut};
use filetime::{FileTime, set_file_mtime};
use formatx::Template;
use futures::future::{
    BoxFuture, Fuse, Future, FutureExt, TryFutureExt, join_all, try_join, try_join_all,
};
use futures::stream::{FuturesUnordered, StreamExt, TryStreamExt};
use nativelink_config::cas_server::{
    Buck2FileCaptureConfig, DiskEnforcement, EnvironmentSource, MemoryEnforcement,
    ResourceEnforcementConfig, UploadActionResultConfig, UploadCacheResultsStrategy,
};
use nativelink_error::{Code, Error, ErrorContext, ResultExt, make_err, make_input_err};
use nativelink_metric::MetricsComponent;
use nativelink_proto::build::bazel::remote::execution::v2::{
    Action, ActionResult as ProtoActionResult, Command as ProtoCommand,
    Directory as ProtoDirectory, Directory, DirectoryNode, ExecuteResponse, FileNode, SymlinkNode,
    Tree as ProtoTree, UpdateActionResultRequest,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, HistoricalExecuteResponse, Reservation, ResourceOutcome, StartExecute,
};
use nativelink_store::ac_utils::{
    ESTIMATED_DIGEST_SIZE, compute_buf_digest, get_and_decode_digest, message_to_digest,
    serialize_and_upload_message,
};
use nativelink_store::cas_utils::is_zero_digest;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::filesystem_store::{FileEntry, FileEntryImpl, FilesystemStore};
use nativelink_store::grpc_store::GrpcStore;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, BOUND_KILL_ERROR_TIP, DirectoryInfo, ExecutionMetadata, FileInfo,
    NameOrPath, OperationId, STORE_UNREACHABLE_ERROR_TIP, SymlinkInfo, to_execute_response,
};
use nativelink_util::common::{DigestInfo, fs};
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::metrics::{INPUT_MOUNT_METRICS, record_input_relink, record_prepare_retry};
use nativelink_util::metrics_utils::{AsyncCounterWrapper, CounterWithTime};
use nativelink_util::store_trait::{Store, StoreDriver, StoreLike, UploadSizeInfo, blob_presence};
use nativelink_util::task::JoinHandleDropGuard;
use nativelink_util::{background_spawn, spawn, spawn_blocking};
use parking_lot::Mutex;
use prost::Message;
use relative_path::RelativePath;
use scopeguard::{ScopeGuard, guard};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::process;
use tokio::sync::{Notify, Semaphore, SemaphorePermit, oneshot, watch};
use tokio::time::Instant;
use tokio_stream::wrappers::ReadDirStream;
use tonic::Request;
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

use crate::buck2_file_capture::Buck2FileCapture;
use crate::input_mounts::InputMounts;
use crate::persistent_worker::{
    Input as PersistentWorkerInput, PersistentWorkerPool, PoolConfig, WireFormat, WorkRequest,
    WorkerKey,
};
use crate::process_table::{
    EXACT_MEMORY_READ_WALKS_PAGES, ProcessTableCache, live_process_table, process_exists,
    read_process_cpu_ticks, read_process_memory_bound_kb, read_process_memory_kb, ticks_to_millis,
    worker_pgid,
};

/// For simplicity we use a fixed exit code for cases when our program is terminated
/// due to a signal.
const EXIT_CODE_FOR_SIGNAL: i32 = 9;

const SUPPORTS_WORKERS_PROPERTY: &str = "supports-workers";
const REQUIRES_WORKER_PROTOCOL_PROPERTY: &str = "requires-worker-protocol";

/// Default strategy for uploading historical results.
/// Note: If this value changes the config documentation
/// should reflect it.
const DEFAULT_HISTORICAL_RESULTS_STRATEGY: UploadCacheResultsStrategy =
    UploadCacheResultsStrategy::FailuresOnly;

const RESOURCE_USAGE_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// How many output files are open for upload at once on the worker, across
/// every action's output tree, at the least: one pool, taken around each
/// file from open to upload, so neither nested directories nor actions
/// uploading together can multiply the bound. An unbounded set has hit the
/// descriptor limit on actions with tens of thousands of outputs. The pool
/// grows to `ACTION_UPLOAD_CONCURRENCY` for each slot the worker registers,
/// so actions finishing together each keep their share. The same number
/// bounds each stream's fan-out.
const UPLOAD_CONCURRENCY: usize = 64;

/// How many of the worker's upload permits one action holds or waits for at
/// once. The pool serves its waiters in order, so without this one wide
/// output tree would queue ahead of every other action's files.
const ACTION_UPLOAD_CONCURRENCY: usize = 16;

/// The permits an output file holds from open to end of upload: its
/// action's, then the worker's. The file counts on its action's backlog
/// from when the upload reaches it until it is uploaded.
#[derive(Clone, Debug)]
struct Uploads {
    action: Arc<Semaphore>,
    worker: Arc<Semaphore>,
    backlog: Arc<UploadBacklog>,
    /// When `max_upload_timeout` ends the upload; retries stop short of it.
    deadline: Option<Instant>,
}

/// An action's output bytes the upload has reached and not yet sent,
/// counted into the worker's total until each file uploads or the upload
/// ends. No pass over the outputs counts them ahead of the upload.
#[derive(Debug)]
struct UploadBacklog {
    left: AtomicU64,
    metrics: Arc<Metrics>,
}

impl UploadBacklog {
    fn add(&self, bytes: u64) {
        self.left.fetch_add(bytes, Ordering::Relaxed);
        self.metrics
            .upload_backlog_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }

    /// Takes off `bytes`, or what is left if that is less, from the action
    /// and the same from the worker, so the worker's total never drops
    /// below the sum of its actions'.
    fn uploaded(&self, bytes: u64) {
        let left = self
            .left
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                Some(left.saturating_sub(bytes))
            })
            .unwrap_or_else(|left| left);
        self.metrics
            .upload_backlog_bytes
            .fetch_sub(left.min(bytes), Ordering::Relaxed);
    }

    fn clear(&self) {
        let left = self.left.swap(0, Ordering::Relaxed);
        self.metrics
            .upload_backlog_bytes
            .fetch_sub(left, Ordering::Relaxed);
    }
}

impl Uploads {
    async fn acquire(&self) -> Result<(SemaphorePermit<'_>, SemaphorePermit<'_>), Error> {
        let closed = |e| make_err!(Code::Internal, "Upload semaphore closed: {e:?}");
        let action = self.action.acquire().await.map_err(closed)?;
        let worker = self.worker.acquire().await.map_err(closed)?;
        Ok((action, worker))
    }
}

/// What the sampler observed over an action's lifetime.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SampledResourceUsage {
    peak_memory_kb: u64,
    cpu_time_ms: u64,
    /// The last reading before the group was gone, which is what a kernel
    /// kill is judged against.
    last_memory_kb: u64,
    /// The most the action's own files under its directory came to, when
    /// disk was measured; 0 otherwise.
    peak_disk_kb: u64,
    /// `cpu_time_ms` is the cgroup leaf's, which counts every process in it.
    cpu_from_leaf: bool,
}

/// Why the worker ended an action before the action ended itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillReason {
    Timeout,
    Memory,
    Disk,
    /// The work volume ran short under its limit with nothing left to
    /// evict, and this action held the most past its reservation.
    DiskPressure,
    External,
}

const SIGKILL_NUMBER: i32 = 9;

pub use nativelink_util::action_messages::MISSING_INPUT_ERROR_TIP;

fn tag_missing_input(err: Error) -> Error {
    if err.code == Code::NotFound && matches!(err.context, ErrorContext::MissingDigest { .. }) {
        err.append(MISSING_INPUT_ERROR_TIP)
    } else {
        err
    }
}

/// How long a killed action's output pipes, or those of one that left
/// stragglers behind, get to drain. They close when every process holding
/// them is gone, which the SIGKILL to the group sees to; a process that
/// left the group could still hold them, so that wait is bounded, and what
/// was read by then is kept. An action that exited cleanly with nothing
/// left behind is read to the end.
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether an action the kernel killed at a limit above its leaf is sent
/// back with a larger reservation: the kernel picks the largest task, so
/// one with no reservation, over its line at its last sample, or `alone`
/// under the bound is the cause. One within its reservation beside others
/// is requeued as it was.
pub const fn bound_kill_escalates(
    memory_reservation: Option<(u64, u64)>,
    last_kb: u64,
    alone: bool,
) -> bool {
    alone
        || match memory_reservation {
            Some((_, limit_kb)) => last_kb > limit_kb,
            None => true,
        }
}

/// Classifies how an action ended. A kill the worker sent names itself; a
/// SIGKILL nobody here sent, with the last memory sample within 10% of the
/// limit, is the kernel's OOM killer; any other signal is external.
pub fn classify_outcome(
    kill_reason: Option<KillReason>,
    signal: Option<i32>,
    last_memory_kb: u64,
    memory_limit_kb: Option<u64>,
) -> (ResourceOutcome, bool) {
    match (kill_reason, signal) {
        (Some(KillReason::Memory), _) => (ResourceOutcome::KilledMemory, true),
        (Some(KillReason::Disk), _) => (ResourceOutcome::KilledDisk, true),
        (Some(KillReason::DiskPressure), _) => (ResourceOutcome::KilledDiskPressure, true),
        (Some(KillReason::Timeout), _) => (ResourceOutcome::KilledTimeout, false),
        (None, None) => (ResourceOutcome::Completed, false),
        (None, Some(SIGKILL_NUMBER)) => {
            let near_limit = memory_limit_kb.is_some_and(|limit_kb| {
                limit_kb > 0 && last_memory_kb.saturating_mul(10) >= limit_kb.saturating_mul(9)
            });
            if near_limit {
                (ResourceOutcome::KilledMemory, false)
            } else {
                (ResourceOutcome::KilledExternal, false)
            }
        }
        (Some(KillReason::External), _) | (None, Some(_)) => {
            (ResourceOutcome::KilledExternal, false)
        }
    }
}

#[cfg(target_os = "linux")]
type SpawnedChild = crate::namespace_utils::MaybeNamespacedChild;
#[cfg(not(target_os = "linux"))]
type SpawnedChild = process::Child;

/// SIGKILL to every process group holding the action's processes, then
/// through the child wrapper, which takes the action's own group with it;
/// logged if it fails.
async fn hard_kill(child: &mut SpawnedChild, watch: &ActionMemoryWatch, why: &str) {
    #[cfg(target_family = "unix")]
    if let Some(pgid) = child.id() {
        signal_action(pgid, watch, libc::SIGKILL).await;
    }
    #[cfg(not(target_family = "unix"))]
    let _ = watch;
    if let Err(err) = child.kill().await {
        error!(?err, why, "Could not kill process in RunningActionsManager");
    }
}

/// Starts stopping an action. With a grace period the process group gets
/// SIGTERM and the returned future fires when SIGKILL is due; without one
/// SIGKILL goes out now and the future never fires.
async fn stop_action(
    child: &mut SpawnedChild,
    watch: &ActionMemoryWatch,
    grace: Duration,
    why: &str,
) -> Fuse<BoxFuture<'static, ()>> {
    debug!(grace_ms = grace.as_millis(), why, "Stopping action");
    #[cfg(target_family = "unix")]
    if !grace.is_zero()
        && let Some(pgid) = child.id()
    {
        signal_action(pgid, watch, libc::SIGTERM).await;
        return tokio::time::sleep(grace).boxed().fuse();
    }
    hard_kill(child, watch, why).await;
    Fuse::terminated()
}

/// The reservation the action was admitted with, read back from its
/// platform properties so the measurement travels with its yardstick.
fn reservation_of(
    properties: &HashMap<String, String>,
    memory_property: Option<&str>,
    disk_property: Option<&str>,
) -> Option<Reservation> {
    let read = |name: &str| {
        properties
            .get(name)
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    let reservation = Reservation {
        cpu_count: read("cpu_count").unwrap_or(0),
        memory_kb: read(memory_property.unwrap_or("memory_kb")).unwrap_or(0),
        disk_kb: read(disk_property.unwrap_or("disk_kb")).unwrap_or(0),
    };
    (reservation.cpu_count > 0 || reservation.memory_kb > 0 || reservation.disk_kb > 0)
        .then_some(reservation)
}

#[cfg(target_os = "linux")]
fn pod_memory_limit_kb() -> Option<u64> {
    crate::capacity::observe_cgroup().map(|observed| observed.memory_kb)
}
#[cfg(not(target_os = "linux"))]
const fn pod_memory_limit_kb() -> Option<u64> {
    None
}

struct ActionResourceUsageSampler {
    stop_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<SampledResourceUsage>,
}

/// What the sampler found over a ceiling, with the figure it saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverLimit {
    Memory(u64),
    Disk(u64),
    /// Asked by the disk account; the figure is what the action wrote.
    DiskPressure(u64),
    /// The worker's cgroup stayed under memory pressure and this action
    /// held the most memory of those running; the figures are its last
    /// sample and the pressure that chose it.
    MemoryPressure {
        observed_kb: u64,
        full_avg10_percent: u64,
    },
}

/// What one running action publishes for the worker-wide memory pressure
/// monitor, and the kill it can ask of the action's sampler: the sampler
/// writes `last_memory_kb` every sample and 0 once it stops; the monitor
/// sets `kill_requested_percent` (the pressure it saw, never 0) and the
/// sampler ends the action on its next pass through the same channel a
/// ceiling breach uses.
#[derive(Debug, Default)]
pub struct ActionMemoryWatch {
    last_memory_kb: AtomicU64,
    /// The highest figure the sampler has read for the action; it only
    /// rises. Reported on the keepalive so a scheduler that loses this
    /// worker can tell which action grew past its reservation.
    peak_memory_kb: AtomicU64,
    /// The memory reservation the action runs under, 0 when it has none.
    reserved_memory_kb: AtomicU64,
    kill_requested_percent: AtomicU64,
    /// Every process group the sampler last found holding the action's
    /// processes. A test that `set -m` put in a group of its own keeps
    /// nothing linking it to the action once its wrapper exits; this is
    /// how the sampler still counts it and a kill still reaches it. Only
    /// the Linux sampler fills it.
    process_groups: Mutex<Vec<u32>>,
    /// The cgroup leaf the action runs in, while it runs. Every signal to
    /// the action goes to the processes in it.
    leaf: Mutex<Option<crate::cgroup_leaf::LeafLease>>,
}

impl ActionMemoryWatch {
    pub fn leaf_path(&self) -> Option<PathBuf> {
        self.leaf
            .lock()
            .as_ref()
            .map(|lease| lease.path().to_path_buf())
    }

    /// The leaf and its counters as taken, which the action's figures are
    /// measured from.
    fn leaf_start(&self) -> Option<(PathBuf, crate::cgroup_leaf::LeafCounters)> {
        self.leaf
            .lock()
            .as_ref()
            .map(|lease| (lease.path().to_path_buf(), lease.start()))
    }

    /// Gives the leaf back; nothing signals through it afterwards. Returns
    /// whether the action's memory is free: the leaf emptied, and what its
    /// processes left in shared memory is no more than a reused leaf may
    /// hold. False without a leaf.
    async fn release_leaf(&self) -> bool {
        let Some(lease) = self.leaf.lock().take() else {
            return false;
        };
        crate::blocking::off_runtime("leaf_give_back", move || lease.end())
            .await
            .ok()
            .flatten()
            .is_some_and(|left_kb| left_kb <= crate::cgroup_leaf::LEFTOVER_LIMIT_KB)
    }

    pub fn last_memory_kb(&self) -> u64 {
        self.last_memory_kb.load(Ordering::Relaxed)
    }

    pub fn peak_memory_kb(&self) -> u64 {
        self.peak_memory_kb.load(Ordering::Relaxed)
    }

    /// Records a sample: the last figure, and the peak if it is higher.
    pub fn observe(&self, memory_kb: u64) {
        self.last_memory_kb.store(memory_kb, Ordering::Relaxed);
        self.peak_memory_kb.fetch_max(memory_kb, Ordering::Relaxed);
    }

    pub fn reserved_memory_kb(&self) -> u64 {
        self.reserved_memory_kb.load(Ordering::Relaxed)
    }

    pub fn kill_requested(&self) -> bool {
        self.kill_requested_percent.load(Ordering::Relaxed) > 0
    }
}

/// One running action as the memory pressure kill sees it.
#[derive(Debug, Clone, Copy)]
pub struct PressureCandidate<T> {
    pub item: T,
    /// The sampler's last figure, 0 before the first sample and after the
    /// sampler stopped.
    pub last_kb: u64,
    /// Its memory reservation, 0 when it has none.
    pub reserved_kb: u64,
    pub kill_requested: bool,
}

/// Picks the action a memory pressure kill lands on, among those with a
/// sample and no kill already asked: the one furthest over its
/// reservation, or, when none is over, the one whose last sample is
/// largest. An action with no reservation counts as reserved 0: it declared
/// nothing, so all it uses is over. An action that reserves `whole_worker_kb` or more is never
/// picked: it already has the worker to itself, and a memory kill there
/// would leave the scheduler nothing larger to requeue it on. `None` when
/// nothing qualifies, so a worker under pressure from something other than
/// its actions kills nothing.
pub fn pick_pressure_victim<T>(
    candidates: impl IntoIterator<Item = PressureCandidate<T>>,
    whole_worker_kb: Option<u64>,
) -> Option<T> {
    let eligible: Vec<PressureCandidate<T>> = candidates
        .into_iter()
        .filter(|c| c.last_kb > 0 && !c.kill_requested)
        .filter(|c| {
            !whole_worker_kb.is_some_and(|whole_kb| whole_kb > 0 && c.reserved_kb >= whole_kb)
        })
        .collect();
    let furthest_over = eligible
        .iter()
        .enumerate()
        .filter(|(_, c)| c.last_kb > c.reserved_kb)
        .max_by_key(|(_, c)| c.last_kb - c.reserved_kb)
        .map(|(index, _)| index);
    let index = furthest_over.or_else(|| {
        eligible
            .iter()
            .enumerate()
            .max_by_key(|(_, c)| c.last_kb)
            .map(|(index, _)| index)
    })?;
    eligible.into_iter().nth(index).map(|c| c.item)
}

/// Decides when sustained memory pressure becomes a kill: `observe` is
/// handed each `memory.pressure` `full avg10` reading and answers true
/// once the reading has stayed at or above the threshold for `after`.
/// A reading under the threshold starts over, and so does a kill, so the
/// next one waits a whole window again while the freed memory takes
/// effect.
#[derive(Debug, Clone, Copy)]
pub struct PressureWindow {
    threshold_percent: f64,
    after: Duration,
    over_since: Option<Instant>,
}

impl PressureWindow {
    pub const fn new(threshold_percent: u64, after: Duration) -> Self {
        Self {
            threshold_percent: threshold_percent as f64,
            after,
            over_since: None,
        }
    }

    pub fn observe(&mut self, full_avg10_percent: f64, now: Instant) -> bool {
        if full_avg10_percent < self.threshold_percent {
            self.over_since = None;
            return false;
        }
        let since = *self.over_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= self.after {
            self.over_since = None;
            return true;
        }
        false
    }
}

/// How often the worker reads its cgroup's `memory.pressure`.
#[cfg(target_os = "linux")]
const MEMORY_PRESSURE_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

/// A PSI percentage as a whole number for the kill's message: clamped to
/// 0 to 100 first, so the cast cannot truncate or lose a sign.
#[cfg(target_os = "linux")]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
const fn whole_percent(value: f64) -> u64 {
    value.clamp(0.0, 100.0).round() as u64
}

/// The ceilings the sampler enforces. Memory: two consecutive samples over
/// `memory_limit_kb`, or one at twice it. Disk: one sample of the action's
/// own files over `disk_limit_kb`. The first breach is sent on
/// `over_limit_tx` and the caller kills the action; nothing is sent when no
/// ceiling is set, and the caller keeps the sender alive so the receiver
/// stays pending.
struct Ceilings {
    memory_limit_kb: Option<u64>,
    disk_limit_kb: Option<u64>,
    over_limit_tx: Option<oneshot::Sender<OverLimit>>,
    /// Where each sample is published and where a pressure kill arrives.
    watch: Arc<ActionMemoryWatch>,
}

/// One disk sample every this many memory samples: a walk of the action
/// directory is a stat per file, so it runs every
/// `crate::disk::WALK_INTERVAL`, not four times a second.
const DISK_SAMPLE_EVERY: u32 = 40;

/// Where an action's directory is walked from, and where the walks go.
struct DiskWalk {
    directory: PathBuf,
    /// The stamp taken just before the command started.
    since: SystemTime,
    walker: Arc<crate::disk::Walker>,
    record: Arc<crate::disk::ActionDisk>,
}

/// `oom_limit_kb` is what a SIGKILL nobody here sent is judged against (see
/// [`classify_outcome`]): the enforced ceiling, or the pod's limit without
/// one. It is not enforced; the sampler keeps its figure exact near it.
fn start_action_resource_usage_sampler(
    pgid: u32,
    ceilings: Ceilings,
    oom_limit_kb: Option<u64>,
    disk_walk: Option<DiskWalk>,
    process_table: Arc<ProcessTableCache>,
) -> ActionResourceUsageSampler {
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = background_spawn!(
        "action_resource_usage_sampler",
        sample_action_resource_usage(
            pgid,
            stop_rx,
            ceilings,
            oom_limit_kb,
            disk_walk,
            process_table
        )
    );
    ActionResourceUsageSampler { stop_tx, handle }
}

/// KiB on disk of the files under `directory`. What the action wrote is the
/// regular files modified at or after `since`, the directory's stamp from
/// just before its command started (see [`directory_stamp`]). Its inputs
/// were materialized before that, as hard links into the CAS store or
/// private copies, and keep their earlier times, so they are told apart by
/// time rather than by link count: a hard link drops to one link the moment
/// the store evicts the blob, and would then pass for the action's own.
/// What it holds beyond the store adds every other regular file with one
/// link, which is how a volume limit sees them. Symlinks and the
/// directories' own blocks are not counted. Blocking; run it on the
/// blocking pool.
#[cfg(target_family = "unix")]
pub fn directory_disk_kb(directory: &Path, since: SystemTime) -> crate::disk::DirectorySample {
    crate::blocking::enter();
    let mut written_blocks: u64 = 0;
    let mut private_blocks: u64 = 0;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let file_type = metadata.file_type();
            if file_type.is_dir() {
                pending.push(entry.path());
            } else if file_type.is_file() {
                if metadata.modified().is_ok_and(|modified| modified >= since) {
                    written_blocks = written_blocks.saturating_add(metadata.blocks());
                    private_blocks = private_blocks.saturating_add(metadata.blocks());
                } else if metadata.nlink() == 1 {
                    private_blocks = private_blocks.saturating_add(metadata.blocks());
                }
            }
        }
    }
    // st_blocks are 512-byte units whatever the filesystem's block size.
    crate::disk::DirectorySample {
        written_kb: written_blocks / 2,
        private_kb: private_blocks / 2,
    }
}

#[cfg(not(target_family = "unix"))]
pub fn directory_disk_kb(_directory: &Path, _since: SystemTime) -> crate::disk::DirectorySample {
    crate::disk::DirectorySample::default()
}

/// Touches `directory` and returns the time the filesystem recorded for it.
/// File mtimes come from the kernel's coarse clock, which on Linux can lag
/// the wall clock by a tick, so a file written right after
/// `SystemTime::now()` can look older than that moment. The walk compares
/// mtimes against this stamp, taken from the same clock, so a file the
/// action writes afterwards is never older than it.
#[cfg(target_family = "unix")]
pub fn directory_stamp(directory: &Path) -> Result<SystemTime, Error> {
    use std::os::unix::io::AsRawFd;
    crate::blocking::enter();
    let dir = std::fs::File::open(directory)
        .err_tip(|| format!("Opening {} to stamp it", directory.display()))?;
    // SAFETY: a zeroed timespec is valid; only tv_nsec is set.
    let mut now: libc::timespec = unsafe { core::mem::zeroed() };
    now.tv_nsec = libc::UTIME_NOW;
    let times = [now, now];
    // SAFETY: futimens takes an open fd and a pointer to two timespecs that
    // outlive the call.
    if unsafe { libc::futimens(dir.as_raw_fd(), times.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .err_tip(|| format!("Stamping {}", directory.display()));
    }
    dir.metadata()
        .and_then(|metadata| metadata.modified())
        .err_tip(|| format!("Reading the stamp on {}", directory.display()))
}

#[cfg(not(target_family = "unix"))]
pub fn directory_stamp(_directory: &Path) -> Result<SystemTime, Error> {
    Ok(SystemTime::now())
}

/// Starts a disk sample: the action's own files, walked on the blocking
/// pool as a task of its own, so the memory samples carry on while a large
/// tree is being walked. `None` when there is no directory to measure.
fn start_disk_sample(
    walk: Option<&DiskWalk>,
) -> Option<JoinHandleDropGuard<Option<crate::disk::DirectorySample>>> {
    let walk = walk?;
    let (directory, since, walker) = (walk.directory.clone(), walk.since, walk.walker.clone());
    Some(spawn!("action_disk_sample", async move {
        walker
            .walk(move || directory_disk_kb(&directory, since))
            .await
    }))
}

/// A signal to every process in the action's group. The action is its own
/// group leader, so this reaches the children a shell forked. The SIGKILL
/// at the end of a kill goes through the child wrapper, which takes the
/// group with it (or tells the stub, namespaced); this is for the SIGTERM
/// that gives an action its grace, and for the stragglers left once the
/// action's own process has exited. Returns whether any process got it.
#[cfg(target_family = "unix")]
fn signal_process_group(pgid: u32, signal: i32) -> bool {
    let Ok(pgid) = i32::try_from(pgid) else {
        return false;
    };
    // SAFETY: killpg only takes integers and has no memory safety
    // considerations; a stale group id is reported as ESRCH, not acted on.
    unsafe { libc::killpg(pgid, signal) == 0 }
}

/// A signal to every process group holding the action's processes: its
/// own group, the groups the sampler last found, and whatever those reach
/// now (see [`action_membership`]). The action's own group alone misses a
/// test that `set -m` moved to a group of its own, which would survive the
/// kill and keep its memory. Returns whether any process got it.
///
/// A group that left the action's is found by following parent pids from
/// it, so the scan comes before any signal: a parent killed first lets its
/// job be reparented, and then nothing leads to it. The scan reads every
/// process on the host, so it and the signals run on the blocking pool;
/// without a pool (the runtime is shutting down) only the action's own group
/// is signalled.
#[cfg(target_family = "unix")]
async fn signal_action(action_pgid: u32, watch: &ActionMemoryWatch, signal: i32) -> bool {
    #[cfg(target_os = "linux")]
    if let Some(leaf) = watch.leaf_path() {
        return crate::blocking::off_runtime("leaf_signal", move || {
            crate::cgroup_leaf::signal_leaf(&leaf, signal)
        })
        .await
        .unwrap_or(false);
    }
    let mut seeds = watch.process_groups.lock().clone();
    seeds.push(action_pgid);
    crate::blocking::off_runtime("action_signal", move || {
        let mut groups = action_membership_live(&seeds).groups;
        groups.insert(action_pgid);
        let mut delivered = false;
        for pgid in groups {
            delivered |= signal_process_group(pgid, signal);
        }
        delivered
    })
    .await
    .unwrap_or_else(|_| signal_process_group(action_pgid, signal))
}

async fn finish_action_resource_usage_sampler(
    sampler: ActionResourceUsageSampler,
) -> Option<SampledResourceUsage> {
    let _ = sampler.stop_tx.send(true);
    sampler.handle.await.ok()
}

async fn sample_action_resource_usage(
    pgid: u32,
    mut stop_rx: watch::Receiver<bool>,
    mut ceilings: Ceilings,
    oom_limit_kb: Option<u64>,
    disk_walk: Option<DiskWalk>,
    process_table: Arc<ProcessTableCache>,
) -> SampledResourceUsage {
    let mut peak_memory_kb = 0;
    let mut last_memory_kb = 0;
    let mut peak_disk_kb = 0;
    let mut samples_over_limit = 0u32;
    // The first walk comes one interval in, not at the first tick.
    let mut samples_since_disk = 0;
    // The walk in flight, if one is; polled, never awaited, from the loop.
    let mut disk_sample: Option<JoinHandleDropGuard<Option<crate::disk::DirectorySample>>> = None;
    // CPU time is cumulative per process and a process that exits stops
    // appearing, so summing the live group at the end would lose everything
    // short-lived. Keep the last figure seen for each pid and total them at
    // the end instead.
    let mut cpu_ticks_by_pid = HashMap::new();
    // What the group had already spent when sampling began. A one-shot
    // process starts at nothing; a pooled process carries every request it
    // served before, which is not this action's.
    let mut baseline_ticks: Option<u64> = None;

    let mut memory_gate = ExactMemoryGate::new(oom_limit_kb);

    let watch = ceilings.watch.clone();
    // One sample: the members' memory, and whether the action is gone (its
    // group leader reaped and no member left). Every read is a blocking one
    // per member process, so the whole sample runs on the blocking pool;
    // the tick map and the gate travel there and back. A pool that is gone
    // means the runtime is shutting down, which ends the sampler.
    // The action's leaf and its counters as taken. A leaf whose files stop
    // reading leaves the rest of the action to the process sampler.
    let mut leaf = ceilings.watch.leaf_start();
    let mut leaf_cpu_usec = None;
    let sample = async |peak_memory_kb: &mut u64,
                        cpu_ticks_by_pid: &mut HashMap<u32, u64>,
                        memory_gate: &mut ExactMemoryGate,
                        leaf: &mut Option<(PathBuf, crate::cgroup_leaf::LeafCounters)>,
                        leaf_cpu_usec: &mut Option<u64>,
                        exact: bool| {
        if let Some((path, start)) = leaf.clone() {
            let read = crate::blocking::off_runtime("leaf_sample", move || {
                let fs = crate::cgroup_leaf::RealFs;
                (
                    crate::cgroup_leaf::read_counters(&fs, &path).ok(),
                    crate::cgroup_leaf::is_empty(&fs, &path),
                )
            })
            .await;
            if let Ok((Some(now), empty)) = read {
                let memory_kb = now.memory_kb.saturating_sub(start.memory_kb);
                *peak_memory_kb = (*peak_memory_kb).max(memory_kb);
                *leaf_cpu_usec = Some(now.cpu_usec.saturating_sub(start.cpu_usec));
                // Not what the action held: an emptied leaf reads what the
                // kernel left, and the final reading comes after the
                // action's process exited and the rest were killed.
                return ((!empty && !exact).then_some(memory_kb), empty);
            }
            warn!("The action's cgroup leaf stopped reading; sampling its processes");
            *leaf = None;
            *leaf_cpu_usec = None;
        }
        let table = process_table.current().await;
        let watch = watch.clone();
        let mut ticks = core::mem::take(cpu_ticks_by_pid);
        let mut gate = *memory_gate;
        let sampled = crate::blocking::off_runtime("action_sample", move || {
            let observed = sample_process_group(pgid, &table, &watch, &mut ticks, &mut gate, exact);
            let gone = observed.is_none() && !process_exists(pgid);
            (observed, gone, ticks, gate)
        })
        .await;
        let Ok((observed, gone, ticks, gate)) = sampled else {
            return (None, true);
        };
        *cpu_ticks_by_pid = ticks;
        *memory_gate = gate;
        if let Some(memory_kb) = observed {
            *peak_memory_kb = (*peak_memory_kb).max(memory_kb);
        }
        (observed, gone)
    };

    loop {
        let (observed, gone) = sample(
            &mut peak_memory_kb,
            &mut cpu_ticks_by_pid,
            &mut memory_gate,
            &mut leaf,
            &mut leaf_cpu_usec,
            false,
        )
        .await;
        if baseline_ticks.is_none() {
            baseline_ticks = Some(cpu_ticks_by_pid.values().sum());
        }
        if let Some(memory_kb) = observed {
            last_memory_kb = memory_kb;
            ceilings.watch.observe(memory_kb);
        }
        if gone {
            break;
        }
        // Two consecutive samples over the ceiling, so one spike between
        // reads is not a kill; one sample at twice the ceiling is, because
        // an allocation that fast reaches the pod's limit before the next
        // read (observed: twelve 20 GiB allocators filled a 52 GiB pod in
        // under a second).
        if let (Some(observed_kb), Some(limit_kb)) = (observed, ceilings.memory_limit_kb) {
            if observed_kb > limit_kb {
                samples_over_limit += 1;
            } else {
                samples_over_limit = 0;
            }
            let gross = observed_kb >= limit_kb.saturating_mul(2);
            if (samples_over_limit >= 2 || gross)
                && let Some(over_limit_tx) = ceilings.over_limit_tx.take()
                && over_limit_tx.send(OverLimit::Memory(observed_kb)).is_err()
            {
                // The receiver is gone only when the action already ended.
                debug!(observed_kb, "Memory ceiling breached, action already ended");
            }
        }
        // The worker-wide monitor chose this action under sustained memory
        // pressure; the kill goes the way a ceiling breach does.
        let full_avg10_percent = ceilings
            .watch
            .kill_requested_percent
            .load(Ordering::Relaxed);
        if full_avg10_percent > 0
            && let Some(over_limit_tx) = ceilings.over_limit_tx.take()
            && over_limit_tx
                .send(OverLimit::MemoryPressure {
                    observed_kb: last_memory_kb,
                    full_avg10_percent,
                })
                .is_err()
        {
            debug!(
                last_memory_kb,
                "Memory pressure kill asked, action already ended"
            );
        }

        // A walk that finished since the last sample; the memory samples
        // above never waited for it.
        if let Some(handle) = disk_sample.as_mut()
            && let core::task::Poll::Ready(finished) = futures::poll!(handle)
        {
            disk_sample = None;
            if let Ok(Some(sample)) = finished {
                if let Some(walk) = &disk_walk {
                    walk.record.record(sample);
                }
                let disk_kb = sample.written_kb;
                peak_disk_kb = peak_disk_kb.max(disk_kb);
                if let Some(limit_kb) = ceilings.disk_limit_kb
                    && disk_kb > limit_kb
                    && let Some(over_limit_tx) = ceilings.over_limit_tx.take()
                    && over_limit_tx.send(OverLimit::Disk(disk_kb)).is_err()
                {
                    debug!(disk_kb, "Disk ceiling breached, action already ended");
                }
            }
        }
        // The disk account chose this action to end for disk pressure.
        if let Some(walk) = &disk_walk
            && walk.record.kill_requested()
            && let Some(over_limit_tx) = ceilings.over_limit_tx.take()
            && over_limit_tx
                .send(OverLimit::DiskPressure(walk.record.written_peak_kb()))
                .is_err()
        {
            debug!("Disk pressure kill asked, action already ended");
        }
        // The periodic walk: what the action wrote so far is what the disk
        // guard and the soft limit read while it runs.
        samples_since_disk += 1;
        if disk_walk.is_some() && samples_since_disk >= DISK_SAMPLE_EVERY && disk_sample.is_none() {
            samples_since_disk = 0;
            disk_sample = start_disk_sample(disk_walk.as_ref());
        }

        if *stop_rx.borrow() {
            break;
        }

        tokio::select! {
            changed = stop_rx.changed() => {
                if changed.is_ok() && *stop_rx.borrow() {
                    break;
                }
            }
            () = tokio::time::sleep(RESOURCE_USAGE_SAMPLE_INTERVAL) => {}
        }
    }
    // The final figure settles the peak and how the action ended, so every
    // way out takes it exact. A pooled process is still there to read; a
    // finished group has nothing left and changes nothing.
    if let (Some(memory_kb), _) = sample(
        &mut peak_memory_kb,
        &mut cpu_ticks_by_pid,
        &mut memory_gate,
        &mut leaf,
        &mut leaf_cpu_usec,
        true,
    )
    .await
    {
        last_memory_kb = memory_kb;
    }
    // What the action left on disk at the end is the figure that matters
    // for sizing, so a last walk takes it. Not under the shared permits:
    // the action's result waits on this walk, and a queue of other actions'
    // walks would hold every result back.
    // Nothing is sampled from here on, so the pressure monitor must not
    // pick this action on a stale figure while its outputs upload.
    ceilings.watch.last_memory_kb.store(0, Ordering::Relaxed);
    drop(disk_sample.take());
    if let Some(walk) = &disk_walk {
        walk.record.mark_executed();
        let (directory, since) = (walk.directory.clone(), walk.since);
        if let Ok(sample) = crate::blocking::off_runtime("action_disk_sample", move || {
            directory_disk_kb(&directory, since)
        })
        .await
        {
            walk.record.record(sample);
            peak_disk_kb = peak_disk_kb.max(sample.written_kb);
        }
    }

    SampledResourceUsage {
        peak_memory_kb,
        cpu_time_ms: leaf_cpu_usec.map_or_else(
            || {
                ticks_to_millis(
                    cpu_ticks_by_pid
                        .values()
                        .sum::<u64>()
                        .saturating_sub(baseline_ticks.unwrap_or(0)),
                )
            },
            |usec| usec / 1000,
        ),
        last_memory_kb,
        peak_disk_kb,
        cpu_from_leaf: leaf_cpu_usec.is_some(),
    }
}

/// CPU milliseconds of `pid` and every descendant it waited for, read from
/// its zombie so the wait that follows still reaps it; `None` once reaped.
/// Descendants it never waited for, such as a double fork's, are missed.
#[cfg(target_os = "linux")]
async fn cpu_ms_at_exit(pid: u32) -> Option<u64> {
    use tokio::signal::unix::{SignalKind, signal};
    // Taken before the first look, so an exit between the look and the
    // await still wakes it.
    let mut exits = signal(SignalKind::child()).ok()?;
    let pid = libc::pid_t::try_from(pid).ok()?;
    loop {
        // SAFETY: all-zero bytes are a valid siginfo_t and rusage.
        let (mut info, mut usage): (libc::siginfo_t, libc::rusage) =
            unsafe { (core::mem::zeroed(), core::mem::zeroed()) };
        // The raw syscall, as glibc's waitid takes no rusage. Under WNOWAIT
        // the kernel fills RUSAGE_BOTH for the zombie and leaves it there.
        // SAFETY: both pointers are to locals that outlive the call.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PID,
                pid,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                &raw mut usage,
            )
        };
        if rc != 0 {
            return None;
        }
        // SAFETY: the kernel set `info` for a WEXITED wait; a pid of 0 is
        // a child still running.
        if unsafe { info.si_pid() } == pid {
            let ms = |time: libc::timeval| {
                u64::try_from(time.tv_sec)
                    .unwrap_or(0)
                    .saturating_mul(1000)
                    .saturating_add(u64::try_from(time.tv_usec).unwrap_or(0) / 1000)
            };
            return Some(ms(usage.ru_utime).saturating_add(ms(usage.ru_stime)));
        }
        exits.recv().await?;
    }
}

/// One process as `/proc/<pid>/stat` describes it: its parent and its
/// process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub pgrp: u32,
}

/// The pids that belong to the action, to a fixpoint: every process in the
/// action's process group, every child of a member, and every process in a
/// member's process group. The action is spawned as its own group leader
/// (`process_group(0)` in `inner_execute`), so `action_pgid` is the spawned
/// child's pid and its direct descendants inherit the group.
///
/// Neither link alone is enough. An intermediate shell often exits and
/// reparents the real workload to the worker (pid 1 in a pod), so a walk by
/// parent from the spawned pid sees a childless zombie; the group survives
/// that. Bazel's `test-setup.sh` runs under `set -m`, which puts the test
/// binary in a process group of its own, so the group alone sees the few MB
/// of the wrapper shell and never the test; the parent link reaches it, and
/// its group then covers whatever it reparents. Nothing in the worker's own
/// group is ever a member.
pub fn action_member_pids(action_pgid: u32, worker_pgid: u32, procs: &[ProcEntry]) -> HashSet<u32> {
    action_membership(&[action_pgid], worker_pgid, procs).pids
}

/// The processes that belong to an action and the process groups they are
/// in.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ActionMembers {
    pub pids: HashSet<u32>,
    /// Every group holding a member. A seed group with no process left is
    /// not here, so a group id the kernel reuses later is never signalled.
    pub groups: HashSet<u32>,
}

/// [`action_member_pids`] from several starting groups: the action's own
/// and the groups found on earlier samples, which still hold a `set -m`
/// test after its wrapper exited and nothing else links it to the action.
pub fn action_membership(
    seed_groups: &[u32],
    worker_pgid: u32,
    procs: &[ProcEntry],
) -> ActionMembers {
    let mut members = HashSet::new();
    let mut groups: HashSet<u32> = seed_groups
        .iter()
        .copied()
        .filter(|pgid| *pgid != worker_pgid)
        .collect();
    loop {
        let mut grew = false;
        for proc_entry in procs {
            if proc_entry.pgrp == worker_pgid || members.contains(&proc_entry.pid) {
                continue;
            }
            if groups.contains(&proc_entry.pgrp) || members.contains(&proc_entry.ppid) {
                members.insert(proc_entry.pid);
                groups.insert(proc_entry.pgrp);
                grew = true;
            }
        }
        if !grew {
            let groups = procs
                .iter()
                .filter(|proc_entry| members.contains(&proc_entry.pid))
                .map(|proc_entry| proc_entry.pgrp)
                .collect();
            return ActionMembers {
                pids: members,
                groups,
            };
        }
    }
}

/// The action's members on the live system; see [`action_membership`].
/// The kills resolve the groups to signal through this.
pub fn action_membership_live(seed_groups: &[u32]) -> ActionMembers {
    let table: Vec<ProcEntry> = live_process_table()
        .into_iter()
        .map(|(entry, _)| entry)
        .collect();
    action_membership(seed_groups, worker_pgid(), &table)
}

/// Sums the resident memory of every process that belongs to the action
/// (see [`action_membership`] and [`members_memory_kb`]) and records their
/// CPU ticks, and the groups they are in in `watch`. Returns `None` when no
/// member process can be read (the action has no processes left).
fn sample_process_group(
    pgid: u32,
    table: &[(ProcEntry, Option<u64>)],
    watch: &ActionMemoryWatch,
    cpu_ticks_by_pid: &mut HashMap<u32, u64>,
    memory_gate: &mut ExactMemoryGate,
    exact: bool,
) -> Option<u64> {
    let entries: Vec<ProcEntry> = table.iter().map(|(entry, _)| *entry).collect();
    let mut seeds = watch.process_groups.lock().clone();
    seeds.push(pgid);
    let ActionMembers {
        pids: members,
        groups,
    } = action_membership(&seeds, worker_pgid(), &entries);
    *watch.process_groups.lock() = groups.into_iter().collect();
    let mut member_pids = Vec::new();
    for &(entry, ticks) in table {
        if !members.contains(&entry.pid) {
            continue;
        }
        member_pids.push(entry.pid);
        // Read now, not from the shared snapshot: a request to a pooled
        // process can start and end within one snapshot's lifetime, and
        // would then measure nothing.
        if let Some(ticks) = read_process_cpu_ticks(entry.pid).or(ticks) {
            // Monotonic per process, but a pid could in principle be reused
            // within one action, so never let the figure go backwards.
            let slot = cpu_ticks_by_pid.entry(entry.pid).or_insert(0);
            *slot = (*slot).max(ticks);
        }
    }
    members_memory_kb(&member_pids, memory_gate, exact)
}

/// How long the sampler may reuse an exact memory figure; see
/// [`ExactMemoryGate`].
const EXACT_MEMORY_MAX_AGE: Duration = Duration::from_secs(2);

/// How far, in percent, the members' RSS may move from where it was when
/// the exact memory figure was read before the sampler reads it again; see
/// [`ExactMemoryGate`].
const EXACT_MEMORY_MAX_DRIFT_PERCENT: u64 = 10;

/// Decides which samples read the exact memory figure. On Linux that is
/// `Pss` from `smaps_rollup`, a walk of the page tables that costs several
/// milliseconds per resident GiB, four times a second for every running
/// action. The members' RSS is a counter read that `Pss` never exceeds, so
/// a sample reuses the last exact figure, capped at the RSS, only while:
/// - the RSS is under 90% of the limit a kill is judged against, so no
///   ceiling kill and no near-limit OOM classification (see
///   [`classify_outcome`]) can follow from the figure;
/// - the RSS is within [`EXACT_MEMORY_MAX_DRIFT_PERCENT`] of where it was
///   at the last exact read, so an action is read again as it grows, and
///   one that ends before the next refresh still reports its peak;
/// - that read is under [`EXACT_MEMORY_MAX_AGE`] old. `Pss` can rise while
///   the RSS stays flat, when another process sharing the pages exits, so
///   this age alone bounds how far the peak and the figure the pressure
///   monitor compares can trail.
#[derive(Debug, Clone, Copy)]
pub struct ExactMemoryGate {
    oom_limit_kb: Option<u64>,
    last: Option<ExactMemoryReading>,
}

#[derive(Debug, Clone, Copy)]
struct ExactMemoryReading {
    read_at: Instant,
    bound_kb: u64,
    exact_kb: u64,
}

impl ExactMemoryGate {
    /// `oom_limit_kb` is what a SIGKILL nobody here sent is judged against.
    pub const fn new(oom_limit_kb: Option<u64>) -> Self {
        Self {
            oom_limit_kb,
            last: None,
        }
    }

    /// The figure for a sample whose members' RSS is `bound_kb`, when the
    /// last exact one serves; `None` when the sample must read it.
    pub fn reuse(&self, bound_kb: u64, now: Instant) -> Option<u64> {
        let last = self.last?;
        let under_ceiling = self
            .oom_limit_kb
            .is_none_or(|limit_kb| bound_kb.saturating_mul(10) < limit_kb.saturating_mul(9));
        let fresh = now.saturating_duration_since(last.read_at) < EXACT_MEMORY_MAX_AGE;
        let steady = bound_kb.abs_diff(last.bound_kb).saturating_mul(100)
            <= last.bound_kb.saturating_mul(EXACT_MEMORY_MAX_DRIFT_PERCENT);
        (under_ceiling && fresh && steady).then(|| last.exact_kb.min(bound_kb))
    }

    pub const fn record(&mut self, bound_kb: u64, exact_kb: u64, now: Instant) {
        self.last = Some(ExactMemoryReading {
            read_at: now,
            bound_kb,
            exact_kb,
        });
    }
}

/// The members' memory summed, `None` when none of them can be read. Where
/// the exact figure walks pages (see [`EXACT_MEMORY_READ_WALKS_PAGES`]) it
/// is read only when `exact` asks for it or `memory_gate` cannot reuse the
/// last one.
fn members_memory_kb(pids: &[u32], memory_gate: &mut ExactMemoryGate, exact: bool) -> Option<u64> {
    let sum = |read: fn(u32) -> Option<u64>| {
        pids.iter()
            .filter_map(|&pid| read(pid))
            .reduce(|total_kb, kb| total_kb + kb)
    };
    if !EXACT_MEMORY_READ_WALKS_PAGES {
        return sum(read_process_memory_kb);
    }
    let bound_kb = sum(read_process_memory_bound_kb)?;
    let now = Instant::now();
    if !exact && let Some(memory_kb) = memory_gate.reuse(bound_kb, now) {
        return Some(memory_kb);
    }
    let exact_kb = sum(read_process_memory_kb)?;
    memory_gate.record(bound_kb, exact_kb, now);
    Some(exact_kb)
}

/// The value of a `Field:    1234 kB` line in `/proc` text, in KiB.
pub fn parse_kb_field(text: &str, field: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(field)?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// Parses the process group id (`pgrp`, field 5) from the contents of a
/// `/proc/<pid>/stat` line.
///
/// `comm` (field 2) can contain spaces and parentheses, so fields are parsed
/// relative to the final `)` to avoid miscounting. Returns `None` when the
/// line is malformed.
#[cfg(target_os = "linux")]
pub fn parse_pgid_from_stat(stat: &str) -> Option<u32> {
    parse_links_from_stat(stat).map(|(_, pgrp)| pgrp)
}

/// Parses the parent pid (`ppid`, field 4) and the process group id
/// (`pgrp`, field 5) from the contents of a `/proc/<pid>/stat` line, located
/// relative to the final `)` as [`parse_pgid_from_stat`] does.
pub fn parse_links_from_stat(stat: &str) -> Option<(u32, u32)> {
    let after_comm = stat.rsplit_once(')')?.1;
    // Fields after the final ')': state(0) ppid(1) pgrp(2) ...
    let mut fields = after_comm.split_whitespace().skip(1);
    let ppid = fields.next()?.parse().ok()?;
    let pgrp = fields.next()?.parse().ok()?;
    Some((ppid, pgrp))
}

/// Sums user and system CPU ticks (`utime` + `stime`, fields 14 and 15) from
/// the contents of a `/proc/<pid>/stat` line.
///
/// Parsed relative to the final `)` for the same reason as the pgid above:
/// `comm` can contain spaces and parentheses. Returns `None` when the line is
/// malformed.
///
/// `cutime`/`cstime` are deliberately not included. They only cover children
/// this process has already reaped, so adding them here would double count
/// every child that is still its own entry in the group.
#[cfg(target_os = "linux")]
pub fn parse_cpu_ticks_from_stat(stat: &str) -> Option<u64> {
    let after_comm = stat.rsplit_once(')')?.1;
    let mut fields = after_comm.split_whitespace();
    // Fields after the final ')': state(0) ppid(1) pgrp(2) session(3) tty(4)
    // tpgid(5) flags(6) minflt(7) cminflt(8) majflt(9) cmajflt(10)
    // utime(11) stime(12) ...
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some(utime.saturating_add(stime))
}

/// Valid string reasons for a failure.
/// Note: If these change, the documentation should be updated.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SideChannelFailureReason {
    /// Task should be considered timed out.
    Timeout,
}

/// This represents the json data that can be passed from the running process
/// to the parent via the `SideChannelFile`. See:
/// `config::EnvironmentSource::sidechannelfile` for more details.
/// Note: Any fields added here must be added to the documentation.
#[derive(Debug, Deserialize, Default)]
struct SideChannelInfo {
    /// If the task should be considered a failure and why.
    failure: Option<SideChannelFailureReason>,
    /// Peak device memory the action held on its GPU, in KiB, when whatever
    /// wraps the action measured it. The worker reads no device itself; it
    /// carries the figure to the scheduler in the action's resource usage.
    #[serde(default)]
    peak_gpu_memory_kb: Option<u64>,
}

/// What a side channel file said about the action that wrote it.
#[derive(Debug, Default)]
struct SideChannelReport {
    /// The failure to record against the action, when the file names one.
    error: Option<Error>,
    /// Zero when the file states none.
    peak_gpu_memory_kb: u64,
}

fn action_supports_persistent_workers(
    action_info: &ActionInfo,
) -> Option<Result<WireFormat, Error>> {
    if action_info
        .platform_properties
        .get(SUPPORTS_WORKERS_PROPERTY)
        .is_none_or(|value| value != "1")
    {
        return None;
    }

    let protocol = action_info
        .platform_properties
        .get(REQUIRES_WORKER_PROTOCOL_PROPERTY)
        .map_or("proto", String::as_str);
    Some(WireFormat::parse(protocol))
}

fn os_args_to_strings(args: &[&OsStr]) -> Result<Vec<String>, Error> {
    args.iter()
        .map(|arg| {
            arg.to_str().map(str::to_owned).ok_or_else(|| {
                make_err!(
                    Code::InvalidArgument,
                    "Persistent worker command arguments must be valid UTF-8: {arg:?}"
                )
            })
        })
        .collect()
}

fn persistent_worker_request_arguments(argv: &[String]) -> Vec<String> {
    argv.iter()
        .skip(1)
        .skip_while(|arg| !arg.starts_with('@'))
        .cloned()
        .collect()
}
/// Maximum number of file-materialization (hardlink) or subdirectory
/// recursion futures polled concurrently per directory level. Higher values
/// drown APFS's per-volume metadata lock with `hardlink(2)` syscalls and
/// regress overall throughput vs lower-contention concurrency.
///
/// 64 is well above the inflection point on any modern Linux filesystem,
/// so this is also a no-op on Linux beyond replacing tokio scheduling
/// overhead.
const DOWNLOAD_TO_DIRECTORY_CONCURRENCY: usize = 64;

/// One permit per blob fetched into the worker's store, from the pool the
/// worker shares across every action it is staging. The pool is never
/// closed, so a refusal here is a bug, not a condition.
async fn acquire_download_permit(downloads: &Semaphore) -> Result<SemaphorePermit<'_>, Error> {
    downloads
        .acquire()
        .await
        .map_err(|e| make_err!(Code::Internal, "Input download pool closed: {e:?}"))
}

/// The size of the input fetch pool when none is configured: the fan-out
/// one directory of an input tree already had, now shared by the worker.
pub const DEFAULT_INPUT_DOWNLOADS: usize = 64;

/// The pool every input fetch on this worker draws from. Never unbounded:
/// 0, the default, is [`DEFAULT_INPUT_DOWNLOADS`], so several cold actions
/// share one bounded set of fetches without a key asking for it.
fn input_download_pool(max_concurrent_input_downloads: usize) -> Semaphore {
    Semaphore::new(match max_concurrent_input_downloads {
        0 => DEFAULT_INPUT_DOWNLOADS,
        n => n.min(Semaphore::MAX_PERMITS),
    })
}

/// Keeps every digest used by an action present in locally eviction-managed
/// CAS tiers.
///
/// A lease is registered before a digest is populated. This is important for
/// blobs that are not yet in the fast tier: reserving the key first prevents
/// the insertion that follows from immediately evicting the blob under pressure.
/// Every directly discoverable filesystem tier of the worker's
/// `FastSlowStore` is leased when present (including a `RefStore` target).
/// Transforming wrappers remain opaque by design. The reference count lets
/// concurrent actions share a digest safely.
#[derive(Debug)]
struct ActionInputLease {
    filesystem_stores: Vec<Arc<FilesystemStore>>,
    digests: Mutex<Option<HashSet<DigestInfo>>>,
}

impl ActionInputLease {
    fn new(
        cas_store: &FastSlowStore,
        command_digest: DigestInfo,
        input_root_digest: DigestInfo,
    ) -> Arc<Self> {
        let lease = Arc::new(Self {
            filesystem_stores: cas_store.get_filesystem_stores(),
            digests: Mutex::new(Some(HashSet::new())),
        });
        lease.lease_digest(&command_digest);
        lease.lease_digest(&input_root_digest);
        lease
    }

    fn lease_digest(&self, digest: &DigestInfo) {
        let mut digests = self.digests.lock();
        let Some(digests) = digests.as_mut() else {
            return;
        };
        if digests.insert(*digest) {
            for filesystem_store in &self.filesystem_stores {
                filesystem_store.lease_digest(digest);
            }
        }
    }

    fn take_release_work(&self) -> Option<(Vec<Arc<FilesystemStore>>, Vec<DigestInfo>)> {
        let digests = self.digests.lock().take()?.into_iter().collect();
        Some((self.filesystem_stores.clone(), digests))
    }

    fn spawn_release(&self) -> Option<tokio::task::JoinHandle<()>> {
        let (filesystem_stores, digests) = self.take_release_work()?;
        Some(background_spawn!(
            "action_input_lease_release",
            release_filesystem_stores(filesystem_stores, digests)
        ))
    }

    async fn release(self: Arc<Self>) {
        let Some(handle) = self.spawn_release() else {
            return;
        };
        // Detach the actual release before awaiting it so cancellation of the
        // action cleanup future cannot strand leases in a later filesystem
        // tier.
        let _result = handle.await;
    }
}

impl crate::directory_cache::DigestLease for ActionInputLease {
    fn acquire(&self, digest: &DigestInfo) {
        self.lease_digest(digest);
    }
}

impl Drop for ActionInputLease {
    fn drop(&mut self) {
        drop(self.spawn_release());
    }
}

async fn release_filesystem_stores(
    filesystem_stores: Vec<Arc<FilesystemStore>>,
    digests: Vec<DigestInfo>,
) {
    join_all(
        filesystem_stores
            .iter()
            .map(|filesystem_store| filesystem_store.release_digests(&digests)),
    )
    .await;
}

/// Input bytes an action's fetch hardlinked, and how many of them the local
/// store already held. Counted per fetch attempt: [`INPUT_FETCH_STATS`] is
/// scoped around one attempt's download, so a retried attempt starts again
/// from zero instead of counting the tree twice. What a failed attempt
/// fetched is carried over by `fetch_with_retry`.
#[derive(Debug, Default)]
pub struct InputFetchStats {
    total_bytes: AtomicU64,
    cached_bytes: AtomicU64,
}

impl InputFetchStats {
    fn record(&self, digest: &DigestInfo, cached: bool) {
        let bytes = digest.size_bytes();
        self.total_bytes.fetch_add(bytes, Ordering::Relaxed);
        if cached {
            self.cached_bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    /// Total input bytes and the cached part of them.
    pub fn bytes(&self) -> (u64, u64) {
        (
            self.total_bytes.load(Ordering::Relaxed),
            self.cached_bytes.load(Ordering::Relaxed),
        )
    }
}

tokio::task_local! {
    /// The counters of the fetch attempt running on this task, if any. A
    /// task local rather than a parameter: the download functions are
    /// public and recursive, and the counts are a report, not an input.
    pub static INPUT_FETCH_STATS: Arc<InputFetchStats>;
}

/// Runs `fut`, one input fetch attempt, with fresh counters in scope and
/// returns them with its output.
pub async fn with_input_fetch_stats<F: Future>(fut: F) -> (F::Output, Arc<InputFetchStats>) {
    let stats = Arc::new(InputFetchStats::default());
    let out = INPUT_FETCH_STATS.scope(stats.clone(), fut).await;
    (out, stats)
}

/// Counts one resolved input file against the attempt in scope; a no-op
/// outside one, as in the download functions' own tests.
fn record_input_file(digest: &DigestInfo, cached: bool) {
    let _ = INPUT_FETCH_STATS.try_with(|stats| stats.record(digest, cached));
}

/// Milliseconds from `start` to `end`; zero when either was never set or
/// the clock ran backwards between them.
fn phase_ms(start: SystemTime, end: SystemTime) -> u64 {
    if start == SystemTime::UNIX_EPOCH || end == SystemTime::UNIX_EPOCH {
        return 0;
    }
    end.duration_since(start)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Fills the parts of an action's usage report that are known only once its
/// result is uploaded: how long the input fetch and the output upload took,
/// from the result's execution metadata, and how many bytes it produced.
pub fn with_phases(usage: &mut ActionResourceUsage, result: &ActionResult) {
    let m = &result.execution_metadata;
    usage.input_fetch_ms = phase_ms(
        m.input_fetch_start_timestamp,
        m.input_fetch_completed_timestamp,
    );
    usage.output_upload_ms = phase_ms(
        m.output_upload_start_timestamp,
        m.output_upload_completed_timestamp,
    );
    usage.output_bytes = result
        .output_files
        .iter()
        .map(|file| file.digest.size_bytes())
        .chain(
            result
                .output_folders
                .iter()
                .map(|dir| dir.tree_digest.size_bytes()),
        )
        .chain([
            result.stdout_digest.size_bytes(),
            result.stderr_digest.size_bytes(),
        ])
        .sum();
}

/// Aggressively download the digests of files and make a local folder from it. This function
/// gates each directory level to at most `DOWNLOAD_TO_DIRECTORY_CONCURRENCY`
/// concurrent in-flight materialization futures.
/// We require the `FilesystemStore` to be the `fast` store of `FastSlowStore`. This is for
/// efficiency reasons. We will request the `FastSlowStore` to populate the entry then we will
/// assume the `FilesystemStore` has the file available immediately after and hardlink the file
/// to a new location.
// Sadly we cannot use `async fn` here because the rust compiler cannot determine the auto traits
// of the future. So we need to force this function to return a dynamic future instead.
// see: https://github.com/rust-lang/rust/issues/78649
pub fn download_to_directory<'a>(
    cas_store: &'a FastSlowStore,
    filesystem_store: Pin<&'a FilesystemStore>,
    digest: &'a DigestInfo,
    current_directory: &'a str,
) -> BoxFuture<'a, Result<(), Error>> {
    async move {
        // No shared pool, as for a worker without
        // `max_concurrent_input_downloads`; the worker's own arrives through
        // `prepare_action_inputs`.
        let downloads = input_download_pool(0);
        download_to_directory_bounded(
            cas_store,
            filesystem_store,
            digest,
            current_directory,
            &downloads,
        )
        .await
    }
    .boxed()
}

/// `download_to_directory` drawing its fetches from `downloads`, the pool
/// the worker shares across the actions it stages.
pub fn download_to_directory_bounded<'a>(
    cas_store: &'a FastSlowStore,
    filesystem_store: Pin<&'a FilesystemStore>,
    digest: &'a DigestInfo,
    current_directory: &'a str,
    downloads: &'a Semaphore,
) -> BoxFuture<'a, Result<(), Error>> {
    download_to_directory_with_mounts(
        cas_store,
        filesystem_store,
        digest,
        current_directory,
        None,
        None,
        downloads,
    )
}

fn download_to_directory_with_mounts<'a>(
    cas_store: &'a FastSlowStore,
    filesystem_store: Pin<&'a FilesystemStore>,
    digest: &'a DigestInfo,
    current_directory: &'a str,
    input_lease: Option<Arc<ActionInputLease>>,
    input_mounts: Option<Arc<InputMounts>>,
    downloads: &'a Semaphore,
) -> BoxFuture<'a, Result<(), Error>> {
    async move {
        let (dirs, files, inline_nodes) = collect_download_links(
            cas_store,
            digest,
            current_directory,
            input_lease,
            input_mounts,
            downloads,
        )
        .await?;

        let (exec_files, plain_files): (Vec<_>, Vec<_>) =
            files.into_iter().partition(|file| file.executable);
        let mut links =
            resolve_plain_files(cas_store, filesystem_store, plain_files, downloads).await?;
        links.extend(resolve_exec_files(cas_store, filesystem_store, exec_files, downloads).await?);

        // Every directory exists before anything is written into one, so no
        // later pass has to create a parent it happens to need.
        fs::create_dir_many(dirs).await?;
        materialize_inline_nodes(cas_store, filesystem_store, inline_nodes, downloads).await?;
        materialize_links(cas_store, filesystem_store, links, downloads).await
    }
    .boxed()
}

/// A hardlink deferred to the end of the input-tree walk, so the whole tree is
/// materialized by one batched [`fs::hard_link_many`] pass instead of one
/// `spawn_blocking` dispatch per file.
struct PendingLink {
    src: PathBuf,
    dst: PathBuf,
    /// What `src` was resolved from, so a link whose source is gone by the
    /// time the batch runs can be resolved and made again.
    digest: DigestInfo,
    executable: bool,
    /// Keeps the CAS blob's `FileEntry` alive until the link is made, so the
    /// inode cannot be dropped out from under the batch, and names the entry
    /// to drop if the file is short. `None` for an
    /// executable variant, which is a private file outside the entry map and so
    /// has no entry to hold.
    ///
    /// A held entry pins the inode but does not stop an eviction from renaming
    /// the blob, and a variant is deleted outright by the eviction callback, so
    /// a link in the batch can still find its source gone; [`relink_evicted_input`]
    /// then fetches the blob back and links it at once. A worker leases its
    /// active inputs, and a leased digest is not evicted, so an operator who
    /// still sees those repairs often is running the store at its ceiling and
    /// should raise the store's `max_bytes`.
    entry: Option<Arc<FileEntryImpl>>,
}

/// A file whose CAS blob has not been resolved to a path yet.
struct PendingFile {
    digest: DigestInfo,
    dst: String,
    executable: bool,
}

/// The directories to create, the files to hardlink, and the nodes to
/// materialize one at a time, for one input subtree.
type CollectedTree = (Vec<PathBuf>, Vec<PendingFile>, Vec<InlineNode>);

/// How many evicted inputs of one tree are fetched back at once.
const INPUT_RELINK_CONCURRENCY: usize = 32;

/// How many times an input is fetched into the fast store and resolved
/// before the action fails. A store at its ceiling can take a blob away
/// again between the fetch and the lookup, or between the lookup and the
/// link.
const INPUT_FETCH_ATTEMPTS: u32 = 3;

/// The pause before a retry grows by this much per attempt, plus a jitter
/// of up to the same amount taken from the digest, so the retry does not
/// land in the eviction pass that took the blob and a tree's inputs do not
/// all come back in one burst.
const INPUT_FETCH_PAUSE_STEP_MS: u64 = 20;

fn input_fetch_pause(attempt: u32, digest: &DigestInfo) -> Duration {
    let attempt = u64::from(attempt);
    let jitter = (u64::from(digest.packed_hash()[0]) * attempt) % INPUT_FETCH_PAUSE_STEP_MS;
    Duration::from_millis(INPUT_FETCH_PAUSE_STEP_MS * attempt + jitter)
}

/// The pause before a whole input tree is fetched again doubles from here.
const PREPARE_RETRY_PAUSE_MS: u64 = 1000;

/// The pause before a whole input tree is fetched again never exceeds this.
const PREPARE_RETRY_PAUSE_CAP_MS: u64 = 30_000;

/// Whether a failed input fetch is worth trying again from this worker.
/// These are the codes the store retrier itself treats as transient; a
/// throttled object store surfaces as `Internal` once the retrier gives up,
/// and an unclassified store failure as `Unknown`. The worker's own
/// filesystem lands on those two codes as well: a full disk, a blob at
/// its link limit or a read-only mount map to `Unknown`, a broken pipe to
/// `Internal`. A worker whose disk is the problem has to hand the action
/// back so it lands on a healthy one, not fetch into the same disk until
/// the deadline, so an operating system error is never retried here. Such
/// an error carries the OS error number in its message; a store's does not.
fn is_transient_fetch_error(err: &Error) -> bool {
    match err.code {
        Code::Unavailable
        | Code::ResourceExhausted
        | Code::Aborted
        | Code::DeadlineExceeded
        | Code::DataLoss => true,
        Code::Internal | Code::Unknown => !is_os_error(err),
        _ => false,
    }
}

/// Whether the error was raised by the operating system on this worker:
/// `std::io::Error` prints those as `... (os error N)`.
fn is_os_error(err: &Error) -> bool {
    err.messages
        .iter()
        .any(|message| message.contains("(os error "))
}

/// Pause before fetching the input tree again: 1 s, 2 s, 4 s ... capped at
/// 30 s, shortened by up to a quarter with a jitter taken from the digest so
/// the workers that failed together do not all come back together.
fn prepare_retry_pause(attempt: u32, digest: &DigestInfo) -> Duration {
    let doublings = attempt.saturating_sub(1).min(5);
    let base_ms = (PREPARE_RETRY_PAUSE_MS << doublings).min(PREPARE_RETRY_PAUSE_CAP_MS);
    let jitter_byte = (u64::from(digest.packed_hash()[0]) * u64::from(attempt)) % 256;
    Duration::from_millis(base_ms - base_ms * jitter_byte / 1024)
}

/// Counts the retries of one input fetch on `worker.prepare.retries` and
/// settles it on exactly one terminal outcome once a retry was made:
/// `recovered`, `exhausted`, `failed` when a later attempt failed for good,
/// or `abandoned` when the fetch was dropped mid-retry by a kill or the
/// download timeout. A fetch that succeeded or failed first time records
/// nothing, so the terminal outcomes add up to the fetches retried.
struct PrepareRetries<R: Fn(&'static str)> {
    record: R,
    retries: u32,
    settled: bool,
}

impl<R: Fn(&'static str)> PrepareRetries<R> {
    const fn new(record: R) -> Self {
        Self {
            record,
            retries: 0,
            settled: false,
        }
    }

    fn retried(&mut self) {
        self.retries += 1;
        (self.record)("retried");
    }

    fn settle(mut self, outcome: &'static str) {
        self.settled = true;
        if self.retries > 0 {
            (self.record)(outcome);
        }
    }
}

impl<R: Fn(&'static str)> Drop for PrepareRetries<R> {
    fn drop(&mut self) {
        if !self.settled && self.retries > 0 {
            (self.record)("abandoned");
        }
    }
}

/// Records on `worker.prepare.retries`. A named function rather than the
/// helper itself, so the metrics reference generator sees the call.
fn record_prepare_outcome(outcome: &'static str) {
    record_prepare_retry(outcome);
}

/// Fetches a blob into the fast store with `populate` and resolves it there
/// with `resolve`, again when the store has taken it away in between.
async fn fetch_and_resolve<T, P, PFut, R, RFut>(
    digest: DigestInfo,
    populate: P,
    resolve: R,
) -> Result<T, Error>
where
    P: Fn() -> PFut,
    PFut: Future<Output = Result<(), Error>>,
    R: Fn() -> RFut,
    RFut: Future<Output = Result<T, Error>>,
{
    let mut attempt = 1;
    loop {
        // Boxed: a store fill's future is tens of KiB, and held inline it
        // would make every input file's pending resolution that size,
        // resident or not.
        Box::pin(populate())
            .await
            .err_tip(|| format!("Fetching {digest} for an input"))?;
        match resolve().await {
            Err(err) if err.code == Code::NotFound => {
                if attempt >= INPUT_FETCH_ATTEMPTS {
                    record_input_relink("exhausted");
                    return Err(err);
                }
                tokio::time::sleep(input_fetch_pause(attempt, &digest)).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// Executes every deferred hardlink of an input tree in one batched pass.
///
/// A link whose source has gone missing since it was resolved is made again
/// from a fresh copy of the blob; any other failure fails the tree.
async fn materialize_links(
    cas_store: &FastSlowStore,
    filesystem_store: Pin<&FilesystemStore>,
    links: Vec<PendingLink>,
    downloads: &Semaphore,
) -> Result<(), Error> {
    // A cached file can be cut on disk after it was indexed, so each source
    // is checked against its digest before it joins the tree.
    let lengths = fs::lengths_many(links.iter().map(|link| link.src.clone()).collect()).await?;
    let mut evicted = Vec::new();
    let mut whole = Vec::with_capacity(links.len());
    for (link, length) in links.iter().zip(lengths) {
        let Some(on_disk) = length.filter(|&n| n != link.digest.size_bytes()) else {
            whole.push(link);
            continue;
        };
        match &link.entry {
            Some(entry) => drop(
                filesystem_store
                    .check_copy_length(&link.digest, entry, on_disk)
                    .await,
            ),
            None => {
                filesystem_store
                    .drop_short_variant(&link.digest, on_disk)
                    .await;
            }
        }
        evicted.push(link);
    }
    let pairs = whole
        .iter()
        .map(|link| (link.src.clone(), link.dst.clone()))
        .collect();
    for (link, result) in whole.into_iter().zip(fs::hard_link_many(pairs).await?) {
        let Err(err) = result else {
            continue;
        };
        // `NotFound` is the source: this walk made the destination's parent.
        // The store evicted the blob, or deleted the variant, after it was
        // resolved. Looking for the source now would prove nothing, since a
        // neighbouring action that stages the same file builds the variant
        // again within milliseconds; the link is made again from a fetch.
        if err.code != Code::NotFound {
            return Err(hardlink_error(filesystem_store, link, err));
        }
        evicted.push(link);
    }
    if evicted.is_empty() {
        return Ok(());
    }
    // The store at its ceiling is where several inputs of one tree go at
    // once, so they are fetched back together, not one round trip each.
    let repairs: Vec<BoxFuture<'_, Result<(), Error>>> = evicted
        .into_iter()
        .map(|link| relink_and_report(cas_store, filesystem_store, link, downloads).boxed())
        .collect();
    futures::stream::iter(repairs)
        .buffer_unordered(INPUT_RELINK_CONCURRENCY)
        .try_collect::<()>()
        .await
}

async fn relink_and_report(
    cas_store: &FastSlowStore,
    filesystem_store: Pin<&FilesystemStore>,
    link: &PendingLink,
    downloads: &Semaphore,
) -> Result<(), Error> {
    let _permit = acquire_download_permit(downloads).await?;
    info!(
        digest = %link.digest,
        src_path = ?link.src,
        "Hardlink source was evicted while the input tree was staged, fetching it again"
    );
    relink_evicted_input(cas_store, filesystem_store, link)
        .await
        .map_err(|err| hardlink_error(filesystem_store, link, err))
}

/// The error a failed input hardlink surfaces as, with what an operator needs
/// to tell an evicted source from everything else.
fn hardlink_error(filesystem_store: Pin<&FilesystemStore>, link: &PendingLink, e: Error) -> Error {
    let (src_path, dest) = (&link.src, &link.dst);
    let src_metadata = std::fs::metadata(src_path);
    let dest_metadata = std::fs::metadata(dest);
    let dest_parent_metadata = dest.parent().map(Path::metadata);
    let snapshot = filesystem_store.get_eviction_snapshot();
    warn!(?e, fs_eviction_snapshot = %snapshot, ?src_path, ?src_metadata, ?dest, ?dest_metadata, ?dest_parent_metadata, "Could not make hardlink");
    if e.code == Code::NotFound {
        e.append(
            format!(
            "Could not make hardlink from {} to {}, file was likely evicted from cache.\n\
            This error often occurs when the filesystem store's max_bytes is too small for your workload.\n\
            To fix this issue:\n\
            1. Increase the 'max_bytes' value in your filesystem store configuration\n\
            2. Example: Change 'max_bytes: 10000000000' to 'max_bytes: 50000000000' (or higher)\n\
            3. The setting is typically found in your nativelink.json config under:\n\
            stores -> [your_filesystem_store] -> filesystem -> eviction_policy -> max_bytes\n\
            4. Restart NativeLink after making the change\n\n\
            If this error persists after increasing max_bytes several times, please report at:\n\
            https://github.com/TraceMachina/nativelink/issues\n\
            Include your config file and both server and client logs to help us assist you.",
            src_path.display(), dest.display()
        ))
    } else {
        e.append(format!(
            "Could not make hardlink from {} to {}",
            src_path.display(),
            dest.display()
        ))
    }
}

/// Makes one hardlink again after the batch found its source gone.
///
/// Every source of an input tree is resolved before the first link is made,
/// and a store at its ceiling can evict a blob in between: eviction renames a
/// plain blob out from under the path that was resolved, and deletes an
/// executable variant outright. The blob is still in the slow tier, so it is
/// fetched back and linked at once. A plain blob is linked inside its entry's
/// path lock, which an eviction has to take to rename it, so this link cannot
/// lose the same race again; a variant is linked straight after it is
/// resolved, which leaves a window of one call where the batch left a whole
/// tree's worth.
async fn relink_evicted_input(
    cas_store: &FastSlowStore,
    filesystem_store: Pin<&FilesystemStore>,
    link: &PendingLink,
) -> Result<(), Error> {
    if link.executable {
        fetch_and_resolve(
            link.digest,
            || cas_store.populate_fast_store(link.digest.into()),
            || async {
                let src = filesystem_store
                    .get_executable_hardlink_source(&link.digest)
                    .await
                    .err_tip(|| {
                        format!("Resolving the executable variant for {} again", link.digest)
                    })?;
                fs::hard_link(src, &link.dst).await
            },
        )
        .await?;
        record_input_relink("executable");
        return Ok(());
    }
    fetch_and_resolve(
        link.digest,
        || cas_store.populate_fast_store(link.digest.into()),
        || async {
            let file_entry = filesystem_store
                .get_file_entry_for_digest(&link.digest)
                .await
                .err_tip(|| "Resolving an evicted hardlink source again")?;
            let dst = link.dst.clone();
            file_entry
                .get_file_path_locked(|src| async move { fs::hard_link(src, dst).await })
                .await
        },
    )
    .await?;
    record_input_relink("plain");
    Ok(())
}

/// Resolves every non-executable file of an input tree to its CAS blob path.
///
/// The blob is nearly always resident, and `populate_fast_store` would take the
/// store's eviction lock only to discover that, so resolving the entry directly
/// answers the same question and yields the path. Only a genuine miss pays the
/// populate round trip.
async fn resolve_plain_files(
    cas_store: &FastSlowStore,
    filesystem_store: Pin<&FilesystemStore>,
    files: Vec<PendingFile>,
    downloads: &Semaphore,
) -> Result<Vec<PendingLink>, Error> {
    let mut tasks = Vec::with_capacity(files.len());
    for file in files {
        tasks.push(async move {
            let file_entry = if let Ok(entry) = filesystem_store
                .get_file_entry_for_digest(&file.digest)
                .await
            {
                record_input_file(&file.digest, true);
                entry
            } else {
                let _permit = acquire_download_permit(downloads).await?;
                let entry = fetch_and_resolve(
                    file.digest,
                    || cas_store.populate_fast_store(file.digest.into()),
                    || filesystem_store.get_file_entry_for_digest(&file.digest),
                )
                .await
                .err_tip(|| "During hard link")?;
                record_input_file(&file.digest, false);
                entry
            };
            // TODO: add a test for #2051: deadlock with large number of files
            let src_path = file_entry
                .get_file_path_locked(|src| async move { Ok(src) })
                .await
                .err_tip(|| format!("for digest {}", file.digest))?;
            Ok::<_, Error>(PendingLink {
                src: PathBuf::from(src_path),
                dst: PathBuf::from(file.dst),
                digest: file.digest,
                executable: false,
                entry: Some(file_entry),
            })
        });
    }
    collect_links(tasks).await
}

/// Runs the resolution tasks of one input tree, bounded, into the link batch.
async fn collect_links(
    tasks: Vec<impl Future<Output = Result<PendingLink, Error>>>,
) -> Result<Vec<PendingLink>, Error> {
    futures::stream::iter(tasks)
        .buffer_unordered(DOWNLOAD_TO_DIRECTORY_CONCURRENCY)
        .try_collect()
        .await
}

/// Resolves every executable file of an input tree to its 0o555 variant.
///
/// The shared 0o444 CAS blob cannot carry the executable bit, so each of these
/// digests hardlinks a private variant instead, and the batch checks the whole
/// tree's variants for existence in one dispatch.
///
/// A variant cannot be built from a blob that is not resident, and only this
/// caller can fetch one, so those digests are fetched and resolved here, again
/// if the store evicts the blob before the variant is built.
async fn resolve_exec_files(
    cas_store: &FastSlowStore,
    filesystem_store: Pin<&FilesystemStore>,
    files: Vec<PendingFile>,
    downloads: &Semaphore,
) -> Result<Vec<PendingLink>, Error> {
    let digests: Vec<DigestInfo> = files.iter().map(|file| file.digest).collect();
    let sources = filesystem_store
        .get_executable_hardlink_sources(&digests)
        .await;

    let mut tasks = Vec::with_capacity(files.len());
    for (file, source) in files.into_iter().zip(sources) {
        tasks.push(async move {
            let src_path = if let Ok(src_path) = source {
                record_input_file(&file.digest, true);
                src_path
            } else {
                let _permit = acquire_download_permit(downloads).await?;
                let src_path = fetch_and_resolve(
                    file.digest,
                    || cas_store.populate_fast_store(file.digest.into()),
                    || filesystem_store.get_executable_hardlink_source(&file.digest),
                )
                .await
                .err_tip(|| format!("Resolving executable variant for {}", file.digest))?;
                record_input_file(&file.digest, false);
                src_path
            };
            Ok::<_, Error>(PendingLink {
                src: PathBuf::from(src_path),
                dst: PathBuf::from(file.dst),
                digest: file.digest,
                executable: true,
                entry: None,
            })
        });
    }
    collect_links(tasks).await
}

/// Walks the input tree, reading its `Directory` protos and sorting every node
/// into one of the passes the caller then runs: directories to create, files to
/// hardlink in a batch, and the few nodes that need individual treatment.
///
/// Nothing is written to disk here, which is what lets the caller create every
/// directory before any node is materialized into one.
fn collect_download_links<'a>(
    cas_store: &'a FastSlowStore,
    digest: &'a DigestInfo,
    current_directory: &'a str,
    input_lease: Option<Arc<ActionInputLease>>,
    input_mounts: Option<Arc<InputMounts>>,
    downloads: &'a Semaphore,
) -> BoxFuture<'a, Result<CollectedTree, Error>> {
    async move {
        if let Some(input_lease) = &input_lease {
            input_lease.lease_digest(digest);
        }
        if let Some(mounts) = &input_mounts {
            let lease = input_lease
                .as_deref()
                .map(|lease| -> &dyn crate::directory_cache::DigestLease { lease });
            if mounts
                .prepare(Path::new(current_directory), *digest, lease)
                .await?
            {
                return Ok((Vec::new(), Vec::new(), Vec::new()));
            }
        }
        // The permit covers the fetch alone, never the walk below it: a
        // parent holding one while its children wait for theirs would
        // deadlock a tree deeper than the pool. A directory the fast store
        // already holds is a local read, not a fetch, and takes no permit,
        // as a resident file takes none.
        let resident = matches!(cas_store.fast_store().has(*digest).await, Ok(Some(_)));
        let permit = if resident {
            None
        } else {
            Some(acquire_download_permit(downloads).await?)
        };
        let directory = get_and_decode_digest::<ProtoDirectory>(cas_store, digest.into())
            .await
            .err_tip(|| "Converting digest to Directory")?;
        drop(permit);
        let mut futures = Vec::new();
        let mut pending_files = Vec::new();
        let mut inline_nodes = Vec::new();

        for file in directory.files {
            let digest: DigestInfo = file
                .digest
                .err_tip(|| "Expected Digest to exist in Directory::file::digest")?
                .try_into()
                .err_tip(|| "In Directory::file::digest")?;
            let dest = format!("{}/{}", current_directory, file.name);
            let is_executable = file.is_executable;
            let (mtime, custom_unix_mode) = match file.node_properties {
                Some(properties) => (properties.mtime, properties.unix_mode),
                None => (None, None),
            };
            if let Some(input_lease) = &input_lease {
                input_lease.lease_digest(&digest);
            }
            // Hot path: nothing to stamp, so the file needs nothing from the
            // walk beyond its digest. Hand it up unresolved and let the caller
            // resolve and link the whole tree in one batch.
            if mtime.is_none() && custom_unix_mode.is_none() && !is_zero_digest(digest) {
                pending_files.push(PendingFile {
                    digest,
                    dst: dest,
                    executable: is_executable,
                });
                continue;
            }
            inline_nodes.push(InlineNode::File {
                digest,
                dst: dest,
                is_executable,
                mtime: mtime
                    .map(|mtime| FileTime::from_unix_time(mtime.seconds, mtime.nanos as u32)),
                custom_unix_mode,
            });
        }

        for sub_directory in directory.directories {
            let digest: DigestInfo = sub_directory
                .digest
                .err_tip(|| "Expected Digest to exist in Directory::directories::digest")?
                .try_into()
                .err_tip(|| "In Directory::file::digest")?;
            let new_directory_path = format!("{}/{}", current_directory, sub_directory.name);
            if let Some(input_lease) = &input_lease {
                // Reserve queued child directories before their futures are
                // polled. Without this, a large parent can leave later
                // directory digests exposed to slow-tier eviction while the
                // first batch of children is being materialized.
                input_lease.lease_digest(&digest);
            }
            let input_lease = input_lease.clone();
            let input_mounts = input_mounts.clone();
            futures.push(
                async move {
                    let (mut sub_dirs, files, inline) = collect_download_links(
                        cas_store,
                        &digest,
                        &new_directory_path,
                        input_lease,
                        input_mounts,
                        downloads,
                    )
                    .await
                    .err_tip(|| format!("in download_to_directory : {new_directory_path}"))?;
                    sub_dirs.push(PathBuf::from(new_directory_path));
                    Ok::<_, Error>((sub_dirs, files, inline))
                }
                .boxed(),
            );
        }

        #[cfg(target_family = "unix")]
        for symlink_node in directory.symlinks {
            inline_nodes.push(InlineNode::Symlink {
                target: symlink_node.target,
                dst: format!("{}/{}", current_directory, symlink_node.name),
            });
        }

        // Gate concurrency: at most DOWNLOAD_TO_DIRECTORY_CONCURRENCY futures
        // polled at once for this directory level. Previously all futures were
        // pushed into an unbounded FuturesUnordered, which on macOS produced
        // thousands of parallel hardlink(2) calls fighting APFS's per-volume
        // metadata lock and regressing throughput vs serial.
        let collected: Vec<CollectedTree> = futures::stream::iter(futures)
            .buffer_unordered(DOWNLOAD_TO_DIRECTORY_CONCURRENCY)
            .try_collect()
            .await?;

        let mut dirs = Vec::new();
        for (sub_dirs, sub_files, sub_inline) in collected {
            dirs.extend(sub_dirs);
            pending_files.extend(sub_files);
            inline_nodes.extend(sub_inline);
        }
        Ok((dirs, pending_files, inline_nodes))
    }
    .boxed()
}

/// A node materialized one at a time rather than through a batch, because it
/// needs a private inode or is not a hardlink at all.
///
/// These are a tiny fraction of an input tree, and deferring them alongside the
/// batched files keeps one ordering rule for the whole walk: nothing is written
/// until every directory exists.
enum InlineNode {
    /// A zero-digest file, or one carrying metadata that must be stamped onto
    /// an inode private to this action.
    File {
        digest: DigestInfo,
        dst: String,
        is_executable: bool,
        mtime: Option<FileTime>,
        custom_unix_mode: Option<u32>,
    },
    #[cfg(target_family = "unix")]
    Symlink { target: String, dst: String },
}

/// Stamps the mode an input file asked for. `dest` must be an inode private to
/// this action: the same call on a hardlinked CAS blob would mutate the inode
/// every other action shares.
#[cfg(target_family = "unix")]
async fn stamp_unix_mode(
    dest: &str,
    is_executable: bool,
    custom_unix_mode: Option<u32>,
) -> Result<(), Error> {
    let mode = match (custom_unix_mode, is_executable) {
        (Some(mode), true) => mode | 0o111,
        (Some(mode), false) => mode,
        (None, true) => 0o555,
        (None, false) => return Ok(()),
    };
    fs::set_permissions(dest, Permissions::from_mode(mode))
        .await
        .err_tip(|| format!("Could not set unix mode in download_to_directory {dest}"))
}

/// Non-unix has no mode to stamp.
#[cfg(not(target_family = "unix"))]
async fn stamp_unix_mode(
    _dest: &str,
    _is_executable: bool,
    _custom_unix_mode: Option<u32>,
) -> Result<(), Error> {
    Ok(())
}

/// Materializes the nodes the batched passes cannot handle.
async fn materialize_inline_nodes(
    cas_store: &FastSlowStore,
    filesystem_store: Pin<&FilesystemStore>,
    nodes: Vec<InlineNode>,
    downloads: &Semaphore,
) -> Result<(), Error> {
    let mut futures = Vec::with_capacity(nodes.len());
    for node in nodes {
        futures.push(async move {
            match node {
                #[cfg(target_family = "unix")]
                InlineNode::Symlink { target, dst } => fs::symlink(&target, &dst)
                    .await
                    .err_tip(|| format!("Could not create symlink {target} -> {dst}")),
                InlineNode::File {
                    digest,
                    dst: dest,
                    is_executable,
                    mtime,
                    custom_unix_mode,
                } => {
                    {
                        let _permit = acquire_download_permit(downloads).await?;
                        cas_store.populate_fast_store(digest.into()).await?;
                    }
                    async move {
                        if is_zero_digest(digest) {
                            // Zero-digest files are never persisted by the
                            // FilesystemStore, so materialise them directly in
                            // the worker exec dir.
                            let mut file_slot = fs::create_file(&dest)
                                .await
                                .err_tip(|| format!("Could not create zero-digest file at {dest}"))?;
                            file_slot
                                .write_all(&[])
                                .await
                                .err_tip(|| format!("Could not write zero-digest file at {dest}"))?;
                        } else {
                            // Rare path: per-file metadata (a custom unix_mode or
                            // an mtime) must land on a PRIVATE inode. A
                            // chmod/utimes on a hardlink mutates the shared CAS
                            // inode for every other action that hardlinked it
                            // (the #2347 corruption class). Copy the blob into a
                            // private inode, then stamp mode/mtime onto it below.
                            fetch_and_resolve(
                                digest,
                                || cas_store.populate_fast_store(digest.into()),
                                || async {
                                    let file_entry = filesystem_store
                                        .get_file_entry_for_digest(&digest)
                                        .await
                                        .err_tip(|| "During private copy")?;
                                    let src_path = file_entry
                                        .get_file_path_locked(|src| async move { Ok(src) })
                                        .await?;
                                    let spawned_dest = dest.clone();
                                    let copied = spawn_blocking!("download_to_directory_private_copy", move || {
                                        std::fs::copy(&src_path, &spawned_dest).map_err(|e| {
                                            make_err!(
                                                Code::Internal,
                                                "Failed to copy CAS blob into a private inode at {spawned_dest}: {e:?}"
                                            )
                                        })
                                    })
                                    .await
                                    .err_tip(|| {
                                        "Failed to launch spawn_blocking private copy in download_to_directory"
                                    })??;
                                    filesystem_store
                                        .check_copy_length(&digest, &file_entry, copied)
                                        .await
                                },
                            )
                            .await?;
                        }

                        // Private-inode tail (zero-digest or private copy only):
                        // stamp the requested mode and mtime. Safe because the
                        // inode is private to this action.
                        stamp_unix_mode(&dest, is_executable, custom_unix_mode).await?;
                        if let Some(mtime) = mtime {
                            let spawned_dest = dest.clone();
                            spawn_blocking!("download_to_directory_set_mtime", move || {
                                set_file_mtime(&spawned_dest, mtime).err_tip(|| {
                                    format!("Failed to set mtime in download_to_directory {spawned_dest}")
                                })
                            })
                            .await
                            .err_tip(
                                || "Failed to launch spawn_blocking in download_to_directory",
                            )??;
                        }
                        Ok(())
                    }
                    .await
                    .map_err(|e: Error| e.append(format!("for digest {digest}")))
                }
            }
        });
    }
    futures::stream::iter(futures)
        .buffer_unordered(DOWNLOAD_TO_DIRECTORY_CONCURRENCY)
        .try_collect()
        .await
}

/// Prepares action inputs by first trying the directory cache (if available),
/// then falling back to traditional `download_to_directory`.
///
/// This provides a significant performance improvement for repeated builds
/// with the same input directories.
///
/// `work_directory` must already exist and be empty when this is called: the
/// caller pre-creates it so that, on the fallback path, `download_to_directory`
/// has a destination to write into. The directory cache, however, materializes
/// the tree with `hardlink_directory_tree` / APFS `clonefile(2)`, both of which
/// require the destination to *not* exist — so this function removes the empty
/// directory before invoking the cache and recreates it if the cache fails.
pub async fn prepare_action_inputs(
    directory_cache: &Option<Arc<crate::directory_cache::DirectoryCache>>,
    cas_store: &FastSlowStore,
    filesystem_store: Pin<&FilesystemStore>,
    digest: &DigestInfo,
    work_directory: &str,
    downloads: &Semaphore,
) -> Result<(), Error> {
    prepare_action_inputs_with_lease(
        directory_cache,
        cas_store,
        filesystem_store,
        digest,
        work_directory,
        None,
        downloads,
    )
    .await
}

async fn prepare_action_inputs_with_lease(
    directory_cache: &Option<Arc<crate::directory_cache::DirectoryCache>>,
    cas_store: &FastSlowStore,
    filesystem_store: Pin<&FilesystemStore>,
    digest: &DigestInfo,
    work_directory: &str,
    input_lease: Option<Arc<ActionInputLease>>,
    downloads: &Semaphore,
) -> Result<(), Error> {
    // Try cache first if available. Cache hits are safe while an action lease
    // is active because the directory cache pins its own materialized tree
    // across the hardlink operation. On a miss, pass the action lease into
    // cache construction so every CAS digest is reserved before it is
    // fetched/populated.
    if let Some(cache) = directory_cache {
        // `clonefile(2)` and `hardlink_directory_tree` both require the
        // destination to not exist. Remove the empty directory the caller
        // pre-created; without this the cache fails its precondition on every
        // action and silently falls back to the slow download path.
        fs::remove_dir(work_directory)
            .await
            .err_tip(|| format!("Failed to clear pre-created work directory {work_directory}"))?;
        let cache_result = if let Some(input_lease) = &input_lease {
            cache
                .get_or_create_with_lease(
                    *digest,
                    Path::new(work_directory),
                    Some(input_lease.as_ref()),
                )
                .await
        } else {
            cache
                .get_or_create(*digest, Path::new(work_directory))
                .await
        };
        match cache_result {
            Ok(cache_hit) => {
                // The materialized tree is already usable. The directory
                // cache locks each entry down with `set_readonly_recursive`,
                // which leaves directories writable (0o755) and only makes
                // files read-only (0o555). The macOS `clonefile(2)` path
                // copies those modes verbatim and the Linux hardlink walk
                // creates fresh writable directories, so every directory in
                // the materialized tree already accepts the nested output
                // files Bazel actions declare — no separate per-materialize
                // recursive chmod walk is needed here. Files stay read-only,
                // preserving the hermeticity contract and the CAS-hardlink
                // shared-inode invariant.
                trace!(
                    ?digest,
                    work_directory, cache_hit, "Successfully prepared inputs via directory cache"
                );
                return Ok(());
            }
            Err(e) => {
                warn!(
                    ?digest,
                    ?e,
                    "Directory cache failed, falling back to traditional download"
                );
                // The cache may have materialized a partial tree before
                // failing. `download_to_directory` needs an existing, empty
                // destination, so discard any partial state and recreate the
                // work directory.
                let _cleanup = fs::remove_dir_all(work_directory).await;
                fs::create_dir(work_directory)
                    .await
                    .err_tip(|| format!("Failed to recreate work directory {work_directory}"))?;
            }
        }
    }

    // Traditional path (cache disabled or failed)
    download_to_directory_with_mounts(
        cas_store,
        filesystem_store,
        digest,
        work_directory,
        input_lease,
        None,
        downloads,
    )
    .await
}

#[cfg(target_family = "windows")]
fn is_executable(_metadata: &std::fs::Metadata, full_path: &impl AsRef<Path>) -> bool {
    static EXECUTABLE_EXTENSIONS: &[&str] = &["exe", "bat", "com"];
    EXECUTABLE_EXTENSIONS
        .iter()
        .any(|ext| full_path.as_ref().extension().map_or(false, |v| v == *ext))
}

#[cfg(target_family = "unix")]
fn is_executable(metadata: &std::fs::Metadata, _full_path: &impl AsRef<Path>) -> bool {
    (metadata.mode() & 0o111) != 0
}

type DigestUploader = Arc<tokio::sync::OnceCell<()>>;

/// Runs `upload` again while it fails with a transient store error and
/// `deadline` leaves room for another attempt, pausing as an input fetch
/// does. Each call starts from a fresh source: a store that streams the
/// upload on cannot replay what it already read, so one it gave up on (a
/// CAS out of transfer budget answers `Unavailable`) is only saved by
/// starting over here; failing it would run the whole action again.
async fn retry_upload<F, Fut>(
    digest: &DigestInfo,
    deadline: Option<Instant>,
    mut upload: F,
) -> Result<(), Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let started = Instant::now();
    let mut attempt: u32 = 1;
    loop {
        let err = match upload().await {
            Err(err) if is_transient_fetch_error(&err) => err,
            result => return result,
        };
        let pause = prepare_retry_pause(attempt, digest);
        if deadline.is_some_and(|deadline| Instant::now() + pause >= deadline) {
            return Err(err
                .append(format!(
                    "Upload of {digest} failed {attempt} time(s) over {}s; the next retry would start after max_upload_timeout",
                    started.elapsed().as_secs()
                ))
                .append(STORE_UNREACHABLE_ERROR_TIP));
        }
        warn!(
            ?digest,
            attempt,
            wait_ms = pause.as_millis(),
            error = %err,
            "upload_results: upload failed, retrying"
        );
        tokio::time::sleep(pause).await;
        attempt += 1;
    }
}

/// Uploads the file at `path`, whose digest is `digest`, starting from
/// `file`. A failed attempt took the open file with it, so a retry opens
/// the file again.
async fn upload_whole_file(
    store: Pin<&dyn StoreDriver>,
    path: &Path,
    file: fs::FileSlot,
    digest: DigestInfo,
    deadline: Option<Instant>,
) -> Result<(), Error> {
    let mut file = Some(file);
    retry_upload(&digest, deadline, move || {
        let file = file.take();
        async move {
            let file = match file {
                Some(file) => file,
                None => fs::open_file(path, 0, u64::MAX)
                    .await
                    .err_tip(|| format!("Could not open file {}", path.display()))?
                    .into_inner(),
            };
            store
                .update_with_whole_file(
                    digest.into(),
                    path.into(),
                    file,
                    UploadSizeInfo::ExactSize(digest.size_bytes()),
                )
                .await
                .map(|_slot| ())
        }
    })
    .await
}

/// Uploads `data`, whose digest is `digest`, retrying as `retry_upload` does.
async fn upload_bytes(
    store: Pin<&dyn StoreDriver>,
    digest: DigestInfo,
    data: Bytes,
    deadline: Option<Instant>,
) -> Result<(), Error> {
    retry_upload(&digest, deadline, move || {
        store.update_oneshot(digest.into(), data.clone())
    })
    .await
}

/// `serialize_and_upload_message`, retrying the upload.
async fn upload_message(
    message: &impl Message,
    cas_store: Pin<&impl StoreLike>,
    hasher: DigestHasherFunc,
    deadline: Option<Instant>,
) -> Result<DigestInfo, Error> {
    let mut buffer = BytesMut::with_capacity(message.encoded_len());
    let digest = message_to_digest(message, &mut buffer, &mut hasher.hasher())
        .err_tip(|| "In upload_message")?;
    upload_bytes(
        cas_store.as_store_driver_pin(),
        digest,
        buffer.freeze(),
        deadline,
    )
    .await
    .err_tip(|| "In upload_message")?;
    Ok(digest)
}

async fn upload_file(
    cas_store: Pin<&impl StoreLike>,
    full_path: impl AsRef<Path> + Debug + Send + Sync,
    hasher: DigestHasherFunc,
    metadata: std::fs::Metadata,
    digest_uploaders: Arc<Mutex<HashMap<DigestInfo, DigestUploader>>>,
    uploads: Uploads,
) -> Result<FileInfo, Error> {
    let file_size = metadata.len();
    uploads.backlog.add(file_size);
    // Held from the open to the end of the upload: this is the bound on
    // files open at once for the worker.
    let _permits = uploads.acquire().await?;
    let is_executable = is_executable(&metadata, &full_path);
    let file = fs::open_file(&full_path, 0, u64::MAX)
        .await
        .err_tip(|| format!("Could not open file {full_path:?}"))?;

    let (digest, mut file) = hasher
        .hasher()
        .digest_for_file(&full_path, file.into_inner(), Some(file_size))
        .await
        .err_tip(|| format!("Failed to hash file in digest_for_file failed for {full_path:?}"))?;

    let digest_uploader = match digest_uploaders.lock().entry(digest) {
        std::collections::hash_map::Entry::Occupied(occupied_entry) => occupied_entry.get().clone(),
        std::collections::hash_map::Entry::Vacant(vacant_entry) => vacant_entry
            .insert(Arc::new(tokio::sync::OnceCell::new()))
            .clone(),
    };

    // Only upload a file with a given hash once.  The file may exist multiple
    // times in the output with different names.
    digest_uploader
        .get_or_try_init(async || {
            // Only upload if the digest doesn't already exist, this should be
            // a much cheaper operation than an upload.
            let cas_store = cas_store.as_store_driver_pin();
            let store_key: nativelink_util::store_trait::StoreKey<'_> = digest.into();
            let has_start = std::time::Instant::now();
            // A copy of another length is missing too, so this upload
            // replaces it.
            if cas_store
                .has(store_key.borrow())
                .await
                .is_ok_and(|size| blob_presence(&digest, size).is_some())
            {
                trace!(
                    ?digest,
                    has_elapsed_ms = has_start.elapsed().as_millis(),
                    "upload_file: digest already exists in CAS, skipping upload",
                );
                return Ok(());
            }
            trace!(
                ?digest,
                has_elapsed_ms = has_start.elapsed().as_millis(),
                file_size = digest.size_bytes(),
                "upload_file: digest not in CAS, starting upload",
            );

            file.rewind().await.err_tip(|| "Could not rewind file")?;

            // Note: For unknown reasons we appear to be hitting:
            // https://github.com/rust-lang/rust/issues/92096
            // or a similar issue if we try to use the non-store driver function, so we
            // are using the store driver function here.
            let file_upload_start = std::time::Instant::now();
            let upload_result = upload_whole_file(
                cas_store,
                full_path.as_ref(),
                file,
                digest,
                uploads.deadline,
            )
            .await;
            trace!(
                ?digest,
                upload_elapsed_ms = file_upload_start.elapsed().as_millis(),
                success = upload_result.is_ok(),
                "upload_file: update_with_whole_file completed",
            );

            match upload_result {
                Ok(()) => Ok(()),
                Err(err) => {
                    // Output uploads run concurrently and may overlap (e.g. a file is listed
                    // both as an output file and inside an output directory). When another
                    // upload has already moved the file into CAS, this update can fail with
                    // NotFound even though the digest is now present. Per the RE spec, missing
                    // outputs should be ignored, so treat this as success if the digest exists.
                    if err.code == Code::NotFound
                        && cas_store
                            .has(store_key.borrow())
                            .await
                            .is_ok_and(|size| blob_presence(&digest, size).is_some())
                    {
                        Ok(())
                    } else {
                        Err(err)
                    }
                }
            }
        })
        .await
        .err_tip(|| format!("for {full_path:?}"))?;
    uploads.backlog.uploaded(file_size);

    let name = full_path
        .as_ref()
        .file_name()
        .err_tip(|| format!("Expected file_name to exist on {full_path:?}"))?
        .to_str()
        .err_tip(|| {
            make_err!(
                Code::Internal,
                "Could not convert {:?} to string",
                full_path
            )
        })?
        .to_string();

    Ok(FileInfo {
        name_or_path: NameOrPath::Name(name),
        digest,
        is_executable,
    })
}

async fn upload_symlink(
    full_path: impl AsRef<Path> + Debug + Send + Sync,
    full_work_directory_path: impl AsRef<Path> + Send + Sync,
) -> Result<SymlinkInfo, Error> {
    let full_target_path = with_open_directories(
        full_path.as_ref(),
        full_work_directory_path.as_ref(),
        || fs::read_link(full_path.as_ref()),
    )
    .await
    .err_tip(|| format!("Could not get read_link path of {full_path:?}"))?;

    // Detect if our symlink is inside our work directory, if it is find the
    // relative path otherwise use the absolute path.
    let target = if full_target_path.starts_with(full_work_directory_path.as_ref()) {
        let full_target_path = RelativePath::from_path(&full_target_path)
            .map_err(|v| make_err!(Code::Internal, "Could not convert {} to RelativePath", v))?;
        RelativePath::from_path(full_work_directory_path.as_ref())
            .map_err(|v| make_err!(Code::Internal, "Could not convert {} to RelativePath", v))?
            .relative(full_target_path)
            .normalize()
            .into_string()
    } else {
        full_target_path
            .to_str()
            .err_tip(|| {
                make_err!(
                    Code::Internal,
                    "Could not convert '{:?}' to string",
                    full_target_path
                )
            })?
            .to_string()
    };

    let name = full_path
        .as_ref()
        .file_name()
        .err_tip(|| format!("Expected file_name to exist on {full_path:?}"))?
        .to_str()
        .err_tip(|| {
            make_err!(
                Code::Internal,
                "Could not convert {:?} to string",
                full_path
            )
        })?
        .to_string();

    Ok(SymlinkInfo {
        name_or_path: NameOrPath::Name(name),
        target,
    })
}

#[cfg(target_family = "unix")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirOpenOutcome {
    /// Path is a real directory and now has owner read/search (`u+rx`).
    Ready,
    /// Path is missing or not a real directory (file or symlink).
    NotDirectory,
    /// Path is a real directory lacking `u+rx`, and `chmod` failed.
    Failed,
}

/// Grants the owner `rwx` on `dir_path` if it is a real directory lacking
/// owner read or search (`u+rx`).
#[cfg(target_family = "unix")]
fn open_directory(dir_path: &Path) -> DirOpenOutcome {
    let Ok(metadata) = std::fs::symlink_metadata(dir_path) else {
        return DirOpenOutcome::NotDirectory;
    };
    if !metadata.is_dir() {
        return DirOpenOutcome::NotDirectory;
    }
    let mode = metadata.permissions().mode();
    if mode & 0o500 != 0o500 {
        let new_mode = mode | 0o700;
        if let Err(err) = std::fs::set_permissions(dir_path, Permissions::from_mode(new_mode)) {
            debug!(
                path = %dir_path.display(),
                ?err,
                "Failed to grant owner rwx on non-searchable output directory"
            );
            return DirOpenOutcome::Failed;
        }
        debug!(
            path = %dir_path.display(),
            old_mode = format_args!("{:o}", mode & 0o7777),
            new_mode = format_args!("{:o}", new_mode & 0o7777),
            "Granted owner rwx on non-searchable output directory before upload"
        );
    }
    DirOpenOutcome::Ready
}

/// Grants the owner `rwx` on `work_directory` and every directory from
/// `work_directory` down to `path` that the owner cannot both list and search.
///
/// Each component is checked with `symlink_metadata` before descending: the
/// walk ends at the first component that is missing or is not a real
/// directory, avoiding symlinks and files (which may be hardlinks shared with
/// the CAS). Returns whether every directory above `path` was reached, which
/// is when repeating a denied access to `path` can succeed.
#[cfg(target_family = "unix")]
fn open_directories(path: &Path, work_directory: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(work_directory) else {
        return false;
    };
    if open_directory(work_directory) != DirOpenOutcome::Ready {
        return false;
    }
    let mut current = work_directory.to_path_buf();
    let mut components = relative
        .components()
        .filter(|component| *component != std::path::Component::CurDir)
        .peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return false;
        };
        current.push(name);
        match open_directory(&current) {
            DirOpenOutcome::Ready => {}
            DirOpenOutcome::Failed => return false,
            DirOpenOutcome::NotDirectory => return components.peek().is_none(),
        }
    }
    true
}

/// Resolves a relative symlink `target` from `link_path` lexically inside
/// `work_directory`, returning `None` if it escapes `work_directory`.
#[cfg(target_family = "unix")]
fn resolve_relative_within_work_directory(
    link_path: &Path,
    target: &Path,
    work_directory: &Path,
) -> Option<PathBuf> {
    let parent = link_path.parent()?;
    let relative_parent = parent.strip_prefix(work_directory).ok()?;
    let mut parts = Vec::new();
    for component in relative_parent.components().chain(target.components()) {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(name) => parts.push(name),
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    let mut resolved = work_directory.to_path_buf();
    for part in parts {
        resolved.push(part);
    }
    Some(resolved)
}

/// Runs [`open_directories`] on the blocking pool without acquiring an
/// `OPEN_FILE_SEMAPHORE` permit. `open_directories` only calls `lstat` and
/// `chmod` (never opening an FD), and callers such as `upload_directory`
/// may already hold a semaphore permit for an open `ReadDir`.
#[cfg(target_family = "unix")]
async fn try_open_directories(path: &Path, work_directory: &Path) -> bool {
    let (path, work_directory) = (path.to_path_buf(), work_directory.to_path_buf());
    spawn_blocking!("open_directories", move || {
        open_directories(&path, &work_directory)
    })
    .await
    .unwrap_or(false)
}

/// Runs `access` on `path`, and once more when it was denied and the
/// directories leading to `path` could be opened.
///
/// An archive may record a directory without its search bit, and an action
/// that extracts it leaves a tree its own user cannot traverse. Only the
/// denied access is repeated, never the walk above it, so a file an earlier
/// access already moved into the CAS is not listed a second time.
#[cfg(target_family = "unix")]
async fn with_open_directories<T, Fut>(
    path: &Path,
    work_directory: &Path,
    access: impl Fn() -> Fut,
) -> Result<T, Error>
where
    Fut: Future<Output = Result<T, Error>>,
{
    let result = access().await;
    if !matches!(&result, Err(err) if err.code == Code::PermissionDenied) {
        return result;
    }
    if try_open_directories(path, work_directory).await {
        return access().await;
    }
    result
}

#[cfg(not(target_family = "unix"))]
async fn with_open_directories<T, Fut>(
    _path: &Path,
    _work_directory: &Path,
    access: impl Fn() -> Fut,
) -> Result<T, Error>
where
    Fut: Future<Output = Result<T, Error>>,
{
    access().await
}

fn upload_directory<'a, P: AsRef<Path> + Debug + Send + Sync + Clone + 'a>(
    cas_store: Pin<&'a impl StoreLike>,
    full_dir_path: P,
    full_work_directory: &'a str,
    hasher: DigestHasherFunc,
    digest_uploaders: Arc<Mutex<HashMap<DigestInfo, DigestUploader>>>,
    uploads: Uploads,
) -> BoxFuture<'a, Result<(Directory, VecDeque<ProtoDirectory>), Error>> {
    Box::pin(async move {
        let mut file_futures = Vec::new();
        let mut dir_futures = Vec::new();
        let mut symlink_futures = Vec::new();
        {
            let (_permit, dir_handle) = with_open_directories(
                full_dir_path.as_ref(),
                Path::new(full_work_directory),
                || fs::read_dir(&full_dir_path),
            )
            .await
            .err_tip(|| format!("Error reading dir for reading {full_dir_path:?}"))?
            .into_inner();
            let mut dir_stream = ReadDirStream::new(dir_handle);
            // Note: Try very hard to not leave file descriptors open. Try to keep them as short
            // lived as possible. This is why we iterate the directory and then build a bunch of
            // futures with all the work we are wanting to do then execute it. It allows us to
            // close the directory iterator file descriptor, then open the child files/folders.
            while let Some(entry_result) = dir_stream.next().await {
                let entry = entry_result.err_tip(|| "Error while iterating directory")?;
                let full_path = full_dir_path.as_ref().join(entry.path());
                let file_type =
                    with_open_directories(&full_path, Path::new(full_work_directory), || {
                        entry.file_type().map_err(Error::from)
                    })
                    .await
                    .err_tip(|| format!("Error running file_type() on {entry:?}"))?;
                if file_type.is_dir() {
                    let full_dir_path = full_dir_path.clone();
                    let deadline = uploads.deadline;
                    dir_futures.push(
                        upload_directory(
                            cas_store,
                            full_path.clone(),
                            full_work_directory,
                            hasher,
                            digest_uploaders.clone(),
                            uploads.clone(),
                        )
                        .and_then(move |(dir, all_dirs)| async move {
                            let directory_name = full_path
                                .file_name()
                                .err_tip(|| {
                                    format!("Expected file_name to exist on {full_dir_path:?}")
                                })?
                                .to_str()
                                .err_tip(|| {
                                    make_err!(
                                        Code::Internal,
                                        "Could not convert {:?} to string",
                                        full_dir_path
                                    )
                                })?
                                .to_string();

                            let digest = upload_message(&dir, cas_store, hasher, deadline)
                                .await
                                .err_tip(|| format!("for {}", full_path.display()))?;

                            Result::<(DirectoryNode, VecDeque<Directory>), Error>::Ok((
                                DirectoryNode {
                                    name: directory_name,
                                    digest: Some(digest.into()),
                                },
                                all_dirs,
                            ))
                        })
                        .boxed(),
                    );
                } else if file_type.is_file() {
                    let digest_uploaders = digest_uploaders.clone();
                    let uploads = uploads.clone();
                    file_futures.push(async move {
                        let metadata = with_open_directories(
                            &full_path,
                            Path::new(full_work_directory),
                            || fs::metadata(&full_path),
                        )
                        .await
                        .err_tip(|| format!("Could not open file {}", full_path.display()))?;
                        upload_file(
                            cas_store,
                            &full_path,
                            hasher,
                            metadata,
                            digest_uploaders,
                            uploads,
                        )
                        .map_ok(TryInto::try_into)
                        .await?
                    });
                } else if file_type.is_symlink() {
                    symlink_futures.push(
                        upload_symlink(full_path, &full_work_directory)
                            .map(|symlink| symlink?.try_into()),
                    );
                }
            }
        }

        // The stream bound keeps the fan-out in check at each level; the
        // files open at once are bounded by `uploads`, which every level
        // shares, since per-level bounds would multiply.
        let dir_entries = futures::stream::iter(dir_futures)
            .buffer_unordered(UPLOAD_CONCURRENCY)
            .try_collect::<Vec<(DirectoryNode, VecDeque<Directory>)>>()
            .await?;
        let (mut file_nodes, mut symlinks) = try_join(
            futures::stream::iter(file_futures)
                .buffer_unordered(UPLOAD_CONCURRENCY)
                .try_collect::<Vec<FileNode>>(),
            futures::stream::iter(symlink_futures)
                .buffer_unordered(UPLOAD_CONCURRENCY)
                .try_collect::<Vec<SymlinkNode>>(),
        )
        .await?;

        let mut directory_nodes = Vec::with_capacity(dir_entries.len());
        // For efficiency we use a deque because it allows cheap concat of Vecs.
        // We make the assumption here that when performance is important it is because
        // our directory is quite large. This allows us to cheaply merge large amounts of
        // directories into one VecDeque. Then after we are done we need to collapse it
        // down into a single Vec.
        let mut all_child_directories = VecDeque::with_capacity(dir_entries.len());
        for (directory_node, mut recursive_child_directories) in dir_entries {
            directory_nodes.push(directory_node);
            all_child_directories.append(&mut recursive_child_directories);
        }

        file_nodes.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        directory_nodes.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        symlinks.sort_unstable_by(|a, b| a.name.cmp(&b.name));

        let directory = Directory {
            files: file_nodes,
            directories: directory_nodes,
            symlinks,
            node_properties: None, // We don't support file properties.
        };
        all_child_directories.push_back(directory.clone());

        Ok((directory, all_child_directories))
    })
}

async fn process_side_channel_file(
    side_channel_file: Cow<'_, OsStr>,
    args: &[&OsStr],
    timeout: Duration,
) -> Result<SideChannelReport, Error> {
    let mut json_contents = String::new();
    {
        // Note: Scoping `file_slot` allows the file_slot semaphore to be released faster.
        let mut file_slot = match fs::open_file(side_channel_file, 0, u64::MAX).await {
            Ok(file_slot) => file_slot,
            Err(e) => {
                if e.code != Code::NotFound {
                    return Err(e).err_tip(|| "Error opening side channel file");
                }
                // Note: If file does not exist, it's ok. Users are not required to create this file.
                return Ok(SideChannelReport::default());
            }
        };
        file_slot
            .read_to_string(&mut json_contents)
            .await
            .err_tip(|| "Error reading side channel file")?;
    }

    let side_channel_info: SideChannelInfo = serde_json5::from_str(&json_contents)
        .map_err(Error::from)
        .err_tip(|| "Could not convert contents of side channel file (json) to SideChannelInfo")?;
    let error = side_channel_info.failure.map(|failure| match failure {
        SideChannelFailureReason::Timeout => {
            let join_args = args.join(OsStr::new(" "));
            let command = join_args.to_string_lossy();
            warn!(%command, timeout=timeout.as_secs_f32(), "Side channel timeout for command");
            Error::new(
                Code::DeadlineExceeded,
                format!(
                    "Command '{}' timed out after {} seconds",
                    command,
                    timeout.as_secs_f32()
                ),
            )
        }
    });
    Ok(SideChannelReport {
        error,
        peak_gpu_memory_kb: side_channel_info.peak_gpu_memory_kb.unwrap_or(0),
    })
}

async fn do_cleanup(
    running_actions_manager: &Arc<RunningActionsManagerImpl>,
    operation_id: &OperationId,
    action_directory: &str,
) -> Result<(), Error> {
    // Mark this operation as being cleaned up. The other holders of the
    // mark are the orphan sweep and a retry's stale-directory removal, both
    // brief; waiting on them is what keeps this cleanup from being skipped,
    // which would leave the action's entries and reservations in place for
    // good.
    let _cleaning_guard = running_actions_manager
        .take_cleanup_mark(operation_id.clone())
        .await;

    let capture = running_actions_manager
        .buck2_captures
        .lock()
        .remove(operation_id);
    if let Some(capture) = capture
        && let Err(err) = capture.finish().await
    {
        // Capture completeness is independent of the execution result.
        warn!(%operation_id, ?err, "Buck2 archive finalization was partial");
    }

    // Debug-only hack to not cleanup workers when we need to debug something
    if !env::var("NATIVELINK_DONT_CLEANUP")
        .unwrap_or_default()
        .is_empty()
    {
        info!("Skip because env var");
        return Ok(());
    }

    debug!(%action_directory, "Worker cleaning up");
    // Note: We need to be careful to keep trying to cleanup even if one of the steps fails.
    // A fetch or an upload ended by a kill or a timeout can leave a blocking
    // copy or a stamp finishing inside the tree for a moment; the removal is
    // retried through that instead of failing on the first try.
    let remove_deadline = Instant::now() + running_actions_manager.max_cleanup_wait;
    let remove_dir_result = loop {
        match fs::remove_dir_all(action_directory).await {
            Ok(()) => break Ok(()),
            Err(err) if Instant::now() < remove_deadline => {
                debug!(%operation_id, ?err, "Removing the working directory again");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(err) => {
                break Err(err)
                    .err_tip(|| format!("Could not remove working directory {action_directory}"));
            }
        }
    };

    if let Err(err) = running_actions_manager.cleanup_action(operation_id) {
        error!(%operation_id, ?err, "Error cleaning up action");
        Result::<(), Error>::Err(err).merge(remove_dir_result)
    } else if let Err(err) = remove_dir_result {
        error!(%operation_id, ?err, "Error removing working directory");
        Err(err)
    } else {
        Ok(())
    }
}

pub trait RunningAction: Sync + Send + Sized + Unpin + 'static {
    /// Returns the action id of the action.
    fn get_operation_id(&self) -> &OperationId;

    /// Anything that needs to execute before the actions is actually executed should happen here.
    fn prepare_action(self: Arc<Self>) -> impl Future<Output = Result<Arc<Self>, Error>> + Send;

    /// Actually perform the execution of the action.
    fn execute(self: Arc<Self>) -> impl Future<Output = Result<Arc<Self>, Error>> + Send;

    /// Any uploading, processing or analyzing of the results should happen here.
    fn upload_results(self: Arc<Self>) -> impl Future<Output = Result<Arc<Self>, Error>> + Send;

    /// Cleanup any residual files, handles or other junk resulting from running the action.
    fn cleanup(self: Arc<Self>) -> impl Future<Output = Result<Arc<Self>, Error>> + Send;

    /// Returns the final result. As a general rule this action should be thought of as
    /// a consumption of `self`, meaning once a return happens here the lifetime of `Self`
    /// is over and any action performed on it after this call is undefined behavior.
    fn get_finished_result(
        self: Arc<Self>,
    ) -> impl Future<Output = Result<ActionResult, Error>> + Send;

    /// Returns worker-observed resource usage captured while this action ran.
    fn resource_usage(&self) -> Option<ActionResourceUsage>;

    /// Whether the action set `do_not_cache`, in which case its result must
    /// not be written to the Action Cache.
    fn do_not_cache(&self) -> bool;

    /// Returns the work directory of the action.
    fn get_work_directory(&self) -> &String;

    /// Whether every process the action started had ended when `execute`
    /// returned, as its own cgroup leaf emptying shows.
    fn processes_ended(&self) -> bool {
        false
    }
}

/// How much of an action's stdout or stderr stays in memory when no cap is
/// configured; the rest spills to disk. An action that prints gigabytes
/// would otherwise grow the worker by that much.
pub const DEFAULT_MAX_CAPTURED_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

/// What an action wrote to stdout or stderr: in memory when small, on disk
/// past `max_captured_output_bytes`, with the head kept for the log.
#[derive(Debug)]
pub enum CapturedOutput {
    Memory(Bytes),
    Spilled {
        path: PathBuf,
        len: u64,
        head: Bytes,
    },
}

impl CapturedOutput {
    const fn len(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            Self::Spilled { len, .. } => *len,
        }
    }

    /// The first bytes, for a log line; all of them when in memory.
    fn head(&self) -> &[u8] {
        match self {
            Self::Memory(bytes) => bytes,
            Self::Spilled { head, .. } => head,
        }
    }
}

/// The first `limit` bytes of captured output as text for a log line. The
/// cut is by bytes, so one through a multibyte character becomes U+FFFD
/// rather than a panic.
pub fn log_excerpt(bytes: &[u8], limit: usize) -> Cow<'_, str> {
    String::from_utf8_lossy(&bytes[..min(bytes.len(), limit)])
}

impl From<Bytes> for CapturedOutput {
    fn from(bytes: Bytes) -> Self {
        Self::Memory(bytes)
    }
}

/// Reads a child's stream to the end, or until `stop` says to keep what
/// has been read: an action can leave a process behind that holds the
/// pipe open after the action itself has exited, and its output must not
/// wait on that. Up to `cap` bytes stay in memory; the moment the buffer
/// passes the cap, everything so far and everything after goes to
/// `spill_path`, and the buffer is cut back to the cap as the head.
pub async fn capture_output<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    cap: u64,
    spill_path: PathBuf,
    what: &str,
    mut stop: watch::Receiver<bool>,
) -> Result<CapturedOutput, Error> {
    // `None` when told to stop; a closed sender counts as that too.
    async fn read_or_stop<R: tokio::io::AsyncRead + Unpin>(
        reader: &mut R,
        buf: &mut BytesMut,
        stop: &mut watch::Receiver<bool>,
        what: &str,
    ) -> Result<Option<usize>, Error> {
        if *stop.borrow() {
            return Ok(None);
        }
        tokio::select! {
            // Data already in the pipe is read before a stop is honoured.
            biased;
            read = reader.read_buf(buf) => read
                .map(Some)
                .err_tip(|| format!("Error reading {what} stream")),
            _ = stop.changed() => Ok(None),
        }
    }
    let mut buf = BytesMut::new();
    // A raw handle, outside the open-file budget on purpose: the spill
    // lives as long as the child's stream, an fd the budget never covered,
    // and a permit held for a whole noisy action would starve the store
    // paths the budget exists for.
    let mut spill: Option<(tokio::fs::File, u64)> = None;
    loop {
        if let Some((file, len)) = spill.as_mut() {
            let mut chunk = BytesMut::with_capacity(64 * 1024);
            let Some(sz) = read_or_stop(&mut reader, &mut chunk, &mut stop, what).await? else {
                break;
            };
            if sz == 0 {
                break;
            }
            file.write_all(&chunk)
                .await
                .err_tip(|| format!("Error spilling {what} to {}", spill_path.display()))?;
            *len += sz as u64;
            continue;
        }
        let Some(sz) = read_or_stop(&mut reader, &mut buf, &mut stop, what).await? else {
            break;
        };
        if sz == 0 {
            break;
        }
        if cap > 0 && buf.len() as u64 > cap {
            let mut file = tokio::fs::File::create(&spill_path)
                .await
                .err_tip(|| format!("Error creating {what} spill file {}", spill_path.display()))?;
            file.write_all(&buf)
                .await
                .err_tip(|| format!("Error spilling {what} to {}", spill_path.display()))?;
            let len = buf.len() as u64;
            buf.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
            spill = Some((file, len));
        }
    }
    match spill {
        None => Ok(CapturedOutput::Memory(buf.freeze())),
        Some((mut file, len)) => {
            file.flush()
                .await
                .err_tip(|| format!("Error flushing {what} spill file"))?;
            drop(file);
            Ok(CapturedOutput::Spilled {
                path: spill_path,
                len,
                head: buf.freeze(),
            })
        }
    }
}

/// Uploads captured output to the CAS, from memory or from its spill file.
async fn upload_captured_output(
    cas_store: Pin<&FastSlowStore>,
    output: CapturedOutput,
    hasher: DigestHasherFunc,
    what: &str,
    deadline: Option<Instant>,
) -> Result<DigestInfo, Error> {
    match output {
        CapturedOutput::Memory(data) => {
            let digest = compute_buf_digest(&data, &mut hasher.hasher());
            upload_bytes(cas_store.as_store_driver_pin(), digest, data, deadline)
                .await
                .err_tip(|| format!("Uploading {what}"))?;
            Ok(digest)
        }
        CapturedOutput::Spilled { path, len, .. } => {
            let file = fs::open_file(&path, 0, u64::MAX)
                .await
                .err_tip(|| format!("Could not open {what} spill file {}", path.display()))?;
            let (digest, file) = hasher
                .hasher()
                .digest_for_file(&path, file.into_inner(), Some(len))
                .await
                .err_tip(|| format!("Failed to hash {what} spill file {}", path.display()))?;
            upload_whole_file(
                cas_store.as_store_driver_pin(),
                &path,
                file,
                digest,
                deadline,
            )
            .await
            .err_tip(|| format!("Uploading {what} from {}", path.display()))?;
            Ok(digest)
        }
    }
}

#[derive(Debug)]
struct RunningActionImplExecutionResult {
    stdout: CapturedOutput,
    stderr: CapturedOutput,
    exit_code: i32,
    resource_usage: Option<ActionResourceUsage>,
}

#[derive(Debug)]
struct RunningActionImplState {
    command_proto: Option<ProtoCommand>,
    // TODO(palfrey) Kill is not implemented yet, but is instrumented.
    // However, it is used if the worker disconnects to destroy current jobs.
    kill_channel_tx: Option<oneshot::Sender<()>>,
    kill_channel_rx: Option<oneshot::Receiver<()>>,
    execution_result: Option<RunningActionImplExecutionResult>,
    action_result: Option<ActionResult>,
    resource_usage: Option<ActionResourceUsage>,
    /// Input bytes of the fetch attempt that succeeded, and the cached part.
    input_bytes: (u64, u64),
    execution_metadata: ExecutionMetadata,
    // If there was an internal error, this will be set.
    // This should NOT be set if everything was fine, but the process had a
    // non-zero exit code. Instead this should be used for internal errors
    // that prevented the action from running, upload failures, timeouts, exc...
    // but we have (or could have) the action results (like stderr/stdout).
    error: Option<Error>,
    input_mounts: Option<Arc<InputMounts>>,
}

#[derive(Debug)]
pub struct RunningActionImpl {
    operation_id: OperationId,
    action_directory: String,
    work_directory: String,
    action_info: ActionInfo,
    /// The Action's `do_not_cache`. Kept here rather than on `ActionInfo`,
    /// which is serialized into the scheduler databases.
    do_not_cache: bool,
    /// `Some` when the manager leases active inputs, as a worker's always
    /// does; `None` leaves eviction untouched.
    input_lease: Option<Arc<ActionInputLease>>,
    timeout: Duration,
    running_actions_manager: Arc<RunningActionsManagerImpl>,
    /// Set on a kill; every phase that can wait watches it, so a kill ends
    /// a fetch or an upload as surely as it ends the command.
    kill_token: watch::Sender<bool>,
    state: Mutex<RunningActionImplState>,
    has_manager_entry: AtomicBool,
    did_cleanup: AtomicBool,
    /// The sampler's latest memory figure and the pressure monitor's kill
    /// request; see [`ActionMemoryWatch`].
    memory_watch: Arc<ActionMemoryWatch>,
    /// What the walks of the action's directory found.
    disk: Arc<crate::disk::ActionDisk>,
    /// Its outputs still to upload.
    upload_backlog: Arc<UploadBacklog>,
    /// Its cgroup leaf emptied when its command ended: every process it
    /// started is gone.
    processes_ended: AtomicBool,
}

impl RunningActionImpl {
    /// The most this action has been seen to have written, in KiB.
    pub fn disk_written_peak_kb(&self) -> u64 {
        self.disk.written_peak_kb()
    }

    /// How many walks of its directory have reported.
    pub fn disk_walks(&self) -> u64 {
        self.disk.walks()
    }

    /// Asks the action's sampler to end it for disk pressure, as the disk
    /// account does; takes effect on the sampler's next pass.
    pub fn request_disk_pressure_kill(&self) {
        self.disk.request_kill();
    }

    /// The memory the sampler last saw this action hold, 0 before a sample.
    pub fn last_memory_kb(&self) -> u64 {
        self.memory_watch.last_memory_kb()
    }

    /// Asks the action's sampler to end it for worker memory pressure,
    /// naming the `full avg10` percent that chose it (never 0). Takes
    /// effect on the sampler's next pass; a second request changes nothing.
    pub fn request_memory_pressure_kill(&self, full_avg10_percent: u64) {
        self.memory_watch
            .kill_requested_percent
            .store(full_avg10_percent.max(1), Ordering::Relaxed);
    }

    pub fn new(
        execution_metadata: ExecutionMetadata,
        operation_id: OperationId,
        action_directory: String,
        action_info: ActionInfo,
        do_not_cache: bool,
        timeout: Duration,
        running_actions_manager: Arc<RunningActionsManagerImpl>,
    ) -> Self {
        let work_directory = format!("{}/{}", action_directory, "work");
        let input_lease = running_actions_manager.active_input_leases.then(|| {
            ActionInputLease::new(
                running_actions_manager.cas_store.as_ref(),
                action_info.command_digest,
                action_info.input_root_digest,
            )
        });
        let (kill_channel_tx, kill_channel_rx) = oneshot::channel();
        let (kill_token, _) = watch::channel(false);
        Self {
            kill_token,
            operation_id,
            action_directory,
            work_directory,
            action_info,
            do_not_cache,
            input_lease,
            timeout,
            state: Mutex::new(RunningActionImplState {
                command_proto: None,
                kill_channel_rx: Some(kill_channel_rx),
                kill_channel_tx: Some(kill_channel_tx),
                execution_result: None,
                action_result: None,
                resource_usage: None,
                input_bytes: (0, 0),
                execution_metadata,
                error: None,
                input_mounts: None,
            }),
            // Set to true only after the action is inserted into the manager.
            // The constructor can fail the operation-id uniqueness check
            // immediately after this object is created.
            has_manager_entry: AtomicBool::new(false),
            // Only needs to be cleaned up after a prepare_action call, set there.
            did_cleanup: AtomicBool::new(true),
            memory_watch: Arc::new(ActionMemoryWatch::default()),
            disk: Arc::new(crate::disk::ActionDisk::default()),
            upload_backlog: Arc::new(UploadBacklog {
                left: AtomicU64::new(0),
                metrics: running_actions_manager.metrics.clone(),
            }),
            processes_ended: AtomicBool::new(false),
            running_actions_manager,
        }
    }

    #[allow(
        clippy::missing_const_for_fn,
        reason = "False positive on stable, but not on nightly"
    )]
    fn metrics(&self) -> &Arc<Metrics> {
        &self.running_actions_manager.metrics
    }

    /// Prepares any actions needed to execute this action. This action will do the following:
    ///
    /// * Download any files needed to execute the action
    /// * Build a folder with all files needed to execute the action.
    ///
    /// This function will aggressively download and spawn potentially thousands of futures. It is
    /// up to the stores to rate limit if needed.
    /// Fetches the Command and the input tree into the work directory,
    /// again after a transient store failure while `deadline` (none:
    /// unbounded) leaves room for another attempt. A worker that already
    /// holds part of the tree in its fast store finishes the job here rather
    /// than handing the action back for another worker to fetch everything
    /// against the same struggling store. The two fetches are retried
    /// together: a Command read that fails during the same storm would
    /// otherwise fail the action while the inputs were still being retried.
    /// A `prefetched_command`, read earlier to choose the read-only input
    /// mounts, is used instead of reading the Command again.
    async fn fetch_with_retry(
        &self,
        filesystem_store: Pin<&FilesystemStore>,
        deadline: Option<Instant>,
        prefetched_command: Option<ProtoCommand>,
    ) -> Result<ProtoCommand, Error> {
        let started = Instant::now();
        let mut attempt: u32 = 1;
        let mut retries = PrepareRetries::new(record_prepare_outcome);
        // Bytes earlier attempts fetched from the CAS. The next attempt finds
        // them in the local store, so they are taken back off its cached part.
        let mut fetched_earlier: u64 = 0;
        loop {
            let command_fut = async {
                match &prefetched_command {
                    Some(command) => Ok(command.clone()),
                    None => self.fetch_command().await,
                }
            };
            let stats = Arc::new(InputFetchStats::default());
            let inputs_fut = INPUT_FETCH_STATS.scope(
                stats.clone(),
                self.metrics()
                    .download_to_directory
                    .wrap(self.download_inputs(filesystem_store)),
            );
            let result = try_join(command_fut, inputs_fut).await;
            let (total, cached) = stats.bytes();
            let err = match result {
                Ok((command, ())) => {
                    self.state.lock().input_bytes = (total, cached.saturating_sub(fetched_earlier));
                    if attempt > 1 {
                        info!(
                            operation_id = %self.operation_id,
                            attempt,
                            elapsed_s = started.elapsed().as_secs(),
                            "prepare_action: input fetch recovered"
                        );
                    }
                    retries.settle("recovered");
                    return Ok(command);
                }
                Err(err) if is_transient_fetch_error(&err) => err,
                Err(err) => {
                    retries.settle("failed");
                    return Err(err);
                }
            };
            fetched_earlier = fetched_earlier.saturating_add(total - cached);
            let pause = prepare_retry_pause(attempt, &self.action_info.input_root_digest);
            if deadline.is_some_and(|deadline| Instant::now() + pause >= deadline) {
                retries.settle("exhausted");
                return Err(err
                    .append(format!(
                        "Input fetch of operation {} failed {attempt} time(s) over {}s; the next retry would start after max_download_timeout",
                        self.operation_id,
                        started.elapsed().as_secs()
                    ))
                    .append(STORE_UNREACHABLE_ERROR_TIP));
            }
            warn!(
                operation_id = %self.operation_id,
                attempt,
                wait_ms = pause.as_millis(),
                error = %err,
                "prepare_action: input fetch failed, retrying"
            );
            retries.retried();
            // Start the next attempt from an empty directory: the
            // directories and links of the partial tree would otherwise
            // fail it with AlreadyExists.
            if let Err(err) = self.clear_work_directory().await {
                retries.settle("failed");
                return Err(err);
            }
            tokio::time::sleep(pause).await;
            attempt += 1;
        }
    }

    /// Empties the work directory between two fetch attempts.
    async fn clear_work_directory(&self) -> Result<(), Error> {
        if let Err(remove_err) = fs::remove_dir_all(&self.work_directory).await
            && remove_err.code != Code::NotFound
        {
            return Err(remove_err.append(format!(
                "Failed to clear work directory {} before fetching the inputs again",
                self.work_directory
            )));
        }
        fs::create_dir(&self.work_directory)
            .await
            .err_tip(|| format!("Error recreating work directory {}", self.work_directory))
    }

    /// Fetches and decodes the action's Command.
    async fn fetch_command(&self) -> Result<ProtoCommand, Error> {
        self.metrics()
            .get_proto_command_from_store
            .wrap(async {
                get_and_decode_digest::<ProtoCommand>(
                    self.running_actions_manager.cas_store.as_ref(),
                    self.action_info.command_digest.into(),
                )
                .await
                .err_tip(|| "Converting command_digest to Command")
            })
            .await
    }

    /// Chooses the read-only input mounts for this action and keeps them in
    /// its state, where their cache pins are held through cleanup. Whether
    /// mounts apply depends on the Command's output paths, so with mounts
    /// configured the Command is read here and returned for the fetch to
    /// reuse; without them nothing is read, and the Command and inputs are
    /// fetched concurrently. A failure here only means ordinary input setup:
    /// the fetch that follows reads the Command and inputs with its retries.
    async fn select_input_mounts(&self) -> Option<ProtoCommand> {
        let manager = &self.running_actions_manager;
        #[cfg(target_os = "linux")]
        let mount_paths = &manager.readonly_input_mounts;
        #[cfg(not(target_os = "linux"))]
        let mount_paths: &[String] = &[];
        if mount_paths.is_empty() {
            return None;
        }
        let command = if action_supports_persistent_workers(&self.action_info).is_none() {
            match self.fetch_command().await {
                Ok(command) => Some(command),
                Err(error) => {
                    warn!(
                        ?error,
                        "Reading the Command to choose input mounts failed; using ordinary input setup"
                    );
                    None
                }
            }
        } else {
            None
        };
        let mut input_mounts = match (&command, &manager.directory_cache) {
            (Some(command), Some(cache)) => InputMounts::for_command(
                cache.clone(),
                mount_paths,
                Path::new(&self.work_directory),
                command,
            ),
            _ => None,
        };
        if input_mounts.is_some() {
            match crate::input_mounts::has_mountable_inputs(
                &manager.cas_store,
                self.action_info.input_root_digest,
                mount_paths,
                self.input_lease
                    .as_deref()
                    .map(|lease| -> &dyn crate::directory_cache::DigestLease { lease }),
            )
            .await
            {
                Ok(true) => {}
                Ok(false) => input_mounts = None,
                Err(error) => {
                    warn!(
                        ?error,
                        "Checking for mountable inputs failed; using ordinary input setup"
                    );
                    input_mounts = None;
                }
            }
        }
        if input_mounts.is_none() {
            INPUT_MOUNT_METRICS.fallbacks.add(1, &[]);
        }
        self.state.lock().input_mounts.clone_from(&input_mounts);
        command
    }

    /// Materializes the input tree into the work directory: through the
    /// read-only input mounts chosen for this action, which leave a mount
    /// point for each selected subtree, or else through the directory cache
    /// when one is configured. If preparing the mounts fails, they are
    /// dropped and the tree is downloaded without them; later attempts of
    /// the fetch then take the ordinary path.
    async fn download_inputs(&self, filesystem_store: Pin<&FilesystemStore>) -> Result<(), Error> {
        let manager = &self.running_actions_manager;
        let downloads = &manager.input_downloads;
        let input_mounts = self.state.lock().input_mounts.clone();
        if input_mounts.is_none() {
            return prepare_action_inputs_with_lease(
                &manager.directory_cache,
                &manager.cas_store,
                filesystem_store,
                &self.action_info.input_root_digest,
                &self.work_directory,
                self.input_lease.clone(),
                downloads,
            )
            .await;
        }
        let result = download_to_directory_with_mounts(
            &manager.cas_store,
            filesystem_store,
            &self.action_info.input_root_digest,
            &self.work_directory,
            self.input_lease.clone(),
            input_mounts,
            downloads,
        )
        .await;
        if let Err(error) = result {
            INPUT_MOUNT_METRICS.prepare_failures.add(1, &[]);
            INPUT_MOUNT_METRICS.fallbacks.add(1, &[]);
            warn!(
                ?error,
                "Input mount preparation failed; retrying without mounts"
            );
            // No child has started. Discard partial inputs before
            // releasing pins and retrying the ordinary download once.
            fs::remove_dir_all(&self.work_directory).await?;
            self.state.lock().input_mounts.take();
            fs::create_dir(&self.work_directory).await?;
            download_to_directory_with_mounts(
                &manager.cas_store,
                filesystem_store,
                &self.action_info.input_root_digest,
                &self.work_directory,
                self.input_lease.clone(),
                None,
                downloads,
            )
            .await?;
        }
        Ok(())
    }

    async fn inner_prepare_action(
        self: Arc<Self>,
        download_deadline: Option<Instant>,
    ) -> Result<Arc<Self>, Error> {
        // Before anything lands on disk: an action that reserved more than
        // the room is refused as backpressure, not run into ENOSPC halfway
        // through its inputs. The room is what is free after what the
        // actions already admitted may still write: four 4 GiB actions
        // dispatched in one second all see the same 10 GiB, so the disk
        // alone would admit them all. The action is in the account until
        // its cleanup.
        //
        // An action that runs alone is admitted whatever it reserved:
        // waiting frees nothing here, and the scheduler does not count a
        // refusal, so it would be offered and refused for ever. Its own
        // disk kill or the store's limit decides instead.
        let alone = {
            let running = self.running_actions_manager.running_actions.lock();
            running.iter().all(|(operation_id, action)| {
                *operation_id == self.operation_id || action.strong_count() == 0
            })
        };
        if let Some(configured) = self
            .running_actions_manager
            .execution_configuration
            .resource_enforcement
            .as_ref()
            .and_then(|enforcement| enforcement.disk_property_name.as_deref())
        {
            let disk = &self.running_actions_manager.disk;
            // The scheduler's property when it vetoes on disk, so the two
            // read the same reservation; then, and only then, the floor.
            let scheduler_property = disk.scheduler_property();
            let floor = scheduler_property.is_some();
            let property = scheduler_property.as_deref().unwrap_or(configured);
            let reserved_kb = self
                .action_info
                .platform_properties
                .get(property)
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            // `statvfs` can wait on a busy volume.
            let stat = {
                let (probe, root) = (disk.probe(), disk.root().to_string());
                crate::blocking::off_runtime("disk_guard", move || probe.stat(&root))
                    .await
                    .ok()
                    .flatten()
            };
            let mut admitted = disk.admit(
                &self.operation_id,
                reserved_kb,
                alone,
                stat,
                floor,
                self.disk.clone(),
            );
            // The ledger has room and the volume does not, yet: the caches
            // may be holding it. Shrink them once, wait for the space to come
            // back, and decide again on a fresh reading.
            if let Err(refusal) = &admitted
                && refusal.figures.action_room_kb.is_none_or(|action_room_kb| {
                    action_room_kb.saturating_sub(refusal.held.held_kb) >= reserved_kb
                })
            {
                let needed_kb = if refusal.floor {
                    crate::disk::DISK_FLOOR_KB
                } else {
                    refusal.reserved_kb
                }
                .saturating_sub(refusal.room_kb);
                let wait = download_deadline.map_or(crate::disk::DELETE_WAIT, |deadline| {
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(crate::disk::DELETE_WAIT)
                });
                disk.make_room(needed_kb, wait).await;
                let (probe, root) = (disk.probe(), disk.root().to_string());
                let stat = crate::blocking::off_runtime("disk_guard", move || probe.stat(&root))
                    .await
                    .ok()
                    .flatten();
                admitted = disk.admit(
                    &self.operation_id,
                    reserved_kb,
                    alone,
                    stat,
                    floor,
                    self.disk.clone(),
                );
            }
            if let Err(refusal) = admitted {
                self.metrics().disk_guard_refusals.inc();
                return Err(make_err!(
                    Code::ResourceExhausted,
                    "{refusal} under {} ({property}): reserved by the actions already admitted or kept back",
                    self.running_actions_manager.root_action_directory
                ));
            }
        }
        {
            let mut state = self.state.lock();
            state.execution_metadata.input_fetch_start_timestamp =
                (self.running_actions_manager.callbacks.now_fn)();
        }
        let command = {
            let filesystem_store_pin =
                Pin::new(self.running_actions_manager.filesystem_store.as_ref());
            let prefetched_command = self.select_input_mounts().await;
            fs::create_dir(&self.work_directory)
                .await
                .err_tip(|| format!("Error creating work directory {}", self.work_directory))?;
            // Now the work directory has been created, we have to clean up.
            self.did_cleanup.store(false, Ordering::Release);
            // Fetch and decode the Command and download the input tree into
            // the work directory, retried together after a store failure.
            self.fetch_with_retry(filesystem_store_pin, download_deadline, prefetched_command)
                .await
                .map_err(tag_missing_input)?
        };
        {
            // Create all directories needed for our output paths. This is required by the bazel spec.
            let prepare_output_directories = |output_file| {
                let full_output_path = if command.working_directory.is_empty() {
                    format!("{}/{}", self.work_directory, output_file)
                } else {
                    format!(
                        "{}/{}/{}",
                        self.work_directory, command.working_directory, output_file
                    )
                };
                async move {
                    let full_parent_path = Path::new(&full_output_path)
                        .parent()
                        .err_tip(|| format!("Parent path for {full_output_path} has no parent"))?;
                    fs::create_dir_all(full_parent_path).await.err_tip(|| {
                        format!(
                            "Error creating output directory {} (file)",
                            full_parent_path.display()
                        )
                    })?;
                    Result::<(), Error>::Ok(())
                }
            };
            self.metrics()
                .prepare_output_files
                .wrap(try_join_all(
                    command.output_files.iter().map(prepare_output_directories),
                ))
                .await?;
            self.metrics()
                .prepare_output_paths
                .wrap(try_join_all(
                    command.output_paths.iter().map(prepare_output_directories),
                ))
                .await?;
        }
        debug!(?command, "Worker received command");
        {
            let mut state = self.state.lock();
            state.command_proto = Some(command);
            state.execution_metadata.input_fetch_completed_timestamp =
                (self.running_actions_manager.callbacks.now_fn)();
        }
        Ok(self)
    }

    /// The program to run. One named with a path is resolved against the
    /// action's work directory; resolving walks the filesystem, so it runs
    /// on the blocking pool, and no lock is held while it does.
    pub async fn canonicalise_path(
        self: &Arc<Self>,
        arg: &OsStr,
        working_directory: &String,
    ) -> Result<PathBuf, Error> {
        #[cfg(target_os = "linux")]
        {
            let mounts = self.state.lock().input_mounts.clone();
            if let Some(mounts) = mounts {
                let (working_directory, arg) = (working_directory.clone(), arg.to_owned());
                let in_mount = crate::blocking::off_runtime("resolve_mounted_program", move || {
                    mounts.executable_path(&working_directory, &arg)
                })
                .await??;
                if let Some(path) = in_mount {
                    return Ok(path);
                }
            }
        }
        // If the program contains a slash, we treat it as a path and resolve it relative to the work directory.
        if Path::new(arg).components().count() <= 1 {
            return Ok(PathBuf::from(arg));
        }
        let path = PathBuf::from(&self.work_directory)
            .join(working_directory)
            .join(arg);
        crate::blocking::off_runtime("resolve_program", move || {
            crate::blocking::enter();
            if cfg!(target_os = "windows") {
                // Workaround for https://github.com/rust-lang/rust/issues/42869 using a windows-specific crate
                dunce::canonicalize(path)
            } else {
                path.canonicalize()
            }
        })
        .await?
        .err_tip(|| {
            format!(
                "Could not canonicalize path for command root {}.",
                arg.to_string_lossy()
            )
        })
    }

    /// The environment an action's process starts with: the worker's
    /// `additional_environment`, then the action's own variables on top,
    /// and on Windows the `SystemRoot` and `PATH` defaults without which
    /// nothing runs. With `per_action` the sources that belong to one
    /// action (its timeout, a side channel file, its directory) are in and
    /// the side channel file is reported through it; without it they are
    /// left out, for a pooled process that serves many actions.
    fn action_environment(
        &self,
        command_proto: &ProtoCommand,
        requested_timeout: Duration,
        mut per_action: Option<&mut Option<Cow<'_, OsStr>>>,
    ) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        if let Some(additional_environment) = &self
            .running_actions_manager
            .execution_configuration
            .additional_environment
        {
            for (name, source) in additional_environment {
                let value = match source {
                    EnvironmentSource::Property(property) => self
                        .action_info
                        .platform_properties
                        .get(property)
                        .cloned()
                        .unwrap_or_default(),
                    EnvironmentSource::Value(value) => value.clone(),
                    EnvironmentSource::FromEnvironment => env::var(name).unwrap_or_default(),
                    EnvironmentSource::TimeoutMillis => {
                        if per_action.is_none() {
                            continue;
                        }
                        requested_timeout.as_millis().to_string()
                    }
                    EnvironmentSource::SideChannelFile => {
                        let Some(side_channel_file) = per_action.as_mut() else {
                            continue;
                        };
                        let file = format!("{}/{}", self.action_directory, Uuid::new_v4().simple());
                        **side_channel_file = Some(Cow::Owned(file.clone().into()));
                        file
                    }
                    EnvironmentSource::ActionDirectory => {
                        if per_action.is_none() {
                            continue;
                        }
                        self.action_directory.clone()
                    }
                };
                env.insert(name.clone(), value);
            }
        }
        for variable in &command_proto.environment_variables {
            env.insert(variable.name.clone(), variable.value.clone());
        }
        // If SystemRoot is not set on windows we set it to default. Failing
        // to do this causes all commands to fail.
        #[cfg(target_family = "windows")]
        {
            if !env.keys().any(|name| name.to_uppercase() == "SYSTEMROOT") {
                env.insert("SystemRoot".to_string(), "C:\\Windows".to_string());
            }
            if !env.keys().any(|name| name.to_uppercase() == "PATH") {
                env.insert("PATH".to_string(), "C:\\Windows\\System32".to_string());
            }
        }
        env
    }

    /// What the scheduler's kill leaves behind for a pooled action, whether
    /// it came while waiting for a worker process or while one served it.
    fn record_persistent_worker_kill(&self, command_proto: ProtoCommand, command: &str) {
        let mut state = self.state.lock();
        state.error = Error::merge_option(
            state.error.take(),
            Some(Error::new(
                Code::Cancelled,
                format!("Persistent worker command '{command}' was killed by scheduler"),
            )),
        );
        state.command_proto = Some(command_proto);
        state.execution_result = Some(RunningActionImplExecutionResult {
            stdout: Bytes::new().into(),
            stderr: Bytes::new().into(),
            exit_code: EXIT_CODE_FOR_SIGNAL,
            resource_usage: None,
        });
        state.execution_metadata.execution_completed_timestamp =
            (self.running_actions_manager.callbacks.now_fn)();
    }

    async fn inner_execute(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        let (command_proto, mut kill_channel_rx) = {
            let mut state = self.state.lock();
            state.execution_metadata.execution_start_timestamp =
                (self.running_actions_manager.callbacks.now_fn)();
            (
                state
                    .command_proto
                    .take()
                    .err_tip(|| "Expected state to have command_proto in execute()")?,
                state
                    .kill_channel_rx
                    .take()
                    .err_tip(|| "Expected state to have kill_channel_rx in execute()")?
                    // This is important as we may be killed at any point.
                    .fuse(),
            )
        };
        if command_proto.arguments.is_empty() {
            return Err(make_input_err!("No arguments provided in Command proto"));
        }
        let args: Vec<&OsStr> = if let Some(entrypoint) = &self
            .running_actions_manager
            .execution_configuration
            .entrypoint
        {
            core::iter::once(entrypoint.as_ref())
                .chain(command_proto.arguments.iter().map(AsRef::as_ref))
                .collect()
        } else {
            command_proto.arguments.iter().map(AsRef::as_ref).collect()
        };
        let command_directory = if command_proto.working_directory.is_empty() {
            self.work_directory.clone()
        } else {
            format!(
                "{}/{}",
                self.work_directory, command_proto.working_directory
            )
        };
        // TODO(palfrey): This should probably be in debug, but currently
        //                    that's too busy and we often rely on this to
        //                    figure out toolchain misconfiguration issues.
        //                    De-bloat the `debug` level by using the `trace`
        //                    level more effectively and adjust this.
        info!(?args, %command_directory, "Executing command");

        let program = self
            .canonicalise_path(args[0], &command_proto.working_directory)
            .await
            .err_tip(|| format!("Canonicalisation failure. Command={args:#?}"))?;
        let requested_timeout = if self.action_info.timeout.is_zero() {
            self.running_actions_manager.max_action_timeout
        } else {
            self.action_info.timeout
        };
        if self
            .running_actions_manager
            .execution_configuration
            .persistent_workers
            .enabled
            && let Some(wire_format_result) = action_supports_persistent_workers(&self.action_info)
        {
            match wire_format_result {
                Ok(wire_format) => {
                    let command_argv = os_args_to_strings(&args)?;
                    // What a one-shot action gets, but for the sources that
                    // belong to one action: a process that serves many
                    // cannot carry a timeout, a side channel file or an
                    // action directory.
                    let env = self.action_environment(&command_proto, requested_timeout, None);
                    let key = WorkerKey::from_argv(&command_argv, wire_format)?
                        .with_env(env.into_iter().collect());
                    let request = WorkRequest {
                        arguments: persistent_worker_request_arguments(&command_argv),
                        inputs: Vec::<PersistentWorkerInput>::new(),
                        request_id: 0,
                        cancel: false,
                        verbosity: 0,
                        sandbox_dir: command_directory.clone(),
                    };
                    let worker_cwd =
                        PathBuf::from(&self.running_actions_manager.root_action_directory);

                    // The wait for a process is bounded by the action's own
                    // timeout as well as the pool's, and raced against the
                    // kill: a cancelled action must not hold a slot, and a
                    // short action cannot wait longer than it may run.
                    let acquire_started = Instant::now();
                    let acquire_bound = self
                        .running_actions_manager
                        .persistent_worker_pool
                        .acquire_timeout()
                        .min(self.timeout);
                    let acquired = {
                        let acquire_fut = self
                            .running_actions_manager
                            .persistent_worker_pool
                            .acquire(key.clone(), &program, &worker_cwd);
                        tokio::pin!(acquire_fut);
                        tokio::select! {
                            result = &mut acquire_fut => Some(result),
                            _ = &mut kill_channel_rx => None,
                            () = tokio::time::sleep(acquire_bound) => Some(Err(make_err!(
                                Code::DeadlineExceeded,
                                "No persistent worker came back within the action's remaining time ({acquire_bound:?})"
                            ))),
                        }
                    };
                    let Some(acquired) = acquired else {
                        let command = args.join(OsStr::new(" ")).to_string_lossy().into_owned();
                        self.record_persistent_worker_kill(command_proto, &command);
                        return Ok(self);
                    };
                    match acquired {
                        Ok(mut lease) => {
                            self.metrics().persistent_worker_dispatches.inc();
                            let timer = self.metrics().child_process.begin_timer();
                            let execution_started = Instant::now();
                            // What the pooled process and its children use
                            // while they serve this request. The process is
                            // shared, so nothing here is enforced against
                            // the action's reservation; it is measured so
                            // the sizing loop learns what the tool needs.
                            // CPU is what the process spent from here on;
                            // peak memory is the whole process, which holds
                            // what earlier requests left in it.
                            let sampler = lease.worker().pid().map(|pgid| {
                                start_action_resource_usage_sampler(
                                    pgid,
                                    Ceilings {
                                        memory_limit_kb: None,
                                        disk_limit_kb: None,
                                        over_limit_tx: None,
                                        // A detached watch: the process
                                        // outlives this action and serves
                                        // others, so it is never a pressure
                                        // kill's victim.
                                        watch: Arc::new(ActionMemoryWatch::default()),
                                    },
                                    // Its outcome is classified against no limit.
                                    None,
                                    None,
                                    self.running_actions_manager.process_table.clone(),
                                )
                            });
                            let dispatch_result = {
                                let remaining =
                                    self.timeout.saturating_sub(acquire_started.elapsed());
                                let dispatch_fut =
                                    lease.worker().dispatch_with_timeout(&request, remaining);
                                tokio::pin!(dispatch_fut);
                                tokio::select! {
                                    result = &mut dispatch_fut => Some(result),
                                    _ = &mut kill_channel_rx => None,
                                }
                            };
                            let sampled_usage = match sampler {
                                Some(sampler) => finish_action_resource_usage_sampler(sampler)
                                    .await
                                    .unwrap_or_default(),
                                None => SampledResourceUsage::default(),
                            };
                            let response = match dispatch_result {
                                Some(Ok(response)) => {
                                    lease.release(true).await;
                                    response
                                }
                                Some(Err(err)) => {
                                    lease.release(false).await;
                                    return Err(err).err_tip(|| {
                                        format!("Dispatching action to persistent worker {key:?}")
                                    });
                                }
                                None => {
                                    drop(timer);
                                    lease.release(false).await;
                                    let command =
                                        args.join(OsStr::new(" ")).to_string_lossy().into_owned();
                                    self.record_persistent_worker_kill(command_proto, &command);
                                    return Ok(self);
                                }
                            };
                            timer.measure();

                            if response.exit_code == 0 {
                                self.metrics().child_process_success_error_code.inc();
                            } else {
                                self.metrics().child_process_failure_error_code.inc();
                            }
                            info!(?args, ?key, "Persistent worker command complete");
                            let (memory_property, disk_property) = self
                                .running_actions_manager
                                .execution_configuration
                                .resource_enforcement
                                .as_ref()
                                .map_or((None, None), |e| {
                                    (
                                        e.memory.as_ref().map(|m| m.property_name.as_str()),
                                        e.disk_property_name.as_deref(),
                                    )
                                });
                            let (outcome, enforced) =
                                classify_outcome(None, None, sampled_usage.last_memory_kb, None);
                            let fetched_input = self.state.lock().input_bytes;
                            let resource_usage = Some(ActionResourceUsage {
                                peak_memory_kb: sampled_usage.peak_memory_kb,
                                cpu_time_ms: sampled_usage.cpu_time_ms,
                                sampled: sampled_usage.peak_memory_kb > 0
                                    || sampled_usage.cpu_time_ms > 0,
                                operation_id: String::new(),
                                worker_id: String::new(),
                                wall_time_ms: u64::try_from(
                                    execution_started.elapsed().as_millis(),
                                )
                                .unwrap_or(u64::MAX),
                                peak_disk_kb: 0,
                                outcome: outcome.into(),
                                enforced,
                                reserved: reservation_of(
                                    &self.action_info.platform_properties,
                                    memory_property,
                                    disk_property,
                                ),
                                input_bytes: fetched_input.0,
                                input_cached_bytes: fetched_input.1,
                                ..Default::default()
                            });
                            {
                                let mut state = self.state.lock();
                                state.command_proto = Some(command_proto);
                                state.execution_result = Some(RunningActionImplExecutionResult {
                                    stdout: Bytes::new().into(),
                                    stderr: Bytes::from(response.output).into(),
                                    exit_code: response.exit_code,
                                    resource_usage,
                                });
                                state.execution_metadata.execution_completed_timestamp =
                                    (self.running_actions_manager.callbacks.now_fn)();
                            }
                            return Ok(self);
                        }
                        Err(err) => {
                            self.metrics().persistent_worker_fallbacks.inc();
                            info!(
                                ?err,
                                ?key,
                                "Falling back to one-shot execution; persistent worker unavailable"
                            );
                        }
                    }
                }
                Err(err) => {
                    self.metrics().persistent_worker_fallbacks.inc();
                    info!(
                        ?err,
                        "Falling back to one-shot execution; unsupported persistent worker protocol"
                    );
                }
            }
        }

        let mut command_builder = process::Command::new(program);
        #[cfg(target_family = "unix")]
        command_builder.arg0(args[0]);
        command_builder
            .args(&args[1..])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(command_directory.clone())
            .env_clear();

        if self
            .running_actions_manager
            .execution_configuration
            .set_tmpdir
        {
            // One tmp per action, removed with the action directory, so two
            // actions writing the same name under $TMPDIR no longer collide.
            // Code that hardcodes /tmp still does.
            let tmp_directory = format!("{}/tmp", self.action_directory);
            fs::create_dir_all(&tmp_directory)
                .await
                .err_tip(|| format!("Creating {tmp_directory} for TMPDIR"))?;
            command_builder.env("TMPDIR", &tmp_directory);
        }

        let mut maybe_side_channel_file: Option<Cow<'_, OsStr>> = None;
        for (name, value) in self.action_environment(
            &command_proto,
            requested_timeout,
            Some(&mut maybe_side_channel_file),
        ) {
            command_builder.env(name, value);
        }

        // The reservation the scheduler placed this action by, if the
        // worker is asked to hold it to that number.
        let memory_reservation = self
            .running_actions_manager
            .execution_configuration
            .resource_enforcement
            .as_ref()
            .and_then(|enforcement| {
                let memory = enforcement.memory.as_ref()?;
                let reserved_kb = self
                    .action_info
                    .platform_properties
                    .get(&memory.property_name)?
                    .parse::<u64>()
                    .ok()?;
                (reserved_kb > 0).then(|| (reserved_kb, memory.limit_kb(reserved_kb)))
            });

        // The join runs before the namespace hook below: hooks run in the
        // order added, and the action's namespaces are entered from its leaf.
        #[cfg(target_os = "linux")]
        let leaf_join = match self
            .running_actions_manager
            .execution_configuration
            .cgroup_leaves
            .clone()
        {
            Some(pool) => {
                let taker = pool.clone();
                // The kernel kills at once where the sampler did: at twice
                // the line two samples over it kill at.
                let leaf_limit_kb =
                    memory_reservation.map(|(_, limit_kb)| limit_kb.saturating_mul(2));
                match crate::blocking::off_runtime("cgroup_leaf_take", move || {
                    let (leaf, start) = taker.take(leaf_limit_kb)?;
                    let dying = taker.dying();
                    match crate::cgroup_leaf::open_join(&leaf) {
                        Ok(fd) => Ok((leaf, start, fd, dying)),
                        Err(err) => {
                            taker.give_back(leaf);
                            Err(err)
                        }
                    }
                })
                .await
                {
                    Ok(Ok((leaf, start, fd, dying))) => {
                        if let Some(dying) = dying {
                            self.metrics()
                                .cgroup_dying_leaves
                                .store(dying, Ordering::Relaxed);
                        }
                        let raw = std::os::fd::AsRawFd::as_raw_fd(&fd);
                        // SAFETY: the hook is two writes and an open, each
                        // async-signal-safe; `fd` outlives the spawn below.
                        unsafe {
                            command_builder.pre_exec(move || {
                                crate::cgroup_leaf::join_in_child(raw);
                                Ok(())
                            });
                        }
                        Some((crate::cgroup_leaf::LeafLease::new(pool, leaf, start), fd))
                    }
                    failed => {
                        warn!(
                            ?failed,
                            "No cgroup leaf for this action; sampling its processes"
                        );
                        self.metrics().cgroup_leaf_fallbacks.inc();
                        None
                    }
                }
            }
            None => None,
        };

        #[cfg(target_os = "linux")]
        let cgroup_namespace = leaf_join.is_some();
        // Sandboxing of the command if we are running on Linux, this resolves issues where
        // children can spawn children and also provides better reproducibility.
        #[cfg(target_os = "linux")]
        {
            let use_namespaces = self.running_actions_manager.use_namespaces;

            if !matches!(use_namespaces, UseNamespaces::No) {
                let (mount, isolate_tmp) = match use_namespaces {
                    UseNamespaces::YesAndMount { isolate_tmp } => (true, isolate_tmp),
                    UseNamespaces::No | UseNamespaces::Yes => (false, false),
                };
                let root_action_directory = std::ffi::CString::new(
                    self.running_actions_manager.root_action_directory.clone(),
                )
                .err_tip(|| "In RunningActionImpl::inner_execute()")?;
                let action_directory = std::ffi::CString::new(self.action_directory.clone())
                    .err_tip(|| "In RunningActionImpl::inner_execute()")?;
                // The action's private /tmp is its own tmp directory, the
                // same one TMPDIR points at, bound over /tmp in the child.
                let tmp_directory = if isolate_tmp {
                    let tmp_directory = format!("{}/tmp", self.action_directory);
                    fs::create_dir_all(&tmp_directory)
                        .await
                        .err_tip(|| format!("Creating {tmp_directory} for the private /tmp"))?;
                    Some(
                        std::ffi::CString::new(tmp_directory)
                            .err_tip(|| "In RunningActionImpl::inner_execute()")?,
                    )
                } else {
                    None
                };

                let input_mounts = self.state.lock().input_mounts.clone();
                let bind_mounts = input_mounts
                    .as_ref()
                    .map(|mounts| mounts.bind_mounts())
                    .transpose()?
                    .unwrap_or_default();
                // SAFETY: This function is specifically designed to operate in a async-signal-safe
                // environment.
                unsafe {
                    command_builder.pre_exec(move || {
                        crate::namespace_utils::configure_namespace_with_input_mounts(
                            mount,
                            tmp_directory.as_deref(),
                            &root_action_directory,
                            &action_directory,
                            &bind_mounts,
                            cgroup_namespace,
                        )
                    });
                }
            }
        }
        // Run the action as its own process-group leader (pgid == child
        // pid) on every unix. The resource-usage sampler attributes memory
        // by process group, and the kill at exit ends the group, so this
        // keeps the whole action together, including processes reparented
        // to the worker when an intermediate shell exits, and never
        // conflates it with the worker's own group.
        #[cfg(target_family = "unix")]
        command_builder.process_group(0);

        // The disk reservation, held to only with `disk: soft`. Measuring
        // walks the whole action directory, inputs included, so it is paid
        // only for an action that reserved disk or under `disk: soft`.
        let disk_enforcement = self
            .running_actions_manager
            .execution_configuration
            .resource_enforcement
            .as_ref()
            .and_then(|enforcement| {
                let property = enforcement.disk_property_name.as_deref()?;
                let reserved_kb = self
                    .action_info
                    .platform_properties
                    .get(property)
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(0);
                let limit_kb = (enforcement.disk_soft && reserved_kb > 0).then(|| {
                    reserved_kb.saturating_mul(100 + enforcement.disk_headroom_percent) / 100
                });
                (reserved_kb > 0
                    || enforcement.disk_soft
                    || self.running_actions_manager.disk.walks_every_action())
                .then_some((reserved_kb, limit_kb))
            });
        // The stamp the disk walk compares file times against, taken just
        // before the fork. Both block, so each runs on the blocking pool.
        let disk_walk = match disk_enforcement {
            Some(_) => {
                let directory = PathBuf::from(&self.action_directory);
                let stamped = directory.clone();
                let since =
                    crate::blocking::off_runtime("disk_stamp", move || directory_stamp(&stamped))
                        .await
                        .and_then(|stamp| stamp)
                        .unwrap_or_else(|err| {
                            warn!(?err, "Timing the disk walk by the wall clock instead");
                            SystemTime::now()
                        });
                Some(DiskWalk {
                    directory,
                    since,
                    walker: Arc::new(self.running_actions_manager.walk_pool.walker()),
                    record: self.disk.clone(),
                })
            }
            None => None,
        };
        let spawned = crate::blocking::off_runtime("action_spawn", move || {
            crate::blocking::enter();
            command_builder.spawn()
        })
        .await?;
        let mut child_process =
            spawned.err_tip(|| format!("Could not execute command {args:?}"))?;
        #[cfg(target_os = "linux")]
        if let (Some((lease, fd)), Some(pid)) = (leaf_join, child_process.id()) {
            drop(fd);
            let leaf = lease.path().to_path_buf();
            let joined = crate::blocking::off_runtime("cgroup_leaf_check", move || {
                crate::cgroup_leaf::is_in(pid, &leaf)
            })
            .await
            .unwrap_or(false);
            if joined {
                *self.memory_watch.leaf.lock() = Some(lease);
            } else {
                warn!(
                    pid,
                    "The action did not join its cgroup leaf; sampling its processes"
                );
                self.metrics().cgroup_leaf_fallbacks.inc();
                // A misread would end the action with the leaf.
                lease.detach();
            }
        }
        // Ours until the wait below collects it; the reaper leaves it alone.
        let _owned_child = crate::reaper::OwnedChild::new(child_process.id());
        let stdout_reader = child_process
            .stdout
            .take()
            .err_tip(|| "Expected stdout to exist on command this should never happen")?;
        let stderr_reader = child_process
            .stderr
            .take()
            .err_tip(|| "Expected stderr to exist on command this should never happen")?;

        #[cfg(target_os = "linux")]
        // Wrap the child process to send SIGTERM rather than SIGKILL if namespaced to
        // prevent zombie processes.
        let child_process = crate::namespace_utils::MaybeNamespacedChild::new(
            !matches!(
                self.running_actions_manager.use_namespaces,
                UseNamespaces::No,
            ),
            child_process,
        );

        self.memory_watch.reserved_memory_kb.store(
            memory_reservation.map_or(0, |(reserved_kb, _)| reserved_kb),
            Ordering::Relaxed,
        );
        let (over_limit_tx, over_limit_rx) = oneshot::channel::<OverLimit>();
        // Holds the sender when no ceiling is enforced, so the receiver
        // below stays pending instead of resolving closed.
        let mut over_limit_keepalive = Some(over_limit_tx);
        // What a SIGKILL nobody here sent is judged against; the sampler
        // keeps its figure exact near it.
        let oom_limit_kb = memory_reservation
            .map(|(_, limit_kb)| limit_kb)
            .or(self.running_actions_manager.pod_memory_limit_kb);
        let mut maybe_resource_usage_sampler = child_process.id().map(|pgid| {
            let memory_limit_kb = memory_reservation.map(|(_, limit_kb)| limit_kb);
            let disk_limit_kb = disk_enforcement.and_then(|(_, limit_kb)| limit_kb);
            let pressure_kill_armed = self
                .running_actions_manager
                .execution_configuration
                .resource_enforcement
                .as_ref()
                .is_some_and(|enforcement| enforcement.pressure_kill.is_some());
            // Under a limit every action is walked and may be chosen for a
            // disk pressure kill.
            let disk_pressure_armed = self.running_actions_manager.disk.walks_every_action();
            let over_limit_tx = (memory_limit_kb.is_some()
                || disk_limit_kb.is_some()
                || pressure_kill_armed
                || disk_pressure_armed)
                .then(|| over_limit_keepalive.take())
                .flatten();
            start_action_resource_usage_sampler(
                pgid,
                Ceilings {
                    memory_limit_kb,
                    disk_limit_kb,
                    over_limit_tx,
                    watch: self.memory_watch.clone(),
                },
                oom_limit_kb,
                disk_walk,
                self.running_actions_manager.process_table.clone(),
            )
        });
        let mut over_limit_fut = over_limit_rx.fuse();

        // The group to end when the action's own process has exited; taken
        // before the guard owns the child.
        #[cfg(target_family = "unix")]
        let action_pgid = child_process.id();
        let mut child_process_guard = guard(child_process, |mut child_process| {
            let result: Result<Option<std::process::ExitStatus>, std::io::Error> =
                child_process.try_wait();
            match result {
                Ok(res) if res.is_some() => {
                    // The child already exited, probably a timeout or kill operation
                }
                result => {
                    error!(
                        ?result,
                        "Child process was not cleaned up before dropping the call to execute(), killing in background spawn."
                    );
                    background_spawn!("running_actions_manager_kill_child_process", async move {
                        drop(child_process.kill().await);
                        // The leader is gone; take its group with it so
                        // helpers it forked do not outlive the action.
                        #[cfg(target_family = "unix")]
                        if let Some(pgid) = action_pgid {
                            signal_process_group(pgid, libc::SIGKILL);
                        }
                    });
                }
            }
        });

        let output_cap = self
            .running_actions_manager
            .execution_configuration
            .max_captured_output_bytes;
        let stdout_spill = PathBuf::from(&self.action_directory).join("nativelink.stdout");
        let stderr_spill = PathBuf::from(&self.action_directory).join("nativelink.stderr");
        // Flipped when the pipes have had their drain after the action
        // ended; the readers then keep what they have.
        let (drain_stop_tx, drain_stop_rx) = watch::channel(false);
        let stdout_stop = drain_stop_rx.clone();
        let all_stdout_fut = spawn!("stdout_reader", async move {
            capture_output(
                stdout_reader,
                output_cap,
                stdout_spill,
                "stdout",
                stdout_stop,
            )
            .await
        });
        let all_stderr_fut = spawn!("stderr_reader", async move {
            capture_output(
                stderr_reader,
                output_cap,
                stderr_spill,
                "stderr",
                drain_stop_rx,
            )
            .await
        });
        let mut kill_reason: Option<KillReason> = None;
        let kill_grace = self
            .running_actions_manager
            .execution_configuration
            .kill_grace;
        // Armed by a soft kill; fires SIGKILL if the action is still there
        // when the grace period ends.
        let mut grace_fut: Fuse<BoxFuture<'static, ()>> = Fuse::terminated();
        let execution_started = std::time::Instant::now();

        let timer = self.metrics().child_process.begin_timer();
        let mut sleep_fut = (self.running_actions_manager.callbacks.sleep_fn)(self.timeout).fuse();
        loop {
            tokio::select! {
                () = &mut sleep_fut => {
                    self.running_actions_manager.metrics.task_timeouts.inc();
                    kill_reason = Some(KillReason::Timeout);
                    grace_fut = stop_action(&mut child_process_guard, &self.memory_watch, kill_grace, "action timeout").await;
                    {
                        let joined_command = args.join(OsStr::new(" "));
                        let command = joined_command.to_string_lossy();
                        info!(
                            seconds = self.action_info.timeout.as_secs_f32(),
                            %command,
                            %command_directory,
                            "Command timed out"
                        );
                        let mut state = self.state.lock();
                        state.error = Error::merge_option(state.error.take(), Some(Error::new(
                            Code::DeadlineExceeded,
                            format!(
                                "Command '{}' timed out after {} seconds",
                                command,
                                self.action_info.timeout.as_secs_f32()
                            )
                        )));
                    }
                },
                () = &mut grace_fut => {
                    warn!(
                        operation_id = ?self.operation_id,
                        grace_ms = kill_grace.as_millis(),
                        "Action did not leave on SIGTERM within its grace period, sending SIGKILL"
                    );
                    hard_kill(&mut child_process_guard, &self.memory_watch, "grace period expired").await;
                },
                Ok(over_limit) = &mut over_limit_fut => match over_limit {
                    OverLimit::Disk(observed_kb) => {
                        self.running_actions_manager.metrics.disk_reservation_kills.inc();
                        kill_reason = Some(KillReason::Disk);
                        // The files are still being written; no grace here.
                        hard_kill(&mut child_process_guard, &self.memory_watch, "disk reservation").await;
                        let (reserved_kb, limit_kb) = disk_enforcement
                            .map_or((0, 0), |(reserved_kb, limit_kb)| {
                                (reserved_kb, limit_kb.unwrap_or(0))
                            });
                        let (property, headroom) = self
                            .running_actions_manager
                            .execution_configuration
                            .resource_enforcement
                            .as_ref()
                            .map_or(("", 0), |e| (e.disk_property_name.as_deref().unwrap_or(""), e.disk_headroom_percent));
                        warn!(
                            operation_id = ?self.operation_id,
                            reserved_kb,
                            limit_kb,
                            observed_kb,
                            "Action exceeded its disk reservation, killed"
                        );
                        let mut state = self.state.lock();
                        state.error = Error::merge_option(state.error.take(), Some(Error::new(
                            Code::FailedPrecondition,
                            format!(
                                "Action exceeded its disk reservation: reserved {reserved_kb} KiB ({property}), \
                                 limit {limit_kb} KiB with {headroom}% headroom, its own files came to {observed_kb} KiB. \
                                 Raise the reservation or write less."
                            ),
                        )));

                    }
                    OverLimit::DiskPressure(observed_kb) => {
                        self.running_actions_manager.metrics.disk_pressure_kills.inc();
                        kill_reason = Some(KillReason::DiskPressure);
                        // The volume is short now; no grace here.
                        hard_kill(&mut child_process_guard, &self.memory_watch, "disk pressure").await;
                        let reserved_kb = disk_enforcement.map_or(0, |(reserved_kb, _)| reserved_kb);
                        warn!(
                            operation_id = ?self.operation_id,
                            reserved_kb,
                            observed_kb,
                            "Work volume short under its limit with nothing left to evict; killed the action furthest past its disk reservation"
                        );
                        let mut state = self.state.lock();
                        state.error = Error::merge_option(state.error.take(), Some(Error::new(
                            Code::ResourceExhausted,
                            format!(
                                "Action was killed to keep the worker within its disk limit: it wrote {observed_kb} KiB \
                                 against a reservation of {reserved_kb} KiB, and nothing was left to evict. It runs again \
                                 reserving what it wrote."
                            ),
                        )));
                    }
                    OverLimit::Memory(observed_kb) => {
                        self.running_actions_manager.metrics.memory_reservation_kills.inc();
                        kill_reason = Some(KillReason::Memory);
                        // Memory is still growing; no grace here.
                        hard_kill(&mut child_process_guard, &self.memory_watch, "memory reservation").await;
                        let (reserved_kb, limit_kb) = memory_reservation.unwrap_or((0, 0));
                        let (property, line) = self
                            .running_actions_manager
                            .execution_configuration
                            .resource_enforcement
                            .as_ref()
                            .and_then(|e| e.memory.as_ref())
                            .map_or(("", String::new()), |m| {
                                let line = if m.reserves_whole_worker(reserved_kb) {
                                    "all this worker gives its actions".to_string()
                                } else {
                                    format!("with {}% headroom", m.headroom_percent)
                                };
                                (m.property_name.as_str(), line)
                            });
                        warn!(
                            operation_id = ?self.operation_id,
                            reserved_kb,
                            limit_kb,
                            observed_kb,
                            "Action exceeded its memory reservation, killed"
                        );
                        let mut state = self.state.lock();
                        state.error = Error::merge_option(state.error.take(), Some(Error::new(
                            Code::FailedPrecondition,
                            format!(
                                "Action exceeded its memory reservation: reserved {reserved_kb} KiB ({property}), \
                                 limit {limit_kb} KiB {line}, observed {observed_kb} KiB. \
                                 Raise the reservation or shrink the action."
                            ),
                        )));

                    }
                    OverLimit::MemoryPressure { observed_kb, full_avg10_percent } => {
                        self.running_actions_manager.metrics.memory_pressure_kills.inc();
                        kill_reason = Some(KillReason::Memory);
                        // The worker is thrashing; no grace here either.
                        hard_kill(&mut child_process_guard, &self.memory_watch, "memory pressure").await;
                        let reserved_kb = memory_reservation.map_or(0, |(reserved_kb, _)| reserved_kb);
                        let after_s = self
                            .running_actions_manager
                            .execution_configuration
                            .resource_enforcement
                            .as_ref()
                            .and_then(|e| e.pressure_kill.as_ref())
                            .map_or(0, |p| p.after.as_secs());
                        warn!(
                            operation_id = ?self.operation_id,
                            reserved_kb,
                            observed_kb,
                            full_avg10_percent,
                            "Action killed under sustained worker memory pressure"
                        );
                        let why = if observed_kb > reserved_kb {
                            format!(
                                "this action was the furthest over its reservation of those running, \
                                 {observed_kb} KiB against {reserved_kb} KiB. The reservation is too small for it."
                            )
                        } else {
                            format!(
                                "the worker was out of memory and this action held the most of what was running, \
                                 {observed_kb} KiB, within its reservation of {reserved_kb} KiB."
                            )
                        };
                        let mut state = self.state.lock();
                        state.error = Error::merge_option(state.error.take(), Some(Error::new(
                            Code::FailedPrecondition,
                            format!(
                                "Action was killed under worker memory pressure: the worker's cgroup spent \
                                 {full_avg10_percent}% of the last 10 s with every task stalled on memory for {after_s} s, \
                                 and {why}"
                            ),
                        )));
                    }
                },
                (maybe_exit_status, cpu_at_exit_ms) = async {
                    #[cfg(target_os = "linux")]
                    let cpu = match child_process_guard.id() {
                        Some(pid) => cpu_ms_at_exit(pid).await,
                        None => None,
                    };
                    #[cfg(not(target_os = "linux"))]
                    let cpu: Option<u64> = None;
                    (child_process_guard.wait().await, cpu)
                } => {
                    // Defuse our guard so it does not try to cleanup and make senseless logs.
                    drop(ScopeGuard::<_, _>::into_inner(child_process_guard));
                    drop(over_limit_keepalive.take());
                    let exit_status = maybe_exit_status.err_tip(|| "Failed to collect exit code of process")?;
                    // TODO(palfrey) We should implement stderr/stdout streaming to client here.
                    // If we get killed before the stream is started, then these will lock up.
                    let killed_action = kill_reason.is_some();
                    if killed_action {
                        drop(timer);
                    } else {
                        timer.measure();
                    }
                    // The action is over; anything still running in its
                    // group is a straggler (a background job, a helper that
                    // daemonized) holding the pipes open, and without this
                    // the action would sit here until its timeout. The
                    // sandboxes Bazel runs locally end them the same way.
                    #[cfg(target_family = "unix")]
                    let had_stragglers = match action_pgid {
                        Some(pgid) => signal_action(pgid, &self.memory_watch, libc::SIGKILL).await,
                        None => false,
                    };
                    #[cfg(not(target_family = "unix"))]
                    let had_stragglers = false;
                    // An action that exited on its own with nothing left in
                    // its group closes its pipes itself, and its output is
                    // the result, so that read runs to the end: a reader
                    // slowed by a busy spill must not lose bytes to a clock.
                    // The wait is bounded only when there was something to
                    // hold the pipes: a killed action, whose output is a
                    // bonus, or stragglers, one of which may have left the
                    // group. What was read by then is kept.
                    let mut drain = core::pin::pin!(async { tokio::join!(all_stdout_fut, all_stderr_fut) });
                    let (maybe_all_stdout, maybe_all_stderr) = if killed_action || had_stragglers {
                        tokio::select! {
                            outputs = &mut drain => outputs,
                            () = tokio::time::sleep(OUTPUT_DRAIN_TIMEOUT) => {
                                warn!(
                                    operation_id = ?self.operation_id,
                                    drain_s = OUTPUT_DRAIN_TIMEOUT.as_secs(),
                                    killed_action,
                                    had_stragglers,
                                    "A process held the action's output pipes open past the drain; keeping what was read"
                                );
                                drain_stop_tx.send_replace(true);
                                drain.await
                            }
                        }
                    } else {
                        drain.await
                    };
                    let (stdout, stderr) = (
                        maybe_all_stdout.err_tip(|| "Internal error reading from stdout of worker task")??,
                        maybe_all_stderr.err_tip(|| "Internal error reading from stderr of worker task")??,
                    );

                    let mut sampled_usage = match maybe_resource_usage_sampler.take() {
                        Some(sampler) => finish_action_resource_usage_sampler(sampler)
                            .await
                            .unwrap_or_default(),
                        None => SampledResourceUsage::default(),
                    };
                    // The sampler misses a process that starts and ends between
                    // two samples. The two figures overlap, so the larger stands.
                    if !sampled_usage.cpu_from_leaf {
                        sampled_usage.cpu_time_ms =
                            sampled_usage.cpu_time_ms.max(cpu_at_exit_ms.unwrap_or(0));
                    }
                    // Read before the leaf goes back: what its counters say
                    // the kernel did to the action, and for a kill at the
                    // bound whether another leaf shared it, as it was then.
                    #[cfg(target_os = "linux")]
                    let (leaf_end, alone_at_the_bound) = match self.memory_watch.leaf_start() {
                        Some((leaf, start)) => {
                            let pool = self.running_actions_manager.execution_configuration.cgroup_leaves.clone();
                            crate::blocking::off_runtime("leaf_end", move || {
                                let end = crate::cgroup_leaf::read_counters(&crate::cgroup_leaf::RealFs, &leaf)
                                    .ok()
                                    .map(|end| crate::cgroup_leaf::leaf_end(start, end));
                                let alone = end == Some(crate::cgroup_leaf::LeafEnd::AboveTheLeaf)
                                    && pool.is_some_and(|pool| !pool.another_leaf_populated(&leaf));
                                (end, alone)
                            })
                            .await
                            .unwrap_or((None, false))
                        }
                        None => (None, false),
                    };
                    #[cfg(not(target_os = "linux"))]
                    let (leaf_end, alone_at_the_bound): (Option<crate::cgroup_leaf::LeafEnd>, bool) = (None, false);
                    let processes_ended = self.memory_watch.release_leaf().await;
                    self.processes_ended.store(processes_ended, Ordering::Relaxed);

                    // In a leaf the kernel's kill is counted, not guessed.
                    let memory_limit_kb = oom_limit_kb.filter(|_| leaf_end.is_none());
                    // The signal that ended the process, where the platform reports one.
                    #[cfg(target_family = "unix")]
                    let signal = exit_status.signal();
                    #[cfg(not(target_family = "unix"))]
                    let signal = None;
                    let (outcome, enforced) = classify_outcome(
                        kill_reason,
                        signal,
                        sampled_usage.last_memory_kb,
                        memory_limit_kb,
                    );
                    let mut kernel_kill = None;
                    let mut bound_kill_within_reservation = false;
                    let mut refused_at_the_bound = false;
                    let (outcome, enforced) = match (kill_reason, leaf_end) {
                        // An action that succeeded anyway stays a success.
                        (None, Some(crate::cgroup_leaf::LeafEnd::OwnLimit)) if !exit_status.success() => {
                            kernel_kill = Some(format!(
                                "Action reached its memory limit of {} KiB, twice its reservation plus headroom, and the kernel \
                                 killed it or refused it memory: out of memory. Raise the reservation or shrink the action.",
                                memory_reservation.map_or(0, |(_, limit_kb)| limit_kb.saturating_mul(2)),
                            ));
                            (ResourceOutcome::KilledMemory, true)
                        }
                        // A straggler killed after the action exited is not the action's end.
                        (None, Some(crate::cgroup_leaf::LeafEnd::AboveTheLeaf)) if signal == Some(SIGKILL_NUMBER) => {
                            self.metrics().cgroup_bound_kills.inc();
                            if bound_kill_escalates(memory_reservation, sampled_usage.last_memory_kb, alone_at_the_bound) {
                                kernel_kill = Some(if alone_at_the_bound {
                                    format!(
                                        "Action was killed by the kernel at the memory bound of the worker's actions, \
                                         running alone under it, its sampled peak {} KiB: out of memory.",
                                        sampled_usage.peak_memory_kb,
                                    )
                                } else {
                                    format!(
                                        "Action was killed by the kernel when the worker's actions together reached their memory bound, \
                                         holding {} KiB, past its reservation or with none: out of memory.",
                                        sampled_usage.last_memory_kb,
                                    )
                                });
                                (ResourceOutcome::KilledMemory, true)
                            } else {
                                bound_kill_within_reservation = true;
                                (outcome, enforced)
                            }
                        }
                        // Not its failure: retried as it was, not escalated.
                        (None, Some(crate::cgroup_leaf::LeafEnd::RefusedAtTheBound)) if !exit_status.success() => {
                            refused_at_the_bound = true;
                            (outcome, enforced)
                        }
                        _ => (outcome, enforced),
                    };

                    let exit_code = exit_status.code().map_or_else(|| {
                        self.metrics().child_process_failure_error_code.inc();
                        if kill_reason.is_none() {
                            // No exit code and no kill of ours: a signal from
                            // outside. SIGKILL near the memory limit is the
                            // kernel's OOM killer.
                            warn!(
                                ?args,
                                outcome = outcome.as_str_name(),
                                last_memory_kb = sampled_usage.last_memory_kb,
                                ?memory_limit_kb,
                                "Runner subprocess terminated by a signal nobody here sent"
                            );
                        }
                        EXIT_CODE_FOR_SIGNAL
                    }, |exit_code| {
                        if exit_code == 0 {
                            self.metrics().child_process_success_error_code.inc();
                        } else {
                            self.metrics().child_process_failure_error_code.inc();
                        }
                        exit_code
                    });
                    if kill_reason.is_none() && outcome == ResourceOutcome::KilledMemory {
                        let message = kernel_kill.unwrap_or_else(|| format!(
                            "Action was killed by the kernel at {} KiB, within 10% of the {} KiB memory limit: \
                             out of memory. Raise the reservation or shrink the action.",
                            sampled_usage.last_memory_kb,
                            memory_limit_kb.unwrap_or(0),
                        ));
                        let mut state = self.state.lock();
                        state.error = Error::merge_option(
                            state.error.take(),
                            Some(Error::new(Code::FailedPrecondition, message)),
                        );
                    }

                    let (memory_property, disk_property) = self
                        .running_actions_manager
                        .execution_configuration
                        .resource_enforcement
                        .as_ref()
                        .map_or((None, None), |e| {
                            (
                                e.memory.as_ref().map(|m| m.property_name.as_str()),
                                e.disk_property_name.as_deref(),
                            )
                        });
                    let fetched_input = self.state.lock().input_bytes;
                    let mut resource_usage = Some(ActionResourceUsage {
                        peak_memory_kb: sampled_usage.peak_memory_kb,
                        cpu_time_ms: sampled_usage.cpu_time_ms,
                        // An action too short to catch a sample leaves both at
                        // zero; say so rather than report a misleading zero.
                        sampled: sampled_usage.peak_memory_kb > 0
                            || sampled_usage.cpu_time_ms > 0
                            || sampled_usage.peak_disk_kb > 0,
                        operation_id: String::new(),
                        worker_id: String::new(),
                        wall_time_ms: u64::try_from(execution_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        peak_disk_kb: sampled_usage.peak_disk_kb,
                        outcome: outcome.into(),
                        enforced,
                        reserved: reservation_of(
                            &self.action_info.platform_properties,
                            memory_property,
                            disk_property,
                        ),
                        input_bytes: fetched_input.0,
                        input_cached_bytes: fetched_input.1,
                        // Phases and outputs are known only once the
                        // result is uploaded; `with_phases` fills them.
                        ..Default::default()
                    });

                    // log something useful instead of repeating same ?arg
                    info!(?exit_code, outcome = outcome.as_str_name(), "Command complete");

                    let side_channel = if let Some(side_channel_file) = maybe_side_channel_file {
                        process_side_channel_file(side_channel_file.clone(), &args, requested_timeout).await
                        .err_tip(|| format!("Error processing side channel file: {}", side_channel_file.display()))?
                    } else {
                        SideChannelReport::default()
                    };
                    if let Some(usage) = resource_usage.as_mut() {
                        usage.peak_gpu_memory_kb = side_channel.peak_gpu_memory_kb;
                    }
                    let maybe_error_override = side_channel.error;
                    {
                        let mut state = self.state.lock();
                        state.error = Error::merge_option(state.error.take(), maybe_error_override);

                        state.command_proto = Some(command_proto);
                        state.execution_result = Some(RunningActionImplExecutionResult{
                            stdout,
                            stderr,
                            exit_code,
                            resource_usage,
                        });
                        state.execution_metadata.execution_completed_timestamp = (self.running_actions_manager.callbacks.now_fn)();
                    }
                    // Only a scheduler that vetoes on disk requeues it reserving
                    // what it wrote. Asked of one that no longer does (it
                    // reconnected to an older one), the kill is an attempt
                    // that spends `max_job_retries`: as backpressure it would
                    // be rerun at the same size for ever.
                    // The bound chose an action within its reservation: not
                    // its failure, so not escalated, and tagged so the
                    // scheduler does not count it against this worker.
                    if bound_kill_within_reservation {
                        return Err(make_err!(
                            Code::Aborted,
                            "Action was killed within its memory reservation"
                        )
                        .append(BOUND_KILL_ERROR_TIP));
                    }
                    if refused_at_the_bound {
                        return Err(make_err!(
                            Code::Aborted,
                            "Action was refused memory when the worker's actions together reached their memory bound"
                        )
                        .append(BOUND_KILL_ERROR_TIP));
                    }
                    if kill_reason == Some(KillReason::DiskPressure)
                        && self.running_actions_manager.disk.scheduler_property().is_none()
                    {
                        return Err(make_err!(
                            Code::Aborted,
                            "Action was killed to keep the worker within its disk limit"
                        ));
                    }
                    return Ok(self);
                },
                _ = &mut kill_channel_rx => {
                    kill_reason = Some(KillReason::External);
                    grace_fut = stop_action(&mut child_process_guard, &self.memory_watch, kill_grace, "scheduler kill").await;
                    {
                        let mut state = self.state.lock();
                        state.error = Error::merge_option(state.error.take(), Some(Error::new(
                            Code::Aborted,
                            format!(
                                "Command '{}' was killed by scheduler",
                                args.join(OsStr::new(" ")).to_string_lossy()
                            )
                        )));
                    }
                },
            }
        }
        // Unreachable.
    }

    async fn inner_upload_results(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        enum OutputType {
            None,
            File(FileInfo),
            Directory(DirectoryInfo),
            FileSymlink(SymlinkInfo),
            DirectorySymlink(SymlinkInfo),
        }

        let upload_start = std::time::Instant::now();
        debug!(
            operation_id = ?self.operation_id,
            "Worker uploading results - starting",
        );
        let (mut command_proto, execution_result, mut execution_metadata) = {
            let mut state = self.state.lock();
            state.execution_metadata.output_upload_start_timestamp =
                (self.running_actions_manager.callbacks.now_fn)();
            (
                state
                    .command_proto
                    .take()
                    .err_tip(|| "Expected state to have command_proto in execute()")?,
                state
                    .execution_result
                    .take()
                    .err_tip(|| "Execution result does not exist at upload_results stage")?,
                state.execution_metadata.clone(),
            )
        };
        let cas_store = self.running_actions_manager.cas_store.as_ref();
        let hasher = self.action_info.unique_qualifier.digest_function();

        let mut output_path_futures: Vec<BoxFuture<'_, Result<OutputType, Error>>> = Vec::new();
        let mut output_paths = command_proto.output_paths;
        if output_paths.is_empty() {
            output_paths
                .reserve(command_proto.output_files.len() + command_proto.output_directories.len());
            output_paths.append(&mut command_proto.output_files);
            output_paths.append(&mut command_proto.output_directories);
        }
        let digest_uploaders = Arc::new(Mutex::new(HashMap::new()));
        let uploads = Uploads {
            action: Arc::new(Semaphore::new(ACTION_UPLOAD_CONCURRENCY)),
            worker: self.running_actions_manager.uploads.clone(),
            backlog: self.upload_backlog.clone(),
            deadline: Instant::now().checked_add(self.running_actions_manager.max_upload_timeout),
        };
        for entry in output_paths {
            let full_path = OsString::from(if command_proto.working_directory.is_empty() {
                format!("{}/{}", self.work_directory, entry)
            } else {
                format!(
                    "{}/{}/{}",
                    self.work_directory, command_proto.working_directory, entry
                )
            });
            let work_directory = &self.work_directory;
            let digest_uploaders = digest_uploaders.clone();
            let uploads = uploads.clone();
            let deadline = uploads.deadline;
            output_path_futures.push(
                async move {
                    let metadata = {
                        let metadata = match with_open_directories(
                            Path::new(&full_path),
                            Path::new(work_directory),
                            || fs::symlink_metadata(&full_path),
                        )
                        .await
                        {
                            Ok(file) => file,
                            Err(e) => {
                                if e.code == Code::NotFound {
                                    // In the event our output does not exist, according to the bazel remote
                                    // execution spec, we simply ignore it continue.
                                    return Result::<OutputType, Error>::Ok(OutputType::None);
                                }
                                return Err(e).err_tip(|| {
                                    format!("Could not open file {}", full_path.display())
                                });
                            }
                        };

                        if metadata.is_file() {
                            return Ok(OutputType::File(
                                upload_file(
                                    cas_store.as_pin(),
                                    &full_path,
                                    hasher,
                                    metadata,
                                    digest_uploaders,
                                    uploads,
                                )
                                .await
                                .map(|mut file_info| {
                                    file_info.name_or_path = NameOrPath::Path(entry);
                                    file_info
                                })
                                .err_tip(|| format!("Uploading file {}", full_path.display()))?,
                            ));
                        }
                        metadata
                    };
                    if metadata.is_dir() {
                        Ok(OutputType::Directory(
                            upload_directory(
                                cas_store.as_pin(),
                                &full_path,
                                work_directory,
                                hasher,
                                digest_uploaders,
                                uploads,
                            )
                            .and_then(|(root_dir, children)| async move {
                                let tree = ProtoTree {
                                    root: Some(root_dir),
                                    children: children.into(),
                                };
                                let tree_digest =
                                    upload_message(&tree, cas_store.as_pin(), hasher, deadline)
                                        .await
                                        .err_tip(|| format!("While processing {entry}"))?;
                                Ok(DirectoryInfo {
                                    path: entry,
                                    tree_digest,
                                })
                            })
                            .await
                            .err_tip(|| format!("Uploading directory {}", full_path.display()))?,
                        ))
                    } else if metadata.is_symlink() {
                        // Resolve the symlink to determine what it points to.
                        // Symlinks created by DirectoryCache (absolute paths into
                        // the cache directory) must NOT be uploaded as symlinks —
                        // the target path is worker-local and meaningless to the
                        // client. Instead, follow the symlink and upload the
                        // resolved content (file or directory).
                        let target = fs::read_link(&full_path).await.err_tip(|| {
                            format!("Reading symlink target for {}", full_path.display())
                        })?;
                        let is_absolute_symlink = Path::new(&target).is_absolute();

                        if is_absolute_symlink {
                            // Absolute symlink — resolve and upload contents.
                            match fs::metadata(&full_path).await {
                                Ok(resolved_meta) => {
                                    if resolved_meta.is_dir() {
                                        // Upload as directory (Tree proto).
                                        Ok(OutputType::Directory(
                                            upload_directory(
                                                cas_store.as_pin(),
                                                &full_path,
                                                work_directory,
                                                hasher,
                                                digest_uploaders,
                                                uploads,
                                            )
                                            .and_then(|(root_dir, children)| async move {
                                                let tree = ProtoTree {
                                                    root: Some(root_dir),
                                                    children: children.into(),
                                                };
                                                let tree_digest = upload_message(
                                                    &tree,
                                                    cas_store.as_pin(),
                                                    hasher,
                                                    deadline,
                                                )
                                                .await
                                                .err_tip(|| format!("While processing {entry}"))?;
                                                Ok(DirectoryInfo {
                                                    path: entry,
                                                    tree_digest,
                                                })
                                            })
                                            .await
                                            .err_tip(
                                                || {
                                                    format!(
                                                        "Uploading symlinked directory {}",
                                                        full_path.display()
                                                    )
                                                },
                                            )?,
                                        ))
                                    } else {
                                        // Upload as file (follow symlink).
                                        Ok(OutputType::File(
                                            upload_file(
                                                cas_store.as_pin(),
                                                &full_path,
                                                hasher,
                                                resolved_meta,
                                                digest_uploaders,
                                                uploads,
                                            )
                                            .await
                                            .map(|mut file_info| {
                                                file_info.name_or_path = NameOrPath::Path(entry);
                                                file_info
                                            })
                                            .err_tip(
                                                || {
                                                    format!(
                                                        "Uploading symlinked file {}",
                                                        full_path.display()
                                                    )
                                                },
                                            )?,
                                        ))
                                    }
                                }
                                Err(e) => {
                                    if e.code != Code::NotFound {
                                        return Err(e).err_tip(|| {
                                            format!(
                                                "While resolving absolute symlink {}",
                                                full_path.display()
                                            )
                                        });
                                    }
                                    Ok(OutputType::None)
                                }
                            }
                        } else {
                            // Relative symlink — action intentionally created it.
                            // Upload as a proper symlink.
                            let output_symlink = upload_symlink(&full_path, work_directory)
                                .await
                                .map(|mut symlink_info| {
                                    symlink_info.name_or_path = NameOrPath::Path(entry);
                                    symlink_info
                                })
                                .err_tip(|| format!("Uploading symlink {}", full_path.display()))?;
                            let target_metadata = match fs::metadata(&full_path).await {
                                #[cfg(target_family = "unix")]
                                Err(e) if e.code == Code::PermissionDenied => {
                                    if let Some(target_path) =
                                        resolve_relative_within_work_directory(
                                            Path::new(&full_path),
                                            &target,
                                            Path::new(work_directory),
                                        )
                                        && try_open_directories(
                                            &target_path,
                                            Path::new(work_directory),
                                        )
                                        .await
                                    {
                                        fs::metadata(&full_path).await
                                    } else {
                                        Err(e)
                                    }
                                }
                                other => other,
                            };
                            match target_metadata {
                                Ok(metadata) => {
                                    if metadata.is_dir() {
                                        Ok(OutputType::DirectorySymlink(output_symlink))
                                    } else {
                                        // Note: If it's anything but directory we put it as a file symlink.
                                        Ok(OutputType::FileSymlink(output_symlink))
                                    }
                                }
                                Err(e) => {
                                    if e.code != Code::NotFound {
                                        return Err(e).err_tip(|| {
                                            format!(
                                                "While querying target symlink metadata for {}",
                                                full_path.display()
                                            )
                                        });
                                    }
                                    // If the file doesn't exist, we consider it a file. Even though the
                                    // file doesn't exist we still need to populate an entry.
                                    Ok(OutputType::FileSymlink(output_symlink))
                                }
                            }
                        }
                    } else {
                        Err(make_err!(
                            Code::Internal,
                            "{full_path:?} was not a file, folder or symlink. Must be one.",
                        ))
                    }
                }
                .boxed(),
            );
        }
        let mut output_files = vec![];
        let mut output_folders = vec![];
        let mut output_directory_symlinks = vec![];
        let mut output_file_symlinks = vec![];

        if execution_result.exit_code != 0 {
            error!(
                exit_code = ?execution_result.exit_code,
                stdout = ?log_excerpt(execution_result.stdout.head(), 1000),
                stderr = ?log_excerpt(execution_result.stderr.head(), 1000),
                command = ?command_proto.arguments,
                "Command returned non-zero exit code",
            );
        }

        let stdout_digest_fut = self.metrics().upload_stdout.wrap(async {
            let start = std::time::Instant::now();
            let data = execution_result.stdout;
            let data_len = data.len();
            // Boxed: the upload future is large, and two of them inline
            // pushed the debug test binary past its thread stack.
            let digest = Box::pin(upload_captured_output(
                cas_store.as_pin(),
                data,
                hasher,
                "stdout",
                uploads.deadline,
            ))
            .await?;
            debug!(
                ?digest,
                data_len,
                elapsed_ms = start.elapsed().as_millis(),
                "upload_results: stdout upload completed",
            );
            Result::<DigestInfo, Error>::Ok(digest)
        });
        let stderr_digest_fut = self.metrics().upload_stderr.wrap(async {
            let start = std::time::Instant::now();
            let data = execution_result.stderr;
            let data_len = data.len();
            // Boxed: the upload future is large, and two of them inline
            // pushed the debug test binary past its thread stack.
            let digest = Box::pin(upload_captured_output(
                cas_store.as_pin(),
                data,
                hasher,
                "stderr",
                uploads.deadline,
            ))
            .await?;
            debug!(
                ?digest,
                data_len,
                elapsed_ms = start.elapsed().as_millis(),
                "upload_results: stderr upload completed",
            );
            Result::<DigestInfo, Error>::Ok(digest)
        });

        debug!(
            operation_id = ?self.operation_id,
            num_output_paths = output_path_futures.len(),
            "upload_results: starting stdout/stderr/output_paths uploads",
        );
        let mut output_path_futures =
            futures::stream::iter(output_path_futures).buffer_unordered(UPLOAD_CONCURRENCY);
        let join_start = std::time::Instant::now();
        let upload_result = futures::try_join!(stdout_digest_fut, stderr_digest_fut, async {
            while let Some(output_type) = output_path_futures.try_next().await? {
                match output_type {
                    OutputType::File(output_file) => output_files.push(output_file),
                    OutputType::Directory(output_folder) => output_folders.push(output_folder),
                    OutputType::FileSymlink(output_symlink) => {
                        output_file_symlinks.push(output_symlink);
                    }
                    OutputType::DirectorySymlink(output_symlink) => {
                        output_directory_symlinks.push(output_symlink);
                    }
                    OutputType::None => { /* Safe to ignore */ }
                }
            }
            Ok(())
        });
        drop(output_path_futures);
        debug!(
            operation_id = ?self.operation_id,
            elapsed_ms = join_start.elapsed().as_millis(),
            success = upload_result.is_ok(),
            "upload_results: all uploads completed",
        );
        let resource_usage = execution_result.resource_usage.clone();
        let (stdout_digest, stderr_digest) = match upload_result {
            Ok((stdout_digest, stderr_digest, ())) => (stdout_digest, stderr_digest),
            Err(e) => return Err(e).err_tip(|| "Error while uploading results"),
        };

        execution_metadata.output_upload_completed_timestamp =
            (self.running_actions_manager.callbacks.now_fn)();
        output_files.sort_unstable_by(|a, b| a.name_or_path.cmp(&b.name_or_path));
        output_folders.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        output_file_symlinks.sort_unstable_by(|a, b| a.name_or_path.cmp(&b.name_or_path));
        output_directory_symlinks.sort_unstable_by(|a, b| a.name_or_path.cmp(&b.name_or_path));
        let num_output_files = output_files.len();
        let num_output_folders = output_folders.len();
        {
            let mut state = self.state.lock();
            execution_metadata.worker_completed_timestamp =
                (self.running_actions_manager.callbacks.now_fn)();
            state.action_result = Some(ActionResult {
                output_files,
                output_folders,
                output_directory_symlinks,
                output_file_symlinks,
                exit_code: execution_result.exit_code,
                stdout_digest,
                stderr_digest,
                execution_metadata,
                server_logs: HashMap::default(), // TODO(palfrey) Not implemented.
                error: state.error.clone(),
                message: String::new(), // Will be filled in on cache_action_result if needed.
            });
            state.resource_usage = resource_usage;
        }
        debug!(
            operation_id = ?self.operation_id,
            total_elapsed_ms = upload_start.elapsed().as_millis(),
            num_output_files,
            num_output_folders,
            "upload_results: inner_upload_results completed successfully",
        );
        Ok(self)
    }

    async fn inner_get_finished_result(self: Arc<Self>) -> Result<ActionResult, Error> {
        let mut state = self.state.lock();
        state
            .action_result
            .take()
            .err_tip(|| "Expected action_result to exist in get_finished_result")
    }
}

impl Drop for RunningActionImpl {
    fn drop(&mut self) {
        if self.did_cleanup.load(Ordering::Acquire) {
            if self.has_manager_entry.load(Ordering::Acquire) {
                drop(
                    self.running_actions_manager
                        .cleanup_action(&self.operation_id),
                );
            }
            if let Some(input_lease) = self.input_lease.clone() {
                background_spawn!(
                    "running_action_impl_release_input_lease",
                    input_lease.release()
                );
            }
            return;
        }
        let operation_id = self.operation_id.clone();
        error!(
            %operation_id,
            "RunningActionImpl did not cleanup. This is a violation of the requirements, will attempt to do it in the background."
        );
        let running_actions_manager = self.running_actions_manager.clone();
        let action_directory = self.action_directory.clone();
        let input_lease = self.input_lease.clone();
        let input_mounts = self.state.get_mut().input_mounts.take();
        background_spawn!("running_action_impl_drop", async move {
            let cleanup_result =
                do_cleanup(&running_actions_manager, &operation_id, &action_directory).await;
            drop(input_mounts);
            if let Some(input_lease) = input_lease {
                input_lease.release().await;
            }
            if let Err(err) = cleanup_result {
                error!(
                    %operation_id,
                    ?action_directory,
                    ?err,
                    "Error cleaning up action"
                );
            }
        });
    }
}

impl RunningAction for RunningActionImpl {
    fn get_operation_id(&self) -> &OperationId {
        &self.operation_id
    }

    async fn prepare_action(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        let download_timeout = self.running_actions_manager.max_download_timeout;
        let operation_id = self.operation_id.clone();
        let metrics = self.metrics().clone();
        let mut kill_rx = self.kill_token.subscribe();
        // The retry loop inside stops short of this; the timeout below is
        // the backstop for an attempt that never answers. The retries are
        // also bounded by the action's own timeout: the scheduler ends the
        // action soon after that passes, whatever the worker is still
        // fetching. A window too far out to represent leaves the retries
        // unbounded, as the timeout is.
        let action_timeout = self.action_info.timeout;
        let retry_window = if action_timeout.is_zero() {
            download_timeout
        } else {
            download_timeout.min(action_timeout)
        };
        let download_deadline = Instant::now().checked_add(retry_window);
        // Boxed: the prepare state machine is large, and pinning it on the
        // stack next to the select below overflowed a test thread.
        let mut prepare_fut = Box::pin(
            metrics
                .prepare_action
                .wrap(Self::inner_prepare_action(self, download_deadline)),
        );
        // A fetch that never answers would otherwise hold the slot for good
        // while the worker's keepalives say it is fine: name it every minute
        // and give up at the timeout, so the scheduler can retry elsewhere.
        let stall_warn_fut = async {
            let mut elapsed_secs = 0u64;
            loop {
                tokio::time::sleep(Duration::from_mins(1)).await;
                elapsed_secs += 60;
                warn!(
                    ?operation_id,
                    elapsed_s = elapsed_secs,
                    timeout_s = download_timeout.as_secs(),
                    "prepare_action: still fetching inputs, possible stall",
                );
            }
        };
        let res = tokio::time::timeout(download_timeout, async {
            tokio::pin!(stall_warn_fut);
            tokio::select! {
                result = &mut prepare_fut => result,
                _ = kill_rx.wait_for(|killed| *killed) => {
                    warn!(%operation_id, "prepare_action: killed while fetching inputs");
                    Err(make_err!(
                        Code::Aborted,
                        "Operation {operation_id} was killed while fetching its inputs"
                    ))
                }
                () = &mut stall_warn_fut => unreachable!(),
            }
        })
        .await
        .map_err(|_| {
            warn!(
                %operation_id,
                timeout_s = download_timeout.as_secs(),
                "prepare_action: input fetch timed out"
            );
            make_err!(
                Code::DeadlineExceeded,
                "Fetching the inputs of operation {operation_id} took longer than max_download_timeout ({}s)",
                download_timeout.as_secs(),
            )
        })
        .and_then(|res| res);
        if let Err(ref e) = res {
            warn!(?e, "Error during prepare_action");
        }
        res
    }

    async fn execute(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        // Boxed, as the prepare and upload state machines are: on Linux
        // it is more than a test thread has stack for where it is pinned.
        let res = self
            .metrics()
            .clone()
            .execute
            .wrap(Box::pin(Self::inner_execute(self)))
            .await;
        if let Err(ref e) = res {
            warn!(?e, "Error during prepare_action");
        }
        res
    }

    async fn upload_results(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        let upload_timeout = self.running_actions_manager.max_upload_timeout;
        let operation_id = self.operation_id.clone();
        info!(
            ?operation_id,
            upload_timeout_s = upload_timeout.as_secs(),
            "upload_results: starting with timeout",
        );
        let metrics = self.metrics().clone();
        let kill_token = self.kill_token.clone();
        // Whatever ends the upload, what it did not send leaves the backlog.
        let _backlog = guard(self.upload_backlog.clone(), |backlog| backlog.clear());
        let upload_fut = metrics
            .upload_results
            .wrap(Box::pin(Self::inner_upload_results(self)));

        let stall_warn_fut = async {
            let mut elapsed_secs = 0u64;
            loop {
                tokio::time::sleep(Duration::from_mins(1)).await;
                elapsed_secs += 60;
                warn!(
                    ?operation_id,
                    elapsed_s = elapsed_secs,
                    timeout_s = upload_timeout.as_secs(),
                    "upload_results: still in progress — possible stall",
                );
            }
        };

        // Only a kill that arrives during the upload ends it: a kill that
        // already ended the command leaves a killed result that still has to
        // reach the scheduler, so the token's current state is taken as seen
        // and only a change from here on aborts.
        let mut kill_rx = kill_token.subscribe();
        kill_rx.borrow_and_update();
        let res = tokio::time::timeout(upload_timeout, async {
            tokio::pin!(upload_fut);
            tokio::pin!(stall_warn_fut);
            tokio::select! {
                result = &mut upload_fut => result,
                Ok(()) = kill_rx.changed() => {
                    warn!(%operation_id, "upload_results: killed while uploading");
                    Err(make_err!(
                        Code::Aborted,
                        "Operation {operation_id} was killed while uploading its results"
                    ))
                }
                () = &mut stall_warn_fut => unreachable!(),
            }
        })
        .await
        .map_err(|err| {
            warn!(%operation_id, timeout=upload_timeout.as_secs(), "Upload results timeout");
            Error::from_std_err(Code::DeadlineExceeded, &err).append(format!(
                "Upload results timed out after {}s for operation {:?}",
                upload_timeout.as_secs(),
                operation_id,
            ))
        })?;
        if let Err(ref e) = res {
            warn!(?operation_id, ?e, "Error during upload_results");
        }
        res
    }

    async fn cleanup(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        let res = self
            .metrics()
            .clone()
            .cleanup
            .wrap(async move {
                let result = do_cleanup(
                    &self.running_actions_manager,
                    &self.operation_id,
                    &self.action_directory,
                )
                .await;
                self.has_manager_entry.store(false, Ordering::Release);
                self.did_cleanup.store(true, Ordering::Release);
                self.state.lock().input_mounts.take();
                // The work directory and manager entry are gone before the
                // lease is released. If this future is cancelled while the
                // release task is finishing, Drop still observes a completed
                // cleanup and cannot strand the action in the manager.
                if let Some(input_lease) = self.input_lease.clone() {
                    input_lease.release().await;
                }
                result.map(move |()| self)
            })
            .await;
        if let Err(ref e) = res {
            warn!(?e, "Error during cleanup");
        }
        res
    }

    async fn get_finished_result(self: Arc<Self>) -> Result<ActionResult, Error> {
        self.metrics()
            .clone()
            .get_finished_result
            .wrap(Self::inner_get_finished_result(self))
            .await
    }

    fn resource_usage(&self) -> Option<ActionResourceUsage> {
        self.state.lock().resource_usage.clone()
    }

    fn do_not_cache(&self) -> bool {
        self.do_not_cache
    }

    fn get_work_directory(&self) -> &String {
        &self.work_directory
    }

    fn processes_ended(&self) -> bool {
        self.processes_ended.load(Ordering::Relaxed)
    }
}

pub trait RunningActionsManager: Sync + Send + Sized + Unpin + 'static {
    type RunningAction: RunningAction;

    fn create_and_add_action(
        self: &Arc<Self>,
        worker_id: String,
        start_execute: StartExecute,
    ) -> impl Future<Output = Result<Arc<Self::RunningAction>, Error>> + Send;

    /// Uploads the result to the Action Cache and the historical results
    /// store as configured. With `do_not_cache` set, the Action Cache is
    /// skipped; a historical result is still uploaded.
    fn cache_action_result(
        &self,
        action_digest: DigestInfo,
        action_result: &mut ActionResult,
        hasher: DigestHasherFunc,
        do_not_cache: bool,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    fn kill_all(&self) -> impl Future<Output = ()> + Send;

    fn kill_operation(
        &self,
        operation_id: &OperationId,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    fn metrics(&self) -> &Arc<Metrics>;

    /// The highest memory sampled so far for each running operation that
    /// has been sampled, as `(operation id, KiB)`, for the keepalive
    /// (RFC-0018). Empty where nothing samples.
    fn memory_peaks(&self) -> Vec<(String, u64)> {
        Vec::new()
    }

    /// The disk the worker could give its next action, in KiB, for the
    /// keepalive; `None` where nothing accounts for it.
    fn free_disk_kb(&self) -> Option<u64> {
        None
    }

    /// Bytes of output files the uploads have reached and not yet sent, for
    /// the keepalive; `None` where nothing counts them.
    fn upload_backlog_bytes(&self) -> Option<u64> {
        None
    }

    /// The disk to advertise when the worker derives its capacity, in KiB.
    fn derived_disk_kb(&self) -> Option<u64> {
        None
    }

    /// What the scheduler was told: the disk the worker advertises, which
    /// its guard holds the actions to, and the property the scheduler vetoes
    /// on (`None` when it does not).
    fn registered_disk(&self, _advertised_kb: Option<u64>, _scheduler_property: Option<&str>) {}

    /// How many actions the worker registered to run at once.
    fn registered_slots(&self, _max_inflight_tasks: u64) {}
}

/// A function to get the current system time, used to allow mocking for tests
type NowFn = fn() -> SystemTime;
type SleepFn = fn(Duration) -> BoxFuture<'static, ()>;

/// Functions that may be injected for testing purposes, during standard control
/// flows these are specified by the new function.
#[derive(Clone, Copy)]
pub struct Callbacks {
    /// A function that gets the current time.
    pub now_fn: NowFn,
    /// A function that sleeps for a given Duration.
    pub sleep_fn: SleepFn,
}

impl Debug for Callbacks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Callbacks").finish_non_exhaustive()
    }
}

/// The set of additional information for executing an action over and above
/// those given in the `ActionInfo` passed to the worker.  This allows
/// modification of the action for execution on this particular worker.  This
/// may be used to run the action with a particular set of additional
/// environment variables, or perhaps configure it to execute within a
/// container.
/// What the worker holds an action to beyond the scheduler's ledger. Each
/// axis is on or off on its own; the value exists when at least one is on.
#[derive(Debug, Clone)]
pub struct ResourceEnforcement {
    /// Soft memory enforcement: the worker kills an action whose process
    /// group grows past its reservation plus headroom. Linux only; the
    /// sampler that measures it does not exist elsewhere. An action run
    /// through a persistent worker is not covered: that process outlives
    /// the action and serves others, so its memory is no one action's
    /// reservation, and only the pod's limit bounds it.
    pub memory: Option<MemoryLimit>,
    /// Refuse an action whose disk reservation, under this property, is
    /// more than the free space under the work directory less what the
    /// actions already admitted reserved, and measure what the action
    /// writes.
    pub disk_property_name: Option<String>,
    /// Kill an action whose own files pass the disk reservation plus
    /// `disk_headroom_percent`.
    pub disk_soft: bool,
    pub disk_headroom_percent: u64,
    /// Kill the action holding the most memory when the worker's cgroup
    /// stays under memory pressure; `None` leaves a thrashing worker alone.
    pub pressure_kill: Option<PressureKill>,
}

/// When sustained memory pressure on the worker's cgroup kills an action.
#[derive(Debug, Clone, Copy)]
pub struct PressureKill {
    /// `memory.pressure` `full avg10` at or above this value (0 to 100) counts.
    pub full_avg10_percent: u64,
    /// For this long without a break.
    pub after: Duration,
}

/// The reservation a memory ceiling is built from.
#[derive(Debug, Clone)]
pub struct MemoryLimit {
    /// Platform property carrying the reservation in KiB.
    pub property_name: String,
    /// Percent above the reservation the action may reach.
    pub headroom_percent: u64,
    /// The largest memory reservation the worker advertises. An action
    /// holding it has the worker to itself: it is never a pressure kill's
    /// victim and is held to `whole_worker_limit_kb`. `None` falls back to
    /// the cgroup limit for the pressure kill.
    pub largest_reservation_kb: Option<u64>,
    /// What the worker gives its actions, the line of the actions' cgroup
    /// bound: its limit less the reserve it keeps.
    pub whole_worker_limit_kb: Option<u64>,
}

impl MemoryLimit {
    /// Whether `reserved_kb` is the whole worker.
    pub const fn reserves_whole_worker(&self, reserved_kb: u64) -> bool {
        matches!(self.largest_reservation_kb, Some(largest_kb) if largest_kb > 0 && reserved_kb >= largest_kb)
    }

    /// The line an action reserving `reserved_kb` is killed at: its
    /// reservation plus headroom, or what the worker gives its actions for
    /// one that reserves the whole worker, so the sampler agrees with the
    /// actions' bound and the container rather than killing a steady fill
    /// that they hold.
    pub fn limit_kb(&self, reserved_kb: u64) -> u64 {
        let line_kb = reserved_kb.saturating_mul(100 + self.headroom_percent) / 100;
        match self.whole_worker_limit_kb {
            Some(whole_kb) if self.reserves_whole_worker(reserved_kb) => whole_kb.max(line_kb),
            _ => line_kb,
        }
    }
}

impl ResourceEnforcement {
    /// From the worker's configuration. `None` when neither axis is on;
    /// `disk: guard` alone is honoured as much as `memory: soft` alone.
    pub fn from_config(config: &ResourceEnforcementConfig) -> Option<Self> {
        let memory = match config.memory {
            MemoryEnforcement::None => None,
            MemoryEnforcement::Soft => Some(MemoryLimit {
                property_name: config.memory_property_name.clone(),
                headroom_percent: config.memory_headroom_percent,
                largest_reservation_kb: None,
                whole_worker_limit_kb: None,
            }),
        };
        let disk_property_name =
            (config.disk != DiskEnforcement::None).then(|| config.disk_property_name.clone());
        if config.memory_pressure_kill_percent > 100 {
            warn!(
                memory_pressure_kill_percent = config.memory_pressure_kill_percent,
                "memory_pressure_kill_percent is over 100; using 100"
            );
        }
        if config.memory_pressure_kill_percent > 0 && config.memory_pressure_kill_after_s == 0 {
            warn!("memory_pressure_kill_after_s is 0; using 1");
        }
        let pressure_kill = (config.memory_pressure_kill_percent > 0).then(|| PressureKill {
            full_avg10_percent: config.memory_pressure_kill_percent.min(100),
            after: Duration::from_secs(config.memory_pressure_kill_after_s.max(1)),
        });
        if pressure_kill.is_some() && memory.is_none() {
            info!("memory: none turns the memory pressure kill off too; it needs memory: soft");
        }
        let pressure_kill = pressure_kill.filter(|_| memory.is_some());
        (memory.is_some() || disk_property_name.is_some()).then_some(Self {
            memory,
            disk_property_name,
            disk_soft: config.disk == DiskEnforcement::Soft,
            disk_headroom_percent: config.disk_headroom_percent,
            pressure_kill,
        })
    }
}

#[derive(Debug, Default)]
pub struct ExecutionConfiguration {
    /// Where each action gets a cgroup leaf of its own; `None` measures
    /// actions by sampling their processes.
    pub cgroup_leaves: Option<Arc<crate::cgroup_leaf::LeafPool>>,
    /// Bytes of stdout or stderr kept in memory before the rest spills to a
    /// file under the action directory; 0 is the default cap of 4 MiB.
    pub max_captured_output_bytes: u64,
    /// Kill an action that exceeds its memory reservation, before the
    /// pod's cgroup limit takes the whole worker with it.
    pub resource_enforcement: Option<ResourceEnforcement>,
    /// Time a timed-out or cancelled action gets between SIGTERM and
    /// SIGKILL to write its own cleanup; zero sends SIGKILL at once.
    pub kill_grace: Duration,
    /// Point `TMPDIR` at a directory of the action's own, removed with it.
    pub set_tmpdir: bool,
    /// How many input blobs the worker fetches into its store at once,
    /// across every action it is staging; 0 is the default pool of 64.
    pub max_concurrent_input_downloads: usize,
    /// Buck2-only helper, configured for a dedicated execution container.
    pub buck2_file_capture: Option<Buck2FileCaptureConfig>,
    /// If set, will be executed instead of the first argument passed in the
    /// `ActionInfo` with all of the arguments in the `ActionInfo` passed as
    /// arguments to this command.
    pub entrypoint: Option<String>,
    /// The only environment variables that will be specified when the command
    /// executes other than those in the `ActionInfo`.  On Windows, `SystemRoot`
    /// and PATH are also assigned (see `inner_execute`).
    pub additional_environment: Option<HashMap<String, EnvironmentSource>>,
    /// Bazel persistent workers: whether an action that supports them runs
    /// in a pooled process, and how the pool is sized.
    pub persistent_workers: PersistentWorkersSettings,
    /// The disk the pod's limits and the operator give the worker.
    pub disk: crate::disk::DiskSettings,
}

/// See `ExecutionConfiguration::persistent_workers`. Off by default.
#[derive(Debug, Clone, Copy, Default)]
pub struct PersistentWorkersSettings {
    pub enabled: bool,
    pub pool: PoolConfig,
}

#[derive(Debug)]
struct UploadActionResults {
    upload_ac_results_strategy: UploadCacheResultsStrategy,
    upload_historical_results_strategy: UploadCacheResultsStrategy,
    ac_store: Option<Store>,
    historical_store: Store,
    success_message_template: Template,
    failure_message_template: Template,
}

impl UploadActionResults {
    fn new(
        config: &UploadActionResultConfig,
        ac_store: Option<Store>,
        historical_store: Store,
    ) -> Result<Self, Error> {
        let upload_historical_results_strategy = config
            .upload_historical_results_strategy
            .unwrap_or(DEFAULT_HISTORICAL_RESULTS_STRATEGY);
        if !matches!(
            config.upload_ac_results_strategy,
            UploadCacheResultsStrategy::Never
        ) && ac_store.is_none()
        {
            return Err(make_input_err!(
                "upload_ac_results_strategy is set, but no ac_store is configured"
            ));
        }
        Ok(Self {
            upload_ac_results_strategy: config.upload_ac_results_strategy,
            upload_historical_results_strategy,
            ac_store,
            historical_store,
            success_message_template: Template::new(&config.success_message_template).map_err(
                |e| {
                    Error::from_std_err(Code::InvalidArgument, &e).append(format!(
                        "Could not convert success_message_template to rust template: {}",
                        config.success_message_template
                    ))
                },
            )?,
            failure_message_template: Template::new(&config.failure_message_template).map_err(
                |e| {
                    Error::from_std_err(Code::InvalidArgument, &e).append(format!(
                        "Could not convert failure_message_template to rust template: {}",
                        config.success_message_template
                    ))
                },
            )?,
        })
    }

    const fn should_cache_result(
        strategy: UploadCacheResultsStrategy,
        action_result: &ActionResult,
        treat_infra_error_as_failure: bool,
    ) -> bool {
        let did_fail = action_result.exit_code != 0
            || (treat_infra_error_as_failure && action_result.error.is_some());
        match strategy {
            UploadCacheResultsStrategy::SuccessOnly => !did_fail,
            UploadCacheResultsStrategy::Never => false,
            // Never cache internal errors or timeouts.
            UploadCacheResultsStrategy::Everything => {
                treat_infra_error_as_failure || action_result.error.is_none()
            }
            UploadCacheResultsStrategy::FailuresOnly => did_fail,
        }
    }

    /// Formats the message field in `ExecuteResponse` from the `success_message_template`
    /// or `failure_message_template` config templates.
    fn format_execute_response_message(
        mut template_str: Template,
        action_digest_info: DigestInfo,
        maybe_historical_digest_info: Option<DigestInfo>,
        hasher: DigestHasherFunc,
    ) -> Result<String, Error> {
        template_str.replace(
            "digest_function",
            hasher.proto_digest_func().as_str_name().to_lowercase(),
        );
        template_str.replace(
            "action_digest_hash",
            action_digest_info.packed_hash().to_string(),
        );
        template_str.replace("action_digest_size", action_digest_info.size_bytes());
        if let Some(historical_digest_info) = maybe_historical_digest_info {
            template_str.replace(
                "historical_results_hash",
                format!("{}", historical_digest_info.packed_hash()),
            );
            template_str.replace(
                "historical_results_size",
                historical_digest_info.size_bytes(),
            );
        } else {
            template_str.replace("historical_results_hash", "");
            template_str.replace("historical_results_size", "");
        }
        template_str.text().map_err(|e| {
            Error::from_std_err(Code::InvalidArgument, &e)
                .append("Could not convert template to text")
        })
    }

    async fn upload_ac_results(
        &self,
        action_digest: DigestInfo,
        action_result: ProtoActionResult,
        hasher: DigestHasherFunc,
    ) -> Result<(), Error> {
        let Some(ac_store) = self.ac_store.as_ref() else {
            return Ok(());
        };
        // If we are a GrpcStore we shortcut here, as this is a special store.
        if let Some(grpc_store) = ac_store.downcast_ref::<GrpcStore>(Some(action_digest.into())) {
            let update_action_request = UpdateActionResultRequest {
                // This is populated by `update_action_result`.
                instance_name: String::new(),
                action_digest: Some(action_digest.into()),
                action_result: Some(action_result),
                results_cache_policy: None,
                digest_function: hasher.proto_digest_func().into(),
            };
            return grpc_store
                .update_action_result(Request::new(update_action_request))
                .await
                .map(|_| ())
                .err_tip(|| "Caching ActionResult");
        }

        let mut store_data = BytesMut::with_capacity(ESTIMATED_DIGEST_SIZE);
        action_result
            .encode(&mut store_data)
            .err_tip(|| "Encoding ActionResult for caching")?;

        ac_store
            .update_oneshot(action_digest, store_data.split().freeze())
            .await
            .err_tip(|| "Caching ActionResult")
    }

    async fn upload_historical_results_with_message(
        &self,
        action_digest: DigestInfo,
        execute_response: ExecuteResponse,
        message_template: Template,
        hasher: DigestHasherFunc,
    ) -> Result<String, Error> {
        let historical_digest_info = serialize_and_upload_message(
            &HistoricalExecuteResponse {
                action_digest: Some(action_digest.into()),
                execute_response: Some(execute_response.clone()),
            },
            self.historical_store.as_pin(),
            &mut hasher.hasher(),
        )
        .await
        .err_tip(|| format!("Caching HistoricalExecuteResponse for digest: {action_digest}"))?;

        Self::format_execute_response_message(
            message_template,
            action_digest,
            Some(historical_digest_info),
            hasher,
        )
        .err_tip(|| "Could not format message in upload_historical_results_with_message")
    }

    async fn cache_action_result(
        &self,
        action_info: DigestInfo,
        action_result: &mut ActionResult,
        hasher: DigestHasherFunc,
        do_not_cache: bool,
    ) -> Result<(), Error> {
        let should_upload_historical_results =
            Self::should_cache_result(self.upload_historical_results_strategy, action_result, true);
        // REv2 `Action.do_not_cache`: "If true, then the Action's result
        // cannot be cached". The historical results store is a debugging
        // record under its own digest, not the Action Cache, so it is
        // unaffected.
        let should_upload_ac_results = !do_not_cache
            && Self::should_cache_result(self.upload_ac_results_strategy, action_result, false);
        // Shortcut so we don't need to convert to proto if not needed.
        if !should_upload_ac_results && !should_upload_historical_results {
            return Ok(());
        }

        let mut execute_response = to_execute_response(action_result.clone());

        // In theory exit code should always be != 0 if there's an error, but for safety we
        // catch both.
        let message_template = if action_result.exit_code == 0 && action_result.error.is_none() {
            self.success_message_template.clone()
        } else {
            self.failure_message_template.clone()
        };

        let upload_historical_results_with_message_result = if should_upload_historical_results {
            let maybe_message = self
                .upload_historical_results_with_message(
                    action_info,
                    execute_response.clone(),
                    message_template,
                    hasher,
                )
                .await;
            match maybe_message {
                Ok(message) => {
                    action_result.message.clone_from(&message);
                    execute_response.message = message;
                    Ok(())
                }
                Err(e) => Result::<(), Error>::Err(e),
            }
        } else {
            match Self::format_execute_response_message(message_template, action_info, None, hasher)
            {
                Ok(message) => {
                    action_result.message.clone_from(&message);
                    execute_response.message = message;
                    Ok(())
                }
                Err(e) => Err(e).err_tip(|| "Could not format message in cache_action_result"),
            }
        };

        // Note: Done in this order because we assume most results will succeed and most configs will
        // either always upload upload historical results or only upload on failure. In which case
        // we can avoid an extra clone of the protos by doing this last with the above assumption.
        let ac_upload_results = if should_upload_ac_results {
            self.upload_ac_results(
                action_info,
                execute_response
                    .result
                    .err_tip(|| "No result set in cache_action_result")?,
                hasher,
            )
            .await
        } else {
            Ok(())
        };
        upload_historical_results_with_message_result.merge(ac_upload_results)
    }
}

#[cfg(target_os = "linux")]
#[derive(Copy, Clone, Debug)]
pub enum UseNamespaces {
    No,
    Yes,
    /// Also unshare the mount namespace. With `isolate_tmp` each action gets
    /// a private `/tmp`, its own tmp directory bound over `/tmp`, on top of
    /// the masked root action directory.
    YesAndMount {
        isolate_tmp: bool,
    },
}

#[derive(Debug)]
pub struct RunningActionsManagerArgs<'a> {
    pub root_action_directory: String,
    pub execution_configuration: ExecutionConfiguration,
    pub cas_store: Arc<FastSlowStore>,
    pub ac_store: Option<Store>,
    pub historical_store: Store,
    pub upload_action_result_config: &'a UploadActionResultConfig,
    pub max_action_timeout: Duration,
    pub max_upload_timeout: Duration,
    pub max_download_timeout: Duration,
    pub max_cleanup_wait: Duration,
    pub max_cleanup_backoff: Duration,
    pub timeout_handled_externally: bool,
    pub directory_cache: Option<Arc<crate::directory_cache::DirectoryCache>>,
    /// When true, every digest in an active action's input Merkle closure is
    /// leased in the locally eviction-managed CAS tiers until the action's
    /// cleanup completes. While leases are held, those tiers may temporarily
    /// exceed their configured `max_bytes` / `max_count` eviction limits.
    pub active_input_leases: bool,
    #[cfg(target_os = "linux")]
    pub readonly_input_mounts: Vec<String>,
    #[cfg(target_os = "linux")]
    pub use_namespaces: UseNamespaces,
}

/// The mark that an operation's directory is being cleaned; dropping it
/// clears the mark and wakes whoever waits for it.
#[derive(Debug)]
pub struct CleanupGuard {
    manager: Weak<RunningActionsManagerImpl>,
    operation_id: OperationId,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let Some(manager) = self.manager.upgrade() else {
            return;
        };
        let mut cleaning = manager.cleaning_up_operations.lock();
        cleaning.remove(&self.operation_id);
        manager.cleanup_complete_notify.notify_waiters();
    }
}

/// Holds state info about what is being executed and the interface for interacting
/// with actions while they are running.
#[derive(Debug)]
pub struct RunningActionsManagerImpl {
    root_action_directory: String,
    execution_configuration: ExecutionConfiguration,
    cas_store: Arc<FastSlowStore>,
    filesystem_store: Arc<FilesystemStore>,
    upload_action_results: UploadActionResults,
    max_action_timeout: Duration,
    max_upload_timeout: Duration,
    max_download_timeout: Duration,
    timeout_handled_externally: bool,
    /// The container's memory limit, the yardstick for calling a SIGKILL
    /// nobody here sent an OOM kill.
    pod_memory_limit_kb: Option<u64>,
    #[cfg(target_os = "linux")]
    use_namespaces: UseNamespaces,
    /// The process table every action's resource-usage sampler shares.
    process_table: Arc<ProcessTableCache>,
    running_actions: Mutex<HashMap<OperationId, Weak<RunningActionImpl>>>,
    /// Set once the memory pressure monitor has been started; it starts
    /// with the first action, so a manager that never runs one never
    /// reads the cgroup.
    pressure_monitor_started: AtomicBool,
    // Note: We don't use Notify because we need to support a .wait_for()-like function, which
    // Notify does not support.
    action_done_tx: watch::Sender<()>,
    callbacks: Callbacks,
    metrics: Arc<Metrics>,
    /// The account of the work volume the disk guard admits by. An action
    /// is in it from the guard passing to `cleanup_action`.
    disk: crate::disk::DiskAccountant,
    /// Track operations being cleaned up to avoid directory collisions during action retries.
    /// When an action fails and is retried on the same worker, we need to ensure the previous
    /// attempt's directory is fully cleaned up before creating a new one.
    /// See: <https://github.com/TraceMachina/nativelink/issues/1859>
    cleaning_up_operations: Mutex<HashSet<OperationId>>,
    max_cleanup_wait: Duration,
    max_cleanup_backoff: Duration,
    /// Notify waiters when a cleanup operation completes. This is used in conjunction with
    /// `cleaning_up_operations` to coordinate directory cleanup and creation.
    cleanup_complete_notify: Arc<Notify>,
    /// Optional directory cache for improving performance by caching reconstructed
    /// input directories and using hardlinks.
    directory_cache: Option<Arc<crate::directory_cache::DirectoryCache>>,
    /// Whether active action inputs are leased against eviction in the local
    /// CAS tiers. A worker always asks for it.
    active_input_leases: bool,
    /// The pool every input fetch draws a permit from, shared by all the
    /// actions this worker stages; see
    /// `ExecutionConfiguration::max_concurrent_input_downloads`.
    input_downloads: Semaphore,
    /// The pool every output file's upload draws a permit from, shared by
    /// all the actions this worker uploads.
    uploads: Arc<Semaphore>,
    /// The permits `uploads` was given in all.
    upload_permits: AtomicUsize,
    #[cfg(target_os = "linux")]
    readonly_input_mounts: Vec<String>,
    persistent_worker_pool: PersistentWorkerPool,
    /// Retires idle persistent workers; ends with the manager.
    _persistent_worker_sweeper: JoinHandleDropGuard<()>,
    buck2_captures: Mutex<HashMap<OperationId, Buck2FileCapture>>,
    /// The permits every action's directory walk shares.
    walk_pool: Arc<crate::disk::WalkPool>,
    /// What `check_volumes` worked out to advertise, plus one; 0 for none.
    derived_disk_kb: AtomicU64,
}

impl RunningActionsManagerImpl {
    /// Reads, once at start, what the work directory, the store and the
    /// directory cache sit on, says so when it is an overlay, and leaves
    /// out of the account a cache on another device.
    pub async fn check_volumes(self: &Arc<Self>) {
        let probe = self.disk.probe();
        let mut paths = vec![
            ("work directory", self.root_action_directory.clone()),
            ("store", self.filesystem_store.content_path().to_string()),
        ];
        if let Some(directory_cache) = &self.directory_cache {
            paths.push((
                "directory cache",
                directory_cache.cache_root().to_string_lossy().into_owned(),
            ));
        }
        let manager = self.clone();
        let overlay = crate::blocking::off_runtime("disk_volumes", move || {
            manager.disk.check_devices();
            let paths: Vec<(&str, &str)> = paths
                .iter()
                .map(|(what, path)| (*what, path.as_str()))
                .collect();
            crate::disk::report_volumes(probe.as_ref(), &paths)
        })
        .await
        .unwrap_or(false);
        self.disk.set_overlay(overlay);
        // The disk to advertise, read once: the capacity and the budgets it
        // comes from do not change under a running worker.
        let (probe, root) = (self.disk.probe(), self.disk.root().to_string());
        if let Ok(Some(stat)) =
            crate::blocking::off_runtime("disk_capacity", move || probe.stat(&root)).await
            && let Some(derived_kb) = self.disk.derived_action_room_kb(stat)
        {
            self.derived_disk_kb
                .store(derived_kb.saturating_add(1), Ordering::Relaxed);
        }
        self.metrics
            .disk_on_overlay
            .store(u64::from(overlay), Ordering::Relaxed);
    }

    /// Whether `check_volumes` found an overlay filesystem.
    pub fn on_overlay(&self) -> bool {
        self.disk.on_overlay()
    }

    /// The account of the work volume.
    pub const fn disk(&self) -> &crate::disk::DiskAccountant {
        &self.disk
    }

    /// The permits the actions' periodic directory walks share.
    pub const fn walk_pool(&self) -> &Arc<crate::disk::WalkPool> {
        &self.walk_pool
    }

    /// One turn of the disk account, every second: read the volume, shrink
    /// or regrow the caches, and publish the room for the keepalive.
    pub async fn refresh_disk(&self) {
        let (probe, root) = (self.disk.probe(), self.disk.root().to_string());
        let stat = crate::blocking::off_runtime("disk_refresh", move || probe.stat(&root))
            .await
            .ok()
            .flatten();
        if let Some(stat) = stat {
            match self.disk.control(stat, std::time::Instant::now()).await {
                crate::disk::ControlOutcome::Stepped {
                    shortfall_kb,
                    evicted_kb,
                } => {
                    self.metrics
                        .disk_shortfall_kb
                        .store(shortfall_kb, Ordering::Relaxed);
                    info!(
                        shortfall_kb,
                        evicted_kb, "Work volume short of space; evicted from the caches"
                    );
                }
                crate::disk::ControlOutcome::Ineffective {
                    evicted_kb,
                    freed_kb,
                } => {
                    self.metrics.disk_evictions_ineffective.inc();
                    warn!(
                        evicted_kb,
                        freed_kb,
                        "Evicting from the caches freed little of what it evicted; lowering nothing for a while"
                    );
                }
                crate::disk::ControlOutcome::Holding { shortfall_kb } => self
                    .metrics
                    .disk_shortfall_kb
                    .store(shortfall_kb, Ordering::Relaxed),
                crate::disk::ControlOutcome::Off
                | crate::disk::ControlOutcome::Steady
                | crate::disk::ControlOutcome::Waiting
                | crate::disk::ControlOutcome::Regrew => {
                    self.metrics.disk_shortfall_kb.store(0, Ordering::Relaxed);
                }
            }
        }
        if let Some(stat) = stat
            && let Some((operation_id, reserved_kb, written_kb)) =
                self.disk.pressure_kill(stat).await
        {
            warn!(
                %operation_id,
                reserved_kb,
                written_kb,
                "Work volume short under its limit with nothing left to evict; ending the action furthest past its disk reservation"
            );
        }
        let room_kb = self.disk.publish(stat);
        self.metrics
            .disk_room_kb
            .store(room_kb.unwrap_or(0), Ordering::Relaxed);
    }

    /// How this manager runs actions, as it was built.
    pub const fn execution_configuration(&self) -> &ExecutionConfiguration {
        &self.execution_configuration
    }

    /// Whether this manager leases the inputs of its running actions.
    pub const fn leases_active_inputs(&self) -> bool {
        self.active_input_leases
    }

    /// Permits free in the input fetch pool right now; with nothing staging,
    /// the pool's size.
    pub fn free_input_downloads(&self) -> usize {
        self.input_downloads.available_permits()
    }

    /// Permits free in the upload pool right now.
    pub fn free_uploads(&self) -> usize {
        self.uploads.available_permits()
    }

    pub fn new_with_callbacks(
        args: RunningActionsManagerArgs<'_>,
        callbacks: Callbacks,
    ) -> Result<Self, Error> {
        #[cfg(target_os = "linux")]
        {
            crate::input_mounts::validate_paths(&args.readonly_input_mounts)?;
            if !args.readonly_input_mounts.is_empty()
                && (!matches!(args.use_namespaces, UseNamespaces::YesAndMount { .. })
                    || args.directory_cache.is_none())
            {
                return Err(make_err!(
                    Code::InvalidArgument,
                    "Read-only input mounts require Linux mount namespaces and a directory cache"
                ));
            }
        }
        // Sadly because of some limitations of how Any works we need to clone more times than optimal.
        let filesystem_store = args
            .cas_store
            .fast_store()
            .downcast_ref::<FilesystemStore>(None)
            .err_tip(
                || "Expected FilesystemStore store for .fast_store() in RunningActionsManagerImpl",
            )?
            .get_arc()
            .err_tip(|| "FilesystemStore's internal Arc was lost")?;
        let (action_done_tx, _) = watch::channel(());
        let mut args = args;
        if args.execution_configuration.max_captured_output_bytes == 0 {
            args.execution_configuration.max_captured_output_bytes =
                DEFAULT_MAX_CAPTURED_OUTPUT_BYTES;
        }
        let persistent_worker_pool = PersistentWorkerPool::new_with_leaves(
            args.execution_configuration.persistent_workers.pool,
            args.execution_configuration.cgroup_leaves.clone(),
        );
        let persistent_worker_sweeper = persistent_worker_pool.spawn_sweeper();
        let input_downloads =
            input_download_pool(args.execution_configuration.max_concurrent_input_downloads);
        let mut disk_consumers: Vec<Arc<dyn crate::disk::DiskConsumer>> =
            vec![filesystem_store.clone()];
        if let Some(directory_cache) = &args.directory_cache {
            disk_consumers.push(directory_cache.clone());
        }
        let disk = crate::disk::DiskAccountant::new(
            args.root_action_directory.clone(),
            args.execution_configuration.disk.clone(),
            disk_consumers,
        );
        disk.set_controls(args.active_input_leases);
        Ok(Self {
            root_action_directory: args.root_action_directory,
            execution_configuration: args.execution_configuration,
            input_downloads,
            uploads: Arc::new(Semaphore::new(UPLOAD_CONCURRENCY)),
            upload_permits: AtomicUsize::new(UPLOAD_CONCURRENCY),
            cas_store: args.cas_store,
            filesystem_store,
            upload_action_results: UploadActionResults::new(
                args.upload_action_result_config,
                args.ac_store,
                args.historical_store,
            )
            .err_tip(|| "During RunningActionsManagerImpl construction")?,
            max_action_timeout: args.max_action_timeout,
            pod_memory_limit_kb: pod_memory_limit_kb(),
            max_upload_timeout: args.max_upload_timeout,
            max_download_timeout: args.max_download_timeout,
            timeout_handled_externally: args.timeout_handled_externally,
            running_actions: Mutex::new(HashMap::new()),
            pressure_monitor_started: AtomicBool::new(false),
            action_done_tx,
            callbacks,
            metrics: Arc::new(Metrics {
                directory_cache: args.directory_cache.as_ref().map(Arc::downgrade),
                ..Default::default()
            }),
            disk,
            cleaning_up_operations: Mutex::new(HashSet::new()),
            max_cleanup_wait: args.max_cleanup_wait,
            max_cleanup_backoff: args.max_cleanup_backoff,
            cleanup_complete_notify: Arc::new(Notify::new()),
            directory_cache: args.directory_cache,
            active_input_leases: args.active_input_leases,
            #[cfg(target_os = "linux")]
            readonly_input_mounts: args.readonly_input_mounts,
            persistent_worker_pool,
            _persistent_worker_sweeper: persistent_worker_sweeper,
            buck2_captures: Mutex::new(HashMap::new()),
            #[cfg(target_os = "linux")]
            use_namespaces: args.use_namespaces,
            process_table: Arc::new(ProcessTableCache::new(RESOURCE_USAGE_SAMPLE_INTERVAL)),
            walk_pool: crate::disk::WalkPool::for_host(),
            derived_disk_kb: AtomicU64::new(0),
        })
    }

    pub fn new(args: RunningActionsManagerArgs<'_>) -> Result<Self, Error> {
        Self::new_with_callbacks(
            args,
            Callbacks {
                now_fn: SystemTime::now,
                sleep_fn: |duration| Box::pin(tokio::time::sleep(duration)),
            },
        )
    }

    /// Fixes a race condition that occurs when an action fails to execute on a worker, and the same worker
    /// attempts to re-execute the same action before the physical cleanup (file is removed) completes.
    /// See this issue for additional details: <https://github.com/TraceMachina/nativelink/issues/1859>
    async fn wait_for_cleanup_if_needed(
        self: &Arc<Self>,
        operation_id: &OperationId,
    ) -> Result<(), Error> {
        let start = Instant::now();
        let mut backoff = Duration::from_millis(10);
        let mut has_waited = false;

        loop {
            // The mark is held for the removal below, so it cannot race the
            // orphan sweep's removal of the same tree; while someone else
            // holds it, this waits.
            let mark = self.perform_cleanup(operation_id.clone());
            if let Some(_cleaning_guard) = mark {
                let action_is_running = self
                    .running_actions
                    .lock()
                    .get(operation_id)
                    .and_then(Weak::upgrade)
                    .is_some();
                if action_is_running {
                    return Err(make_err!(
                        Code::AlreadyExists,
                        "Action with operation_id {} is already running",
                        operation_id
                    ));
                }

                let dir_path =
                    PathBuf::from(&self.root_action_directory).join(operation_id.to_string());

                // Resolving it says whether it is there at all.
                let canonical_dir = match fs::canonicalize(&dir_path).await {
                    Ok(canonical_dir) => canonical_dir,
                    Err(err) if err.code == Code::NotFound => return Ok(()),
                    Err(err) => {
                        return Err(err).err_tip(|| {
                            format!("Failed to canonicalize directory: {}", dir_path.display())
                        });
                    }
                };

                // Safety check: ensure we're only removing directories under root_action_directory
                let canonical_root = fs::canonicalize(&self.root_action_directory)
                    .await
                    .err_tip(|| {
                        format!(
                            "Failed to canonicalize root directory: {}",
                            self.root_action_directory
                        )
                    })?;

                if !canonical_dir.starts_with(&canonical_root) {
                    return Err(make_err!(
                        Code::Internal,
                        "Attempted to remove directory outside of root_action_directory: {}",
                        dir_path.display()
                    ));
                }

                // Directory exists but not being cleaned - remove it
                warn!(
                    "Removing stale directory for {}: {}",
                    operation_id,
                    dir_path.display()
                );
                self.metrics.stale_removals.inc();

                // Try to remove the directory, with one retry on failure
                let remove_result = fs::remove_dir_all(&dir_path).await;
                if let Err(e) = remove_result {
                    // Retry once after a short delay in case the directory is temporarily locked
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    fs::remove_dir_all(&dir_path).await.err_tip(|| {
                        format!(
                            "Failed to remove stale directory {} for retry of {} after retry (original error: {})",
                            dir_path.display(),
                            operation_id,
                            e
                        )
                    })?;
                }
                return Ok(());
            }

            if start.elapsed() > self.max_cleanup_wait {
                self.metrics.cleanup_wait_timeouts.inc();
                warn!(%operation_id, waited=?start.elapsed(), "Timeout waiting for previous operation cleanup");
                return Err(make_err!(
                    Code::DeadlineExceeded,
                    "Timeout waiting for previous operation cleanup: {} (waited {:?})",
                    operation_id,
                    start.elapsed()
                ));
            }

            if !has_waited {
                self.metrics.cleanup_waits.inc();
                has_waited = true;
            }

            trace!(
                "Waiting for cleanup of {} (elapsed: {:?}, backoff: {:?})",
                operation_id,
                start.elapsed(),
                backoff
            );

            tokio::select! {
                () = self.cleanup_complete_notify.notified() => {},
                () = tokio::time::sleep(backoff) => {
                    // Exponential backoff
                    backoff = (backoff * 2).min(self.max_cleanup_backoff);
                },
            }
        }
    }

    fn make_action_directory<'a>(
        &'a self,
        operation_id: &'a OperationId,
    ) -> impl Future<Output = Result<String, Error>> + 'a {
        self.metrics.make_action_directory.wrap(async move {
            let action_directory = format!("{}/{}", self.root_action_directory, operation_id);
            fs::create_dir(&action_directory)
                .await
                .err_tip(|| format!("Error creating action directory {action_directory}"))?;
            Ok(action_directory)
        })
    }

    /// Reads the Action, again after a transient store failure while
    /// `max_download_timeout` leaves room for another attempt. It is the one
    /// store read before `prepare_action`'s own retries: a CAS pod being
    /// replaced refused it on the first attempt, the action failed on the
    /// spot, and the scheduler counted that against the action's retries.
    async fn fetch_action_with_retry(&self, action_digest: DigestInfo) -> Result<Action, Error> {
        let started = Instant::now();
        let deadline = started.checked_add(self.max_download_timeout);
        let mut attempt: u32 = 1;
        let mut retries = PrepareRetries::new(record_prepare_outcome);
        loop {
            let err = match get_and_decode_digest::<Action>(
                self.cas_store.as_ref(),
                action_digest.into(),
            )
            .await
            {
                Ok(action) => {
                    if attempt > 1 {
                        info!(
                            %action_digest,
                            attempt,
                            elapsed_s = started.elapsed().as_secs(),
                            "start_action: action read recovered"
                        );
                    }
                    retries.settle("recovered");
                    return Ok(action);
                }
                Err(err) if is_transient_fetch_error(&err) => err,
                Err(err) => {
                    retries.settle("failed");
                    return Err(err);
                }
            };
            let pause = prepare_retry_pause(attempt, &action_digest);
            if deadline.is_some_and(|deadline| Instant::now() + pause >= deadline) {
                retries.settle("exhausted");
                return Err(err
                    .append(format!(
                        "Reading action {action_digest} failed {attempt} time(s) over {}s; the next retry would start after max_download_timeout",
                        started.elapsed().as_secs()
                    ))
                    .append(STORE_UNREACHABLE_ERROR_TIP));
            }
            warn!(
                %action_digest,
                attempt,
                wait_ms = pause.as_millis(),
                error = %err,
                "start_action: action read failed, retrying"
            );
            retries.retried();
            tokio::time::sleep(pause).await;
            attempt += 1;
        }
    }

    fn create_action_info(
        &self,
        start_execute: StartExecute,
        queued_timestamp: SystemTime,
    ) -> impl Future<Output = Result<(ActionInfo, bool), Error>> + '_ {
        self.metrics.create_action_info.wrap(async move {
            let execute_request = start_execute
                .execute_request
                .err_tip(|| "Expected execute_request to exist in StartExecute")?;
            let action_digest: DigestInfo = execute_request
                .action_digest
                .clone()
                .err_tip(|| "Expected action_digest to exist on StartExecute")?
                .try_into()?;
            let load_start_timestamp = (self.callbacks.now_fn)();
            let action = self
                .fetch_action_with_retry(action_digest)
                .await
                .err_tip(|| "During start_action")
                .map_err(tag_missing_input)?;
            // Read before the Action is consumed; `ActionInfo` does not carry it.
            let do_not_cache = action.do_not_cache;
            let mut action_info = ActionInfo::try_from_action_and_execute_request(
                execute_request,
                action,
                load_start_timestamp,
                queued_timestamp,
            )
            .err_tip(|| "Could not create ActionInfo in create_and_add_action()")?;
            // With enforcement on, the scheduler's view of the properties
            // replaces the client's: a hint or cold-start reservation the
            // scheduler placed this action by only exists there, and what
            // is enforced (and exported to the environment) has to be the
            // number the ledger charged. Off, the worker keeps reading the
            // client's copy as it always did, so an upgrade changes no
            // action's environment on its own.
            if self.execution_configuration.resource_enforcement.is_some()
                && let Some(platform) = start_execute.platform
            {
                for property in platform.properties {
                    action_info
                        .platform_properties
                        .insert(property.name, property.value);
                }
            }
            Ok((action_info, do_not_cache))
        })
    }

    /// Removes action directories under the root that no running action
    /// owns and that have not been touched for `max_cleanup_wait`. Only a
    /// directory named the way this worker names one, for an operation id
    /// in the form a scheduler gives it, is the sweep's: anything else under
    /// the root (a mount, a cache, a persistent worker's files, an
    /// operator's) is left alone. A
    /// cleanup that failed (the store was down, the process restarted
    /// mid-removal) leaves its directory behind, and it counts against the
    /// pod's disk until something removes it. A directory that will not go
    /// is logged and counted and the sweep carries on, or one stubborn
    /// entry would stop every sweep at the same place. Returns how many
    /// were removed; the error is for the listing itself failing.
    ///
    /// A directory is named for its operation, and a retry of that
    /// operation may be starting at any moment. The retry's
    /// `wait_for_cleanup_if_needed` waits while the operation is marked as
    /// cleaning, so the sweep takes that mark for the removal and reads
    /// ownership and age under it; a mark already held is the action's own
    /// cleanup, which finishes the job.
    pub async fn sweep_orphaned_directories(self: &Arc<Self>) -> Result<usize, Error> {
        let (_permit, dir_handle) = fs::read_dir(&self.root_action_directory)
            .await
            .err_tip(|| format!("Reading {} for orphans", self.root_action_directory))?
            .into_inner();
        let mut dir_stream = ReadDirStream::new(dir_handle);
        let now = SystemTime::now();
        let mut removed = 0;
        while let Some(entry) = dir_stream.next().await {
            let entry = entry.err_tip(|| "Iterating action root for orphans")?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_operation_directory_name(&name) {
                continue;
            }
            // A running action's directory is not the sweep's to touch, and
            // its cleanup waits on the mark, so the mark is taken only for
            // an unowned directory and given back at once if the directory
            // became owned in between: an action that starts and ends
            // inside that window then cleans up as usual, not later.
            let is_owned = || {
                self.running_actions
                    .lock()
                    .keys()
                    .any(|operation_id| operation_id.to_string() == name)
            };
            if is_owned() {
                continue;
            }
            let Some(_cleaning_guard) = self.perform_cleanup(OperationId::from(name.as_str()))
            else {
                continue;
            };
            if is_owned() {
                continue;
            }
            let path = entry.path();
            // Not followed: a symlink under the root is not an action
            // directory, whatever it points at.
            let Ok(metadata) = fs::symlink_metadata(&path).await else {
                continue;
            };
            if !metadata.is_dir() {
                continue;
            }
            // Young directories may belong to an action between creation and
            // registration; only settled ones are orphans.
            let age = metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .unwrap_or(Duration::MAX);
            if age < self.max_cleanup_wait {
                continue;
            }
            warn!(path = %path.display(), age_secs = age.as_secs(), "Removing orphaned action directory");
            match fs::remove_dir_all(&path).await {
                Ok(()) => {
                    self.metrics.orphan_removals.inc();
                    removed += 1;
                }
                Err(err) => {
                    self.metrics.orphan_removal_failures.inc();
                    warn!(path = %path.display(), ?err, "Could not remove orphaned action directory");
                }
            }
        }
        Ok(removed)
    }

    fn cleanup_action(&self, operation_id: &OperationId) -> Result<(), Error> {
        // The guard must be dropped before notifying: `send_modify` takes
        // the watch channel's internal lock, and a `wait_for` closure that
        // takes `running_actions` runs while holding that same lock, so
        // notifying while holding `running_actions` is an ABBA deadlock
        // (issue #2672). There is no lost wakeup in the gap: the removal
        // happens-before the notify.
        let result = {
            let mut running_actions = self.running_actions.lock();
            running_actions.remove(operation_id).err_tip(|| {
                format!(
                    "Expected operation id '{operation_id}' to exist in RunningActionsManagerImpl"
                )
            })
        };
        self.disk.release(operation_id);
        // No need to copy anything, we just are telling the receivers an event happened.
        self.action_done_tx.send_modify(|()| {});
        result.map(|_| ())
    }

    // Note: We do not capture metrics on this call, only `.kill_all()`.
    // Important: When the future returns the process may still be running.
    async fn kill_operation(action: Arc<RunningActionImpl>) {
        warn!(
            operation_id = ?action.operation_id,
            "Sending kill to running operation",
        );
        // The token first: a phase waiting on it (a fetch, an upload) ends
        // now, whether or not the command ever started.
        action.kill_token.send_replace(true);
        let kill_channel_tx = {
            let mut action_state = action.state.lock();
            action_state.kill_channel_tx.take()
        };
        if let Some(kill_channel_tx) = kill_channel_tx
            && kill_channel_tx.send(()).is_err()
        {
            error!(
                operation_id = ?action.operation_id,
                "Error sending kill to running operation",
            );
        }
    }

    /// Marks the operation as being cleaned and returns the guard that
    /// clears the mark, or `None` when another cleanup already holds it.
    ///
    /// The guard is built only after the lock is released: its `Drop` takes
    /// the same lock, so a guard made under it and thrown away (as
    /// `then_some` did, whatever the insert said) deadlocked the thread on
    /// its own mutex and, one by one, every runtime thread that then came to
    /// clean up or start an action, while the worker's keepalives kept it
    /// looking alive. The orphan sweep made the double mark routine: it marks
    /// every directory it visits, and a directory whose action is mid-cleanup
    /// is already marked.
    pub fn perform_cleanup(self: &Arc<Self>, operation_id: OperationId) -> Option<CleanupGuard> {
        let inserted = self
            .cleaning_up_operations
            .lock()
            .insert(operation_id.clone());
        inserted.then(|| CleanupGuard {
            manager: Arc::downgrade(self),
            operation_id,
        })
    }

    /// Takes the cleanup mark, waiting for whoever holds it to let go. The
    /// wait is armed before the mark is tried, so a release in between is
    /// not missed.
    pub async fn take_cleanup_mark(self: &Arc<Self>, operation_id: OperationId) -> CleanupGuard {
        loop {
            let notified = self.cleanup_complete_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(guard) = self.perform_cleanup(operation_id.clone()) {
                return guard;
            }
            notified.await;
        }
    }
}

impl RunningActionsManagerImpl {
    /// Starts the memory pressure monitor once, when a pressure kill is
    /// configured. It holds a weak reference, so it ends with the manager.
    fn ensure_memory_pressure_monitor(self: &Arc<Self>) {
        let Some(policy) = self
            .execution_configuration
            .resource_enforcement
            .as_ref()
            .and_then(|enforcement| enforcement.pressure_kill)
        else {
            return;
        };
        if self
            .pressure_monitor_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            let manager = Arc::downgrade(self);
            background_spawn!(
                "memory_pressure_monitor",
                memory_pressure_monitor(manager, policy)
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = policy;
            info!(
                "memory.pressure is a Linux cgroup v2 file; the memory pressure kill is off on this platform"
            );
        }
    }
}

/// Whether `name` is one this worker gives an action directory: the
/// operation id, which a scheduler makes a UUID, in its canonical form.
fn is_operation_directory_name(name: &str) -> bool {
    matches!(OperationId::from(name), OperationId::Uuid(uuid) if uuid.to_string() == name)
}

/// The `memory.pressure` the worker-wide rule reads: with cgroup leaves,
/// that of the cgroup holding every action, which none of the worker's own
/// page cache is charged to; otherwise the worker's own.
#[cfg(target_os = "linux")]
pub fn monitored_pressure_file(
    actions: Option<&Path>,
) -> Result<PathBuf, crate::capacity::NoPressureFile> {
    actions.map_or_else(crate::capacity::memory_pressure_file, |actions| {
        Ok(actions.join("memory.pressure"))
    })
}

/// Kills each action whose own leaf has stalled on memory near its own
/// limit for the policy's window (see [`crate::cgroup_leaf::LeafStall`]).
#[cfg(target_os = "linux")]
async fn kill_leaves_stalled_at_their_limit(
    manager: &RunningActionsManagerImpl,
    policy: &PressureKill,
    stalls: &mut HashMap<OperationId, crate::cgroup_leaf::LeafStall>,
) {
    let running: Vec<(Arc<RunningActionImpl>, PathBuf)> = manager
        .running_actions
        .lock()
        .values()
        .filter_map(Weak::upgrade)
        .filter_map(|action| {
            let leaf = action.memory_watch.leaf_path()?;
            Some((action, leaf))
        })
        .collect();
    stalls.retain(|id, _| running.iter().any(|(action, _)| &action.operation_id == id));
    let leaves: Vec<PathBuf> = running.iter().map(|(_, leaf)| leaf.clone()).collect();
    let Ok(readings) = crate::blocking::off_runtime("leaf_pressure", move || {
        leaves
            .iter()
            .map(|leaf| crate::cgroup_leaf::read_stall(leaf))
            .collect::<Vec<_>>()
    })
    .await
    else {
        return;
    };
    let now = Instant::now();
    for ((action, _), reading) in running.iter().zip(readings) {
        let Some((total_usec, near_limit)) = reading else {
            continue;
        };
        let stall = stalls
            .entry(action.operation_id.clone())
            .or_insert_with(|| {
                crate::cgroup_leaf::LeafStall::new(policy.full_avg10_percent, policy.after)
            });
        if stall.observe(total_usec, near_limit, now) && !action.memory_watch.kill_requested() {
            warn!(
                operation_id = ?action.operation_id,
                "An action stalled on memory at its own limit; killing it"
            );
            action.request_memory_pressure_kill(policy.full_avg10_percent);
        }
    }
}

/// Reads the worker cgroup's `memory.pressure` every few seconds and, once
/// its `full avg10` has stayed at or above the policy's percent for the
/// policy's duration, asks the running action with the largest last sample
/// to end (see [`PressureWindow`] and [`pick_pressure_victim`]). The kill
/// reaches the scheduler as a memory kill, so the action comes back with a
/// larger reservation instead of thrashing this worker until it is evicted.
/// Ends when the manager is dropped, or at once when no `memory.pressure`
/// is readable.
#[cfg(target_os = "linux")]
async fn memory_pressure_monitor(manager: Weak<RunningActionsManagerImpl>, policy: PressureKill) {
    let actions = manager.upgrade().and_then(|manager| {
        manager
            .execution_configuration
            .cgroup_leaves
            .as_ref()
            .map(|pool| pool.actions().to_path_buf())
    });
    let mut stalls: HashMap<OperationId, crate::cgroup_leaf::LeafStall> = HashMap::new();
    let path = match monitored_pressure_file(actions.as_deref()) {
        Ok(path) => path,
        // The kill is on by default, so a worker outside a cgroup v2
        // hierarchy gets here without having asked for it.
        Err(crate::capacity::NoPressureFile::Unreadable) => {
            info!(
                "no readable memory.pressure for this worker's cgroup (cgroup v2 only); the memory pressure kill is off"
            );
            return;
        }
        Err(crate::capacity::NoPressureFile::HostWide) => {
            warn!(
                "this worker's cgroup is the root of the cgroup hierarchy, whose memory.pressure is the whole host's; the memory pressure kill is off"
            );
            return;
        }
    };
    info!(
        path = %path.display(),
        full_avg10_percent = policy.full_avg10_percent,
        after_s = policy.after.as_secs(),
        "Memory pressure kill armed"
    );
    let mut window = PressureWindow::new(policy.full_avg10_percent, policy.after);
    loop {
        tokio::time::sleep(MEMORY_PRESSURE_SAMPLE_INTERVAL).await;
        let Some(manager) = manager.upgrade() else {
            return;
        };
        if actions.is_some() {
            kill_leaves_stalled_at_their_limit(&manager, &policy, &mut stalls).await;
        }
        let pressure_file = path.clone();
        let Some(full_avg10) = crate::blocking::off_runtime("memory_pressure", move || {
            std::fs::read_to_string(pressure_file)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|text| crate::capacity::parse_pressure_full_avg10(&text)) else {
            continue;
        };
        if !window.observe(full_avg10, Instant::now()) {
            continue;
        }
        let running: Vec<Arc<RunningActionImpl>> = manager
            .running_actions
            .lock()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        let Some(victim) = pick_pressure_victim(
            running.iter().map(|action| PressureCandidate {
                item: action,
                last_kb: action.memory_watch.last_memory_kb(),
                reserved_kb: action.memory_watch.reserved_memory_kb(),
                kill_requested: action.memory_watch.kill_requested(),
            }),
            manager
                .execution_configuration
                .resource_enforcement
                .as_ref()
                .and_then(|enforcement| enforcement.memory.as_ref())
                .and_then(|memory| memory.largest_reservation_kb)
                .or(manager.pod_memory_limit_kb),
        ) else {
            warn!(
                full_avg10,
                running = running.len(),
                "Worker under sustained memory pressure with no sampled action to kill"
            );
            continue;
        };
        warn!(
            operation_id = ?victim.operation_id,
            full_avg10,
            observed_kb = victim.memory_watch.last_memory_kb(),
            reserved_kb = victim.memory_watch.reserved_memory_kb(),
            running = running.len(),
            "Worker under sustained memory pressure; killing the action furthest over its reservation, or holding the most memory"
        );
        victim.request_memory_pressure_kill(whole_percent(full_avg10));
    }
}

impl RunningActionsManager for RunningActionsManagerImpl {
    type RunningAction = RunningActionImpl;

    async fn create_and_add_action(
        self: &Arc<Self>,
        worker_id: String,
        start_execute: StartExecute,
    ) -> Result<Arc<RunningActionImpl>, Error> {
        self.ensure_memory_pressure_monitor();
        self.metrics
            .create_and_add_action
            .wrap(async move {
                let capture_metadata = start_execute.request_metadata.clone();
                let capture_worker = worker_id.clone();
                let capture_digest = start_execute.execute_request.as_ref()
                    .and_then(|request| request.action_digest.as_ref())
                    .map(|digest| digest.hash.clone()).unwrap_or_default();
                let queued_timestamp = start_execute
                    .queued_timestamp
                    .and_then(|time| time.try_into().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                let operation_id = start_execute
                    .operation_id.as_str().into();
                let (action_info, do_not_cache) =
                    self.create_action_info(start_execute, queued_timestamp).await?;
                debug!(
                    ?action_info,
                    "Worker received action",
                );
                // Wait for any previous cleanup to complete before creating directory
                self.wait_for_cleanup_if_needed(&operation_id).await?;
                let action_directory = self.make_action_directory(&operation_id).await?;
                let execution_metadata = ExecutionMetadata {
                    worker: worker_id,
                    queued_timestamp: action_info.insert_timestamp,
                    worker_start_timestamp: action_info.load_timestamp,
                    worker_completed_timestamp: SystemTime::UNIX_EPOCH,
                    input_fetch_start_timestamp: SystemTime::UNIX_EPOCH,
                    input_fetch_completed_timestamp: SystemTime::UNIX_EPOCH,
                    execution_start_timestamp: SystemTime::UNIX_EPOCH,
                    execution_completed_timestamp: SystemTime::UNIX_EPOCH,
                    output_upload_start_timestamp: SystemTime::UNIX_EPOCH,
                    output_upload_completed_timestamp: SystemTime::UNIX_EPOCH,
                };
                let timeout = if action_info.timeout.is_zero() || self.timeout_handled_externally {
                    self.max_action_timeout
                } else {
                    action_info.timeout
                };
                // REAPI lets a server clamp a timeout over its maximum; the
                // client asked for more time, not for a rejection.
                let timeout = if timeout > self.max_action_timeout {
                    info!(
                        ?operation_id,
                        requested_s = timeout.as_secs_f32(),
                        max_s = self.max_action_timeout.as_secs_f32(),
                        "Action timeout clamped to the worker maximum"
                    );
                    self.max_action_timeout
                } else {
                    timeout
                };
                let running_action = Arc::new(RunningActionImpl::new(
                    execution_metadata,
                    operation_id.clone(),
                    action_directory,
                    action_info,
                    do_not_cache,
                    timeout,
                    self.clone(),
                ));
                {
                    let mut running_actions = self.running_actions.lock();
                    // Check if action already exists and is still alive
                    if let Some(existing_weak) = running_actions.get(&operation_id)
                        && let Some(_existing_action) = existing_weak.upgrade() {
                            return Err(make_err!(
                                Code::AlreadyExists,
                                "Action with operation_id {} is already running",
                                operation_id
                            ));
                    }
                    running_actions.insert(operation_id.clone(), Arc::downgrade(&running_action));
                    running_action
                        .has_manager_entry
                        .store(true, Ordering::Release);
                }
                if let Some(config) = &self.execution_configuration.buck2_file_capture
                    && Buck2FileCapture::eligible(capture_metadata.as_ref()) {
                    // The directory exists already. A cancelled registration must
                    // take the same Drop cleanup path as a prepared action.
                    running_action.did_cleanup.store(false, Ordering::Release);
                    match Buck2FileCapture::start(
                        config,
                        capture_metadata.as_ref(),
                        &capture_worker,
                        &operation_id.to_string(),
                        &capture_digest,
                    ).await {
                        Ok(Some(capture)) => {
                            self.buck2_captures.lock().insert(operation_id, capture);
                        }
                        Ok(None) => {}
                        Err(err) => {
                            warn!(%operation_id, ?err, "Buck2 container file capture could not start");
                        }
                    }
                }
                Ok(running_action)
            })
            .await
    }

    async fn cache_action_result(
        &self,
        action_info: DigestInfo,
        action_result: &mut ActionResult,
        hasher: DigestHasherFunc,
        do_not_cache: bool,
    ) -> Result<(), Error> {
        self.metrics
            .cache_action_result
            .wrap(self.upload_action_results.cache_action_result(
                action_info,
                action_result,
                hasher,
                do_not_cache,
            ))
            .await
    }

    async fn kill_operation(&self, operation_id: &OperationId) -> Result<(), Error> {
        let running_action = {
            let running_actions = self.running_actions.lock();
            running_actions
                .get(operation_id)
                .and_then(Weak::upgrade)
                .ok_or_else(|| make_input_err!("Failed to get running action {operation_id}"))?
        };
        Self::kill_operation(running_action).await;
        Ok(())
    }

    // Note: When the future returns the process should be fully killed and cleaned up.
    async fn kill_all(&self) {
        self.metrics
            .kill_all
            .wrap_no_capture_result(async move {
                let kill_operations: Vec<Arc<RunningActionImpl>> = {
                    let running_actions = self.running_actions.lock();
                    running_actions.values().filter_map(Weak::upgrade).collect()
                };
                let mut kill_futures: FuturesUnordered<_> = kill_operations
                    .into_iter()
                    .map(Self::kill_operation)
                    .collect();
                while kill_futures.next().await.is_some() {}
            })
            .await;
        // Wait for the running actions to drain. Deliberately NOT
        // `wait_for(|()| ...)`: that closure runs while the watch channel's
        // internal lock is held, so taking `running_actions` inside it
        // deadlocks with anyone notifying the channel while holding
        // `running_actions` (issue #2672). Checking outside the channel's
        // lock loses no wakeup: `changed()` reports any version bump since
        // the last check, and `cleanup_action` removes before it notifies.
        let mut action_done_rx = self.action_done_tx.subscribe();
        loop {
            if self.running_actions.lock().is_empty() {
                break;
            }
            // The only sender lives on `self`, so this cannot error; if it
            // ever did, giving up the wait is still the safe answer.
            if action_done_rx.changed().await.is_err() {
                break;
            }
        }
    }

    #[inline]
    fn metrics(&self) -> &Arc<Metrics> {
        &self.metrics
    }

    fn memory_peaks(&self) -> Vec<(String, u64)> {
        self.running_actions
            .lock()
            .iter()
            .filter_map(|(operation_id, action)| {
                let peak_kb = action.upgrade()?.memory_watch.peak_memory_kb();
                (peak_kb > 0).then(|| (operation_id.to_string(), peak_kb))
            })
            .collect()
    }

    fn free_disk_kb(&self) -> Option<u64> {
        self.execution_configuration
            .resource_enforcement
            .as_ref()?
            .disk_property_name
            .as_ref()?;
        self.disk.room_kb()
    }

    fn derived_disk_kb(&self) -> Option<u64> {
        self.derived_disk_kb.load(Ordering::Relaxed).checked_sub(1)
    }

    fn upload_backlog_bytes(&self) -> Option<u64> {
        Some(self.metrics.upload_backlog_bytes.load(Ordering::Relaxed))
    }

    /// Grows the upload pool to each slot's share; it never shrinks, so an
    /// upload under way keeps what it was given.
    fn registered_slots(&self, max_inflight_tasks: u64) {
        let want = usize::try_from(max_inflight_tasks)
            .unwrap_or(usize::MAX)
            .saturating_mul(ACTION_UPLOAD_CONCURRENCY)
            .clamp(UPLOAD_CONCURRENCY, Semaphore::MAX_PERMITS);
        let had = self.upload_permits.fetch_max(want, Ordering::Relaxed);
        if want > had {
            self.uploads.add_permits(want - had);
        }
    }

    fn registered_disk(&self, advertised_kb: Option<u64>, scheduler_property: Option<&str>) {
        // A typed figure above what the volume leaves once the reserve and
        // the caches have theirs cannot be kept: held to it, the cache
        // controller would give the actions the caches' space for good.
        let derived_kb = self.derived_disk_kb();
        let advertised_kb = match (advertised_kb, derived_kb) {
            (Some(typed_kb), Some(derived_kb)) if typed_kb > derived_kb => {
                if self.disk.action_room_kb() != Some(derived_kb) {
                    warn!(
                        typed_kb,
                        derived_kb,
                        "The disk typed for this worker's actions is more than its volume leaves after the reserve and the caches' budgets; holding actions to the smaller figure"
                    );
                }
                Some(derived_kb)
            }
            (advertised_kb, _) => advertised_kb,
        };
        if let Some(advertised_kb) = advertised_kb
            && advertised_kb < crate::disk::DISK_FLOOR_KB
            && self.disk.action_room_kb() != Some(advertised_kb)
        {
            error!(
                advertised_kb,
                floor_kb = crate::disk::DISK_FLOOR_KB,
                "This worker advertises less disk for actions than the disk floor, so a scheduler that vetoes on disk never sends it anything. Give it a larger volume, or smaller store and directory cache budgets"
            );
        }
        self.disk.set_action_room_kb(advertised_kb);
        self.disk.set_scheduler_property(scheduler_property);
    }
}

#[derive(Debug, Default, MetricsComponent)]
pub struct Metrics {
    #[metric(help = "Stats about the create_and_add_action command.")]
    create_and_add_action: AsyncCounterWrapper,
    #[metric(help = "Stats about the cache_action_result command.")]
    cache_action_result: AsyncCounterWrapper,
    #[metric(help = "Stats about the kill_all command.")]
    kill_all: AsyncCounterWrapper,
    #[metric(help = "Stats about the create_action_info command.")]
    create_action_info: AsyncCounterWrapper,
    #[metric(help = "Stats about the make_work_directory command.")]
    make_action_directory: AsyncCounterWrapper,
    #[metric(help = "Stats about the prepare_action command.")]
    prepare_action: AsyncCounterWrapper,
    #[metric(help = "Stats about the execute command.")]
    execute: AsyncCounterWrapper,
    #[metric(help = "Stats about the upload_results command.")]
    upload_results: AsyncCounterWrapper,
    #[metric(help = "Stats about the cleanup command.")]
    cleanup: AsyncCounterWrapper,
    #[metric(help = "Stats about the get_finished_result command.")]
    get_finished_result: AsyncCounterWrapper,
    #[metric(help = "Number of times an action waited for cleanup to complete.")]
    cleanup_waits: CounterWithTime,
    #[metric(help = "Number of stale directories removed during action retries.")]
    stale_removals: CounterWithTime,
    #[metric(help = "Orphaned action directories removed by the periodic sweep.")]
    orphan_removals: CounterWithTime,
    #[metric(help = "Orphaned action directories the sweep could not remove.")]
    orphan_removal_failures: CounterWithTime,
    #[metric(help = "Number of timeouts while waiting for cleanup to complete.")]
    cleanup_wait_timeouts: CounterWithTime,
    #[metric(help = "Stats about the get_proto_command_from_store command.")]
    get_proto_command_from_store: AsyncCounterWrapper,
    #[metric(help = "Stats about the download_to_directory command.")]
    download_to_directory: AsyncCounterWrapper,
    #[metric(help = "Stats about the prepare_output_files command.")]
    prepare_output_files: AsyncCounterWrapper,
    #[metric(help = "Stats about the prepare_output_paths command.")]
    prepare_output_paths: AsyncCounterWrapper,
    #[metric(help = "Stats about the child_process command.")]
    child_process: AsyncCounterWrapper,
    #[metric(help = "Stats about the child_process_success_error_code command.")]
    child_process_success_error_code: CounterWithTime,
    #[metric(help = "Stats about the child_process_failure_error_code command.")]
    child_process_failure_error_code: CounterWithTime,
    #[metric(help = "Total time spent uploading stdout.")]
    upload_stdout: AsyncCounterWrapper,
    #[metric(help = "Total time spent uploading stderr.")]
    upload_stderr: AsyncCounterWrapper,
    #[metric(help = "Total number of task timeouts.")]
    task_timeouts: CounterWithTime,
    #[metric(help = "Actions killed for exceeding their memory reservation.")]
    memory_reservation_kills: CounterWithTime,
    #[metric(help = "Actions killed because the worker's cgroup stayed under memory pressure.")]
    memory_pressure_kills: CounterWithTime,
    #[metric(
        help = "Actions measured by sampling their processes because their cgroup leaf could not be used."
    )]
    cgroup_leaf_fallbacks: CounterWithTime,
    #[metric(
        help = "Removed cgroup leaves the kernel still keeps, as of the last action started."
    )]
    cgroup_dying_leaves: AtomicU64,
    #[metric(help = "Bytes of output files the uploads have reached and not yet sent.")]
    upload_backlog_bytes: AtomicU64,
    #[metric(
        help = "Actions the kernel killed when the worker's actions together reached their memory bound."
    )]
    cgroup_bound_kills: CounterWithTime,
    #[metric(help = "Actions refused because their disk reservation exceeded the free space.")]
    disk_guard_refusals: CounterWithTime,
    #[metric(help = "Actions killed for writing past their disk reservation.")]
    disk_reservation_kills: CounterWithTime,
    #[metric(
        help = "Actions killed because the work volume ran short under its limit with nothing left to evict."
    )]
    disk_pressure_kills: CounterWithTime,
    #[metric(
        help = "1 when the work directory, the store or the directory cache is on the container's overlay filesystem."
    )]
    disk_on_overlay: AtomicU64,
    #[metric(help = "KiB of disk the worker could give its next action, as last worked out.")]
    disk_room_kb: AtomicU64,
    #[metric(help = "KiB the work volume is short of, beyond what the caches gave back.")]
    disk_shortfall_kb: AtomicU64,
    #[metric(help = "Evictions from the caches that freed less than half of what they evicted.")]
    disk_evictions_ineffective: CounterWithTime,
    #[metric(help = "Actions served by a pooled persistent worker process.")]
    persistent_worker_dispatches: CounterWithTime,
    #[metric(
        help = "Actions that asked for a persistent worker and ran one-shot instead: pool at capacity, spawn failure or an unsupported protocol."
    )]
    persistent_worker_fallbacks: CounterWithTime,
    #[metric(
        help = "Stats about the input-directory cache (hits, misses, subtree reuse, evictions, size)."
    )]
    directory_cache: Option<Weak<crate::directory_cache::DirectoryCache>>,
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::AtomicU32;

    use nativelink_macro::nativelink_test;
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn only_missing_digest_is_tagged_as_missing_input() {
        let local_error = make_err!(Code::NotFound, "No such file or directory (os error 2)")
            .append("Could not open worker input path");
        assert_eq!(tag_missing_input(local_error.clone()), local_error);
        let missing = make_err!(Code::NotFound, "CAS blob missing").with_context(
            ErrorContext::MissingDigest {
                hash: "abc".to_string(),
                size: 42,
                digest_function: None,
            },
        );
        assert_eq!(
            tag_missing_input(missing.clone()),
            missing.clone().append(MISSING_INPUT_ERROR_TIP)
        );
        let other_error = Error {
            code: Code::Unavailable,
            ..missing
        };
        assert_eq!(tag_missing_input(other_error.clone()), other_error);
    }

    fn test_digest(first_byte: u8) -> DigestInfo {
        let mut hash = [0u8; 32];
        hash[0] = first_byte;
        DigestInfo::new(hash, 1)
    }

    /// Runs `fetch_and_resolve` against a resolve step that fails with
    /// `fail_with` for the first `failures` calls and succeeds after, and
    /// returns the result with how often each step ran.
    async fn drive(failures: u32, fail_with: Code) -> (Result<u32, Error>, u32, u32) {
        let populates = AtomicU32::new(0);
        let resolves = AtomicU32::new(0);
        let result = fetch_and_resolve(
            test_digest(0),
            || async {
                populates.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
            || async {
                let call = resolves.fetch_add(1, Ordering::Relaxed) + 1;
                if call <= failures {
                    return Err(make_err!(fail_with, "resolve attempt {call} failed"));
                }
                Ok(call)
            },
        )
        .await;
        (
            result,
            populates.load(Ordering::Relaxed),
            resolves.load(Ordering::Relaxed),
        )
    }

    /// A tree's file resolutions are all built before any runs, so each one's
    /// size is paid per input file; the fill they might need must not be in it.
    #[test]
    fn fetch_and_resolve_does_not_hold_the_fill_inline() {
        let fill_state = [0u8; 16 * 1024];
        let pending = fetch_and_resolve(
            test_digest(0),
            || async move {
                core::hint::black_box(&fill_state);
                Ok(())
            },
            || async { Ok(()) },
        );
        assert!(
            size_of_val(&pending) < 4096,
            "a pending resolution is {} bytes",
            size_of_val(&pending)
        );
    }

    #[nativelink_test]
    async fn fetch_and_resolve_retries_a_missing_blob() {
        let (result, populates, resolves) = drive(2, Code::NotFound).await;
        assert_eq!(result.unwrap(), 3);
        assert_eq!(populates, 3);
        assert_eq!(resolves, 3);
    }

    #[nativelink_test]
    async fn fetch_and_resolve_gives_up_after_the_last_attempt() {
        let (result, populates, resolves) = drive(3, Code::NotFound).await;
        assert_eq!(result.unwrap_err().code, Code::NotFound);
        assert_eq!(populates, INPUT_FETCH_ATTEMPTS);
        assert_eq!(resolves, INPUT_FETCH_ATTEMPTS);
    }

    #[nativelink_test]
    async fn fetch_and_resolve_returns_other_errors_at_once() {
        let (result, populates, resolves) = drive(1, Code::Internal).await;
        assert_eq!(result.unwrap_err().code, Code::Internal);
        assert_eq!(populates, 1);
        assert_eq!(resolves, 1);
    }

    #[nativelink_test]
    async fn fetch_and_resolve_stops_when_the_fetch_fails() {
        let resolves = AtomicU32::new(0);
        let result: Result<(), Error> = fetch_and_resolve(
            test_digest(0),
            || async { Err(make_err!(Code::Unavailable, "slow store is down")) },
            || async {
                resolves.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )
        .await;
        assert_eq!(result.unwrap_err().code, Code::Unavailable);
        assert_eq!(resolves.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn input_download_pool_takes_the_configured_size() {
        assert_eq!(input_download_pool(7).available_permits(), 7);
        assert_eq!(
            input_download_pool(usize::MAX).available_permits(),
            Semaphore::MAX_PERMITS,
            "a value past what a semaphore holds is clamped, not a panic"
        );
    }

    #[test]
    fn input_fetch_pause_grows_with_the_attempt_and_stays_bounded() {
        let step = Duration::from_millis(INPUT_FETCH_PAUSE_STEP_MS);
        for first_byte in [0u8, 1, 19, 20, 127, 255] {
            let digest = test_digest(first_byte);
            for attempt in 1..INPUT_FETCH_ATTEMPTS {
                let pause = input_fetch_pause(attempt, &digest);
                assert!(pause >= step * attempt, "{pause:?} for attempt {attempt}");
                assert!(
                    pause < step * (attempt + 1),
                    "{pause:?} for attempt {attempt}"
                );
            }
        }
        assert_ne!(
            input_fetch_pause(1, &test_digest(3)),
            input_fetch_pause(1, &test_digest(7))
        );
    }

    #[test]
    fn prepare_retry_pause_doubles_and_stays_under_the_cap() {
        let cap = Duration::from_millis(PREPARE_RETRY_PAUSE_CAP_MS);
        for first_byte in [0u8, 1, 19, 127, 255] {
            let digest = test_digest(first_byte);
            for attempt in 1..=10u32 {
                let base = Duration::from_millis(
                    (PREPARE_RETRY_PAUSE_MS << attempt.saturating_sub(1).min(5))
                        .min(PREPARE_RETRY_PAUSE_CAP_MS),
                );
                let pause = prepare_retry_pause(attempt, &digest);
                assert!(pause <= base, "{pause:?} for attempt {attempt}");
                assert!(pause > base * 3 / 4, "{pause:?} for attempt {attempt}");
                assert!(pause <= cap, "{pause:?} for attempt {attempt}");
            }
        }
        assert_eq!(
            prepare_retry_pause(1, &test_digest(0)),
            Duration::from_secs(1)
        );
        assert_eq!(
            prepare_retry_pause(2, &test_digest(0)),
            Duration::from_secs(2)
        );
        assert_eq!(
            prepare_retry_pause(3, &test_digest(0)),
            Duration::from_secs(4)
        );
        assert_eq!(prepare_retry_pause(9, &test_digest(0)), cap);
        assert_ne!(
            prepare_retry_pause(1, &test_digest(3)),
            prepare_retry_pause(1, &test_digest(7))
        );
    }

    #[test]
    fn transient_fetch_errors_are_the_retrier_codes() {
        for code in [
            Code::Unavailable,
            Code::ResourceExhausted,
            Code::Aborted,
            Code::Internal,
            Code::Unknown,
            Code::DeadlineExceeded,
            Code::DataLoss,
        ] {
            let err = make_err!(code, "store answered 503 ServerBusy");
            assert!(is_transient_fetch_error(&err), "{code:?}");
        }
        for code in [
            Code::NotFound,
            Code::InvalidArgument,
            Code::FailedPrecondition,
            Code::PermissionDenied,
            Code::Unauthenticated,
            Code::Unimplemented,
            Code::OutOfRange,
            Code::AlreadyExists,
            Code::Cancelled,
        ] {
            let err = make_err!(code, "store answered");
            assert!(!is_transient_fetch_error(&err), "{code:?}");
        }
    }

    /// The worker's own disk failing maps to the same codes a store
    /// failure does, but is never retried on this worker. The error
    /// numbers are Linux's (ENOSPC, EPIPE), so that part runs on unix.
    #[test]
    fn an_operating_system_error_is_not_a_transient_fetch_error() {
        #[cfg(target_family = "unix")]
        {
            let disk_full = Error::from(std::io::Error::from_raw_os_error(28));
            assert_eq!(disk_full.code, Code::Unknown);
            assert!(!is_transient_fetch_error(&disk_full), "{disk_full:?}");
            let broken_pipe =
                Error::from(std::io::Error::from_raw_os_error(32)).append("Writing an input");
            assert_eq!(broken_pipe.code, Code::Internal);
            assert!(!is_transient_fetch_error(&broken_pipe), "{broken_pipe:?}");
        }
        // What the standard library prints for any OS error, whatever the
        // platform's number for it.
        let os_error = Error::from(std::io::Error::other(
            "No space left on device (os error 28)",
        ));
        assert_eq!(os_error.code, Code::Internal);
        assert!(!is_transient_fetch_error(&os_error), "{os_error:?}");
        // A store that reset the connection is not this worker's disk.
        let reset = Error::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert_eq!(reset.code, Code::Unavailable);
        assert!(is_transient_fetch_error(&reset), "{reset:?}");
    }

    /// Every retried fetch settles on one terminal outcome, dropped ones
    /// included; a fetch never retried records nothing.
    #[test]
    fn prepare_retries_settle_once() {
        let recorded = std::cell::RefCell::new(Vec::new());
        let record = |outcome: &'static str| recorded.borrow_mut().push(outcome);

        let mut retries = PrepareRetries::new(record);
        retries.retried();
        retries.retried();
        retries.settle("recovered");
        assert_eq!(*recorded.borrow(), vec!["retried", "retried", "recovered"]);

        recorded.borrow_mut().clear();
        PrepareRetries::new(record).settle("failed");
        assert!(recorded.borrow().is_empty(), "no retry, nothing to settle");

        recorded.borrow_mut().clear();
        {
            let mut retries = PrepareRetries::new(record);
            retries.retried();
        }
        assert_eq!(*recorded.borrow(), vec!["retried", "abandoned"]);
    }
}
