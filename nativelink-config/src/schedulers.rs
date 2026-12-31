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

use std::collections::HashMap;

#[cfg(feature = "dev-schema")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::serde_utils::{
    convert_data_size_with_shellexpand, convert_duration_with_shellexpand,
    convert_duration_with_shellexpand_and_negative, convert_numeric_with_shellexpand,
    convert_optional_numeric_with_shellexpand, convert_string_with_shellexpand,
};
use crate::stores::{GrpcEndpoint, Retry, StoreRefName};

#[derive(Deserialize, Serialize, Debug)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum SchedulerSpec {
    Simple(SimpleSpec),
    Grpc(GrpcSpec),
    CacheLookup(CacheLookupSpec),
    PropertyModifier(PropertyModifierSpec),
    HistoricalResource(HistoricalResourceSpec),
}

/// When the scheduler matches tasks to workers that are capable of running
/// the task, this value will be used to determine how the property is treated.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, Hash, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum PropertyType {
    /// Requires the platform property to be a u64 and when the scheduler looks
    /// for appropriate worker nodes that are capable of executing the task,
    /// the task will not run on a node that has less than this value.
    Minimum,

    /// Requires the platform property to be a string and when the scheduler
    /// looks for appropriate worker nodes that are capable of executing the
    /// task, the task will not run on a node that does not have this property
    /// set to the value with exact string match.
    Exact,

    /// Does not restrict on this value and instead will be passed to the worker
    /// as an informational piece.
    /// TODO(palfrey) In the future this will be used by the scheduler and worker
    /// to cause the scheduler to prefer certain workers over others, but not
    /// restrict them based on these values.
    Priority,

    //// Allows jobs to be requested with said key, but without requiring workers
    //// to have that key
    Ignore,
}

/// When a worker is being searched for to run a job, this will be used
/// on how to choose which worker should run the job when multiple
/// workers are able to run the task.
#[derive(Copy, Clone, Deserialize, Serialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum WorkerAllocationStrategy {
    /// Prefer workers that have been least recently used to run a job.
    #[default]
    LeastRecentlyUsed,
    /// Prefer workers that have been most recently used to run a job.
    MostRecentlyUsed,
    /// Prefer the worker running the fewest actions, least recently used
    /// among equals. A worker that just joined has nothing running, so it
    /// takes the next action instead of waiting for every older worker to
    /// be used once more, and a burst spreads across the fleet instead of
    /// filling one worker to its concurrency cap.
    LeastLoaded,
    /// Prefer the worker the action fits most tightly: among the workers
    /// that can take it, the one whose remaining `minimum` properties
    /// (memory, CPU) would be smallest afterwards, as a share of what it
    /// advertises. Big actions are kept for the workers with big room and
    /// small ones fill the gaps, so a fleet of mixed sizes wastes the
    /// least. A `priority` property on the action that a worker carries
    /// with the same value prefers that worker before the fit is judged,
    /// which is what such a property is for (a zone, a cache locality).
    /// Ties go to the fewest running actions, then least recently used.
    BestFit,
}

// Disabled by default: each log lists every queued and executing operation
// from the scheduler's store, on every replica, which on a shared Redis is
// a full index read per interval per replica.
const fn default_worker_match_logging_interval_s() -> i64 {
    -1
}

// defaults to every 5s
const fn default_fallback_match_interval_s() -> i64 {
    5
}

// defaults to every 30s
const fn default_executing_sweep_interval_s() -> i64 {
    30
}

