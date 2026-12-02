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

//! The worker's account of the volume its actions, its store and its
//! directory cache share.

use core::fmt::Debug;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use futures::future::BoxFuture;
use nativelink_util::action_messages::OperationId;
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tracing::{error, info};

/// `statfs` `f_type` of an overlay filesystem.
pub const OVERLAYFS_SUPER_MAGIC: i64 = 0x794c_7630;
/// `statfs` `f_type` of tmpfs.
pub const TMPFS_MAGIC: i64 = 0x0102_1994;

/// What the worker learns about its volumes from the system. The real one
/// asks the kernel; tests script it.
pub trait VolumeProbe: Debug + Send + Sync {
    /// The `statfs` filesystem type holding `path`, where the platform has
    /// one. Blocking.
    fn filesystem_type(&self, path: &str) -> Option<i64>;

    /// What `statvfs` says of the volume holding `path`. Blocking.
    fn stat(&self, path: &str) -> Option<VolumeStat> {
        SystemProbe.stat(path)
    }

    /// The device holding `path`. Blocking.
    fn device(&self, path: &str) -> Option<u64> {
        SystemProbe.device(path)
    }
}

/// What `statvfs` says of a volume, in KiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeStat {
    /// The filesystem's size less the blocks only root may use, which no
    /// action can ever have.
    pub size_kb: u64,
    /// Free to an unprivileged writer.
    pub free_kb: u64,
}

impl VolumeStat {
    /// From `statvfs`'s block counts and fragment size.
    pub const fn from_blocks(
        blocks: u64,
        blocks_free: u64,
        blocks_available: u64,
        fragment: u64,
    ) -> Self {
        let root_only = blocks_free.saturating_sub(blocks_available);
        Self {
            size_kb: blocks.saturating_sub(root_only).saturating_mul(fragment) / 1024,
            free_kb: blocks_available.saturating_mul(fragment) / 1024,
        }
    }
}

/// The kernel's answers.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProbe;

impl VolumeProbe for SystemProbe {
    #[cfg(target_os = "linux")]
    fn filesystem_type(&self, path: &str) -> Option<i64> {
        crate::blocking::enter();
        let c_path = std::ffi::CString::new(path).ok()?;
        // SAFETY: `c_path` is a valid C string and `stat` is a zeroed out
        // parameter the call fills in.
        let mut stat: libc::statfs = unsafe { core::mem::zeroed() };
        let rc = unsafe { libc::statfs(c_path.as_ptr(), &raw mut stat) };
        #[allow(clippy::cast_lossless, clippy::useless_conversion)]
        (rc == 0).then(|| i64::from(stat.f_type))
    }

    #[cfg(not(target_os = "linux"))]
    fn filesystem_type(&self, _path: &str) -> Option<i64> {
        None
    }

    #[cfg(target_family = "unix")]
    fn stat(&self, path: &str) -> Option<VolumeStat> {
        crate::blocking::enter();
        let c_path = std::ffi::CString::new(path).ok()?;
        // SAFETY: `c_path` is a valid C string and `stat` is a zeroed out
        // parameter the call fills in.
        let mut stat: libc::statvfs = unsafe { core::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &raw mut stat) };
        (rc == 0).then(|| {
            VolumeStat::from_blocks(
                widen(stat.f_blocks),
                widen(stat.f_bfree),
                widen(stat.f_bavail),
                widen(stat.f_frsize),
            )
        })
    }

    #[cfg(not(target_family = "unix"))]
    fn stat(&self, _path: &str) -> Option<VolumeStat> {
        None
    }

    #[cfg(target_family = "unix")]
    fn device(&self, path: &str) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        crate::blocking::enter();
        std::fs::metadata(path).ok().map(|metadata| metadata.dev())
    }

    #[cfg(not(target_family = "unix"))]
    fn device(&self, _path: &str) -> Option<u64> {
        None
    }
}

/// `statvfs` fields are u32 or u64 depending on the platform.
#[cfg(target_family = "unix")]
fn widen(value: impl Into<u64>) -> u64 {
    value.into()
}

/// The probe the worker uses unless one is given.
pub fn system_probe() -> Arc<dyn VolumeProbe> {
    Arc::new(SystemProbe)
}

/// What a filesystem means for disk accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKind {
    /// A container's overlay root: `statvfs` describes the node's image
    /// filesystem, and the directory is lost when the container restarts.
    Overlay,
    /// Memory-backed: its bytes count against the memory limit too.
    Memory,
    /// Anything else.
    Disk,
}

pub const fn volume_kind(filesystem_type: i64) -> VolumeKind {
    match filesystem_type {
        OVERLAYFS_SUPER_MAGIC => VolumeKind::Overlay,
        TMPFS_MAGIC => VolumeKind::Memory,
        _ => VolumeKind::Disk,
    }
}

