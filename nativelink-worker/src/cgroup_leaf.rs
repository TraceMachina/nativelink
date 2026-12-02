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

//! Each action in a cgroup v2 leaf of its own. At start the worker takes
//! its cgroup over: its own processes move to `worker`, and the actions'
//! leaves live under `actions`, bounded together below the worker's limit
//! so that actions overrunning together are killed there, not the worker.

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use tracing::warn;

/// The cgroup files the takeover reads and writes, so it can run against a
/// fake tree in tests.
pub trait CgroupFs {
    fn read(&self, path: &Path) -> io::Result<String>;
    fn write(&self, path: &Path, contents: &str) -> io::Result<()>;
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    fn remove_dir(&self, path: &Path) -> io::Result<()>;
    fn list_dirs(&self, path: &Path) -> io::Result<Vec<PathBuf>>;
    fn exists(&self, path: &Path) -> bool;
}

/// The live cgroup filesystem.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealFs;

impl CgroupFs for RealFs {
    fn read(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }
    fn write(&self, path: &Path, contents: &str) -> io::Result<()> {
        std::fs::write(path, contents)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir(path)
    }
    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_dir(path)
    }
    fn list_dirs(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let mut dirs = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            }
        }
        Ok(dirs)
    }
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// Why the worker did not take its cgroup over. Each leaves it measuring
/// actions by sampling their processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    NotCgroupV2,
    /// The cgroup resolved to the root of the hierarchy, which holds every
    /// process on the host.
    HierarchyRoot,
    ReadOnly,
    NoMemoryController,
    /// The cgroup holds a process that is neither this worker nor one of its
    /// parents: a login session, another service, an exec into the container.
    Shared {
        pid: u32,
    },
    /// Enabling the memory controller kept failing with `EBUSY`.
    Busy,
    Failed {
        step: &'static str,
        error: String,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotCgroupV2 => write!(f, "no cgroup v2 hierarchy"),
            Self::HierarchyRoot => write!(f, "the worker's cgroup is the hierarchy's root"),
            Self::ReadOnly => write!(f, "the cgroup filesystem is read-only (not privileged)"),
            Self::NoMemoryController => write!(f, "no memory controller in the worker's cgroup"),
            Self::Shared { pid } => write!(
                f,
                "the worker's cgroup holds process {pid}, which is not the worker or one of its parents"
            ),
            Self::Busy => write!(f, "enabling the memory controller stayed busy"),
            Self::Failed { step, error } => write!(f, "{step} failed: {error}"),
        }
    }
}

/// The subtree the worker took over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delegated {
    /// The worker's cgroup as it was found: it now holds no process.
    pub root: PathBuf,
    /// Where the actions' leaves live.
    pub actions: PathBuf,
    /// The memory all actions may hold together, when the worker is limited.
    pub bound_kb: Option<u64>,
    /// Leaves an earlier worker process in this cgroup left behind.
    pub swept: usize,
}

/// What the takeover needs besides the tree.
#[derive(Debug)]
pub struct Takeover<'a> {
    pub mount_root: &'a Path,
    /// The worker's cgroup, as `/proc/self/cgroup` resolves it.
    pub own: &'a Path,
    /// This process and its parents: the only processes it may move.
    pub ours: &'a HashSet<u32>,
    /// The worker's own share of a memory limit in KiB. The actions' bound
    /// keeps back at most [`WORKER_RESERVE_KB`] of it, and never more than
    /// half of the limit.
    pub overhead_kb: u64,
}

/// The most the actions' bound keeps back for the worker process. The
/// configured overhead sizes what the worker advertises; held back whole
/// here too, it killed an action the container could hold.
pub const WORKER_RESERVE_KB: u64 = 512 * 1024;

/// What the actions together may hold of a worker limited to `limit_kb`,
/// with `overhead_kb` its configured share.
pub fn actions_bound_kb(limit_kb: u64, overhead_kb: u64) -> u64 {
    limit_kb.saturating_sub(overhead_kb.min(WORKER_RESERVE_KB).min(limit_kb / 2))
}

const WORKER: &str = "worker";
const ACTIONS: &str = "actions";
const ENABLE_TRIES: usize = 5;

