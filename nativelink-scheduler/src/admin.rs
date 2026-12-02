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

//! Read-only views for the admin API: what the scheduler has queued and what
//! it has connected. A provisioner sizes pods from the first and drains
//! through the second, instead of reading the scheduler's store behind its
//! back.

use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use bytes::Bytes;
use futures::future::{BoxFuture, Shared};
use futures::{FutureExt, StreamExt};
use nativelink_config::schedulers::PropertyType;
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_util::action_messages::{ActionStage, OperationId, WorkerId};
use nativelink_util::leadership::Leadership;
use nativelink_util::metrics::{record_admin_view_build, record_awaited_action_orphan};
use nativelink_util::operation_state_manager::{
    ClientStateManager, OperationFilter, OperationStageFlags, OrderDirection,
};
use nativelink_util::{spawn, spawn_blocking};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::api_worker_scheduler::ApiWorkerScheduler;
use crate::fleet_census::FleetCensus;
use crate::pod_facts::{Drain, PodView, epoch_ms, pod_of};
use crate::resource_sketch::{Family, ResourceSketch, SAMPLER_GENERATION, SketchKey};
use crate::simple_scheduler_state_manager::is_lost_record;
use crate::worker_scheduler::WorkerSummary;

/// A queued action as the admin API lists it: enough to size a pod for it
/// and to tell how long it has waited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedDemand {
    pub operation_id: String,
    /// Milliseconds since the epoch when the action was queued.
    pub queued_since_ms: u64,
    pub priority: i32,
    /// The action's properties as the scheduler matches them, reservations
    /// included.
    pub platform_properties: HashMap<String, String>,
    /// Milliseconds since the epoch when a client last checked in on the
    /// operation. A queue entry no client has touched for longer than the
    /// client timeout is one the scheduler will not dispatch.
    pub client_last_seen_ms: Option<u64>,
}

/// Every queued action of the scheduler, highest priority first and then
/// oldest, as the store yields them.
pub async fn queued_demand(scheduler: &dyn ClientStateManager) -> Result<Vec<QueuedDemand>, Error> {
    queued_demand_timed(scheduler)
        .await
        .map(|(demand, _)| demand)
}

/// `queued_demand`, and how long the listing took to collect: the time it
/// held the operations' lock, at most.
async fn queued_demand_timed(
    scheduler: &dyn ClientStateManager,
) -> Result<(Vec<QueuedDemand>, Duration), Error> {
    let listing = Instant::now();
    let mut stream = scheduler
        .filter_operations(OperationFilter {
            stages: OperationStageFlags::Queued,
            // The Redis backend serves the queue in one direction only, the
            // matcher's: highest priority first, then oldest.
            order_by_priority_direction: Some(OrderDirection::Desc),
            ..Default::default()
        })
        .await
        .err_tip(|| "Listing queued operations for the admin API")?;
    let held = listing.elapsed();
    let mut out = Vec::new();
    while let Some(result) = stream.next().await {
        // On the Redis backend the reads below return the record as the
        // listing read it; on the memory one they are live, and the record
        // can have moved on or gone in between. One that is gone or cannot
        // be decoded is left out and counted, one no longer queued is no
        // longer demand, and a store failure is the listing's error.
        let Some((state, _)) = still_listed(result.as_state().await)? else {
            continue;
        };
        if !matches!(state.stage, ActionStage::Queued) {
            continue;
        }
        let Some((action_info, _)) = still_listed(result.as_action_info().await)? else {
            continue;
        };
        let Some(client_last_seen) = still_listed(result.client_last_seen().await)? else {
            continue;
        };
        let client_last_seen_ms = client_last_seen.map(epoch_ms);
        out.push(QueuedDemand {
            operation_id: state.client_operation_id.to_string(),
            queued_since_ms: epoch_ms(action_info.insert_timestamp),
            priority: action_info.priority,
            platform_properties: action_info.platform_properties.clone(),
            client_last_seen_ms,
        });
    }
    Ok((out, held))
}

/// A read of a listed record: the value, `None` for a record that is gone
/// or cannot be decoded (skipped and counted), or the store's error.
fn still_listed<T>(read: Result<T, Error>) -> Result<Option<T>, Error> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(err) if is_lost_record(&err) => {
            warn!(
                ?err,
                "Queued operation listed but its record cannot be read; left out of the demand"
            );
            record_awaited_action_orphan("admin");
            Ok(None)
        }
        Err(err) => Err(err).err_tip(|| "Reading a queued operation for the admin API"),
    }
}