/// Logs what an overlay or memory-backed volume under any of `paths`
/// (`(what, path)`) means, and returns whether any is overlay. The worker
/// runs either way. Blocking.
pub fn report_volumes(probe: &dyn VolumeProbe, paths: &[(&str, &str)]) -> bool {
    let mut overlay = false;
    for (what, path) in paths {
        match probe.filesystem_type(path).map(volume_kind) {
            Some(VolumeKind::Overlay) => {
                overlay = true;
                error!(
                    what,
                    path,
                    "This worker's {what} is on the container's overlay filesystem. Free space there is the node's, not this pod's, so disk is accounted from the worker's own counts and the limit it is given; the kept worker id and unsent results beside the work directory do not survive a container restart. Mount a volume there (in the chart, set workers.scratch.sizeLimit)."
                );
            }
            Some(VolumeKind::Memory) => info!(
                what,
                path,
                "This worker's {what} is memory-backed; what is written there also counts against the memory limit"
            ),
            Some(VolumeKind::Disk) | None => {}
        }
    }
    overlay
}

/// How often an action's directory is walked while it runs, and how long
/// after its command starts the first walk comes.
pub const WALK_INTERVAL: Duration = Duration::from_secs(10);

/// What one walk of an action's directory found, in KiB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectorySample {
    /// Regular files modified at or after the stamp: what the action wrote.
    pub written_kb: u64,
    /// Those, and every other regular file with a single link: what the
    /// action holds on the volume beyond the store's blobs (copied inputs,
    /// files unpacked with their times kept, links the store has evicted).
    pub private_kb: u64,
}

/// One action's disk as its walks found it. Shared between the action's
/// sampler, which writes it, and the accountant, which reads it.
#[derive(Debug, Default)]
pub struct ActionDisk {
    written_peak_kb: AtomicU64,
    private_kb: AtomicU64,
    kill_requested: AtomicBool,
    executed: AtomicBool,
    walks: AtomicU64,
}

impl ActionDisk {
    /// How many walks have reported.
    pub fn walks(&self) -> u64 {
        self.walks.load(Ordering::Relaxed)
    }

    pub fn record(&self, sample: DirectorySample) {
        self.walks.fetch_add(1, Ordering::Relaxed);
        self.written_peak_kb
            .fetch_max(sample.written_kb, Ordering::Relaxed);
        self.private_kb.store(sample.private_kb, Ordering::Relaxed);
    }

    /// The most the action has been seen to have written.
    pub fn written_peak_kb(&self) -> u64 {
        self.written_peak_kb.load(Ordering::Relaxed)
    }

    /// What it held beyond the store's blobs at the last walk.
    pub fn private_kb(&self) -> u64 {
        self.private_kb.load(Ordering::Relaxed)
    }

    /// Asks the action's sampler to end it for disk pressure.
    pub fn request_kill(&self) {
        self.kill_requested.store(true, Ordering::Relaxed);
    }

    pub fn kill_requested(&self) -> bool {
        self.kill_requested.load(Ordering::Relaxed)
    }

    /// The command has ended; what is left is uploading and cleaning up,
    /// which a kill cannot shorten.
    pub fn mark_executed(&self) {
        self.executed.store(true, Ordering::Relaxed);
    }

    pub fn executed(&self) -> bool {
        self.executed.load(Ordering::Relaxed)
    }
}

/// The permits every action's walk shares. It starts with one and adds one
/// whenever a full round, the last walk of every walker over the permits,
/// takes longer than `WALK_INTERVAL`, up to `max`, so no figure goes much
/// longer than that between walks.
#[derive(Debug)]
pub struct WalkPool {
    permits: Semaphore,
    granted: AtomicUsize,
    max: usize,
    next_walker: AtomicU64,
    last_walk: Mutex<HashMap<u64, Duration>>,
}

impl WalkPool {
    pub fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            permits: Semaphore::new(1),
            granted: AtomicUsize::new(1),
            max: max.max(1),
            next_walker: AtomicU64::new(0),
            last_walk: Mutex::new(HashMap::new()),
        })
    }

    /// A quarter of the cores, at least one.
    pub fn for_host() -> Arc<Self> {
        Self::new(usize::try_from(crate::capacity::host_cores() / 4).unwrap_or(1))
    }

    pub fn permits(&self) -> usize {
        self.granted.load(Ordering::Relaxed)
    }

    /// Permits no walk holds right now.
    pub fn available(&self) -> usize {
        self.permits.available_permits()
    }

    pub fn walker(self: &Arc<Self>) -> Walker {
        Walker {
            pool: self.clone(),
            id: self.next_walker.fetch_add(1, Ordering::Relaxed),
        }
    }
}