/// The pids in a `cgroup.procs` file.
pub fn parse_procs(text: &str) -> Vec<u32> {
    text.split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect()
}

fn failed(step: &'static str) -> impl FnOnce(io::Error) -> Refusal {
    move |err| {
        if err.kind() == io::ErrorKind::ReadOnlyFilesystem {
            Refusal::ReadOnly
        } else {
            Refusal::Failed {
                step,
                error: err.to_string(),
            }
        }
    }
}

fn create_dir_once(fs: &impl CgroupFs, dir: &Path, step: &'static str) -> Result<(), Refusal> {
    match fs.create_dir(dir) {
        Err(err) if err.kind() != io::ErrorKind::AlreadyExists => Err(failed(step)(err)),
        _ => Ok(()),
    }
}

/// Takes the worker's cgroup over: everything in it moves to `worker`, the
/// memory controller is enabled for its children, and `actions` is made and
/// bounded. Refuses, touching nothing, where the cgroup is not the worker's
/// alone. A worker restarted inside a cgroup it already took over starts in
/// `worker`; its parent is the cgroup, and the old leaves are swept.
pub fn delegate(fs: &impl CgroupFs, takeover: &Takeover<'_>) -> Result<Delegated, Refusal> {
    let own = takeover.own;
    if !fs.exists(&own.join("cgroup.controllers")) {
        return Err(Refusal::NotCgroupV2);
    }
    if own == takeover.mount_root && !fs.exists(&own.join("memory.max")) {
        return Err(Refusal::HierarchyRoot);
    }
    let root = match own.parent() {
        Some(parent)
            if own.file_name().is_some_and(|name| name == WORKER)
                && fs.exists(&parent.join(ACTIONS).join("cgroup.procs")) =>
        {
            parent.to_path_buf()
        }
        _ => own.to_path_buf(),
    };
    let procs = fs
        .read(&root.join("cgroup.procs"))
        .map_err(failed("reading cgroup.procs"))?;
    if let Some(pid) = parse_procs(&procs)
        .into_iter()
        .find(|pid| !takeover.ours.contains(pid))
    {
        return Err(Refusal::Shared { pid });
    }
    let controllers = fs
        .read(&root.join("cgroup.controllers"))
        .map_err(failed("reading cgroup.controllers"))?;
    if !controllers.split_whitespace().any(|name| name == "memory") {
        return Err(Refusal::NoMemoryController);
    }
    let worker = root.join(WORKER);
    create_dir_once(fs, &worker, "creating the worker cgroup")?;
    let mut enabled = false;
    for _ in 0..ENABLE_TRIES {
        // A process exec'd into the cgroup since the last pass makes the
        // write below fail with EBUSY, so every pass moves everything again.
        if let Ok(procs) = fs.read(&root.join("cgroup.procs")) {
            for pid in parse_procs(&procs) {
                drop(fs.write(&worker.join("cgroup.procs"), &pid.to_string()));
            }
        }
        match fs.write(&root.join("cgroup.subtree_control"), "+memory") {
            Ok(()) => {
                enabled = true;
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::ResourceBusy => {}
            Err(err) => return Err(failed("enabling the memory controller")(err)),
        }
    }
    if !enabled {
        return Err(Refusal::Busy);
    }
    let actions = root.join(ACTIONS);
    create_dir_once(fs, &actions, "creating the actions cgroup")?;
    fs.write(&actions.join("cgroup.subtree_control"), "+memory")
        .map_err(failed("enabling memory for the leaves"))?;
    let read = |path: &Path| fs.read(path).ok();
    let bound_kb = crate::capacity::find_limit(&root, takeover.mount_root, "memory.max", read)
        .and_then(|(_, value)| value.trim().parse::<u64>().ok())
        .map(|limit_bytes| actions_bound_kb(limit_bytes / 1024, takeover.overhead_kb));
    if let Some(bound_kb) = bound_kb {
        fs.write(
            &actions.join("memory.max"),
            &bound_kb.saturating_mul(1024).to_string(),
        )
        .map_err(failed("bounding the actions"))?;
    }
    let swept = sweep(fs, &actions);
    Ok(Delegated {
        root,
        actions,
        bound_kb,
        swept,
    })
}

/// Ends and removes every leaf under `actions`. Only a worker restarted in
/// a cgroup it took over finds any.
fn sweep(fs: &impl CgroupFs, actions: &Path) -> usize {
    let leaves = fs.list_dirs(actions).unwrap_or_default();
    for leaf in &leaves {
        drop(fs.write(&leaf.join("cgroup.kill"), "1"));
    }
    leaves
        .iter()
        .filter(|leaf| remove_when_empty(fs, leaf))
        .count()
}

/// Removes an emptied leaf, waiting briefly for killed processes to exit.
/// Blocking; on the blocking pool.
fn remove_when_empty(fs: &impl CgroupFs, leaf: &Path) -> bool {
    for _ in 0..50 {
        match fs.remove_dir(leaf) {
            Ok(()) => return true,
            Err(err) if err.kind() == io::ErrorKind::ResourceBusy => {
                std::thread::sleep(core::time::Duration::from_millis(10));
            }
            Err(_) => return false,
        }
    }
    false
}

/// A leaf that still holds more than this much memory nobody can reclaim
/// when it is taken (a `/dev/shm` file its last action left) is not
/// reused: the next action would be killed for it at its own limit.
pub const LEFTOVER_LIMIT_KB: u64 = 64 * 1024;

/// A leaf's counters at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LeafCounters {
    /// What the kernel cannot drop, in KiB (see [`memory_figure_kb`]).
    pub memory_kb: u64,
    /// CPU time of every process that ever ran in the leaf, in
    /// microseconds.
    pub cpu_usec: u64,
    /// Times the leaf's own limit left an allocation nowhere to go.
    pub oom: u64,
    /// Processes in the leaf the kernel killed for memory, whichever
    /// limit, the leaf's or one above it, ran out.
    pub oom_kill: u64,
    /// Times a limit above the leaf, the actions' bound or the worker's,
    /// left an allocation nowhere to go, for any of its leaves.
    pub bound_oom: u64,
}