/// One registration a pod drain reached, as the drain answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainedRegistration {
    pub id: String,
    pub connected: bool,
    pub running_actions: u32,
    pub is_draining: bool,
}

/// The demand listing as the JSON body the admin API serves.
pub async fn queued_demand_json(scheduler: &dyn ClientStateManager) -> Result<String, Error> {
    let demand = queued_demand(scheduler).await?;
    serde_json::to_string(&demand).map_err(|e| {
        Error::new(
            Code::Internal,
            format!("Serializing the demand listing: {e}"),
        )
    })
}

/// The worker listing as the JSON body the admin API serves.
pub fn workers_json(workers: &[WorkerSummary]) -> Result<String, Error> {
    serde_json::to_string(workers).map_err(|e| {
        Error::new(
            Code::Internal,
            format!("Serializing the worker listing: {e}"),
        )
    })
}

/// Counts per sketch family.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct FamilyCounts {
    pub target: u64,
    pub mnemonic: u64,
    pub command: u64,
}

impl FamilyCounts {
    fn from_slice<T: Copy + Into<u64>>(values: [T; 3]) -> Self {
        Self {
            target: values[0].into(),
            mnemonic: values[1].into(),
            command: values[2].into(),
        }
    }
}

/// One hint of the listing, in the hints-file shape plus what the sketch
/// knows about it.
#[derive(Debug, Serialize)]
pub struct HintListing {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_mnemonic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub cpu_count: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub memory_kb: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub disk_kb: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub gpu_count: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub gpu_memory_kb: u64,
    pub samples: u32,
    pub last_seen_s: u64,
    /// `measured`, or `seed` for a hint from the file no attempt has
    /// replaced yet.
    pub source: &'static str,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if takes a reference"
)]
const fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// The hints listing: a header with the sketch's size and the shaped hints,
/// most recently used first.
#[derive(Debug, Serialize)]
pub struct HintsListing {
    pub sampler_generation: u32,
    pub window_days: u64,
    pub headroom_percent: u64,
    pub entries: FamilyCounts,
    pub capacity: FamilyCounts,
    pub evictions: FamilyCounts,
    pub samples: FamilyCounts,
    pub probation: u64,
    pub hints: Vec<HintListing>,
}

/// The hints listing as the JSON body the admin API serves. Its `hints`
/// are a valid `hints_file`, so a new fleet can be seeded from an old one.
/// `family` narrows to `target`, `mnemonic` or `command`; `limit` caps the
/// rows, 100,000 by default.
pub fn hints_json(
    sketch: &ResourceSketch,
    family: Option<&str>,
    limit: Option<usize>,
) -> Result<String, Error> {
    let family = match family {
        None | Some("") => None,
        Some("target") => Some(Family::Target),
        Some("mnemonic") => Some(Family::Mnemonic),
        Some("command") => Some(Family::Command),
        Some(other) => {
            return Err(make_input_err!(
                "family must be target, mnemonic or command, not {other:?}"
            ));
        }
    };
    let stats = sketch.stats();
    let hints = sketch
        .hints(family, limit.unwrap_or(100_000))
        .into_iter()
        .map(|row| {
            let (target_id, action_mnemonic, command_digest) = match row.key {
                SketchKey::Target { target, mnemonic } => (
                    Some(target.to_string()),
                    mnemonic.map(|m| m.to_string()),
                    None,
                ),
                SketchKey::Mnemonic { mnemonic } => (None, Some(mnemonic.to_string()), None),
                SketchKey::Command { digest } => (None, None, Some(digest.to_string())),
            };
            HintListing {
                target_id,
                action_mnemonic,
                command_digest,
                class: row.shaped.class,
                cpu_count: row.shaped.cpu_count,
                memory_kb: row.shaped.memory_kb,
                disk_kb: row.shaped.disk_kb,
                gpu_count: row.shaped.gpu_count,
                gpu_memory_kb: row.shaped.gpu_memory_kb,
                samples: row.samples,
                last_seen_s: row.last_seen_s,
                source: if row.seeded { "seed" } else { "measured" },
            }
        })
        .collect();
    let listing = HintsListing {
        sampler_generation: SAMPLER_GENERATION,
        window_days: sketch.window().as_secs() / 86_400,
        headroom_percent: sketch.policy().headroom_percent,
        entries: FamilyCounts::from_slice(
            stats.entries.map(|n| u64::try_from(n).unwrap_or(u64::MAX)),
        ),
        capacity: FamilyCounts::from_slice(
            stats.capacity.map(|n| u64::try_from(n).unwrap_or(u64::MAX)),
        ),
        evictions: FamilyCounts::from_slice(stats.evictions),
        samples: FamilyCounts::from_slice(stats.samples),
        probation: u64::try_from(stats.probation).unwrap_or(u64::MAX),
        hints,
    };
    serde_json::to_string(&listing).map_err(|e| {
        Error::new(
            Code::Internal,
            format!("Serializing the hints listing: {e}"),
        )
    })
}