#[derive(Deserialize, Serialize, Debug, Default)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct SimpleSpec {
    /// A list of supported platform properties mapped to how these properties
    /// are used when the scheduler looks for worker nodes capable of running
    /// the task.
    ///
    /// For example, a value of:
    /// ```json
    /// { "cpu_count": "minimum", "cpu_arch": "exact" }
    /// ```
    /// With a job that contains:
    /// ```json
    /// { "cpu_count": "8", "cpu_arch": "arm" }
    /// ```
    /// Will result in the scheduler filtering out any workers that do not have
    /// `"cpu_arch" = "arm"` and filter out any workers that have less than 8 CPU
    /// cores available.
    ///
    /// The property names here must match the property keys provided by the
    /// worker nodes when they join the pool. In other words, the workers will
    /// publish their capabilities to the scheduler when they join the worker
    /// pool. If the worker fails to notify the scheduler of its (for example)
    /// `"cpu_arch"`, the scheduler will never send any jobs to it, if all jobs
    /// have the `"cpu_arch"` label. We have no special treatment of any platform
    /// property labels other and entirely driven by worker configs and this
    /// config.
    ///
    /// Properties that are not listed here are matched dynamically: workers
    /// that declare the key must match the value exactly, and workers that do
    /// not declare the key are not restricted by it. List a property here to
    /// enforce stricter matching.
    pub supported_platform_properties: Option<HashMap<String, PropertyType>>,

    /// Property requirements a queued action drops once it has waited. When
    /// the scheduler matches a queued action that carries the property
    /// `name` (with `value`, when that is set) and has been queued for
    /// `after_s` seconds or more, it matches the action as if the property
    /// were not there, so any worker that fits the rest of the action can
    /// take it. Nothing is written back: the stored action and the demand
    /// listing of the admin API keep the property.
    ///
    /// The wait runs from when the action was first queued, the time
    /// `unsatisfiable_action_timeout_s` also measures from, so an action
    /// queued again after its worker was lost is usually past it. While one
    /// of these requirements holds, `unsatisfiable_action_timeout_s` judges
    /// the action as if it had lapsed, so the property alone never fails it.
    ///
    /// Meant for a property that a `property_modifier` adds and that is not
    /// listed in `supported_platform_properties`: until the requirement
    /// lapses, workers that advertise another value of the property do not
    /// take the action, and workers that do not advertise it at all do.
    /// Once it lapses the action can run on any pool that fits the rest of
    /// it, so a property used here must not also be what fences other pools.
    ///
    /// Example: `[{ "name": "pool-role", "value": "persistent-workers", "after_s": 180 }]`
    ///
    /// Default: empty (no requirement lapses)
    #[serde(default)]
    pub expiring_requirements: Vec<ExpiringRequirement>,

    /// The amount of time to retain completed actions for in case
    /// a `WaitExecution` is called after the action has completed.
    /// Default: 60 seconds
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub retain_completed_for_s: u32,

    /// Mark operations as completed with error if no client has updated them
    /// within this duration.
    /// Default: 60 seconds
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub client_action_timeout_s: u64,

    /// Periodically count the actions in each stage and report them as the
    /// `execution.active.count` metric.
    ///
    /// Only has an effect when scheduler state lives in a store, which today
    /// means Redis; the in-memory scheduler always maintains this count because
    /// it already holds the state in process. The count is a query against the
    /// scheduler store every 15 seconds from every scheduler replica, so it
    /// adds load to the same backend that serves action scheduling. Leave it
    /// off unless you want the metric.
    ///
    /// Every replica reports the same store-wide totals, so aggregate the
    /// series across replicas with `max`, not `sum`.
    /// Default: false
    #[serde(default)]
    pub enable_active_action_count_metric: bool,

    /// Remove workers from pool once the worker has not responded in this
    /// amount of time in seconds. Any message from the worker counts, not
    /// only keepalives. Eviction requeues everything the worker held, so
    /// keep this well above the longest pause a loaded worker can see.
    /// Default: 10 seconds (four default keepalive intervals)
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub worker_timeout_s: u64,

    /// Maximum time (seconds) an action can stay in Executing state without
    /// any worker update before being timed out and re-queued.
    /// This applies regardless of worker keepalive status, catching cases
    /// where a worker is alive (sending keepalives) but stuck on a specific
    /// action. Set to 0 to disable (relies only on `worker_timeout_s`).
    ///
    /// Default: 0 (disabled)
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub max_action_executing_timeout_s: u64,

    /// How often the scheduler sweeps executing actions for ones to retire:
    /// an action past `max_action_executing_timeout_s` (or its own
    /// `Action.timeout` plus `worker_timeout_s`) with no word from its
    /// worker, and an action whose worker is connected to this scheduler but
    /// no longer runs it, which means its result was lost on the way to the
    /// store. Without the sweep those checks run only inside a client's
    /// `Execute` or `WaitExecution` call, once per `worker_timeout_s`, and never
    /// once the client has gone.
    /// Defaults to 30s. Zero or any negative value disables it.
    #[serde(
        default = "default_executing_sweep_interval_s",
        deserialize_with = "convert_duration_with_shellexpand_and_negative"
    )]
    pub executing_sweep_interval_s: i64,

    /// Evict a worker that has not reported back on an operation it was
    /// told to kill within this many seconds. A healthy worker
    /// acknowledges a kill in moments; one that cannot is wedged, and its
    /// keepalives would otherwise keep `worker_timeout_s` from ever firing
    /// while the dead operation holds its slot. Eviction requeues the
    /// worker's other operations.
    /// Default: 60 seconds
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub unacknowledged_kill_timeout_s: u64,

    /// Requeue a dispatched action the worker has not acknowledged within
    /// this many seconds, untried and without counting an attempt, and
    /// pause the worker. The clock is the worker's own messages: a dispatch
    /// is dated by the worker's last message before it, and the check runs
    /// on each later message, so keep this above a few keepalive intervals.
    /// Workers from v1.7.3 acknowledge every dispatch;
    /// older workers never do, so leave this unset while any are
    /// connected or their every action would be requeued.
    /// Default: unset (off)
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub dispatch_ack_timeout_s: u64,

    /// Fail a queued action once no connected worker has been able to run
    /// it for this many seconds, instead of leaving it queued forever. An
    /// action counts as impossible to run when no connected worker could
    /// take it even when idle: an `exact` value no worker has, a required
    /// key no worker declares, or a `minimum` larger than any worker's
    /// total. An action that is only waiting for a busy worker is never
    /// failed by this setting, and neither is any action while no workers
    /// are connected at all. The `tair` scheduler backend currently requires
    /// 0 because it does not index expiring, non-versioned fleet capability
    /// records.
    ///
    /// The action fails with `FAILED_PRECONDITION` and a message naming the
    /// properties that could not be satisfied. Bazel does not retry this,
    /// and runs the action locally if `--remote_local_fallback` is set.
    ///
    /// The time is measured per distinct set of platform properties, and
    /// each action must also have been queued for this long itself before
    /// it is failed. Actions that queue together therefore fail within
    /// about one timeout of each other, while during a pool outage later
    /// actions fail as they age rather than in an immediate burst. An
    /// action's own wait is measured from its original submission, which
    /// is not reset when a second client attaches to the same action or
    /// when it is queued again after its worker is lost; in those cases
    /// the per-shape clock still guarantees no capable worker was seen for
    /// the full timeout before it is failed.
    ///
    /// Roll this out with the timeout at 0 on every scheduler first and
    /// watch the `scheduler.unsatisfiable.queued` metric for a while:
    /// anything that appears there during normal operation is an action
    /// this setting would have failed. Then set it above the longest time
    /// a worker pool needs to provision or restart, such as scaling up from
    /// zero, a rolling restart of the whole pool, or spot preemption, not
    /// above the typical queue wait. Only properties listed in
    /// `supported_platform_properties` are enforced strictly; a property
    /// that is not listed does not restrict workers that do not declare it.
    /// The memory backend knows only workers connected to this scheduler.
    /// A learned size class is not a promise that its pool is online: a pod
    /// being created or Pending does not stop this clock. For pools that
    /// scale from zero, leave this at 0 or allow the entire cold start through
    /// worker registration, including node creation and image downloads.
    /// Redis peer exchange below also describes connected workers, not
    /// provisioner pool templates. It does not solve this cold-start gap.
    ///
    /// When several schedulers share one Redis backend, each publishes what
    /// its workers can run whenever a worker joins or leaves and at least
    /// every 5 seconds, and reads what the others publish every 5 seconds.
    /// An action is only failed when no scheduler has a worker that could
    /// run it, and never while the other schedulers cannot be read. A
    /// worker that joins or leaves a peer is seen here within about 5
    /// seconds, and the workers of a peer that stops altogether stop
    /// counting within about 20, so keep this well above that. Schedulers
    /// publish whatever this is set to, so roll out a version that has this
    /// setting to every scheduler before setting it on any of them.
    /// (The 5 and 20 seconds follow from `FLEET_EXCHANGE_INTERVAL` and
    /// `FLEET_RECORD_TTL_INTERVALS` in the scheduler; if those change,
    /// remember to change this documentation.)
    ///
    /// Such actions are logged and counted in the
    /// `scheduler.unsatisfiable.queued` metric whatever this is set to.
    ///
    /// Default: 0 (never fail)
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub unsatisfiable_action_timeout_s: u64,

    /// Seconds a queued action waits while no worker at all is connected to
    /// this scheduler, nor, on a shared backend, to any peer, before it
    /// fails with `FailedPrecondition`. `unsatisfiable_action_timeout_s`
    /// only runs against workers that are there, so a pool that scales from
    /// zero is never failed on sight; but a provisioner that will not create
    /// a pod for a shape it cannot serve leaves such an action waiting for
    /// a fleet that never comes, and this is the bound on that. Keep it
    /// above the longest time a pool needs to bring up its first worker.
    /// Default: 0 (never fail)
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub no_worker_action_timeout_s: u64,

    /// If a job returns an internal error or times out this many times the
    /// scheduler completes it with `FailedPrecondition` carrying the last
    /// error, a code clients do not retry. This is to help prevent one rogue
    /// job from infinitely retrying and taking up a lot of resources when the
    /// task itself is the one causing the server to go into a bad state.
    /// A lost worker and a memory escalation are not the action's failures
    /// and have their own budgets: `max_worker_loss_retries` and
    /// `memory_escalation.max_steps`.
    /// Default: 3
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_job_retries: usize,

    /// How many times an action whose worker was lost (disconnected, timed
    /// out, evicted, or OOM-killed as a whole) is queued again before the
    /// scheduler completes it with `FailedPrecondition`. A lost worker is
    /// usually not the action's fault, so these do not spend
    /// `max_job_retries`; the cap only stops an action that takes a worker
    /// down every time it runs.
    /// Default: 10
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_worker_loss_retries: usize,

    /// The strategy used to assign workers jobs.
    #[serde(default)]
    pub allocation_strategy: WorkerAllocationStrategy,

    /// The name of a `minimum` platform property, usually `memory_kb`, that
    /// the scheduler compares against the free memory each worker reports
    /// with its keepalive: a worker reporting less than the action asks for
    /// is skipped for that action, whatever the admission ledger says. The
    /// ledger only subtracts what actions declare; this catches the ones
    /// that declared too little. Workers older than v1.7.3 report nothing
    /// and are never vetoed.
    /// Default: unset (off)
    #[serde(default)]
    pub live_memory_veto: Option<String>,

    /// When a worker reports an action killed for memory (`KILLED_MEMORY`,
    /// by its own reservation enforcement or by the kernel), requeue the
    /// action with a larger reservation instead of failing it. Escalations
    /// have their own budget (`max_steps`) and do not spend
    /// `max_job_retries`. The reservation grows to the largest memory any
    /// connected worker advertises (or `max_kb`); the last step reserves
    /// that worker whole, memory and CPU, so the action runs alone, and only
    /// a kill there fails the action: nothing in the fleet could run it.
    /// A worker that goes away on its own mid-action (a pod OOM-killed as
    /// a whole looks like that) escalates the action the same way: on that
    /// loss when the worker's last keepalive showed the action above its
    /// reservation, otherwise from `escalate_after_worker_losses`. Such
    /// losses still spend
    /// `max_worker_loss_retries`.
    /// Default: unset (a memory kill fails the action)
    #[serde(default)]
    pub memory_escalation: Option<MemoryEscalationSpec>,

    /// Hold a worker for a queued action that keeps finding no room. An
    /// action whose reservation only fits an idle worker starves under
    /// load: every pass tries it first and finds each worker partly busy,
    /// then fills the room that opens with newer, smaller actions, so no
    /// worker ever drains for it. With this set, once such an action has
    /// waited `hold_after_s` and fits no busy worker until more than one
    /// of that worker's actions finish, the scheduler picks a worker that
    /// would fit it idle and offers it nothing else until a worker takes
    /// the action, it leaves the queue, or `max_hold_s` passes. An action
    /// one completion would make room for is waiting its turn and gets no
    /// hold while turns are given. It gets one once the turn is not
    /// coming: some worker that could run it has, since the action had
    /// waited `hold_after_s`, given actions that joined the queue later
    /// and are no more urgent enough room to have held it, whether they
    /// joined before that moment or after. That is the case for every
    /// queued action of a size while one of that size still runs
    /// somewhere. An action no connected worker would fit even idle gets
    /// no hold. Each scheduler replica holds only workers connected to
    /// it; replicas sharing a queue take turns per action, by a hash of
    /// the action over the replicas whose workers would fit it as the
    /// fleet census last read them, so one worker is held for it
    /// fleet-wide. A replica whose own workers go on giving such room
    /// away while the turn is another's holds for the action itself once
    /// that replica has had `max_hold_s` to. While a replica cannot read
    /// the census it holds on its own.
    /// Default: unset (off)
    #[serde(default)]
    pub reservation_hold: Option<ReservationHoldSpec>,

    /// How many times an action whose command ran past its timeout on a
    /// worker is queued again for a different worker before the timeout
    /// is final. A worker whose host has gone slow runs everything it is
    /// given many times slower and times out actions that finish in
    /// seconds elsewhere, and nothing tells that from an action that is
    /// slow by itself until it has run elsewhere: the retry is that second
    /// opinion, and the matcher prefers any worker but the one that timed
    /// it out. An action that times out on the second worker fails with
    /// the timeout, as before. Each retry runs the action again, so this
    /// bounds the cost of an action that really is too slow. 0 keeps a
    /// timeout final on its first occurrence.
    /// The retry also keeps off every worker on the node the timeout
    /// happened on, where workers say which node they are on through the
    /// `node_name` platform property (the chart's `advertiseNodeName`,
    /// off by default). Without it the retry keeps off that worker only
    /// and may land on another worker of the same host.
    /// Default: 1
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub max_timeout_retries: Option<usize>,

    /// Drain a worker whose recent attempts keep failing. A worker that
    /// times out or errors most of what it is given while the rest of the
    /// fleet does not is a bad worker, whatever its host reports; this
    /// stops dispatch to it on the scheduler's own evidence, without a
    /// probe for the cause. See `WorkerOutcomeTripwireSpec`.
    /// Default: unset (off)
    #[serde(default)]
    pub worker_outcome_tripwire: Option<WorkerOutcomeTripwireSpec>,

    /// The storage backend to use for the scheduler.
    /// Default: memory
    pub experimental_backend: Option<ExperimentalSimpleSchedulerBackend>,

    /// Every N seconds, do logging of worker matching
    /// e.g. "worker busy", "can't find any worker", and the oldest queued
    /// and executing operations. Each pass lists every queued and executing
    /// operation from the store, on every scheduler replica: with a shared
    /// Redis that is a full index read per interval per replica, which is
    /// why it is off unless asked for. Turn it on for a look, not for good.
    /// Defaults to `-1` (disabled). Any positive value enables it.
    #[serde(
        default = "default_worker_match_logging_interval_s",
        deserialize_with = "convert_duration_with_shellexpand_and_negative"
    )]
    pub worker_match_logging_interval_s: i64,

    /// Every N seconds, run a worker matching pass even if no task or worker
    /// change notification arrived. This is a safety net for missed
    /// notifications and for scheduler backends with eventually consistent
    /// searches (for example Redis), where an operation that was re-queued
    /// may not be visible to the search triggered by its own notification.
    /// Without this, such an operation can stay queued until an unrelated
    /// event triggers another matching pass.
    /// Defaults to 5s. Zero or any negative value disables it.
    #[serde(
        default = "default_fallback_match_interval_s",
        deserialize_with = "convert_duration_with_shellexpand_and_negative"
    )]
    pub fallback_match_interval_s: i64,
}