/// How the kernel ended an action, from its leaf's counters before and
/// after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeafEnd {
    NoKernelKill,
    /// The leaf reached its own limit: the kernel killed there, or refused
    /// an allocation (a `read` into a buffer fails instead).
    OwnLimit,
    /// Killed at a limit above the leaf: the actions' bound, or the
    /// worker's. An allocation refused there leaves no trace in the leaf.
    AboveTheLeaf,
    /// No kill, but a limit above the leaf refused an allocation while the
    /// action ran: likely its own, refused for what the others hold.
    RefusedAtTheBound,
}

pub const fn leaf_end(start: LeafCounters, end: LeafCounters) -> LeafEnd {
    if end.oom > start.oom {
        LeafEnd::OwnLimit
    } else if end.oom_kill > start.oom_kill {
        LeafEnd::AboveTheLeaf
    } else if end.bound_oom > start.bound_oom {
        LeafEnd::RefusedAtTheBound
    } else {
        LeafEnd::NoKernelKill
    }
}

fn stat_field(text: &str, name: &str) -> u64 {
    text.lines()
        .find_map(|line| {
            let (key, value) = line.split_once(' ')?;
            (key == name).then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0)
}

/// Memory the kernel cannot drop, in KiB: the leaf's usage less its file
/// cache (output it wrote, reclaimed before any kill), with mapped files
/// kept (a linker or a JVM needs them while it runs), reclaimable kernel
/// objects left out, and swap added. Shared memory counts; mapped shared
/// memory counts twice, which errs toward a larger reservation.
pub fn memory_figure_kb(stat: &str, current_bytes: u64, swap_bytes: u64) -> u64 {
    current_bytes
        .saturating_sub(stat_field(stat, "active_file"))
        .saturating_sub(stat_field(stat, "inactive_file"))
        .saturating_add(stat_field(stat, "file_mapped"))
        .saturating_sub(stat_field(stat, "slab_reclaimable"))
        .saturating_add(swap_bytes)
        / 1024
}

/// A leaf's counters now. Blocking.
pub fn read_counters(fs: &impl CgroupFs, leaf: &Path) -> io::Result<LeafCounters> {
    let number = |file: &str| {
        fs.read(&leaf.join(file))
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
    };
    let current = number("memory.current")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no memory.current in the leaf"))?;
    let stat = fs.read(&leaf.join("memory.stat"))?;
    let events = fs.read(&leaf.join("memory.events")).unwrap_or_default();
    // Local, at the actions' bound and the worker's cgroup above it: their
    // own refusals, not a leaf's at its own limit.
    let bound_oom = leaf
        .ancestors()
        .skip(1)
        .take(2)
        .map(|limit| {
            fs.read(&limit.join("memory.events.local"))
                .map_or(0, |events| stat_field(&events, "oom"))
        })
        .sum();
    Ok(LeafCounters {
        oom: stat_field(&events, "oom"),
        oom_kill: stat_field(&events, "oom_kill"),
        bound_oom,
        memory_kb: memory_figure_kb(&stat, current, number("memory.swap.current").unwrap_or(0)),
        cpu_usec: fs
            .read(&leaf.join("cpu.stat"))
            .map_or(0, |text| stat_field(&text, "usage_usec")),
    })
}

/// The `total=` of the `full` line of a `memory.pressure` file: the
/// microseconds every task in the cgroup was stalled on memory.
pub fn parse_full_total(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        line.strip_prefix("full")?
            .split_whitespace()
            .find_map(|field| field.strip_prefix("total="))
            .and_then(|value| value.parse().ok())
    })
}