/// One registration as admin API v2 lists it: the v1 fields and what the
/// leader knows besides.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerV2 {
    #[serde(flatten)]
    pub summary: WorkerSummary,
    /// False for a registration held without a connection.
    pub connected: bool,
    pub registered_at_ms: u64,
    pub last_busy_ms: Option<u64>,
    pub draining_since_ms: Option<u64>,
    pub drain_source: Option<&'static str>,
    /// More actions without a reservation dispatch would send here now;
    /// `None` for a worker with no limit.
    pub free_slots: Option<u32>,
}

/// A registration as the worker scheduler hands it to a view.
#[derive(Debug, Clone)]
pub struct Registration {
    pub summary: WorkerSummary,
    pub connected: bool,
    pub registered_at_ms: u64,
    pub drain: Option<Drain>,
    pub free_slots: Option<u32>,
}

/// Queued, dispatchable operations with identical properties and priority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DemandGroup {
    pub platform_properties: BTreeMap<String, String>,
    pub priority: i32,
    pub count: u64,
    pub oldest_queued_ms: u64,
    pub newest_queued_ms: u64,
}

/// The leader's view through admin API v2.
#[derive(Debug, Clone, Serialize)]
pub struct View {
    pub api_version: u32,
    pub generation: u64,
    pub started_at_ms: u64,
    pub leading_for_ms: u64,
    pub served_at_ms: u64,
    pub queue_complete: bool,
    pub incomplete_reason: Option<&'static str>,
    pub worker_timeout_ms: u64,
    pub supported_platform_properties: BTreeMap<String, PropertyType>,
    pub workers: Vec<WorkerV2>,
    pub demand: Vec<DemandGroup>,
    pub not_dispatchable: u64,
}

/// The answer to an admin API v2 drain.
#[derive(Debug, Clone, Serialize)]
pub struct DrainAnswer {
    pub generation: u64,
    pub pod: String,
    pub draining: bool,
    pub registrations: Vec<DrainedRegistration>,
}

/// Groups the queued operations whose client was heard from within
/// `client_timeout` of `now`, ordered as the matcher serves them; the rest
/// are counted apart.
#[must_use]
pub fn group_demand(
    demand: Vec<QueuedDemand>,
    client_timeout: Duration,
    now: SystemTime,
) -> (Vec<DemandGroup>, u64) {
    let now_ms = epoch_ms(now);
    let timeout_ms = u64::try_from(client_timeout.as_millis()).unwrap_or(u64::MAX);
    let mut groups: BTreeMap<(i32, BTreeMap<String, String>), DemandGroup> = BTreeMap::new();
    let mut not_dispatchable = 0;
    for queued in demand {
        if queued
            .client_last_seen_ms
            .is_some_and(|seen| now_ms.saturating_sub(seen) > timeout_ms)
        {
            not_dispatchable += 1;
            continue;
        }
        let properties: BTreeMap<String, String> = queued.platform_properties.into_iter().collect();
        let group = groups
            .entry((queued.priority, properties.clone()))
            .or_insert_with(|| DemandGroup {
                platform_properties: properties,
                priority: queued.priority,
                count: 0,
                oldest_queued_ms: queued.queued_since_ms,
                newest_queued_ms: queued.queued_since_ms,
            });
        group.count += 1;
        group.oldest_queued_ms = group.oldest_queued_ms.min(queued.queued_since_ms);
        group.newest_queued_ms = group.newest_queued_ms.max(queued.queued_since_ms);
    }
    let mut groups: Vec<DemandGroup> = groups.into_values().collect();
    groups.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then(a.oldest_queued_ms.cmp(&b.oldest_queued_ms))
    });
    (groups, not_dispatchable)
}

