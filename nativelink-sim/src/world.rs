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

//! The production components of one run, wired in-process: the
//! `SimpleScheduler` on the chosen backend, the `ExecutionServer` and the
//! `WorkerApiServer` in front of it, `LocalWorker`s over the in-process
//! network, and client tasks that drive `Execute` the way Bazel does.

use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use nativelink_config::cas_server::{
    EndpointConfig, ExecutionConfig, LocalWorkerConfig, WithInstanceName, WorkerApiConfig,
    WorkerProperty,
};
use nativelink_config::schedulers::SimpleSpec;
use nativelink_config::stores::{EvictionPolicy, MemorySpec, RedisSpec, StoreSpec};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_proto::build::bazel::remote::execution::v2::execution_server::Execution;
use nativelink_proto::build::bazel::remote::execution::v2::{
    Action as ActionProto, Command, Directory, ExecuteOperationMetadata, ExecuteRequest,
    ExecuteResponse, ExecutionPolicy, Platform, WaitExecutionRequest, digest_function, platform,
};
use nativelink_proto::google::longrunning::{Operation, operation};
use nativelink_redis_tester::FakeRedisBackend;
use nativelink_scheduler::default_scheduler_factory::{retain_completed_for_s, worker_timeout_s};
use nativelink_scheduler::journal::Journal;
use nativelink_scheduler::known_platform_property_provider::KnownPlatformPropertyProvider;
use nativelink_scheduler::leader_lease::{LeaderDuties, LeaseTiming, StoreLeaderLease};
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::ADOPTION_WINDOW;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_service::execution_server::ExecutionServer;
use nativelink_service::worker_api_server::{NowFn, WorkerApiServer};
use nativelink_store::ac_utils::serialize_and_upload_message;
use nativelink_store::default_store_factory::store_factory;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager};
use nativelink_store::store_manager::StoreManager;
use nativelink_util::action_messages::OperationId;
use nativelink_util::background_spawn;
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::instant_wrapper::InstantWrapper;
use nativelink_util::leadership::{Leadership, NOT_LEADER_KEY};
use nativelink_util::operation_state_manager::{
    ClientStateManager, OperationFilter, OperationStageFlags, OrderDirection,
};
use nativelink_util::shutdown_guard::{Priority, ShutdownGuard};
use nativelink_util::store_trait::{SchedulerStore, Store, StoreLike};
use nativelink_worker::local_worker::LocalWorker;
use prost::Message as _;
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;
use tonic::{Code as TonicCode, Request};

use crate::actions::{Action, Registry, SimActionsManager};
use crate::adopting_worker::{self, Keeps};
use crate::clock::{SimClock, SimInstant};
use crate::net::{InProcessWorkerClient, Link, Net};
use crate::trace::{Event, Outcome, Rejoin, Stage, Trace};

const INSTANCE_NAME: &str = "sim";
const SCHEDULER_NAME: &str = "sim";
const CAS_NAME: &str = "cas";

/// Which `AwaitedActionDb` the scheduler runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Backend {
    Memory,
    /// The memory backend journaled to a `RedisStore` on the fake Redis.
    FakeRedis,
    /// This many scheduler replicas on one fake Redis, each as `FakeRedis`
    /// is: its own store connection, worker registry, matcher and sweeps.
    /// One leads under the lease, as the scheduler factory builds them, and
    /// clients and workers reach a replica as through a Service: one picked
    /// per connection, each retrying at once on another when told it is not
    /// the leader. Two or more; a run refuses fewer. They share one clock.
    Replicas(u8),
}

impl Backend {
    const fn replicas(self) -> usize {
        match self {
            Self::Memory | Self::FakeRedis => 1,
            Self::Replicas(count) => count as usize,
        }
    }
}

/// One kind of simulated worker.
#[derive(Clone, Debug)]
pub struct WorkerSpec {
    pub(crate) max_inflight: u64,
    pub(crate) properties: Vec<(String, String)>,
    /// The worker's endpoint timeout; it keeps alive every half of it.
    pub(crate) keepalive_timeout_s: f32,
    /// Set for a stand-in that keeps its actions running across a lost
    /// connection, in place of the production worker, which stops them.
    pub(crate) keeps: Option<Keeps>,
    /// The free disk the worker reports at first; `None` reports none.
    pub(crate) free_disk_kb: Option<u64>,
    /// Its actions run in cgroup leaves of their own.
    pub(crate) cgroup_leaves: bool,
}

impl Default for WorkerSpec {
    fn default() -> Self {
        Self {
            max_inflight: 1,
            properties: Vec::new(),
            keepalive_timeout_s: 5.0,
            keeps: None,
            free_disk_kb: None,
            cgroup_leaves: false,
        }
    }
}

impl WorkerSpec {
    #[must_use]
    pub const fn max_inflight(mut self, max_inflight: u64) -> Self {
        self.max_inflight = max_inflight;
        self
    }

    #[must_use]
    pub fn property(mut self, name: &str, value: &str) -> Self {
        self.properties.push((name.to_string(), value.to_string()));
        self
    }

    #[must_use]
    pub const fn keepalive_timeout_s(mut self, seconds: f32) -> Self {
        self.keepalive_timeout_s = seconds;
        self
    }

    /// The free disk the worker reports on its keepalives, in KiB.
    #[must_use]
    pub const fn free_disk_kb(mut self, free_kb: u64) -> Self {
        self.free_disk_kb = Some(free_kb);
        self
    }

    /// Each action runs in a cgroup leaf of its own, so the worker says on
    /// its `ExecuteComplete` that the action's processes have all ended.
    #[must_use]
    pub const fn cgroup_leaves(mut self) -> Self {
        self.cgroup_leaves = true;
        self
    }
}

const CLIENT_RUNNING: u8 = 0;
const CLIENT_DONE: u8 = 1;
const CLIENT_GONE: u8 = 2;