impl SimpleSpec {
    /// The spec an empty `simple` section gives: `Default` plus what serde
    /// fills in for a field left out. `Default` alone leaves the executing
    /// sweep and the fallback matching pass off, which no config does;
    /// whatever wants production's scheduler starts here.
    #[must_use]
    pub fn from_config_defaults() -> Self {
        Self {
            executing_sweep_interval_s: default_executing_sweep_interval_s(),
            worker_match_logging_interval_s: default_worker_match_logging_interval_s(),
            fallback_match_interval_s: default_fallback_match_interval_s(),
            ..Self::default()
        }
    }
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum ExperimentalSimpleSchedulerBackend {
    /// Use an in-memory store for the scheduler.
    Memory,
    /// Use a redis store for the scheduler.
    Redis(ExperimentalRedisSchedulerBackend),
    /// Use a Tair store with `TairSearch` for the scheduler.
    Tair(ExperimentalTairSchedulerBackend),
}

#[derive(Deserialize, Serialize, Debug, Default)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalRedisSchedulerBackend {
    /// A reference to the redis store to use for the scheduler.
    /// Note: This MUST resolve to a `RedisSpec`.
    pub redis_store: StoreRefName,
}

#[derive(Deserialize, Serialize, Debug, Default)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalTairSchedulerBackend {
    /// A reference to the Tair store to use for the scheduler.
    /// Note: This MUST resolve to a `TairStore`.
    pub tair_store: StoreRefName,
}