/// Whether a leaf holds at least 90% of its own `memory.max`; never for a
/// leaf without one.
pub fn near_own_limit(held_bytes: u64, max: &str) -> bool {
    max.trim()
        .parse::<u64>()
        .is_ok_and(|max| held_bytes.saturating_mul(10) >= max.saturating_mul(9))
}

/// A leaf's stall total and whether it sits near its own limit, by its own
/// figure: page cache it can drop does not put it there. Blocking.
pub fn read_stall(leaf: &Path) -> Option<(u64, bool)> {
    crate::blocking::enter();
    let total = parse_full_total(&std::fs::read_to_string(leaf.join("memory.pressure")).ok()?)?;
    let held_bytes = read_counters(&RealFs, leaf)
        .ok()?
        .memory_kb
        .saturating_mul(1024);
    let max = std::fs::read_to_string(leaf.join("memory.max")).ok()?;
    Some((total, near_own_limit(held_bytes, &max)))
}

/// When an action's own stall becomes its kill: each reading is its leaf's
/// stall total and whether it sits near its own limit, and the share of a
/// tick stalled is the total's growth over the tick, so a reused leaf's
/// earlier stall does not count, as a decaying average would. True once
/// the share has stayed at or above the threshold, near the limit, for
/// `after`. Stalls a limit above the leaf causes leave it below its own,
/// and kill nothing here.
#[derive(Debug, Clone, Copy)]
pub struct LeafStall {
    threshold_percent: u64,
    after: core::time::Duration,
    last: Option<(u64, tokio::time::Instant)>,
    over_since: Option<tokio::time::Instant>,
}

impl LeafStall {
    pub const fn new(threshold_percent: u64, after: core::time::Duration) -> Self {
        Self {
            threshold_percent,
            after,
            last: None,
            over_since: None,
        }
    }