struct Client {
    state: Arc<AtomicU8>,
    gone: watch::Sender<bool>,
    /// Set to step the client away for a while; see `Step::ClientAway`.
    away: watch::Sender<Option<(Duration, Rejoin)>>,
    /// The replica the client calls; a new value moves it there.
    home: watch::Sender<usize>,
    action: Action,
}

struct Worker {
    task: JoinHandle<Result<(), Error>>,
    manager: Arc<SimActionsManager>,
    spec: WorkerSpec,
    /// The replica the worker connects to.
    home: Arc<AtomicUsize>,
    /// Its termination signal.
    shutdown: broadcast::Sender<ShutdownGuard>,
    /// The id the production worker names itself by.
    id: Option<String>,
}

struct Scheduler {
    client: Arc<SimpleScheduler>,
    /// The fake Redis listener this incarnation reached the store through.
    redis_port: Option<u16>,
    /// The fake Redis that listener is on.
    redis: Option<FakeRedisBackend<RedisSubscriptionManager>>,
    /// Cut off from the store; see `World::partition_replica`.
    partitioned: bool,
    worker: Arc<dyn WorkerScheduler>,
}

/// Everything one run of a scenario on one backend owns.
pub struct World {
    backend: Backend,
    spec: SimpleSpec,
    net: Arc<Net>,
    trace: Trace,
    registry: Arc<Registry>,
    store_manager: Arc<StoreManager>,
    cas: Store,
    redis: Option<FakeRedisBackend<RedisSubscriptionManager>>,
    /// The replica promoted on the far side of a partition that isolates
    /// the primary, and which scheduler replicas reach it.
    promoted: Option<FakeRedisBackend<RedisSubscriptionManager>>,
    on_promoted: Vec<bool>,
    /// One slot per replica; `None` while that replica is down.
    schedulers: Vec<Option<Scheduler>>,
    workers: Vec<Worker>,
    clients: HashMap<String, Client>,
    next_worker_id: Arc<AtomicU64>,
    next_operation_id: Arc<AtomicU64>,
    /// Matching passes of every replica, and the most store commands one
    /// replica sent between two of its own.
    passes: Arc<AtomicU64>,
    max_commands_per_pass: Arc<AtomicU64>,
    /// Passes before this time are not measured.
    measure_from_ms: Arc<AtomicU64>,
    /// Backstop judgements of the schedulers already gone.
    backstops_gone: u64,
    seed: u64,
}