/// One action's place in the pool; leaving the pool when dropped.
#[derive(Debug)]
pub struct Walker {
    pool: Arc<WalkPool>,
    id: u64,
}

impl Walker {
    /// Runs `walk` on the blocking pool under a permit. `None` when the
    /// runtime is going away.
    pub async fn walk<T: Send + 'static>(
        &self,
        walk: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let _permit = self.pool.permits.acquire().await.ok()?;
        let started = Instant::now();
        let walked = crate::blocking::off_runtime("action_disk_sample", walk)
            .await
            .ok();
        self.walked(started.elapsed());
        walked
    }

    /// Notes how long this walker's last walk took, and grows the pool when
    /// a round no longer fits the interval.
    pub fn walked(&self, took: Duration) {
        let round: Duration = {
            let mut last_walk = self.pool.last_walk.lock();
            last_walk.insert(self.id, took);
            last_walk.values().sum()
        };
        let granted = self.pool.granted.load(Ordering::Relaxed);
        if granted < self.pool.max
            && round / u32::try_from(granted).unwrap_or(u32::MAX) > WALK_INTERVAL
            && self
                .pool
                .granted
                .compare_exchange(granted, granted + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.pool.permits.add_permits(1);
        }
    }
}

impl Drop for Walker {
    fn drop(&mut self) {
        self.pool.last_walk.lock().remove(&self.id);
    }
}

/// No action is offered to a worker with less room than this, reserved or
/// not, and the caches keep at least this much free while they can.
pub const DISK_FLOOR_KB: u64 = 1 << 20;

/// The share of the capacity never given to anyone: what the counts miss
/// (logs, the worker's own files) and what two decisions in one second can
/// both spend.
const RESERVE_PERCENT: u64 = 5;

/// The disk the pod's limits and the operator give the worker.
#[derive(Debug, Clone, Default)]
pub struct DiskSettings {
    /// The smallest limit that bounds the work volume, in KiB.
    pub limit_kb: Option<u64>,
    /// The container's `ephemeral-storage` limit as the downward API reads
    /// it; only ever lowers `limit_kb`.
    pub ephemeral_limit_kb: Option<u64>,
    /// The volume is the worker's alone, so its size is the capacity.
    pub dedicated: bool,
    /// What the worker asks about its volumes; the kernel unless a test
    /// scripts it.
    pub probe: Option<Arc<dyn VolumeProbe>>,
}

impl DiskSettings {
    pub fn probe(&self) -> Arc<dyn VolumeProbe> {
        self.probe.clone().unwrap_or_else(system_probe)
    }
}

/// Something else that keeps bytes on the work volume: the filesystem
/// store, the directory cache.
pub trait DiskConsumer: Debug + Send + Sync {
    /// Where it keeps them.
    fn path(&self) -> String;
    /// What its own budget is charged with, in bytes.
    fn bytes(&self) -> u64;
    /// What else it keeps on the volume that its budget does not see.
    fn uncharged_bytes(&self) -> u64 {
        0
    }
    /// Its configured budget in bytes; 0 for none.
    fn configured_budget(&self) -> u64;
    /// The budget its own inserts evict against, in bytes.
    fn set_budget(&self, bytes: u64);
    /// Evicts until it holds at most `target` bytes, or only what it may not
    /// evict is left; the bytes it evicted.
    fn evict_to(&self, target: u64) -> BoxFuture<'_, u64>;
    /// What it could evict now, in bytes.
    fn evictable_bytes(&self) -> BoxFuture<'_, u64>;
    /// Deletes it has queued or under way.
    fn deletes_in_flight(&self) -> u64;
}

impl DiskConsumer for nativelink_store::filesystem_store::FilesystemStore {
    fn path(&self) -> String {
        self.content_path().to_string()
    }

    fn bytes(&self) -> u64 {
        self.get_eviction_snapshot().current_bytes()
    }

    fn uncharged_bytes(&self) -> u64 {
        self.temp_bytes()
            .saturating_add(self.executable_variant_bytes())
    }

    fn configured_budget(&self) -> u64 {
        self.configured_max_bytes()
    }

    fn set_budget(&self, bytes: u64) {
        self.set_max_bytes(bytes);
    }

    fn evict_to(&self, target: u64) -> BoxFuture<'_, u64> {
        Box::pin(self.evict_to(target))
    }

    fn evictable_bytes(&self) -> BoxFuture<'_, u64> {
        Box::pin(core::future::ready(self.evictable_bytes()))
    }

    fn deletes_in_flight(&self) -> u64 {
        self.unlinks_in_flight()
            .saturating_add(self.cleanups_in_flight())
    }
}

impl DiskConsumer for crate::directory_cache::DirectoryCache {
    fn path(&self) -> String {
        self.cache_root().to_string_lossy().into_owned()
    }

    fn bytes(&self) -> u64 {
        self.size_bytes()
    }