/// A scheduler that forwards requests to an upstream scheduler. This
/// is useful to use when doing some kind of local action cache or CAS away from
/// the main cluster of workers. In general, it's more efficient to point the
/// build at the main scheduler directly though.
#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct GrpcSpec {
    /// The upstream scheduler to forward requests to.
    pub endpoint: GrpcEndpoint,

    /// Retry configuration to use when a network request fails.
    #[serde(default)]
    pub retry: Retry,

    /// Limit the number of simultaneous upstream requests to this many. A
    /// value of zero is treated as unlimited. If the limit is reached the
    /// request is queued.
    /// Default: unlimited
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_concurrent_requests: usize,

    /// The number of connections to make to each specified endpoint to balance
    /// the load over multiple TCP connections.
    /// Default: 1.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub connections_per_endpoint: usize,

    /// Header names to copy from the incoming client request onto every
    /// request sent to the upstream scheduler. Use this to pass through
    /// dynamic credentials such as a JWT sent by the build client.
    ///
    /// Example: `["authorization", "x-custom-token"]`
    ///
    /// The OpenTelemetry trace context and baggage (the client's identity and
    /// build metadata) are always forwarded.
    #[serde(default)]
    pub forward_headers: Vec<String>,

    /// Seconds to wait for the upstream to answer a call, or to start the
    /// stream of an Execute or `WaitExecution`, before giving it up. A
    /// `WaitExecution` or capabilities call given up is tried again. An
    /// Execute is not, since the upstream may have queued it already and
    /// an action with `do_not_cache` set would run twice; the client gets
    /// `DeadlineExceeded` instead.
    /// Default: 30 seconds
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub answer_timeout_s: u64,
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct CacheLookupSpec {
    /// The reference to the action cache store used to return cached
    /// actions from rather than running them again.
    /// To prevent unintended issues, this store should probably be a `CompletenessCheckingSpec`.
    pub ac_store: StoreRefName,

    /// The nested scheduler to use if cache lookup fails.
    pub scheduler: Box<SchedulerSpec>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct PlatformPropertyAddition {
    /// The name of the property to add.
    pub name: String,
    /// The value to assign to the property.
    pub value: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct PlatformPropertyReplacement {
    /// The name of the property to replace.
    pub name: String,
    /// The value to match against, if unset then any instance matches.
    #[serde(default)]
    pub value: Option<String>,
    /// The new name of the property.
    pub new_name: String,
    /// The value to assign to the property, if unset will remain the same.
    #[serde(default)]
    pub new_value: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct PlatformPropertyConditionalAddition {
    /// The property whose presence is the condition. It is left as it is.
    pub when_present: String,
    /// The name of the property to add.
    pub name: String,
    /// The value to assign to the property.
    pub value: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum PropertyModification {
    /// Add a property to the action properties.
    Add(PlatformPropertyAddition),
    /// Add a property only when the action does not set it, keeping the
    /// action's own value when it does.
    Default(PlatformPropertyAddition),
    /// Add a property, overwriting the action's own value, when the action
    /// carries `when_present` with a value that is not empty. For example,
    /// `{ "when_present": "persistentWorkerKey", "name": "pool-role",
    /// "value": "persistent-workers" }` followed by a `default` of
    /// `pool-role` to `general` marks every action with the kind of worker
    /// it should go to.
    AddWhenPresent(PlatformPropertyConditionalAddition),
    /// Remove a named property from the action.
    Remove(String),
    /// If a property is found, then replace it with another one.
    Replace(PlatformPropertyReplacement),
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct PropertyModifierSpec {
    /// A list of modifications to perform to incoming actions for the nested
    /// scheduler. These are performed in order and blindly, so removing a
    /// property that doesn't exist is fine and overwriting an existing property
    /// is also fine. If adding properties that do not exist in the nested
    /// scheduler is not supported and will likely cause unexpected behaviour.
    pub modifications: Vec<PropertyModification>,

    /// The nested scheduler to use after modifying the properties.
    pub scheduler: Box<SchedulerSpec>,
}

const fn default_historical_resource_refresh_interval_s() -> u64 {
    30
}

const fn default_historical_resource_headroom_percent() -> u64 {
    20
}

const fn default_historical_resource_mnemonic_fallback() -> bool {
    true
}

const fn default_historical_resource_window_days() -> u64 {
    7
}

const fn default_historical_resource_memory_budget_bytes() -> u64 {
    512 * 1024 * 1024
}

const fn default_historical_resource_snapshot_interval_s() -> u64 {
    60
}

fn default_historical_resource_cpu_property_name() -> String {
    "cpu_count".to_string()
}

fn default_historical_resource_memory_property_name() -> String {
    "memory_kb".to_string()
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct MemoryEscalationSpec {
    /// The `minimum` platform property carrying the memory reservation.
    /// Default: `memory_kb`
    #[serde(default = "default_historical_resource_memory_property_name")]
    pub property: String,

    /// Each kill scales the reservation by this factor, in hundredths:
    /// 200 doubles it, 150 adds half.
    /// Default: 200
    #[serde(default = "default_memory_escalation_percent")]
    pub percent: u64,

    /// Never reserve more than this many KiB; 0 takes the largest memory
    /// any connected worker advertises.
    /// Default: 0
    #[serde(default)]
    pub max_kb: u64,

    /// The memory values of the fleet's size classes, ascending, in KiB.
    /// When set, a kill steps the reservation to the next class above it
    /// instead of scaling by `percent`; past the top class the last step
    /// reserves the largest worker whole. The chart fills this from the
    /// same classes the `historical_resource` scheduler uses.
    /// Default: empty (scale by `percent`)
    #[serde(default)]
    pub ladder_kb: Vec<u64>,

    /// The `minimum` platform property carrying the CPU reservation. The
    /// last escalation reserves the largest worker's whole memory and,
    /// through this property, its whole CPU, so nothing shares the worker
    /// with the action. Empty leaves CPU alone.
    /// Default: `cpu_count`
    #[serde(default = "default_memory_escalation_cpu_property")]
    pub cpu_property: String,

    /// The most escalations one action gets before the scheduler completes
    /// it with `FailedPrecondition`; 0 lets the ceiling alone bound them.
    /// Escalations on a lost worker spend the same budget, but spending it
    /// there does not end the action: it is queued again at its last
    /// reservation, and `max_worker_loss_retries` ends it if its workers
    /// keep going away.
    /// Default: 8
    #[serde(default = "default_memory_escalation_max_steps")]
    pub max_steps: u64,

    /// From the how-manyth worker lost under one action the requeue also
    /// raises its reservation, the way a memory kill does. A pod
    /// OOM-killed as a whole reaches the scheduler as a lost worker with no
    /// usage report, so without this the action is requeued at the size
    /// that took the pod down until the loss budget ends it. Only a worker
    /// that went away on its own counts (its stream ended, it timed out, or
    /// a command to it failed), not one that was removed, drained or shut
    /// down with the scheduler. 0 never escalates on a loss.
    /// Default: 2
    #[serde(default = "default_memory_escalation_after_worker_losses")]
    pub escalate_after_worker_losses: u64,
}

const fn default_memory_escalation_after_worker_losses() -> u64 {
    2
}

fn default_memory_escalation_cpu_property() -> String {
    "cpu_count".to_string()
}

const fn default_memory_escalation_max_steps() -> u64 {
    8
}

const fn default_memory_escalation_percent() -> u64 {
    200
}

/// A property requirement that a queued action drops once it has waited.
/// See `expiring_requirements`.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExpiringRequirement {
    /// The name of the property.
    pub name: String,
    /// Only this value of the property lapses.
    /// Default: unset (any value lapses)
    #[serde(default)]
    pub value: Option<String>,
    /// Seconds from when the action was queued until the requirement lapses.
    /// At most ten years.
    #[serde(deserialize_with = "convert_expiring_after_s")]
    pub after_s: u64,
}

/// The longest `after_s`: far beyond any queue wait, and far short of
/// overflowing a timestamp.
const MAX_EXPIRING_AFTER_S: u64 = 10 * 365 * 24 * 60 * 60;

fn convert_expiring_after_s<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    let after_s: u64 = convert_duration_with_shellexpand(deserializer)?;
    if after_s > MAX_EXPIRING_AFTER_S {
        return Err(serde::de::Error::custom(format!(
            "after_s of {after_s} is above the limit of {MAX_EXPIRING_AFTER_S} seconds (ten years)"
        )));
    }
    Ok(after_s)
}

#[derive(Deserialize, Serialize, Debug, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ReservationHoldSpec {
    /// Seconds a queued action has to have waited, finding no room on
    /// every pass, before a worker is held for it. Must be above zero.
    /// Default: 30
    #[serde(
        default = "default_reservation_hold_after_s",
        deserialize_with = "convert_duration_with_shellexpand"
    )]
    pub hold_after_s: u64,

    /// Seconds a hold lasts at most, capped at a week. A hold that long
    /// without the action fitting means the worker never reported room for
    /// it even drained; the hold is given up so the worker is not idle for
    /// good, and the action is not held for again until as long has
    /// passed, twice as long for each such expiry in a row on a worker
    /// that was idle (up to sixteen times), since then nothing kept the
    /// action off the worker but the action itself. Must be above zero.
    /// Default: 300
    #[serde(
        default = "default_reservation_max_hold_s",
        deserialize_with = "convert_duration_with_shellexpand"
    )]
    pub max_hold_s: u64,

    /// Most workers held at once on this scheduler replica. 0 is one tenth
    /// of the workers connected to it, and at least one.
    /// Default: 0
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_held_workers: usize,
}