    pub fn observe(
        &mut self,
        total_usec: u64,
        near_limit: bool,
        now: tokio::time::Instant,
    ) -> bool {
        let stalled = self
            .last
            .replace((total_usec, now))
            .is_some_and(|(total, at)| {
                let tick = now.saturating_duration_since(at).as_micros();
                tick > 0
                    && u128::from(total_usec.saturating_sub(total)) * 100
                        >= u128::from(self.threshold_percent) * tick
            });
        if !(stalled && near_limit) {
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

/// Whether a leaf holds no process, by its `cgroup.events`.
pub fn is_empty(fs: &impl CgroupFs, leaf: &Path) -> bool {
    fs.read(&leaf.join("cgroup.events"))
        .is_ok_and(|events| events.lines().any(|line| line.trim() == "populated 0"))
}

/// Leaves handed to one action at a time and reused. A leaf removed while
/// files its action wrote still exist stays behind as a dying memory
/// cgroup, and an action's outputs live on in the store.
#[derive(Debug)]
pub struct LeafPool<F: CgroupFs = RealFs> {
    fs: F,
    actions: PathBuf,
    free: Mutex<Vec<PathBuf>>,
    next: AtomicU64,
}

impl<F: CgroupFs> LeafPool<F> {
    pub const fn new(fs: F, actions: PathBuf) -> Self {
        Self {
            fs,
            actions,
            free: Mutex::new(Vec::new()),
            next: AtomicU64::new(0),
        }
    }

    /// A free leaf, or a new one, limited to `limit_kb` above what it still
    /// holds, with no swap, when given: a kernel kill there ends every
    /// process in it. Returns the leaf's counters as taken, which its
    /// action's figures are measured from. Blocking.
    pub fn take(&self, limit_kb: Option<u64>) -> io::Result<(PathBuf, LeafCounters)> {
        crate::blocking::enter();
        let (leaf, mut start) = loop {
            let reused = self.free.lock().pop();
            let leaf = reused.map_or_else(|| self.new_leaf(), Ok)?;
            let start = read_counters(&self.fs, &leaf)?;
            if start.memory_kb <= LEFTOVER_LIMIT_KB {
                break (leaf, start);
            }
            warn!(
                leaf = %leaf.display(),
                leftover_kb = start.memory_kb,
                "A cgroup leaf still holds memory its last action left; not reusing it"
            );
            drop(self.fs.remove_dir(&leaf));
        };
        if let Some(limit_kb) = limit_kb {
            // The leftover is charged to the leaf too, so it is not the
            // action's to fit in; the write itself can count an `oom`, so
            // the counters are read again after it.
            let limited = self
                .fs
                .write(
                    &leaf.join("memory.max"),
                    &limit_kb
                        .saturating_add(start.memory_kb)
                        .saturating_mul(1024)
                        .to_string(),
                )
                .and_then(|()| self.set_swap(&leaf, "0"))
                .and_then(|()| read_counters(&self.fs, &leaf));
            match limited {
                Ok(counters) => start = counters,
                Err(err) => {
                    self.give_back(leaf);
                    return Err(err);
                }
            }
        }
        Ok((leaf, start))
    }

    /// Removed leaves the kernel still keeps, from `nr_dying_descendants`.
    pub fn dying(&self) -> Option<u64> {
        self.fs
            .read(&self.actions.join("cgroup.stat"))
            .ok()
            .map(|stat| stat_field(&stat, "nr_dying_descendants"))
    }

    fn new_leaf(&self) -> io::Result<PathBuf> {
        let leaf = self
            .actions
            .join(format!("s{}", self.next.fetch_add(1, Ordering::Relaxed)));
        self.fs.create_dir(&leaf)?;
        self.fs.write(&leaf.join("memory.oom.group"), "1")?;
        Ok(leaf)
    }

    /// Swap on a node that has it: a limited leaf that could swap would
    /// slow at its limit instead of being killed there.
    fn set_swap(&self, leaf: &Path, value: &str) -> io::Result<()> {
        let swap = leaf.join("memory.swap.max");
        if self.fs.exists(&swap) {
            self.fs.write(&swap, value)?;
        }
        Ok(())
    }

    /// Ends what is left in `leaf` and puts it back once it is empty and
    /// its limits are cleared. A leaf that does not empty is not reused;
    /// the next start sweeps it. One whose limits stay is removed.
    /// Blocking.
    pub fn give_back(&self, leaf: PathBuf) -> bool {
        if !self.empty(&leaf) {
            warn!(leaf = %leaf.display(), "A cgroup leaf kept processes after its action ended; not reusing it");
            return false;
        }
        // An idle leaf keeps no limit: lowering one below what a leaf
        // holds reclaims synchronously, which would stall a start.
        let reset = self
            .fs
            .write(&leaf.join("memory.max"), "max")
            .and_then(|()| self.set_swap(&leaf, "max"));
        if let Err(err) = reset {
            warn!(leaf = %leaf.display(), ?err, "A cgroup leaf kept its limit; not reusing it");
            drop(self.fs.remove_dir(&leaf));
            return false;
        }
        self.free.lock().push(leaf);
        true
    }

    /// Ends what is left in `leaf` and waits up to half a second for it to
    /// empty. Blocking.
    fn empty(&self, leaf: &Path) -> bool {
        crate::blocking::enter();
        drop(self.fs.write(&leaf.join("cgroup.kill"), "1"));
        for _ in 0..50 {
            if is_empty(&self.fs, leaf) {
                return true;
            }
            std::thread::sleep(core::time::Duration::from_millis(10));
        }
        false
    }

    pub fn free_len(&self) -> usize {
        self.free.lock().len()
    }

    /// Whether a leaf other than `leaf` holds a process: another action or
    /// a pooled process under the same bound. What cannot be read counts as
    /// one. Blocking.
    pub fn another_leaf_populated(&self, leaf: &Path) -> bool {
        crate::blocking::enter();
        let Ok(leaves) = self.fs.list_dirs(&self.actions) else {
            return true;
        };
        leaves
            .iter()
            .any(|other| other != leaf && !is_empty(&self.fs, other))
    }

    /// The cgroup holding every action's leaf.
    pub fn actions(&self) -> &Path {
        &self.actions
    }

    /// A leaf of its own for a pooled process, which serves many actions
    /// and outlives each: not from the reused leaves, and with no limit,
    /// since no one action's reservation is its size. Blocking.
    pub fn take_private(&self) -> io::Result<PrivateLeaf> {
        crate::blocking::enter();
        let leaf = self
            .actions
            .join(format!("p{}", self.next.fetch_add(1, Ordering::Relaxed)));
        self.fs.create_dir(&leaf)?;
        self.fs.write(&leaf.join("memory.oom.group"), "1")?;
        Ok(PrivateLeaf { leaf: Some(leaf) })
    }
}

/// An action's hold on a leaf; dropping it gives the leaf back, ending
/// whatever is still in it, on the blocking pool.
#[derive(Debug)]
pub struct LeafLease {
    pool: Arc<LeafPool>,
    leaf: Option<PathBuf>,
    start: LeafCounters,
}

impl LeafLease {
    pub const fn new(pool: Arc<LeafPool>, leaf: PathBuf, start: LeafCounters) -> Self {
        Self {
            pool,
            leaf: Some(leaf),
            start,
        }
    }

    pub fn path(&self) -> &Path {
        self.leaf.as_deref().unwrap_or_else(|| Path::new(""))
    }

    /// The leaf's counters when it was taken.
    pub const fn start(&self) -> LeafCounters {
        self.start
    }

    /// Lets the leaf go without ending what is in it or reusing it; the
    /// next start sweeps it.
    pub fn detach(mut self) {
        self.leaf = None;
    }

    /// Gives the leaf back now, as dropping it would. Once every process
    /// the action started has ended, returns the memory the leaf still holds
    /// beyond what it held when taken, in KiB: the `/dev/shm` and tmpfs
    /// pages its processes left. `None` when it did not empty or could not
    /// be read. Whether it is pooled again does not change the answer.
    /// Blocking.
    pub fn end(mut self) -> Option<u64> {
        let leaf = self.leaf.take()?;
        let left_kb = self
            .pool
            .empty(&leaf)
            .then(|| read_counters(&self.pool.fs, &leaf).ok())
            .flatten()
            .map(|end| end.memory_kb.saturating_sub(self.start.memory_kb));
        self.pool.give_back(leaf);
        left_kb
    }
}

impl Drop for LeafLease {
    fn drop(&mut self) {
        let Some(leaf) = self.leaf.take() else {
            return;
        };
        let pool = self.pool.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                drop(runtime.spawn_blocking(move || pool.give_back(leaf)));
            }
            Err(_) => {
                pool.give_back(leaf);
            }
        }
    }
}

/// A pooled process's leaf; dropping it ends what is in it and removes it,
/// on the blocking pool.
#[derive(Debug)]
pub struct PrivateLeaf {
    leaf: Option<PathBuf>,
}

impl PrivateLeaf {
    pub fn path(&self) -> &Path {
        self.leaf.as_deref().unwrap_or_else(|| Path::new(""))
    }
}

impl Drop for PrivateLeaf {
    fn drop(&mut self) {
        let Some(leaf) = self.leaf.take() else {
            return;
        };
        let remove = move || {
            drop(RealFs.write(&leaf.join("cgroup.kill"), "1"));
            remove_when_empty(&RealFs, &leaf)
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            Err(_) => {
                remove();
            }
        }
    }
}

/// Opens a leaf's `cgroup.procs` for a child to join between fork and
/// exec (see [`join_in_child`]). The descriptor closes on exec.
#[cfg(target_os = "linux")]
pub fn open_join(leaf: &Path) -> io::Result<std::os::fd::OwnedFd> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(leaf.join("cgroup.procs"))
        .map(Into::into)
}