impl core::fmt::Debug for World {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("World")
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl World {
    pub(crate) async fn new(
        backend: Backend,
        spec: SimpleSpec,
        seed: u64,
        trace: Trace,
    ) -> Result<Self, Error> {
        let registry = Arc::new(Registry::default());
        let net = Net::new(
            registry.clone(),
            trace.clone(),
            backend.replicas(),
            matches!(backend, Backend::Replicas(_)).then_some(seed),
        );
        let store_manager = Arc::new(StoreManager::new());
        store_manager.add_store(
            CAS_NAME,
            store_factory(
                &StoreSpec::Memory(MemorySpec::default()),
                &store_manager,
                None,
            )
            .await?,
        )?;
        let cas = store_manager
            .get_store(CAS_NAME)
            .err_tip(|| "The CAS was just added")?;
        let redis = match backend {
            Backend::Memory => None,
            Backend::FakeRedis | Backend::Replicas(_) => Some(FakeRedisBackend::new()),
        };
        let mut world = Self {
            backend,
            spec,
            net,
            trace,
            registry,
            store_manager,
            cas,
            redis,
            promoted: None,
            on_promoted: vec![false; backend.replicas()],
            schedulers: (0..backend.replicas()).map(|_| None).collect(),
            workers: Vec::new(),
            clients: HashMap::new(),
            next_worker_id: Arc::new(AtomicU64::new(1)),
            next_operation_id: Arc::new(AtomicU64::new(1)),
            passes: Arc::new(AtomicU64::new(0)),
            max_commands_per_pass: Arc::new(AtomicU64::new(0)),
            measure_from_ms: Arc::new(AtomicU64::new(0)),
            backstops_gone: 0,
            seed,
        };
        for replica in 0..backend.replicas() {
            world.scheduler_up(replica).await?;
        }
        Ok(world)
    }

    /// The replica that leads now.
    pub(crate) fn leader(&self) -> Result<usize, Error> {
        self.schedulers
            .iter()
            .position(|scheduler| {
                scheduler
                    .as_ref()
                    .is_some_and(|scheduler| scheduler.client.leadership().is_leading())
            })
            .ok_or_else(|| make_err!(Code::FailedPrecondition, "No replica leads"))
    }

    pub const fn backend(&self) -> Backend {
        self.backend
    }

    pub const fn spec(&self) -> &SimpleSpec {
        &self.spec
    }

    pub const fn trace(&self) -> &Trace {
        &self.trace
    }

    pub const fn redis(&self) -> Option<&FakeRedisBackend<RedisSubscriptionManager>> {
        self.redis.as_ref()
    }

    pub fn passes(&self) -> u64 {
        self.passes.load(Ordering::Acquire)
    }

    pub fn max_commands_per_pass(&self) -> u64 {
        self.max_commands_per_pass.load(Ordering::Acquire)
    }

    /// Versioned store writes refused because another writer got there
    /// first; none on the memory backend.
    pub fn store_conflicts(&self) -> u64 {
        self.redis
            .as_ref()
            .map_or(0, FakeRedisBackend::version_conflicts)
    }

    /// Fenced writes the store refused: a deposed leader's, late.
    pub fn fence_refusals(&self) -> u64 {
        self.redis
            .as_ref()
            .map_or(0, FakeRedisBackend::fence_refusals)
    }

    /// Judgements the backstop scans made that the timer wheel should have,
    /// every scheduler of the run together.
    pub fn backstops(&self) -> u64 {
        self.backstops_gone
            + self
                .schedulers
                .iter()
                .flatten()
                .map(|s| s.client.liveness_for_test().backstops())
                .sum::<u64>()
    }

    /// Measures store commands per pass only from `ms` on.
    pub(crate) fn measure_from(&self, ms: u64) {
        self.measure_from_ms.store(ms, Ordering::Release);
    }

    pub(crate) fn worker_specs(&self) -> Vec<(String, WorkerSpec)> {
        self.workers
            .iter()
            .enumerate()
            .map(|(i, w)| (worker_name(i), w.spec.clone()))
            .collect()
    }

    fn check_replica(&self, replica: usize) -> Result<(), Error> {
        if replica < self.schedulers.len() {
            return Ok(());
        }
        Err(make_err!(
            Code::InvalidArgument,
            "No replica r{replica} on {:?}",
            self.backend
        ))
    }

    /// Builds the replica's scheduler and its servers and starts serving.
    pub(crate) async fn scheduler_up(&mut self, replica: usize) -> Result<(), Error> {
        self.check_replica(replica)?;
        if self.schedulers[replica].is_some() {
            return Ok(());
        }
        let notify = Arc::new(Notify::new());
        // A listener per incarnation, so stopping this scheduler can take
        // its connections with it, and its commands can be told from a
        // peer's.
        let store = if self.on_promoted[replica] {
            self.promoted.as_ref()
        } else {
            self.redis.as_ref()
        };
        let redis = match store {
            Some(fake) => Some((fake.clone(), fake.clone().run().await)),
            None => None,
        };
        let passes = self.passes.clone();
        let max_commands = self.max_commands_per_pass.clone();
        let measure_from_ms = self.measure_from_ms.clone();
        let on_pass = {
            let redis = redis.clone();
            let counted = AtomicU64::new(0);
            move || {
                passes.fetch_add(1, Ordering::AcqRel);
                if let Some((fake, port)) = &redis {
                    let total = fake.commands_from(*port);
                    let commands = total.saturating_sub(counted.swap(total, Ordering::AcqRel));
                    if SimClock::now_ms() >= measure_from_ms.load(Ordering::Acquire) {
                        max_commands.fetch_max(commands, Ordering::AcqRel);
                    }
                }
                tokio::time::sleep(Duration::from_millis(1))
            }
        };
        let (client, worker) = match &redis {
            None => SimpleScheduler::new_with_now_fn(
                &self.spec,
                MemoryAwaitedActionDb::new_with_operation_id_fn(
                    &EvictionPolicy::default(),
                    notify.clone(),
                    SimInstant::now,
                    OperationIdFn::new(operation_ids(self.next_operation_id.clone())),
                ),
                on_pass,
                notify,
                SimInstant::now,
                None,
                None,
            ),
            Some((fake, port)) => {
                let store = RedisStore::new_standard(RedisSpec {
                    addresses: vec![format!("redis://127.0.0.1:{port}")],
                    experimental_pub_sub_channel: Some("sim_channel".to_string()),
                    ..Default::default()
                })
                .await?;
                fake.add_subscriber(*port, store.subscription_manager().await?);
                // As the scheduler factory builds it: the state in memory,
                // journaled to the store. Replicas lead under the lease; a
                // lone scheduler leads from the start, as the only writer.
                let leadership = Leadership::shared();
                store.fence_with(leadership.clone())?;
                let leased = matches!(self.backend, Backend::Replicas(_));
                if !leased {
                    let value: Arc<str> = Arc::from("sim/1 1 sim");
                    fake.set_string("sl_", &value);
                    leadership.extend(
                        &value,
                        leadership.gate(),
                        tokio::time::Instant::now() + Duration::from_hours(10 * 365 * 24),
                    );
                }
                let timing = LeaseTiming::for_worker_timeout(Duration::from_secs(
                    worker_timeout_s(self.spec.worker_timeout_s),
                ));
                let journal = Journal::new(
                    store.clone(),
                    Some(leadership.clone()),
                    timing,
                    Arc::new(|duration| Box::pin(SimInstant::now().sleep(duration))),
                );
                let db = MemoryAwaitedActionDb::new_with_journal(
                    &EvictionPolicy {
                        // As the scheduler factory passes it: 0 is the
                        // default, not "forever" or "expire now".
                        max_seconds: retain_completed_for_s(self.spec.retain_completed_for_s),
                        ..Default::default()
                    },
                    notify.clone(),
                    SimInstant::now,
                    OperationIdFn::new(operation_ids(self.next_operation_id.clone())),
                    Some(journal),
                );
                let db = if leased {
                    db.with_leader_lease(
                        leadership,
                        Arc::new(StoreLeaderLease::new(store)),
                        timing.hold,
                    )
                } else {
                    db
                };
                let built = SimpleScheduler::new_with_now_fn(
                    &self.spec,
                    db,
                    on_pass,
                    notify,
                    SimInstant::now,
                    None,
                    None,
                );
                // As a leader does once its lease is won, with the scheduler
                // built: the replay seeds its census, and the take-over arms
                // the replayed state's deadlines.
                if !leased {
                    LeaderDuties::prepare(&*built.0).await?;
                    LeaderDuties::take_over(&*built.0).await;
                }
                built
            }
        };

        let mut providers: HashMap<String, Arc<dyn KnownPlatformPropertyProvider>> = HashMap::new();
        providers.insert(SCHEDULER_NAME.to_string(), client.clone());
        let execution = ExecutionServer::new(
            &[WithInstanceName {
                instance_name: INSTANCE_NAME.to_string(),
                config: ExecutionConfig {
                    cas_store: CAS_NAME.to_string(),
                    scheduler: SCHEDULER_NAME.to_string(),
                    experimental_buck2_invocation_isolation: false,
                    execute_stream_heartbeat_s: 0,
                },
            }],
            &providers,
            &self.store_manager,
        )?
        .with_now_fn(SimClock::now);

        let mut schedulers: HashMap<String, Arc<dyn WorkerScheduler>> = HashMap::new();
        schedulers.insert(SCHEDULER_NAME.to_string(), worker.clone());
        let config = WorkerApiConfig {
            scheduler: SCHEDULER_NAME.to_string(),
            disable_kill_revoked_operations: false,
            kill_revoked_operations_interval_s: 0,
        };
        let now_fn: Arc<NowFn> = Arc::new(Box::new(since_epoch));
        WorkerApiServer::spawn_timers(&config, &schedulers, &now_fn);
        let next_worker_id = self.next_worker_id.clone();
        let worker_api =
            WorkerApiServer::new_with_now_fn(&config, &schedulers, Box::new(since_epoch), [0; 6])?
                .with_worker_id_fn(Box::new(move || {
                    format!("{}", next_worker_id.fetch_add(1, Ordering::AcqRel))
                }));

        self.net.serve(replica, Arc::new(worker_api), execution);
        self.schedulers[replica] = Some(Scheduler {
            client,
            redis_port: redis.as_ref().map(|(_, port)| *port),
            redis: redis.map(|(fake, _)| fake),
            partitioned: false,
            worker,
        });
        self.trace.record(if self.schedulers.len() == 1 {
            Event::SchedulerUp
        } else {
            Event::ReplicaUp { replica }
        });
        Ok(())
    }

    /// Stops serving and drops the replica's scheduler; every connection
    /// to it closes. The store, Redis or memory, is what survives.
    /// What a dead process leaves behind is only the store: its tasks may
    /// linger in this runtime, but they lose the servers and, on Redis,
    /// every connection to the store.
    pub(crate) fn scheduler_down(&mut self, replica: usize) -> Result<(), Error> {
        self.check_replica(replica)?;
        if let Some(scheduler) = self.schedulers[replica].take() {
            self.backstops_gone += scheduler.client.liveness_for_test().backstops();
            self.net.unserve(replica);
            if let (Some(redis), Some(port)) = (&scheduler.redis, scheduler.redis_port) {
                redis.retire_listener(port);
            }
            self.trace.record(if self.schedulers.len() == 1 {
                Event::SchedulerDown
            } else {
                Event::ReplicaDown { replica }
            });
        }
        Ok(())
    }

    /// The replica's process is told to stop: its scheduler shuts down,
    /// then the process exits as `scheduler_down` has it.
    pub(crate) async fn scheduler_stop(&mut self, replica: usize) -> Result<(), Error> {
        self.check_replica(replica)?;
        if let Some(scheduler) = &self.schedulers[replica] {
            scheduler.worker.shutdown(ShutdownGuard::default()).await;
        }
        self.scheduler_down(replica)
    }

    /// Cuts the replica off from the store, or lets it back: its store
    /// connections close and are refused, and it hears no publish. Its
    /// workers and clients still reach it.
    pub(crate) fn partition_replica(
        &mut self,
        replica: usize,
        partitioned: bool,
    ) -> Result<(), Error> {
        self.cut_off_replica(replica, partitioned, FakeRedisBackend::retire_listener)
    }

    /// As `partition_replica`, but its store connections stay open and
    /// nothing sent on them is answered.
    pub(crate) fn silence_replica(&mut self, replica: usize, silent: bool) -> Result<(), Error> {
        self.cut_off_replica(replica, silent, FakeRedisBackend::silence_listener)
    }

    /// The replica's store connections stop being read, as across a
    /// partition whose packets TCP retransmits: what it sends meanwhile
    /// reaches the store, late, once `release_held` heals it.
    pub(crate) fn hold_replica(&mut self, replica: usize) -> Result<(), Error> {
        self.cut_off_replica(replica, true, FakeRedisBackend::hold_listener)
    }

    /// A zone partition isolates the store's primary with `leader` and the
    /// workers numbered in `with_leader`. The far side promotes a copy of
    /// the store, which every other scheduler replica reaches from now on,
    /// as after re-resolving the master: each restarts on it. The other
    /// workers lose their connections and reach only the far side.
    pub(crate) async fn isolate_primary_with(
        &mut self,
        leader: usize,
        with_leader: &[usize],
    ) -> Result<(), Error> {
        self.check_replica(leader)?;
        let Some(redis) = &self.redis else {
            return Ok(());
        };
        self.promoted = Some(redis.fork());
        // The isolated primary has lost its replicas; the promoted one has one.
        redis.set_replicas(0);
        redis.set_replication(0, 0);
        let others: Vec<usize> = (0..self.schedulers.len())
            .filter(|replica| *replica != leader)
            .collect();
        for replica in &others {
            self.scheduler_down(*replica)?;
            self.on_promoted[*replica] = true;
            self.scheduler_up(*replica).await?;
        }
        for index in 0..self.workers.len() {
            let name = worker_name(index);
            if with_leader.contains(&index) {
                self.net.confine(&name, Some(vec![leader]));
            } else {
                self.net.confine(&name, Some(others.clone()));
                self.net.cut(&name);
            }
        }
        Ok(())
    }

    /// The partition heals: the isolated primary becomes a replica of the
    /// promoted one, so what it took meanwhile is lost, and every scheduler
    /// replica still on it restarts on the promoted one. Every worker
    /// reaches every replica again.
    pub(crate) async fn heal_isolation(&mut self) -> Result<(), Error> {
        if self.promoted.is_none() {
            return Ok(());
        }
        let deposed: Vec<usize> = (0..self.schedulers.len())
            .filter(|replica| !self.on_promoted[*replica])
            .collect();
        for replica in deposed {
            self.scheduler_down(replica)?;
            self.on_promoted[replica] = true;
            self.scheduler_up(replica).await?;
        }
        for index in 0..self.workers.len() {
            self.net.confine(&worker_name(index), None);
        }
        Ok(())
    }

    /// Every held replica's store traffic arrives.
    pub(crate) fn release_held(&self) {
        if let Some(redis) = &self.redis {
            redis.release_held();
        }
    }

    fn cut_off_replica(
        &mut self,
        replica: usize,
        cut: bool,
        how: fn(&FakeRedisBackend<RedisSubscriptionManager>, u16),
    ) -> Result<(), Error> {
        self.check_replica(replica)?;
        let (Some(redis), Some(scheduler)) = (&self.redis, &mut self.schedulers[replica]) else {
            return Ok(());
        };
        let Some(port) = scheduler.redis_port else {
            return Ok(());
        };
        scheduler.partitioned = cut;
        if cut {
            how(redis, port);
        } else {
            redis.restore_listener(port);
        }
        Ok(())
    }

    /// `count` workers that connect to `replica`.
    pub(crate) fn add_workers(
        &mut self,
        replica: usize,
        count: usize,
        spec: &WorkerSpec,
    ) -> Result<(), Error> {
        self.check_replica(replica)?;
        for _ in 0..count {
            let worker = self.new_worker(self.workers.len(), replica, spec, None);
            self.workers.push(worker);
        }
        Ok(())
    }

    /// The worker process dies and a new one starts in its place, naming
    /// itself as the one that died did, as a process restarted in place
    /// with its id file does.
    pub(crate) fn restart_worker(&mut self, index: usize, half_open: bool) {
        let Some(old) = self.workers.get(index) else {
            return;
        };
        if old.task.is_finished() {
            return;
        }
        old.task.abort();
        if !half_open {
            self.net.cut(&worker_name(index));
        }
        self.trace.record(Event::WorkerStopped {
            worker: worker_name(index),
        });
        let (replica, spec, worker_id) = (
            old.home.load(Ordering::Acquire),
            old.spec.clone(),
            old.id.clone(),
        );
        self.workers[index] = self.new_worker(index, replica, &spec, worker_id);
    }

    fn new_worker(
        &self,
        index: usize,
        replica: usize,
        spec: &WorkerSpec,
        worker_id: Option<String>,
    ) -> Worker {
        {
            let name = worker_name(index);
            let config = LocalWorkerConfig {
                name: name.clone(),
                max_inflight_tasks: spec.max_inflight,
                platform_properties: spec
                    .properties
                    .iter()
                    .map(|(k, v)| (k.clone(), WorkerProperty::Values(vec![v.clone()])))
                    .collect(),
                worker_api_endpoint: EndpointConfig {
                    timeout: Some(spec.keepalive_timeout_s),
                    ..Default::default()
                },
                ..Default::default()
            };
            let manager = Arc::new(
                SimActionsManager::new(&name, self.net.clone())
                    .with_cgroup_leaves(spec.cgroup_leaves),
            );
            manager.disk().set_free_kb(spec.free_disk_kb);
            let home = Arc::new(AtomicUsize::new(replica));
            if let Some(keeps) = spec.keeps {
                let task =
                    adopting_worker::spawn(&name, &self.net, &manager, spec, keeps, home.clone());
                return Worker {
                    task,
                    manager,
                    spec: spec.clone(),
                    home,
                    shutdown: broadcast::channel(1).0,
                    id: None,
                };
            }
            let net = self.net.clone();
            let connect_name = name.clone();
            let connect_home = home.clone();
            // A fixed sequence per worker, so backoffs repeat run to run.
            let jitter = AtomicU32::new(
                u32::try_from(self.seed.wrapping_add(index as u64 * 7919) % 1000).unwrap_or(0),
            );
            let worker = LocalWorker::new_with_connection_factory_and_actions_manager(
                Arc::new(config),
                manager.clone(),
                Box::new(move || {
                    let client = InProcessWorkerClient::connect(
                        &connect_name,
                        net.route(connect_home.load(Ordering::Acquire)),
                        &net,
                    );
                    Box::pin(async move { client })
                }),
                Box::new(|duration| Box::pin(tokio::time::sleep(duration))),
            )
            .with_jitter_fn(Box::new(move || jitter.fetch_add(379, Ordering::AcqRel)))
            // Nothing read from the host, nothing on a thread outside this
            // runtime: the run depends on its seed alone.
            .with_observed_capacity(None)
            .with_memory_limited(false)
            // The keepalive carries a load only with a memory figure, as a
            // Linux worker always has; a worker scripted with a disk figure
            // gets a memory figure nothing vetoes on, so its disk is seen.
            .with_fixed_free_memory(spec.free_disk_kb.map(|_| u64::MAX / 2));
            let worker = match worker_id {
                Some(worker_id) => worker.with_worker_id(worker_id),
                None => worker,
            };
            let worker_id = Some(worker.worker_id().to_string());
            let (shutdown, shutdown_rx) = broadcast::channel(1);
            let trace = self.trace.clone();
            let stopped_name = name.clone();
            let task = background_spawn!("sim_worker", async move {
                let result = worker.run(shutdown_rx).await;
                trace.record(Event::WorkerStopped {
                    worker: stopped_name,
                });
                result
            });
            self.trace.record(Event::WorkerStarted { worker: name });
            Worker {
                task,
                manager,
                spec: spec.clone(),
                home,
                shutdown,
                id: worker_id,
            }
        }
    }

    /// The worker's connection closes and it reconnects to `replica`, as
    /// when a load balancer hands its next connection to another replica.
    pub(crate) fn move_worker(&self, index: usize, replica: usize) -> Result<(), Error> {
        self.check_replica(replica)?;
        if let Some(worker) = self.workers.get(index) {
            worker.home.store(replica, Ordering::Release);
            self.net.cut(&worker_name(index));
        }
        Ok(())
    }

    /// The client's stream closes and it re-subscribes at `replica`.
    pub(crate) fn move_client(&self, op: &str, replica: usize) -> Result<(), Error> {
        self.check_replica(replica)?;
        if let Some(client) = self.clients.get(op) {
            client.home.send_replace(replica);
        }
        Ok(())
    }

    /// The free disk worker `index` reports from now on.
    pub(crate) fn set_disk(&self, index: usize, free_kb: u64) {
        if let Some(worker) = self.workers.get(index) {
            worker.manager.disk().set_free_kb(Some(free_kb));
        }
    }

    /// The worker process dies: its task is aborted and its connection
    /// closes.
    pub(crate) fn kill_worker(&self, index: usize) {
        if let Some(worker) = self.workers.get(index) {
            if worker.task.is_finished() {
                return;
            }
            worker.task.abort();
            self.net.cut(&worker_name(index));
            self.trace.record(Event::WorkerStopped {
                worker: worker_name(index),
            });
        }
    }

    /// The worker process gets a termination signal, drains, and exits once
    /// its drain lets go of the signal.
    pub(crate) fn stop_worker(&self, index: usize) {
        let Some(worker) = self.workers.get(index) else {
            return;
        };
        if worker.task.is_finished() {
            return;
        }
        let mut signal = ShutdownGuard::default();
        drop(worker.shutdown.send(signal.clone()));
        let task = worker.task.abort_handle();
        let (net, trace, name) = (self.net.clone(), self.trace.clone(), worker_name(index));
        drop(background_spawn!("sim_worker_exit", async move {
            signal.wait_for(Priority::P0).await;
            if !task.is_finished() {
                task.abort();
                net.cut(&name);
                trace.record(Event::WorkerStopped { worker: name });
            }
        }));
    }

    pub(crate) fn cut_worker(&self, index: usize) {
        self.net.cut(&worker_name(index));
    }

    pub(crate) fn set_link(&self, index: usize, link: Link) {
        self.net.set_link(&worker_name(index), link);
    }

    /// Client `op` calls `Execute` for `action` at `replica`.
    pub(crate) async fn execute(
        &mut self,
        replica: usize,
        op: &str,
        action: &Action,
    ) -> Result<(), Error> {
        self.check_replica(replica)?;
        let action_digest = self.upload(action).await?;
        self.trace.record(Event::Submit {
            op: op.to_string(),
            action: action.label(),
            priority: action.priority,
        });
        let request = ExecuteRequest {
            instance_name: INSTANCE_NAME.to_string(),
            skip_cache_lookup: !action.cacheable,
            action_digest: Some(action_digest.into()),
            execution_policy: Some(ExecutionPolicy {
                priority: action.priority,
            }),
            results_cache_policy: None,
            digest_function: digest_function::Value::Sha256.into(),
            inline_stdout: false,
            inline_stderr: false,
            inline_output_files: Vec::new(),
        };
        let state = Arc::new(AtomicU8::new(CLIENT_RUNNING));
        let (gone, gone_rx) = watch::channel(false);
        let (away, away_rx) = watch::channel(None);
        let (home, home_rx) = watch::channel(replica);
        drop(background_spawn!(
            "sim_client",
            run_client(
                self.net.clone(),
                op.to_string(),
                request,
                state.clone(),
                gone_rx,
                away_rx,
                home_rx
            )
        ));
        self.clients.insert(
            op.to_string(),
            Client {
                state,
                gone,
                away,
                home,
                action: action.clone(),
            },
        );
        Ok(())
    }

    pub(crate) fn client_gone(&self, op: &str) {
        if let Some(client) = self.clients.get(op) {
            client.gone.send_replace(true);
        }
    }

    pub(crate) fn client_away(&self, op: &str, for_: Duration, via: Rejoin) {
        if let Some(client) = self.clients.get(op) {
            client.away.send_replace(Some((for_, via)));
        }
    }

    pub(crate) fn action_of(&self, op: &str) -> Option<Action> {
        self.clients.get(op).map(|c| c.action.clone())
    }

    async fn upload(&self, action: &Action) -> Result<DigestInfo, Error> {
        let command = Command {
            arguments: vec!["sim".to_string(), action.label()],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            self.cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            self.cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let proto = ActionProto {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            timeout: action.timeout.map(prost_types_duration),
            do_not_cache: !action.cacheable,
            platform: (!action.properties.is_empty()).then(|| Platform {
                properties: action
                    .properties
                    .iter()
                    .map(|(name, value)| platform::Property {
                        name: name.clone(),
                        value: value.clone(),
                    })
                    .collect(),
            }),
            ..Default::default()
        };
        let digest = serialize_and_upload_message(
            &proto,
            self.cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        self.registry.insert(digest, action.clone());
        Ok(digest)
    }

    /// Clients still waiting on an operation.
    fn clients_waiting(&self) -> usize {
        self.clients
            .values()
            .filter(|c| c.state.load(Ordering::Acquire) == CLIENT_RUNNING)
            .count()
    }

    /// Executions the live workers have not finished.
    fn executions_running(&self) -> usize {
        self.workers
            .iter()
            .filter(|w| !w.task.is_finished())
            .map(|w| w.manager.running())
            .sum()
    }

    /// When every hold the scheduler may keep for a worker that lost its
    /// connection holding an action, and has not come back, has ended: two
    /// worker timeouts and the adoption window after its last update, and a
    /// sweep. Until then the scheduler counts what it held as executing.
    fn holds_end_ms(&self) -> u64 {
        let timeout_s = if self.spec.worker_timeout_s == 0 {
            10
        } else {
            self.spec.worker_timeout_s
        };
        let hold_ms = (2 * timeout_s + ADOPTION_WINDOW.as_secs() + 2) * 1000;
        // Per worker, the actions dispatched to it that it has not answered.
        let mut held: HashMap<String, Vec<String>> = HashMap::new();
        let mut lost = HashMap::new();
        for record in self.trace.records() {
            match record.event {
                Event::Dispatch { worker, action, .. } => {
                    held.entry(worker).or_default().push(action);
                }
                Event::Result { worker, action, .. } | Event::Decline { worker, action } => {
                    if let Some(actions) = held.get_mut(&worker) {
                        actions.retain(|a| *a != action);
                    }
                }
                Event::WorkerConnected { worker, .. } => {
                    lost.remove(&worker);
                }
                Event::WorkerDisconnected { worker } | Event::WorkerStopped { worker }
                    if held.get(&worker).is_some_and(|actions| !actions.is_empty()) =>
                {
                    lost.insert(worker, record.at_ms);
                }
                _ => {}
            }
        }
        lost.into_values().max().map_or(0, |at| at + hold_ms)
    }

    /// Advances until every client has its answer, no worker is running
    /// anything, every hold for a lost worker has ended and nothing has
    /// reached the trace for `QUIET`, or `budget` runs out. Returns whether
    /// it got quiet.
    pub(crate) async fn settle(&self, clock: &SimClock, budget: Duration) -> bool {
        const QUIET: Duration = Duration::from_secs(2);
        let poll = Duration::from_millis(100);
        let mut waited = Duration::ZERO;
        let mut quiet_for = Duration::ZERO;
        let mut seen = self.trace.len();
        let mut holds_end = None;
        loop {
            let idle = self.clients_waiting() == 0 && self.executions_running() == 0;
            let records = self.trace.len();
            if idle && records == seen {
                if quiet_for >= QUIET
                    && SimClock::now_ms() >= *holds_end.get_or_insert_with(|| self.holds_end_ms())
                {
                    return true;
                }
            } else {
                quiet_for = Duration::ZERO;
                holds_end = None;
            }
            seen = records;
            if waited >= budget {
                return false;
            }
            clock.advance(poll).await;
            waited += poll;
            if idle {
                quiet_for += poll;
            }
        }
    }

    /// Records what the scheduler has executing next to what the workers
    /// run. Replicas share the store, so the leader answers for all of
    /// them; a standby answers nothing.
    pub(crate) async fn record_ledger(&self) -> Result<(), Error> {
        let scheduler = self
            .schedulers
            .iter()
            .flatten()
            .find(|s| !s.partitioned && s.client.leadership().is_leading());
        let scheduler_executing = match scheduler {
            Some(scheduler) => {
                let stream = scheduler
                    .client
                    .filter_operations(OperationFilter {
                        stages: OperationStageFlags::Executing,
                        // The Redis backend only lists in this order.
                        order_by_priority_direction: Some(OrderDirection::Desc),
                        ..Default::default()
                    })
                    .await?;
                stream.count().await
            }
            None => 0,
        };
        self.trace.record(Event::Ledger {
            scheduler_executing,
            workers_running: self.executions_running(),
        });
        Ok(())
    }

    /// Stops every task this world started, so the runtime can go.
    pub(crate) fn shutdown(&mut self) {
        for client in self.clients.values() {
            client.gone.send_replace(true);
        }
        for (index, worker) in self.workers.iter().enumerate() {
            worker.task.abort();
            self.net.cut(&worker_name(index));
        }
        for replica in 0..self.schedulers.len() {
            drop(self.scheduler_down(replica));
        }
    }
}

/// Operation ids in order, `op-1` first, carried over a restart so a new
/// scheduler never reuses one.
fn operation_ids(next: Arc<AtomicU64>) -> impl Fn() -> OperationId + Clone + Send + Sync + 'static {
    move || OperationId::from(format!("op-{}", next.fetch_add(1, Ordering::AcqRel)))
}

/// The steady virtual time since the Unix epoch, as `WorkerApiServer`
/// reads it.
#[allow(clippy::unnecessary_wraps, reason = "the shape `NowFn` takes")]
fn since_epoch() -> Result<Duration, Error> {
    Ok(SimClock::steady()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default())
}

pub(crate) fn worker_name(index: usize) -> String {
    format!("w{index}")
}

fn prost_types_duration(duration: Duration) -> prost_types::Duration {
    prost_types::Duration {
        seconds: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        nanos: i32::try_from(duration.subsec_nanos()).unwrap_or(0),
    }
}

fn stage_of(operation: &Operation) -> Stage {
    operation
        .metadata
        .as_ref()
        .and_then(|any| ExecuteOperationMetadata::decode(any.value.as_slice()).ok())
        .map_or(Stage::Unknown, |metadata| Stage::from_proto(metadata.stage))
}

fn outcome_of(operation: &Operation) -> Outcome {
    match &operation.result {
        Some(operation::Result::Error(status)) => Outcome::Failed(status.code),
        Some(operation::Result::Response(any)) => {
            match ExecuteResponse::decode(any.value.as_slice()) {
                Ok(response) => match response.status {
                    Some(status) if status.code != 0 => Outcome::Failed(status.code),
                    _ => Outcome::Exited(response.result.map_or(0, |r| r.exit_code)),
                },
                Err(_) => Outcome::Failed(Code::Internal as i32),
            }
        }
        None => Outcome::Failed(Code::Unknown as i32),
    }
}

/// How many times a client retries a call that failed outright before it
/// gives up, as Bazel's `--remote_retries` does.
const CLIENT_RETRIES: u32 = 5;
const CLIENT_RETRY_DELAY: Duration = Duration::from_secs(1);
/// Retries at once on another connection after a not-leader answer, before
/// one waits `CLIENT_RETRY_DELAY`.
const NOT_LEADER_RETRIES: u32 = 8;

/// One client operation: `Execute`, then read the stream to the end. A
/// stream that ends or fails early is re-subscribed with `WaitExecution`;
/// one the server no longer knows is executed again. Told to step away, the
/// client drops its stream, waits, and comes back as `away` says. Moved to
/// another replica, it drops its stream and re-subscribes there at once.
async fn run_client(
    net: Arc<Net>,
    op: String,
    request: ExecuteRequest,
    state: Arc<AtomicU8>,
    mut gone: watch::Receiver<bool>,
    mut away: watch::Receiver<Option<(Duration, Rejoin)>>,
    mut home: watch::Receiver<usize>,
) {
    let trace = net.trace().clone();
    let mut name: Option<String> = None;
    let mut failures = 0;
    let mut not_leader = 0;
    // Until when a stream that ended before its operation is subscribed to
    // again without counting a failure, as the gRPC scheduler does.
    let mut resubscribe_until: Option<tokio::time::Instant> = None;
    let mut last_stage = None;
    // Set when the client comes back from stepping away, which it does at
    // once rather than after the retry delay.
    let mut rejoined = false;
    loop {
        if *gone.borrow() {
            break;
        }
        let replica = net.route(*home.borrow_and_update());
        let Some(server) = net.execution(replica) else {
            if wait_or_gone(&mut gone, CLIENT_RETRY_DELAY).await {
                break;
            }
            continue;
        };
        let mut epoch = net.epoch(replica);
        let start_epoch = *epoch.borrow_and_update();
        let response = match &name {
            None => server.execute(Request::new(request.clone())).await,
            Some(name) => {
                server
                    .wait_execution(Request::new(WaitExecutionRequest { name: name.clone() }))
                    .await
            }
        };
        let mut stream = match response {
            Ok(response) => {
                not_leader = 0;
                resubscribe_until = None;
                response.into_inner()
            }
            // At once on another connection, a few times, as the gRPC
            // scheduler retries; then as any other refusal.
            Err(status)
                if status.metadata().get(NOT_LEADER_KEY).is_some()
                    && not_leader < NOT_LEADER_RETRIES =>
            {
                not_leader += 1;
                continue;
            }
            // Within the window of a stream that ended early, the try is
            // made again without counting it, unless the scheduler no longer
            // knows the operation: the gRPC scheduler ends the stream then.
            Err(status)
                if status.code() != TonicCode::NotFound
                    && resubscribe_until
                        .is_some_and(|until| tokio::time::Instant::now() < until) =>
            {
                not_leader = 0;
                if wait_or_gone(&mut gone, CLIENT_RETRY_DELAY).await {
                    break;
                }
                continue;
            }
            Err(status) => {
                not_leader = 0;
                if name.is_some() && status.code() == TonicCode::NotFound {
                    trace.record(Event::ClientResubmit { op: op.clone() });
                    name = None;
                    last_stage = None;
                    continue;
                }
                failures += 1;
                if failures > CLIENT_RETRIES {
                    trace.record(Event::ClientDone {
                        op: op.clone(),
                        outcome: Outcome::Failed(status.code() as i32),
                    });
                    state.store(CLIENT_DONE, Ordering::Release);
                    return;
                }
                trace.record(Event::ClientReconnect {
                    op: op.clone(),
                    code: status.code() as i32,
                });
                if wait_or_gone(&mut gone, CLIENT_RETRY_DELAY).await {
                    break;
                }
                continue;
            }
        };
        loop {
            tokio::select! {
                item = stream.next() => match item {
                    Some(Ok(operation)) => {
                        name = Some(operation.name.clone());
                        let seen = stage_of(&operation);
                        if last_stage != Some(seen) {
                            trace.record(Event::ClientStage { op: op.clone(), stage: seen });
                            last_stage = Some(seen);
                        }
                        if operation.done {
                            trace.record(Event::ClientDone {
                                op: op.clone(),
                                outcome: outcome_of(&operation),
                            });
                            state.store(CLIENT_DONE, Ordering::Release);
                            return;
                        }
                    }
                    Some(Err(status)) => {
                        trace.record(Event::ClientReconnect { op: op.clone(), code: status.code() as i32 });
                        resubscribe_until.get_or_insert_with(|| tokio::time::Instant::now() + ADOPTION_WINDOW);
                        break;
                    }
                    None => {
                        trace.record(Event::ClientReconnect { op: op.clone(), code: -1 });
                        resubscribe_until.get_or_insert_with(|| tokio::time::Instant::now() + ADOPTION_WINDOW);
                        break;
                    }
                },
                changed = gone.changed() => {
                    if changed.is_err() || *gone.borrow() {
                        drop(stream);
                        trace.record(Event::ClientGone { op: op.clone() });
                        state.store(CLIENT_GONE, Ordering::Release);
                        return;
                    }
                }
                changed = epoch.changed() => {
                    if changed.is_err() || *epoch.borrow() != start_epoch {
                        trace.record(Event::ClientReconnect { op: op.clone(), code: Code::Unavailable as i32 });
                        resubscribe_until.get_or_insert_with(|| tokio::time::Instant::now() + ADOPTION_WINDOW);
                        break;
                    }
                }
                changed = home.changed() => {
                    if changed.is_err() {
                        // The world went; nobody will move this client again.
                        trace.record(Event::ClientGone { op: op.clone() });
                        state.store(CLIENT_GONE, Ordering::Release);
                        return;
                    }
                    trace.record(Event::ClientReconnect { op: op.clone(), code: Code::Unavailable as i32 });
                    rejoined = true;
                    break;
                }
                changed = away.changed() => {
                    let step = if changed.is_ok() { *away.borrow_and_update() } else { None };
                    let Some((for_, via)) = step else {
                        if changed.is_err() {
                            // The world went; nobody will step this client again.
                            trace.record(Event::ClientGone { op: op.clone() });
                            state.store(CLIENT_GONE, Ordering::Release);
                            return;
                        }
                        continue;
                    };
                    drop(stream);
                    trace.record(Event::ClientAway { op: op.clone() });
                    if wait_or_gone(&mut gone, for_).await {
                        trace.record(Event::ClientGone { op: op.clone() });
                        state.store(CLIENT_GONE, Ordering::Release);
                        return;
                    }
                    if via == Rejoin::Execute {
                        name = None;
                    }
                    trace.record(Event::ClientRejoin { op: op.clone(), via });
                    rejoined = true;
                    break;
                }
            }
        }
        last_stage = None;
        if std::mem::take(&mut rejoined) {
            continue;
        }
        if wait_or_gone(&mut gone, CLIENT_RETRY_DELAY).await {
            break;
        }
    }
    trace.record(Event::ClientGone { op });
    state.store(CLIENT_GONE, Ordering::Release);
}

/// Sleeps `delay`; true when the client left meanwhile.
async fn wait_or_gone(gone: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    tokio::select! {
        () = tokio::time::sleep(delay) => *gone.borrow(),
        changed = gone.changed() => changed.is_err() || *gone.borrow(),
    }
}