impl Default for ReservationHoldSpec {
    fn default() -> Self {
        Self {
            hold_after_s: default_reservation_hold_after_s(),
            max_hold_s: default_reservation_max_hold_s(),
            max_held_workers: 0,
        }
    }
}

const fn default_reservation_hold_after_s() -> u64 {
    30
}

const fn default_reservation_max_hold_s() -> u64 {
    300
}

/// When the scheduler drains a worker on the outcomes of its own attempts.
/// A command timeout, an input fetch timeout and a worker error are
/// failures; a result, whatever its exit code, is a success. A worker whose
/// last `min_failures` attempts all failed, or whose last `window` attempts
/// hold at least `min_failures` failures that are at least `failure_percent`
/// of them, is drained: it finishes what it runs and is offered nothing
/// more until it reconnects or an operator lifts its drain. Where a worker
/// provisioner runs the fleet, the drain ends with the pod: the provisioner
/// deletes a drained worker once it is idle and replaces it, so the
/// provisioner has to read the drain as evidence about the node, or the
/// replacement lands on the same host and is drained again. The run of failures
/// catches a worker that was healthy and went bad without waiting for half
/// its window to fail; the ratio catches one that fails often but not in a
/// row, and leaves alone one that fails a few of many.
/// At most `max_drained_percent` of the workers connected to this
/// scheduler replica, and at least two (a node's pair), are drained this
/// way at once, so a fault every worker shares (a store down) drains a few
/// workers, not the fleet.
#[derive(Deserialize, Serialize, Debug, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct WorkerOutcomeTripwireSpec {
    /// Recent attempts judged, per worker.
    /// Default: 20
    #[serde(
        default = "default_tripwire_window",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub window: usize,

    /// Failures that drain the worker: this many in a row, or this many
    /// among the attempts judged at `failure_percent` or more of them. Must
    /// be above zero and at most `window`.
    /// Default: 3
    #[serde(
        default = "default_tripwire_min_failures",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub min_failures: usize,

    /// Failures as a percentage of the attempts judged, also required, so
    /// a worker that fails a few of many is left alone. At most 100.
    /// Default: 50
    #[serde(
        default = "default_tripwire_failure_percent",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub failure_percent: usize,

    /// Most workers drained this way at once, as a percentage of the
    /// workers connected to this scheduler replica; at least two. At most
    /// 100.
    /// Default: 20
    #[serde(
        default = "default_tripwire_max_drained_percent",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub max_drained_percent: usize,
}