/// The body of an admin API v2 drain, `{"pod": "<pod name>", "draining":
/// bool}`.
pub fn parse_drain_request(body: &[u8]) -> Result<(String, bool), Error> {
    #[derive(Deserialize)]
    struct DrainRequest {
        pod: String,
        draining: bool,
    }
    serde_json::from_slice::<DrainRequest>(body)
        .map(|request| (request.pod, request.draining))
        .map_err(|err| {
            make_input_err!("A drain is {{\"pod\": <name>, \"draining\": <bool>}}: {err}")
        })
}

/// Removes the census shape a JSON object of platform properties names,
/// each a string as a worker sends it: `{"removed": <bool>}`, false when
/// the census did not have it.
pub fn remove_census_shape(census: &FleetCensus, body: &[u8]) -> Result<String, Error> {
    let properties: HashMap<String, String> = serde_json::from_slice(body).map_err(|err| {
        make_input_err!(
            "A census removal is a JSON object of the shape's platform properties: {err}"
        )
    })?;
    let removed = census.remove_named(properties)?;
    Ok(format!("{{\"removed\":{removed}}}"))
}

/// A drain held in memory whose record has not landed: posted again, it
/// is answered once it has.
const DRAIN_NOT_LANDED: &str =
    "the drain is in effect but its journal record has not landed; post it again";

/// How long a drain waits for its record, inside the provisioner's own
/// three second budget.
pub const DRAIN_WAIT: Duration = Duration::from_secs(2);

/// Views are built at most this often; reads in between get the last.
const VIEW_EVERY_MS: u64 = 1_000;

/// A view build, awaited by every reader of its epoch.
type Build = Shared<BoxFuture<'static, Result<Bytes, String>>>;

#[derive(Default)]
struct ViewCache {
    /// The last view: its epoch, when it was served, and its body.
    built: Option<(u64, u64, Bytes)>,
    /// The last build that failed: its epoch, when, and why.
    failed: Option<(u64, u64, String)>,
    /// The build in flight and the epoch it started at.
    building: Option<(u64, Build)>,
}

/// What a view and its build count saw, for a test or an operator.
#[derive(Debug, Clone, Copy, Default)]
pub struct ViewStats {
    pub builds: u64,
    pub workers_hold: Duration,
    /// How long listing the queue took, its lock's hold included.
    pub operations_listing: Duration,
}

/// The admin API v2 of one scheduler: its view, built at most once a
/// second by one task, and its pod drain.
pub struct AdminViews {
    workers: Arc<ApiWorkerScheduler>,
    operations: Arc<dyn ClientStateManager>,
    leadership: Arc<Leadership>,
    now: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    worker_timeout: Duration,
    client_timeout: Duration,
    properties: BTreeMap<String, PropertyType>,
    /// The generation where no lease gives one.
    drawn_generation: u64,
    started_at_ms: AtomicU64,
    /// Moved by a drain and a role change: a view built before is stale.
    epoch: AtomicU64,
    cache: Mutex<ViewCache>,
    stats: Mutex<ViewStats>,
}

impl core::fmt::Debug for AdminViews {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AdminViews").finish_non_exhaustive()
    }
}

impl AdminViews {
    #[must_use]
    pub fn new(
        workers: Arc<ApiWorkerScheduler>,
        operations: Arc<dyn ClientStateManager>,
        leadership: Arc<Leadership>,
        now: Arc<dyn Fn() -> SystemTime + Send + Sync>,
        worker_timeout: Duration,
        client_timeout: Duration,
        properties: &HashMap<String, PropertyType>,
    ) -> Arc<Self> {
        let started_at_ms = epoch_ms(now());
        Arc::new(Self {
            workers,
            operations,
            leadership,
            now,
            worker_timeout,
            client_timeout,
            properties: properties
                .iter()
                .map(|(name, kind)| (name.clone(), *kind))
                .collect(),
            drawn_generation: uuid::Uuid::new_v4().as_u64_pair().0,
            started_at_ms: AtomicU64::new(started_at_ms),
            epoch: AtomicU64::new(0),
            cache: Mutex::new(ViewCache::default()),
            stats: Mutex::new(ViewStats::default()),
        })
    }