/// Runs in the forked child, before any namespace is entered: moves it
/// into the leaf `fd` was opened on, so everything it starts is born
/// there, and makes it the kernel's first choice at an out-of-memory kill,
/// ahead of the worker. Failures are left for the parent to find, so the
/// spawn never fails for them. Async-signal-safe.
#[cfg(target_os = "linux")]
pub fn join_in_child(fd: std::os::fd::RawFd) {
    // SAFETY: write and open take a descriptor or a static C string and a
    // static buffer; each is async-signal-safe.
    unsafe {
        libc::write(fd, b"0".as_ptr().cast(), 1);
        let adj = libc::open(
            c"/proc/self/oom_score_adj".as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC,
        );
        if adj >= 0 {
            libc::write(adj, b"1000".as_ptr().cast(), 4);
            libc::close(adj);
        }
    }
}

/// Whether `pid` lives in `leaf`. Blocking.
#[cfg(target_os = "linux")]
pub fn is_in(pid: u32, leaf: &Path) -> bool {
    crate::blocking::enter();
    let (Some(name), Some(actions)) = (leaf.file_name(), leaf.parent().and_then(Path::file_name))
    else {
        return false;
    };
    let suffix = Path::new(actions).join(name);
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .ok()
        .as_deref()
        .and_then(crate::capacity::parse_self_cgroup)
        .is_some_and(|path| Path::new(path).ends_with(&suffix))
}