impl Default for WorkerOutcomeTripwireSpec {
    fn default() -> Self {
        Self {
            window: default_tripwire_window(),
            min_failures: default_tripwire_min_failures(),
            failure_percent: default_tripwire_failure_percent(),
            max_drained_percent: default_tripwire_max_drained_percent(),
        }
    }
}

const fn default_tripwire_window() -> usize {
    20
}

const fn default_tripwire_min_failures() -> usize {
    3
}

const fn default_tripwire_failure_percent() -> usize {
    50
}

const fn default_tripwire_max_drained_percent() -> usize {
    20
}

#[derive(Deserialize, Serialize, Debug, Default, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ColdStartSpec {
    /// Value for `cpu_property_name`, on the scale the workers advertise.
    /// 0 leaves the property alone.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub cpu_count: u64,

    /// Value for `memory_property_name`, in KiB. 0 leaves the property alone.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub memory_kb: u64,

    /// Value for `disk_property_name`, in KiB. 0 leaves the property alone.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub disk_kb: u64,
}

fn default_disk_property_name_for_hints() -> String {
    "disk_kb".to_string()
}

fn default_gpu_property_name_for_hints() -> String {
    "gpu_count".to_string()
}

fn default_gpu_memory_property_name_for_hints() -> String {
    "gpu_memory_kb".to_string()
}

/// A named point on the fleet's size ladder. List them ascending; each
/// should dominate the one before on every dimension it names. A zero
/// leaves that dimension alone.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct SizeClassSpec {
    /// Free text, referenced by hints and by the cold-start policy.
    pub name: String,

    /// Value for `cpu_property_name`, on the scale the workers advertise.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub cpu_count: u64,

    /// Value for `memory_property_name`, in KiB.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub memory_kb: u64,

    /// Value for `disk_property_name`, in KiB.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub disk_kb: u64,

    /// Value for `gpu_property_name`, on the scale the workers advertise:
    /// whole devices, or shares of one where a fleet counts a device in
    /// parts. A share is never measured, so it plays no part in choosing a
    /// class for a measured action. It reaches an action three ways: a
    /// hints-file entry that names this class, one of the rules that pick a
    /// class for an action (`class_by_mnemonic`, `class_by_timeout`,
    /// `default_class`), or, for a class that also names `gpu_memory_kb`,
    /// being the class an action's measured device memory fits.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub gpu_count: u64,

    /// Value for `gpu_memory_property_name`, in KiB: the device memory of
    /// the slice of a GPU this class stands for. A class that names it is
    /// chosen only for an action that was measured holding device memory,
    /// as the smallest such class that holds what it held, and a class that
    /// does not name it is chosen only for an action that was not. Past the
    /// largest such class the measured number stands by itself, so the
    /// action is offered only to a worker advertising that much.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub gpu_memory_kb: u64,
}