    /// This process now leads: its generation starts.
    pub fn took_over(&self) {
        self.started_at_ms
            .store(epoch_ms((self.now)()), Ordering::Release);
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// The role changed, or something a view shows did.
    pub fn invalidate(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// The lease's generation while this process leads under one, else the
    /// one drawn at start.
    #[must_use]
    pub fn generation(&self) -> u64 {
        if self.leadership.is_alone() {
            return self.drawn_generation;
        }
        self.leadership
            .value()
            .and_then(|value| value.split(' ').nth(1)?.parse().ok())
            .unwrap_or(self.drawn_generation)
    }

    #[must_use]
    pub fn stats(&self) -> ViewStats {
        *self.stats.lock()
    }

    /// The view as JSON: the last one if it is under a second old and
    /// nothing it shows was invalidated since, else the build in flight for
    /// the same epoch, else a new build in a task of its own, so a reader
    /// that goes away does not cancel it. A build that failed is not tried
    /// again for a second.
    pub async fn view(self: &Arc<Self>) -> Result<Bytes, Error> {
        let now_ms = epoch_ms((self.now)());
        let epoch = self.epoch.load(Ordering::Acquire);
        let building = {
            let mut cache = self.cache.lock();
            if let Some((built_epoch, served_at_ms, body)) = &cache.built
                && *built_epoch == epoch
                && now_ms.saturating_sub(*served_at_ms) < VIEW_EVERY_MS
            {
                return Ok(body.clone());
            }
            if let Some((failed_epoch, failed_at_ms, err)) = &cache.failed
                && *failed_epoch == epoch
                && now_ms.saturating_sub(*failed_at_ms) < VIEW_EVERY_MS
            {
                return Err(make_err!(
                    Code::Unavailable,
                    "Building the admin view: {err}"
                ));
            }
            match &cache.building {
                Some((building_epoch, building)) if *building_epoch == epoch => building.clone(),
                _ => {
                    let building = self.start_build(epoch, now_ms);
                    cache.building = Some((epoch, building.clone()));
                    building
                }
            }
        };
        building
            .await
            .map_err(|err| make_err!(Code::Unavailable, "Building the admin view: {err}"))
    }

    /// A build of the view at `epoch`, in a task of its own. The future
    /// that waits for it records the outcome, a task that panicked
    /// included, so no build is left in flight.
    fn start_build(self: &Arc<Self>, epoch: u64, now_ms: u64) -> Build {
        let this = self.clone();
        let task = spawn!("admin_view_build", async move { this.build_view().await });
        let views = Arc::downgrade(self);
        async move {
            let built = match task.await {
                Ok(built) => built.map_err(|err| format!("{err:?}")),
                Err(err) => Err(format!("{err:?}")),
            };
            let Some(views) = views.upgrade() else {
                return built.map(|(_, body)| body);
            };
            let mut cache = views.cache.lock();
            if cache
                .building
                .as_ref()
                .is_some_and(|(building_epoch, _)| *building_epoch == epoch)
            {
                cache.building = None;
            }
            match built {
                Ok((served_at_ms, body)) => {
                    if cache
                        .built
                        .as_ref()
                        .is_none_or(|(built_epoch, _, _)| *built_epoch <= epoch)
                    {
                        cache.built = Some((epoch, served_at_ms, body.clone()));
                    }
                    cache.failed = None;
                    Ok(body)
                }
                Err(err) => {
                    cache.failed = Some((epoch, now_ms, err.clone()));
                    Err(err)
                }
            }
        }
        .boxed()
        .shared()
    }

    async fn build_view(&self) -> Result<(u64, Bytes), Error> {
        let now = (self.now)();
        let served_at_ms = epoch_ms(now);
        let (registrations, worker_state_manager, workers_hold) =
            self.workers.view_registrations().await;
        let pods = self.workers.pod_facts().view(now);
        // Without it, a worker held after a takeover would be left out and
        // its pod read as idle.
        let executing = worker_state_manager
            .executing_by_worker()
            .await
            .err_tip(|| "Listing executing operations for the admin view")?;
        let (demand, operations_listing) = queued_demand_timed(self.operations.as_ref()).await?;
        record_admin_view_build(workers_hold);
        {
            let mut stats = self.stats.lock();
            stats.builds += 1;
            stats.workers_hold = workers_hold;
            stats.operations_listing = operations_listing;
        }
        let journal = self.workers.pod_facts().journal();
        let incomplete_reason = if journal.is_some_and(|journal| journal.is_degraded()) {
            Some("journal_degraded")
        } else if self
            .workers
            .pod_facts()
            .partial_replay_at()
            .is_some_and(|at| now < at + self.client_timeout)
        {
            Some("import_partial")
        } else {
            None
        };
        let started_at_ms = self.started_at_ms.load(Ordering::Acquire);
        let header = View {
            api_version: 2,
            generation: self.generation(),
            started_at_ms,
            leading_for_ms: served_at_ms.saturating_sub(started_at_ms),
            served_at_ms,
            queue_complete: incomplete_reason.is_none(),
            incomplete_reason,
            worker_timeout_ms: u64::try_from(self.worker_timeout.as_millis()).unwrap_or(u64::MAX),
            supported_platform_properties: self.properties.clone(),
            workers: Vec::new(),
            demand: Vec::new(),
            not_dispatchable: 0,
        };
        let client_timeout = self.client_timeout;
        // Grouping 50,000 operations and serialising is CPU work.
        let body = spawn_blocking!("admin_view_serialize", move || {
            let mut view = header;
            (view.demand, view.not_dispatchable) = group_demand(demand, client_timeout, now);
            view.workers = workers_v2(registrations, &pods, &executing, started_at_ms);
            serde_json::to_vec(&view)
        })
        .await
        .map_err(|err| make_err!(Code::Internal, "Building the admin view: {err}"))?
        .map_err(|err| make_err!(Code::Internal, "Serializing the admin view: {err}"))?;
        Ok((served_at_ms, Bytes::from(body)))
    }

    /// Drains `pod` or lifts its drain, answering once its record landed;
    /// `Unavailable` while it has not, the drain held in memory.
    pub async fn drain(&self, pod: &str, draining: bool) -> Result<String, Error> {
        if pod.is_empty() || pod.contains(char::is_whitespace) {
            return Err(make_input_err!("a pod name, not {pod:?}"));
        }
        let drained = self
            .workers
            .drain_pod(pod, draining, (self.now)(), DRAIN_WAIT)
            .await;
        self.invalidate();
        let (registrations, landed) = drained?;
        if !landed {
            return Err(make_err!(Code::Unavailable, "{DRAIN_NOT_LANDED}"));
        }
        serde_json::to_string(&DrainAnswer {
            generation: self.generation(),
            pod: pod.to_string(),
            draining,
            registrations,
        })
        .map_err(|err| make_err!(Code::Internal, "Serializing the drain answer: {err}"))
    }
}

/// The registrations with their pods' facts, and a held entry for each
/// worker the state has executing operations on that is neither connected
/// nor detached: after a takeover, the last leader's, not yet back.
fn workers_v2(
    registrations: Vec<Registration>,
    pods: &HashMap<String, PodView>,
    executing: &HashMap<WorkerId, Vec<OperationId>>,
    takeover_ms: u64,
) -> Vec<WorkerV2> {
    let pod_view = |id: &str| pod_of(id).and_then(|pod| pods.get(pod)).copied();
    let known: HashSet<String> = registrations
        .iter()
        .map(|registration| registration.summary.id.clone())
        .collect();
    let held = executing
        .iter()
        .filter(|(worker_id, _)| !known.contains(&worker_id.0))
        .map(|(worker_id, operations)| {
            let drain = pod_view(&worker_id.0).and_then(|pod| pod.drain);
            Registration {
                summary: WorkerSummary {
                    id: worker_id.0.clone(),
                    running_actions: u32::try_from(operations.len()).unwrap_or(u32::MAX),
                    max_inflight_tasks: 0,
                    is_paused: false,
                    is_draining: drain.is_some(),
                    last_update_timestamp: 0,
                    platform_properties: HashMap::new(),
                    available_platform_properties: HashMap::new(),
                    free_memory_kb: None,
                },
                connected: false,
                registered_at_ms: takeover_ms,
                drain,
                free_slots: Some(0),
            }
        })
        .collect::<Vec<_>>();
    registrations
        .into_iter()
        .chain(held)
        .map(|registration| {
            let drain = registration
                .drain
                .filter(|_| registration.summary.is_draining);
            WorkerV2 {
                last_busy_ms: pod_view(&registration.summary.id).and_then(|pod| pod.last_busy_ms),
                summary: registration.summary,
                connected: registration.connected,
                registered_at_ms: registration.registered_at_ms,
                draining_since_ms: drain.map(|drain| drain.since_ms),
                drain_source: drain.map(|drain| drain.source.as_str()),
                free_slots: registration.free_slots,
            }
        })
        .collect()
}