    fn configured_budget(&self) -> u64 {
        self.max_size_bytes()
    }

    fn set_budget(&self, bytes: u64) {
        self.set_budget_bytes(bytes);
    }

    fn evict_to(&self, target: u64) -> BoxFuture<'_, u64> {
        Box::pin(self.evict_to(target))
    }

    fn evictable_bytes(&self) -> BoxFuture<'_, u64> {
        Box::pin(self.evictable_bytes())
    }

    fn deletes_in_flight(&self) -> u64 {
        self.deletes_in_flight()
    }
}

/// The figures one decision is taken on, in KiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Figures {
    /// What the volume can hold for this worker; `None` when nothing says.
    pub capacity_kb: Option<u64>,
    pub reserve_kb: u64,
    /// What actions may hold at once, as advertised; `None` when the worker
    /// advertises no disk.
    pub action_room_kb: Option<u64>,
    /// Free now: the volume's, capped under a limit by the limit less what
    /// the worker's own counts say it holds.
    pub free_kb: u64,
    /// Under a limit, the limit rather than the volume is what bounds
    /// `free_kb`.
    pub limit_binds: bool,
}

/// What the admitted actions hold and may still write, in KiB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Held {
    /// The larger of each one's reservation and what it wrote.
    pub held_kb: u64,
    /// What each may still write within its reservation.
    pub outstanding_kb: u64,
    /// What they wrote, at their peaks.
    pub written_kb: u64,
    /// What they keep beyond the store's blobs, at their last walks.
    pub private_kb: u64,
}

impl Held {
    fn add(&mut self, reserved_kb: u64, disk: &ActionDisk) {
        let written_kb = disk.written_peak_kb();
        self.held_kb = self.held_kb.saturating_add(reserved_kb.max(written_kb));
        self.outstanding_kb = self
            .outstanding_kb
            .saturating_add(reserved_kb.saturating_sub(written_kb));
        self.written_kb = self.written_kb.saturating_add(written_kb);
        self.private_kb = self.private_kb.saturating_add(disk.private_kb());
    }
}

/// The disk the next action could have: the smaller of what the
/// advertisement still promises and what is free now less what the
/// admitted actions may still write, never below 0.
pub fn room_kb(figures: Figures, held: Held) -> u64 {
    let truth = i128::from(figures.free_kb)
        - i128::from(figures.reserve_kb)
        - i128::from(held.outstanding_kb);
    let room = figures.action_room_kb.map_or(truth, |action_room_kb| {
        truth.min(i128::from(action_room_kb) - i128::from(held.held_kb))
    });
    u64::try_from(room.max(0)).unwrap_or(u64::MAX)
}

/// Why the guard turned an action away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskRefusal {
    pub reserved_kb: u64,
    pub room_kb: u64,
    /// Refused for the floor rather than for its reservation.
    pub floor: bool,
    pub figures: Figures,
    pub held: Held,
}

impl core::fmt::Display for DiskRefusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.floor {
            write!(
                f,
                "Not enough free disk for any action: {} KiB of room, under the {DISK_FLOOR_KB} KiB floor",
                self.room_kb
            )?;
        } else {
            write!(
                f,
                "Not enough free disk for this action: reserved {} KiB, {} KiB of room",
                self.reserved_kb, self.room_kb
            )?;
        }
        write!(
            f,
            " ({} KiB free, {} KiB kept in reserve, {} KiB still to be written and {} KiB held by the actions already admitted",
            self.figures.free_kb,
            self.figures.reserve_kb,
            self.held.outstanding_kb,
            self.held.held_kb
        )?;
        if let Some(action_room_kb) = self.figures.action_room_kb {
            write!(f, ", of {action_room_kb} KiB advertised")?;
        }
        write!(f, ")")
    }
}

#[derive(Debug)]
struct Admitted {
    reserved_kb: u64,
    disk: Arc<ActionDisk>,
}

/// Stands for "not known" in the atomics below.
const UNKNOWN: u64 = u64::MAX;

/// How long the controller waits for a step's deletes before it steps on
/// regardless: an unlink stuck on a busy volume must not stop it.
pub const DELETE_WAIT: Duration = Duration::from_secs(10);

/// How long the controller lowers nothing after a step that freed less than
/// half of what it evicted.
pub const INEFFECTIVE_HOLD: Duration = Duration::from_mins(1);

/// What one turn of the controller did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlOutcome {
    /// Off: the manager takes no input leases, so a shrink could take the
    /// inputs of a running action.
    Off,
    /// Nothing to do.
    Steady,
    /// The last step's deletes are still under way.
    Waiting,
    /// A recent step freed little of what it evicted; `shortfall_kb` is
    /// still missing.
    Holding { shortfall_kb: u64 },
    /// Evicted `evicted_kb` toward `shortfall_kb`.
    Stepped { shortfall_kb: u64, evicted_kb: u64 },
    /// The last step freed `freed_kb` of the `evicted_kb` it evicted, less
    /// than half; nothing is lowered for a while.
    Ineffective { evicted_kb: u64, freed_kb: u64 },
    /// Free space returned and the budgets rose toward their configured
    /// values.
    Regrew,
}