/// A class for actions whose timeout is at least `min_timeout_s`. Bazel's
/// test sizes arrive as timeouts (short 60 s, moderate 300 s, long 900 s,
/// eternal 3600 s), so this maps them to classes without a CAS fetch.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct TimeoutClassSpec {
    #[serde(deserialize_with = "convert_numeric_with_shellexpand")]
    pub min_timeout_s: u64,
    pub class: String,
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct HistoricalResourceSpec {
    /// Opt in to learning reservations from worker measurements. Defaults to
    /// false: existing configurations keep using `hints_file` and its refresh
    /// interval. In learning mode the file is only a startup seed.
    #[serde(default)]
    pub learn_from_workers: bool,

    /// Whether an action that nothing more specific sizes takes the size of
    /// its mnemonic alone, across every target. For a broad mnemonic such as
    /// `TestRunner` that is the size of the heaviest targets, which a new
    /// target reserves until it has been measured itself. False skips that
    /// step, in the learned sizes and in `hints_file` alike: the action goes
    /// to `class_by_mnemonic`, `class_by_timeout`, `default_class` or
    /// `cold_start`. Set one of those with it, or the action reserves
    /// nothing. An action whose client names a mnemonic and no target is
    /// learned by its mnemonic only, so with false it always takes those
    /// rules.
    /// Default: true
    #[serde(default = "default_historical_resource_mnemonic_fallback")]
    pub mnemonic_fallback: bool,

    /// JSON hints file. With learning disabled, reload it at `refresh_interval_s`
    /// and preserve the last usable hints if a reload fails. In learning mode,
    /// seed the scheduler's sketch from it, read
    /// once at start when no snapshot is loaded. The scheduler learns what
    /// every kind of action uses from the usage its workers report, so a
    /// file is only worth having for a fresh fleet that inherits another's
    /// history: the admin API's `/scheduler/{instance}/hints` is this shape.
    /// A seeded hint stands until the first real sample of its key.
    ///
    /// Supported file shapes:
    /// ```json
    /// [
    ///   { "target_id": "//pkg:test", "action_mnemonic": "TestRunner", "cpu_count": 2, "memory_kb": 12582912 }
    /// ]
    /// ```
    /// or:
    /// ```json
    /// { "hints": [ ... ] }
    /// ```
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub hints_file: String,

    /// Reload interval for `hints_file` when `learn_from_workers` is false.
    /// Zero reads once. Refresh happens in the background, outside Execute.
    /// Ignored only when learning is explicitly enabled. Default: 30 seconds.
    #[serde(
        default = "default_historical_resource_refresh_interval_s",
        deserialize_with = "convert_duration_with_shellexpand"
    )]
    pub refresh_interval_s: u64,

    /// Headroom over the measured 95th percentile, as a share of it: 20
    /// reserves 20% more than was measured.
    /// Default: 20
    #[serde(
        default = "default_historical_resource_headroom_percent",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub headroom_percent: u64,

    /// A key not measured for this many days is forgotten. Within the
    /// window, two half-window histograms retain each sample for between
    /// half and one full window. A memory kill stops lifting the
    /// key's reservation this many days after it.
    /// Default: 7
    #[serde(
        default = "default_historical_resource_window_days",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub window_days: u64,

    /// Accounting budget for the learned sketch, including keys, map and
    /// probation storage and reserved snapshot working memory. One quarter
    /// funds resident entries; the remainder allows encoding/loading snapshots.
    /// Long keys reduce the number of retained entries. This is conservative
    /// allocation accounting, not a process RSS limit (allocator overhead and
    /// other scheduler data are separate). Default: 512 MiB, holding roughly
    /// 55,000 target keys plus mnemonic and command families with short keys.
    /// An explicitly configured budget is unchanged. Size the process memory
    /// limit above this budget plus the scheduler's other allocations.
    #[serde(
        default = "default_historical_resource_memory_budget_bytes",
        deserialize_with = "convert_data_size_with_shellexpand"
    )]
    pub memory_budget_bytes: u64,

    /// Store for this replica's learned sketch. This must name a store in this
    /// scheduler process's own top-level `stores`, not in another CAS process.
    /// A missing name or failed startup probe logs a warning and disables
    /// persistence until restart; scheduling and in-memory learning continue.
    /// Each replica prefers its own key (`historical_resource_sketch/<replica_id>`).
    /// When that key is missing, it restores the newest compatible snapshot
    /// under the prefix if the store supports listing. Only one history is
    /// restored, never merged. Use a separate store prefix for each logical
    /// scheduler. Fallback scans at most 128 keys; retire old keys with a TTL.
    /// Version 4 snapshots add device memory, and version 3 snapshots still
    /// load, without any. Version 3 uses wide histogram counters; older snapshots are
    /// skipped with a warning. Give the store eviction or a TTL for retired
    /// replica keys. It must support string keys; startup probes write/read.
    /// Ignored when `learn_from_workers` is false. Unset means memory only.
    #[serde(default)]
    pub snapshot_store: Option<String>,

    /// Stable snapshot identity, unique among concurrent writers sharing the
    /// snapshot store. Empty uses `HOSTNAME`, or a random ID if unset. A stable
    /// identity avoids snapshot discovery on restart; Deployment pods whose
    /// names change can use the newest-snapshot fallback. Maximum: 256 bytes.
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub replica_id: String,

    /// How often the snapshot is written. Zero turns the periodic write
    /// off. Writes happen on the periodic tick; shutdown does not flush.
    /// Default: 60 seconds
    #[serde(
        default = "default_historical_resource_snapshot_interval_s",
        deserialize_with = "convert_duration_with_shellexpand"
    )]
    pub snapshot_interval_s: u64,

    /// Platform property name used for CPU minimums. The nested scheduler
    /// must declare it as a `minimum` property (as it must the memory and
    /// disk names): an undeclared property is matched as an exact string,
    /// and an action carrying a number would then match no worker.
    /// Default: `cpu_count`
    #[serde(
        default = "default_historical_resource_cpu_property_name",
        deserialize_with = "convert_string_with_shellexpand"
    )]
    pub cpu_property_name: String,

    /// Platform property name used for memory minimums, expressed in KiB.
    /// Declared as `minimum` on the nested scheduler, like the CPU name.
    /// Default: `memory_kb`
    #[serde(
        default = "default_historical_resource_memory_property_name",
        deserialize_with = "convert_string_with_shellexpand"
    )]
    pub memory_property_name: String,

    /// Platform property name used for disk minimums, expressed in KiB.
    /// Declared as `minimum` on the nested scheduler, like the CPU name.
    /// Default: `disk_kb`
    #[serde(
        default = "default_disk_property_name_for_hints",
        deserialize_with = "convert_string_with_shellexpand"
    )]
    pub disk_property_name: String,

    /// Platform property name used for GPU minimums, on the scale the
    /// workers advertise. Declared as `minimum` on the nested scheduler,
    /// like the CPU name.
    ///
    /// A share of a device is stated, never measured. It comes from a
    /// hints-file entry carrying `gpu_count` (or naming a class that does)
    /// while the file is what sizes actions, and otherwise from the class
    /// the cold-start rules name for the action, which is applied even when
    /// the other dimensions were learned. A value the client sent is never
    /// lowered, and a class rule fills the property only when it is absent.
    /// With `learn_from_workers`, a `gpu_count` in the hints file is not
    /// seeded. An action measured holding device memory also takes the
    /// share of the class that memory fits; see `gpu_memory_property_name`.
    /// Default: `gpu_count`
    #[serde(
        default = "default_gpu_property_name_for_hints",
        deserialize_with = "convert_string_with_shellexpand"
    )]
    pub gpu_property_name: String,

    /// Platform property name used for device memory minimums, expressed in
    /// KiB. Declared as `minimum` on the nested scheduler, like the CPU
    /// name, and advertised by each worker as the device memory it holds.
    ///
    /// Unlike the share it is learned, where something measures it. A
    /// worker reads no device itself: whatever wraps an action reports the
    /// peak it held through the side channel file (`peak_gpu_memory_kb`),
    /// and the scheduler reserves the most any run in the window held, plus
    /// `headroom_percent`. With classes that name `gpu_memory_kb`, the
    /// action takes the smallest one that holds it, with that class's
    /// `gpu_count`. A measurement is reserved only when a class names
    /// `gpu_memory_kb`: with no such class, or with no classes at all, it
    /// is recorded and nothing is asked, since nothing says a worker
    /// advertises device memory. A hints-file entry may state
    /// `gpu_memory_kb` while the file is what sizes actions, and a stated
    /// number is applied as written.
    /// Default: `gpu_memory_kb`
    #[serde(
        default = "default_gpu_memory_property_name_for_hints",
        deserialize_with = "convert_string_with_shellexpand"
    )]
    pub gpu_memory_property_name: String,

    /// The fleet's size ladder. A hint may name a `class` instead of
    /// numbers, and the cold-start policy below picks one for actions no
    /// hint matches. Empty means raw numbers only.
    #[serde(default)]
    pub classes: Vec<SizeClassSpec>,

    /// The class an untagged action gets when no hint and no rule below
    /// matches. Takes precedence over `cold_start` when both are set.
    #[serde(default)]
    pub default_class: Option<String>,

    /// Class by Bazel `action_mnemonic` for untagged actions; a known heavy
    /// mnemonic (`TestRunner`, `Link`) starts in the right class.
    #[serde(default)]
    pub class_by_mnemonic: HashMap<String, String>,

    /// Class by the action's timeout, the largest `min_timeout_s` at or
    /// below the timeout wins. Checked before `default_class`, after the
    /// mnemonic rule.
    #[serde(default)]
    pub class_by_timeout: Vec<TimeoutClassSpec>,

    /// Reservation given to an action that no hint matches and the client
    /// left untagged. Only a property that is absent is filled; a value the
    /// client sent is kept. Without this an untagged action costs the
    /// scheduler's ledger nothing, so any number of them can land on one
    /// worker.
    #[serde(default)]
    pub cold_start: Option<ColdStartSpec>,

    /// Places an action whose inputs are large on a worker that has run it
    /// before, so the worker finds most of those inputs in its local store
    /// instead of downloading them again. Requires `learn_from_workers`:
    /// what each worker fetched is learned from the usage it reports.
    ///
    /// Worker affinity is licensed under the Business Source License 1.1
    /// and requires an enterprise license agreement for shared, production
    /// or commercial use; see `nativelink-scheduler/src/worker_affinity.rs`.
    /// Unset turns it off.
    #[serde(default)]
    pub worker_affinity: Option<WorkerAffinitySpec>,

    /// The nested scheduler to use after applying resource hints.
    pub scheduler: Box<SchedulerSpec>,
}