/// Sends `signal` to every process in `leaf`; SIGKILL goes through
/// `cgroup.kill`, which also reaches a process that forks as it is being
/// signalled. Returns whether anything was signalled. Blocking.
#[cfg(target_os = "linux")]
pub fn signal_leaf(leaf: &Path, signal: i32) -> bool {
    crate::blocking::enter();
    if is_empty(&RealFs, leaf) {
        return false;
    }
    if signal == libc::SIGKILL && std::fs::write(leaf.join("cgroup.kill"), "1").is_ok() {
        return true;
    }
    let procs = std::fs::read_to_string(leaf.join("cgroup.procs")).unwrap_or_default();
    let mut delivered = false;
    for pid in parse_procs(&procs) {
        let Ok(pid) = i32::try_from(pid) else {
            continue;
        };
        // SAFETY: kill takes integers; a pid that exited is ESRCH.
        delivered |= unsafe { libc::kill(pid, signal) } == 0;
    }
    delivered
}

/// This process and its parents, by `PPid` up to the first process.
#[cfg(target_os = "linux")]
fn self_and_ancestors() -> HashSet<u32> {
    let mut ours = HashSet::new();
    let mut pid = std::process::id();
    while pid > 0 && ours.insert(pid) {
        pid = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("PPid:"))
                    .and_then(|ppid| ppid.trim().parse().ok())
            })
            .unwrap_or(0);
    }
    ours
}

/// Takes this worker's live cgroup over and pins the capacity reads to it,
/// so they keep reading the level they read before the worker moved.
/// A refusal pins the cgroup as first resolved: a step that failed after
/// the worker moved would otherwise leave them reading its unlimited child.
/// `overhead_kb` is the worker's share of its limit, at most half of it.
/// Blocking; on the blocking pool.
#[cfg(target_os = "linux")]
pub fn delegate_live(fs: &impl CgroupFs, overhead_kb: u64) -> Result<Delegated, Refusal> {
    crate::blocking::enter();
    let own = crate::capacity::cgroup_dir();
    let ours = self_and_ancestors();
    let delegated = delegate(
        fs,
        &Takeover {
            mount_root: Path::new("/sys/fs/cgroup"),
            own: &own,
            ours: &ours,
            overhead_kb,
        },
    );
    crate::capacity::pin_cgroup_dir(
        delegated
            .as_ref()
            .map_or_else(|_| own.clone(), |delegated| delegated.root.clone()),
    );
    delegated
}