#[derive(Debug, Clone, Copy)]
struct Step {
    at: Instant,
    evicted_kb: u64,
    /// Free space plus what the actions wrote, before the step.
    before_kb: u64,
}

#[derive(Debug, Default)]
struct Control {
    /// Each consumer's lowered budget, in bytes; `None` while configured.
    budgets: Vec<Option<u64>>,
    last_step: Option<Step>,
    hold_until: Option<Instant>,
}

/// One account of the work volume: the actions' reservations and what they
/// wrote, the store and the directory cache on the same volume, against
/// what `statvfs` and the limits say.
#[derive(Debug)]
pub struct DiskAccountant {
    root: String,
    settings: DiskSettings,
    consumers: Vec<(Arc<dyn DiskConsumer>, AtomicBool)>,
    overlay: AtomicBool,
    action_room_kb: AtomicU64,
    admitted: Mutex<HashMap<OperationId, Admitted>>,
    room_kb: AtomicU64,
    controls: AtomicBool,
    control: tokio::sync::Mutex<Control>,
    scheduler_property: Mutex<Option<String>>,
    /// The action a pressure kill was asked of, until it is cleaned up.
    pressure_victim: Mutex<Option<OperationId>>,
}

impl DiskAccountant {
    pub fn new(
        root: String,
        settings: DiskSettings,
        consumers: Vec<Arc<dyn DiskConsumer>>,
    ) -> Self {
        Self {
            root,
            settings,
            // Each counts as on the work volume until `check_devices` says
            // otherwise.
            consumers: consumers
                .into_iter()
                .map(|consumer| (consumer, AtomicBool::new(true)))
                .collect(),
            overlay: AtomicBool::new(false),
            action_room_kb: AtomicU64::new(UNKNOWN),
            admitted: Mutex::new(HashMap::new()),
            room_kb: AtomicU64::new(UNKNOWN),
            controls: AtomicBool::new(true),
            control: tokio::sync::Mutex::new(Control::default()),
            scheduler_property: Mutex::new(None),
            pressure_victim: Mutex::new(None),
        }
    }

    /// The property the scheduler vetoes on disk by, as it said at
    /// connection; `None` when it does not veto.
    pub fn scheduler_property(&self) -> Option<String> {
        self.scheduler_property.lock().clone()
    }

    pub fn set_scheduler_property(&self, property: Option<&str>) {
        *self.scheduler_property.lock() = property
            .filter(|property| !property.is_empty())
            .map(str::to_string);
    }

    /// The disk advertised for actions, as last set.
    pub fn action_room_kb(&self) -> Option<u64> {
        let action_room_kb = self.action_room_kb.load(Ordering::Relaxed);
        (action_room_kb != UNKNOWN).then_some(action_room_kb)
    }

    /// Whether the controller may shrink the caches: only when the inputs of
    /// running actions are leased, so a shrink cannot take them.
    pub fn set_controls(&self, controls: bool) {
        self.controls.store(controls, Ordering::Relaxed);
    }