const fn default_worker_affinity_candidates() -> usize {
    3
}

const fn default_worker_affinity_min_input_bytes() -> u64 {
    1 << 30
}

const fn default_worker_affinity_max_wait_s() -> u64 {
    60
}

const fn default_worker_affinity_max_keys() -> usize {
    100_000
}

/// Worker affinity for actions with large inputs, under
/// `historical_resource`. Licensed under the Business Source License 1.1;
/// see `worker_affinity`.
///
/// An action's key is its target and mnemonic, or its command when the
/// client names no target; never a mnemonic alone, which would send a whole
/// class of actions to the same few workers. A key whose runs on workers
/// that had not run it fetched at least `min_input_bytes` from the CAS is
/// offered first to at most `candidates` workers that could take it: the
/// ones that ran it most recently, then, to fill the set, workers chosen by
/// a stable hash of the key, so repeated runs converge on the same few.
/// When none of them is free and another worker is, the action waits only
/// if one of them holds its inputs, and never longer than `max_wait_s` nor
/// longer than its inputs took to fetch on a cold worker, since waiting
/// longer than the download it saves is a loss. After that any worker that
/// can run it may take it.
#[derive(Deserialize, Serialize, Debug, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct WorkerAffinitySpec {
    /// The most workers an action is preferred on. 1 to 16.
    /// Default: 3
    #[serde(
        default = "default_worker_affinity_candidates",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub candidates: usize,

    /// The input bytes a key's runs on cold workers must fetch from the CAS
    /// for the key to get affinity. Bytes already in the worker's local
    /// store do not count, so a toolchain every worker holds does not turn
    /// it on. Only runs on workers that had not run the key measure it, each
    /// new one weighing half: a warm worker reporting few bytes is the
    /// affinity working and must not switch it off.
    /// Default: 1 GiB
    #[serde(
        default = "default_worker_affinity_min_input_bytes",
        deserialize_with = "convert_data_size_with_shellexpand"
    )]
    pub min_input_bytes: u64,

    /// The longest an action waits for a preferred worker while another
    /// could run it, counted from when it was last queued. Also capped by
    /// the key's input fetch time on cold workers. Zero never waits: a
    /// preferred worker is chosen only when one is free.
    /// Default: 60 seconds
    #[serde(
        default = "default_worker_affinity_max_wait_s",
        deserialize_with = "convert_duration_with_shellexpand"
    )]
    pub max_wait_s: u64,

    /// The most keys remembered; the least recently run is forgotten first.
    /// A key not run within the resource window is forgotten as well.
    /// Default: 100000
    #[serde(
        default = "default_worker_affinity_max_keys",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub max_keys: usize,
}

impl Default for WorkerAffinitySpec {
    fn default() -> Self {
        Self {
            candidates: default_worker_affinity_candidates(),
            min_input_bytes: default_worker_affinity_min_input_bytes(),
            max_wait_s: default_worker_affinity_max_wait_s(),
            max_keys: default_worker_affinity_max_keys(),
        }
    }
}