    pub fn probe(&self) -> Arc<dyn VolumeProbe> {
        self.settings.probe()
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn set_overlay(&self, overlay: bool) {
        self.overlay.store(overlay, Ordering::Relaxed);
    }

    pub fn on_overlay(&self) -> bool {
        self.overlay.load(Ordering::Relaxed)
    }

    /// Leaves out a consumer on another device than the work directory: it
    /// keeps its own budget. Blocking.
    pub fn check_devices(&self) {
        let probe = self.probe();
        let Some(work) = probe.device(&self.root) else {
            return;
        };
        for (consumer, governed) in &self.consumers {
            let same = probe
                .device(&consumer.path())
                .is_none_or(|device| device == work);
            governed.store(same, Ordering::Relaxed);
        }
    }

    fn governed(&self) -> impl Iterator<Item = &Arc<dyn DiskConsumer>> {
        self.consumers
            .iter()
            .filter(|(_, governed)| governed.load(Ordering::Relaxed))
            .map(|(consumer, _)| consumer)
    }

    /// Whether a limit bounds the volume, so the worker's own counts, every
    /// action's walk included, carry what `statvfs` cannot see.
    pub const fn walks_every_action(&self) -> bool {
        self.settings.limit_kb.is_some()
    }

    /// What the volume can hold for this worker, in KiB: the limit, or the
    /// volume's size when it is the worker's alone. Never the size of a
    /// volume a pod may share with the node.
    pub fn capacity_kb(&self, stat: VolumeStat) -> Option<u64> {
        match self.settings.limit_kb {
            Some(limit_kb) => Some(
                limit_kb
                    .min(self.settings.ephemeral_limit_kb.unwrap_or(u64::MAX))
                    .min(stat.size_kb),
            ),
            None => (self.settings.dedicated && !self.on_overlay()).then_some(stat.size_kb),
        }
    }

    fn reserve_kb(&self, stat: VolumeStat) -> u64 {
        self.capacity_kb(stat).unwrap_or(stat.size_kb) * RESERVE_PERCENT / 100
    }

    /// The caches' configured budgets on this volume, in KiB. One with no
    /// budget counts as half of what the volume holds after the reserve,
    /// shared with any other such.
    pub fn cache_budget_kb(&self, stat: VolumeStat) -> u64 {
        let budgets: Vec<u64> = self
            .governed()
            .map(|consumer| consumer.configured_budget())
            .collect();
        let unlimited = budgets.iter().filter(|budget| **budget == 0).count() as u64;
        let configured_kb: u64 = budgets.iter().map(|budget| budget / 1024).sum();
        let half_kb = self.capacity_kb(stat).map_or(0, |capacity_kb| {
            capacity_kb.saturating_sub(self.reserve_kb(stat)) / 2
        });
        if unlimited == 0 {
            configured_kb
        } else {
            configured_kb.saturating_add(half_kb)
        }
    }

    /// What the volume leaves actions once the reserve and the caches'
    /// budgets are taken: the disk to advertise, when the capacity is known.
    pub fn derived_action_room_kb(&self, stat: VolumeStat) -> Option<u64> {
        let capacity_kb = self.capacity_kb(stat)?;
        Some(
            capacity_kb
                .saturating_sub(self.reserve_kb(stat))
                .saturating_sub(self.cache_budget_kb(stat)),
        )
    }

    /// The disk the worker advertises, which the ledger term holds to.
    pub fn set_action_room_kb(&self, action_room_kb: Option<u64>) {
        self.action_room_kb
            .store(action_room_kb.unwrap_or(UNKNOWN), Ordering::Relaxed);
    }

    /// What the caches on the volume hold by their own counts, in KiB, when
    /// a limit makes them part of the figures. Read before the admitted
    /// actions' lock: a cache's count can wait on its own lock, which a
    /// large eviction holds.
    fn caches_kb(&self) -> Option<u64> {
        self.settings.limit_kb.map(|_| {
            self.governed()
                .map(|consumer| consumer.bytes().saturating_add(consumer.uncharged_bytes()) / 1024)
                .fold(0, u64::saturating_add)
        })
    }

    fn figures(&self, stat: VolumeStat, held: Held, caches_kb: Option<u64>) -> Figures {
        let capacity_kb = self.capacity_kb(stat);
        let mut free_kb = stat.free_kb;
        let mut limit_binds = false;
        if let (Some(caches_kb), Some(capacity_kb)) = (caches_kb, capacity_kb) {
            let tallies_kb = caches_kb.saturating_add(held.private_kb);
            let under_limit_kb = capacity_kb.saturating_sub(tallies_kb);
            if under_limit_kb < free_kb {
                free_kb = under_limit_kb;
                limit_binds = true;
            }
        }
        let action_room_kb = self.action_room_kb.load(Ordering::Relaxed);
        Figures {
            capacity_kb,
            reserve_kb: self.reserve_kb(stat),
            action_room_kb: (action_room_kb != UNKNOWN).then_some(action_room_kb),
            free_kb,
            limit_binds,
        }
    }

    fn held(admitted: &HashMap<OperationId, Admitted>, except: Option<&OperationId>) -> Held {
        let mut held = Held::default();
        for (operation_id, action) in admitted {
            if Some(operation_id) != except {
                held.add(action.reserved_kb, &action.disk);
            }
        }
        held
    }

    /// The guard: admits the action and records it, or says why not. An
    /// action that would run alone is always admitted, since waiting frees
    /// nothing; `floor` refuses any other below `DISK_FLOOR_KB` of room.
    /// Without a reading of the volume nothing is refused. The check and
    /// the record are one hold of the lock, so two actions cannot both
    /// pass on the same room.
    pub fn admit(
        &self,
        operation_id: &OperationId,
        reserved_kb: u64,
        alone: bool,
        stat: Option<VolumeStat>,
        floor: bool,
        disk: Arc<ActionDisk>,
    ) -> Result<(), DiskRefusal> {
        let caches_kb = if stat.is_some() && !alone {
            self.caches_kb()
        } else {
            None
        };
        let mut admitted = self.admitted.lock();
        if let Some(stat) = stat
            && !alone
        {
            let held = Self::held(&admitted, Some(operation_id));
            let figures = self.figures(stat, held, caches_kb);
            let room_kb = room_kb(figures, held);
            let short_of_reservation = reserved_kb > 0 && room_kb < reserved_kb;
            let short_of_floor = floor && room_kb < DISK_FLOOR_KB;
            if short_of_reservation || short_of_floor {
                return Err(DiskRefusal {
                    reserved_kb,
                    room_kb,
                    floor: !short_of_reservation,
                    figures,
                    held,
                });
            }
        }
        admitted.insert(operation_id.clone(), Admitted { reserved_kb, disk });
        Ok(())
    }

    /// The action is cleaned up; what it held is free.
    pub fn release(&self, operation_id: &OperationId) {
        self.admitted.lock().remove(operation_id);
        let mut victim = self.pressure_victim.lock();
        if victim.as_ref() == Some(operation_id) {
            *victim = None;
        }
    }

    /// When the pod's own limit is what binds, free space no longer covers
    /// what admitted actions may still write, and the caches cannot give
    /// back the difference, asks the action furthest over its reservation to
    /// end, and returns it. A neighbour's use of the node's disk is not
    /// this worker's to settle, and no second kill is asked before the
    /// first is cleaned up. Only for a scheduler that vetoes on disk: it
    /// alone requeues the action reserving what it wrote, and without that
    /// the action would be killed again at the same size.
    pub async fn pressure_kill(&self, stat: VolumeStat) -> Option<(OperationId, u64, u64)> {
        if self.settings.limit_kb.is_none()
            || self.scheduler_property.lock().is_none()
            || self.pressure_victim.lock().is_some()
        {
            return None;
        }
        let caches_kb = self.caches_kb();
        let shortfall_kb = {
            let held = Self::held(&self.admitted.lock(), None);
            let figures = self.figures(stat, held, caches_kb);
            if !figures.limit_binds {
                return None;
            }
            figures
                .reserve_kb
                .saturating_add(held.outstanding_kb)
                .saturating_sub(figures.free_kb)
        };
        // Only when the caches cannot give back the whole shortfall: what
        // they still hold would otherwise go first.
        if shortfall_kb == 0 || self.evictable_kb().await >= shortfall_kb {
            return None;
        }
        let admitted = self.admitted.lock();
        let (operation_id, action) = admitted
            .iter()
            .filter(|(_, action)| {
                !action.disk.executed() && action.disk.written_peak_kb() > action.reserved_kb
            })
            .max_by_key(|(_, action)| action.disk.written_peak_kb() - action.reserved_kb)?;
        action.disk.request_kill();
        *self.pressure_victim.lock() = Some(operation_id.clone());
        Some((
            operation_id.clone(),
            action.reserved_kb,
            action.disk.written_peak_kb(),
        ))
    }

    /// Works the room out from `stat` and keeps it for the keepalive;
    /// `None`, an unreadable volume, publishes nothing.
    pub fn publish(&self, stat: Option<VolumeStat>) -> Option<u64> {
        let room_kb = stat.map(|stat| {
            let caches_kb = self.caches_kb();
            let held = Self::held(&self.admitted.lock(), None);
            room_kb(self.figures(stat, held, caches_kb), held)
        });
        self.room_kb
            .store(room_kb.unwrap_or(UNKNOWN), Ordering::Relaxed);
        room_kb
    }

    /// The shortfall, in KiB, against keeping the advertised action room and
    /// the floor free on disk, or without an advertisement the reserve, the
    /// floor and what admitted actions may still write. Below 0 when there
    /// is space to spare.
    fn shortfall_kb(&self, stat: VolumeStat) -> (i128, Figures, Held) {
        let caches_kb = self.caches_kb();
        let held = Self::held(&self.admitted.lock(), None);
        let figures = self.figures(stat, held, caches_kb);
        let needed = match figures.action_room_kb {
            Some(action_room_kb) => {
                i128::from(action_room_kb)
                    + i128::from(figures.reserve_kb)
                    + i128::from(DISK_FLOOR_KB)
                    - i128::from(held.written_kb)
            }
            None => {
                i128::from(figures.reserve_kb)
                    + i128::from(DISK_FLOOR_KB)
                    + i128::from(held.outstanding_kb)
            }
        };
        (needed - i128::from(figures.free_kb), figures, held)
    }

    /// One turn of the cache controller on a fresh reading of the volume:
    /// shrink the store and the directory cache by the shortfall, wait for
    /// their deletes, notice a step that freed little, and let the budgets
    /// back up slowly when space returns.
    pub async fn control(&self, stat: VolumeStat, now: Instant) -> ControlOutcome {
        if !self.controls.load(Ordering::Relaxed) {
            return ControlOutcome::Off;
        }
        let mut control = self.control.lock().await;
        let consumers: Vec<&Arc<dyn DiskConsumer>> = self.governed().collect();
        if control.budgets.len() != consumers.len() {
            control.budgets = vec![None; consumers.len()];
        }
        let (shortfall_kb, figures, held) = self.shortfall_kb(stat);
        let free_and_written_kb = figures.free_kb.saturating_add(held.written_kb);
        if let Some(step) = control.last_step {
            let deleting = consumers
                .iter()
                .any(|consumer| consumer.deletes_in_flight() > 0);
            if deleting && now.saturating_duration_since(step.at) < DELETE_WAIT {
                return ControlOutcome::Waiting;
            }
            control.last_step = None;
            let freed_kb = free_and_written_kb.saturating_sub(step.before_kb);
            if freed_kb < step.evicted_kb / 2 {
                control.hold_until = Some(now + INEFFECTIVE_HOLD);
                return ControlOutcome::Ineffective {
                    evicted_kb: step.evicted_kb,
                    freed_kb,
                };
            }
        }
        let shortfall = u64::try_from(shortfall_kb.max(0)).unwrap_or(u64::MAX);
        if control.hold_until.is_some_and(|until| now < until) {
            return ControlOutcome::Holding {
                shortfall_kb: shortfall,
            };
        }
        control.hold_until = None;
        if shortfall > 0 {
            let budgets: Vec<u64> = consumers
                .iter()
                .map(|consumer| consumer.configured_budget())
                .collect();
            let total_budget: u64 = budgets.iter().sum();
            let shortfall_bytes = shortfall.saturating_mul(1024);
            let mut evicted = 0;
            for (index, consumer) in consumers.iter().enumerate() {
                // In proportion to the configured budgets; equally when
                // neither has one.
                let share = if total_budget == 0 {
                    shortfall_bytes / consumers.len() as u64
                } else {
                    u64::try_from(
                        u128::from(shortfall_bytes) * u128::from(budgets[index])
                            / u128::from(total_budget),
                    )
                    .unwrap_or(u64::MAX)
                };
                let target = consumer.bytes().saturating_sub(share);
                control.budgets[index] = Some(target);
                consumer.set_budget(target.max(1));
                evicted += consumer.evict_to(target).await;
            }
            control.last_step = Some(Step {
                at: now,
                evicted_kb: evicted / 1024,
                before_kb: free_and_written_kb,
            });
            return ControlOutcome::Stepped {
                shortfall_kb: shortfall,
                evicted_kb: evicted / 1024,
            };
        }
        let spare_kb = u64::try_from((-shortfall_kb).max(0)).unwrap_or(u64::MAX);
        let step_bytes = self
            .capacity_kb(stat)
            .unwrap_or(stat.size_kb)
            .saturating_mul(1024)
            / 100;
        if spare_kb.saturating_mul(1024) > step_bytes && control.budgets.iter().any(Option::is_some)
        {
            for (index, consumer) in consumers.iter().enumerate() {
                let Some(budget) = control.budgets[index] else {
                    continue;
                };
                let configured = consumer.configured_budget();
                let raised = budget.saturating_add(step_bytes);
                if configured > 0 && raised >= configured {
                    control.budgets[index] = None;
                    consumer.set_budget(configured);
                } else {
                    control.budgets[index] = Some(raised);
                    consumer.set_budget(raised);
                }
            }
            return ControlOutcome::Regrew;
        }
        ControlOutcome::Steady
    }

    /// What the caches could still give back now, in KiB.
    pub async fn evictable_kb(&self) -> u64 {
        let mut evictable = 0;
        for consumer in self.governed() {
            evictable += consumer.evictable_bytes().await;
        }
        evictable / 1024
    }

    /// For the guard: evicts about `needed_kb` from the caches at once and
    /// waits, up to `wait`, for the deletes to finish, so a fresh reading of
    /// the volume shows the space. Only when the controller may shrink.
    pub async fn make_room(&self, needed_kb: u64, wait: Duration) {
        if !self.controls.load(Ordering::Relaxed) || needed_kb == 0 {
            return;
        }
        let consumers: Vec<&Arc<dyn DiskConsumer>> = self.governed().collect();
        let needed_bytes = needed_kb.saturating_mul(1024);
        let mut left = needed_bytes;
        for consumer in &consumers {
            if left == 0 {
                break;
            }
            let target = consumer.bytes().saturating_sub(left);
            left = left.saturating_sub(consumer.evict_to(target).await);
        }
        let deadline = Instant::now() + wait;
        while consumers
            .iter()
            .any(|consumer| consumer.deletes_in_flight() > 0)
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The room as last published.
    pub fn room_kb(&self) -> Option<u64> {
        let room_kb = self.room_kb.load(Ordering::Relaxed);
        (room_kb != UNKNOWN).then_some(room_kb)
    }
}
