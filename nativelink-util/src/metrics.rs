// Copyright 2025 Trace Machina, Inc. All rights reserved.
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

use std::sync::LazyLock;
use std::time::SystemTime;

use opentelemetry::{InstrumentationScope, KeyValue, Value, global, metrics};

use crate::action_messages::{ActionResult, ActionStage};

// Metric attribute keys for cache operations.
pub const CACHE_TYPE: &str = "cache.type";
pub const CACHE_OPERATION: &str = "cache.operation.name";
pub const CACHE_RESULT: &str = "cache.operation.result";

// Metric attribute keys for remote execution operations.
pub const EXECUTION_STAGE: &str = "execution.stage";
pub const EXECUTION_RESULT: &str = "execution.result";
pub const EXECUTION_INSTANCE: &str = "execution.instance";
pub const EXECUTION_PRIORITY: &str = "execution.priority";
pub const EXECUTION_WORKER_ID: &str = "execution.worker_id";
pub const EXECUTION_OUTCOME: &str = "execution.outcome";
pub const EXECUTION_ACTION_MNEMONIC: &str = "execution.action_mnemonic";
pub const EXECUTION_EXIT_CODE: &str = "execution.exit_code";

// Metric attribute keys for gRPC serving, following OTel rpc semconv.
pub const RPC_SERVICE: &str = "rpc.service";
pub const RPC_METHOD: &str = "rpc.method";
pub const RPC_STATUS_CODE: &str = "rpc.grpc.status_code";

// Metric attribute keys for the scheduler.
pub const SCHEDULER_MATCH_RESULT: &str = "scheduler.match.result";
/// The platform properties no worker could satisfy, comma separated.
pub const SCHEDULER_UNSATISFIABLE_PROPERTIES: &str = "scheduler.unsatisfiable.properties";
pub const SCHEDULER_HOLD_OUTCOME: &str = "scheduler.hold.outcome";
/// The age bucket of a queued or executing action.
pub const SCHEDULER_ACTION_AGE: &str = "scheduler.action.age";

// Metric attribute keys for the worker.
pub const WORKER_PREPARE_OUTCOME: &str = "worker.prepare.outcome";
pub const WORKER_RELINK_KIND: &str = "worker.relink.kind";

// Metric attribute keys for object stores.
pub const STORE_OBJECT_PROVIDER: &str = "store.object.provider";
pub const STORE_OBJECT_OPERATION: &str = "store.object.operation";

// Metric attribute keys for tiered stores.
pub const STORE_TIER: &str = "store.tier";
pub const STORE_RESULT: &str = "store.result";
pub const STORE_DIRECTION: &str = "store.direction";

// Metric attribute keys for connection pools.
pub const CONNECTION_POOL: &str = "connection.pool";
pub const CONNECTION_RESULT: &str = "connection.result";

// Metric attribute keys for health checks.
pub const HEALTH_NAMESPACE: &str = "health.namespace";
pub const HEALTH_STATUS: &str = "health.status";

// Metric attribute keys for the worker fleet.
pub const WORKER_STATE: &str = "worker.state";
pub const WORKER_DISCONNECT_REASON: &str = "worker.disconnect.reason";

/// Why a worker left the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerDisconnectReason {
    /// The worker's connection ended without a drain.
    Disconnected,
    /// The worker announced a drain and its connection ended after it.
    Drained,
    /// No message within `worker_timeout_s`.
    Timeout,
    /// A kill sent to the worker was never acknowledged.
    KillUnacknowledged,
    /// A command to the worker or an update from it failed.
    Error,
    /// Removed through the admin API.
    Removed,
    /// The scheduler is shutting down.
    Shutdown,
}

impl WorkerDisconnectReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Drained => "drained",
            Self::Timeout => "timeout",
            Self::KillUnacknowledged => "kill_unacknowledged",
            Self::Error => "error",
            Self::Removed => "removed",
            Self::Shutdown => "shutdown",
        }
    }
}

/// Cache operation types for metrics classification.
#[derive(Debug, Clone, Copy)]
pub enum CacheOperationName {
    /// Data retrieval operations (get, peek, contains, etc.)
    Read,
    /// Data storage operations (insert, update, replace, etc.)
    Write,
    /// Explicit data removal operations
    Delete,
    /// Automatic cache maintenance (evictions, TTL cleanup, etc.)
    Evict,
}

impl From<CacheOperationName> for Value {
    fn from(op: CacheOperationName) -> Self {
        match op {
            CacheOperationName::Read => Self::from("read"),
            CacheOperationName::Write => Self::from("write"),
            CacheOperationName::Delete => Self::from("delete"),
            CacheOperationName::Evict => Self::from("evict"),
        }
    }
}

/// Results of cache operations.
///
/// Result semantics vary by operation type:
/// - Read: Hit/Miss/Expired indicate data availability
/// - Write/Delete/Evict: Success/Error indicate completion status
#[derive(Debug, Clone, Copy)]
pub enum CacheOperationResult {
    /// Data found and valid (Read operations)
    Hit,
    /// Data not found (Read operations)
    Miss,
    /// Data found but invalid/expired (Read operations)
    Expired,
    /// Operation completed successfully (Write/Delete/Evict operations)
    Success,
    /// Operation failed (any operation type)
    Error,
}

impl From<CacheOperationResult> for Value {
    fn from(result: CacheOperationResult) -> Self {
        match result {
            CacheOperationResult::Hit => Self::from("hit"),
            CacheOperationResult::Miss => Self::from("miss"),
            CacheOperationResult::Expired => Self::from("expired"),
            CacheOperationResult::Success => Self::from("success"),
            CacheOperationResult::Error => Self::from("error"),
        }
    }
}

/// Remote execution stages for metrics classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionStage {
    /// Unknown stage
    Unknown,
    /// Checking cache for existing results
    CacheCheck,
    /// Action is queued waiting for execution
    Queued,
    /// Action is being executed by a worker
    Executing,
    /// Action execution completed
    Completed,
}

impl From<ExecutionStage> for Value {
    fn from(stage: ExecutionStage) -> Self {
        match stage {
            ExecutionStage::Unknown => Self::from("unknown"),
            ExecutionStage::CacheCheck => Self::from("cache_check"),
            ExecutionStage::Queued => Self::from("queued"),
            ExecutionStage::Executing => Self::from("executing"),
            ExecutionStage::Completed => Self::from("completed"),
        }
    }
}

impl From<ActionStage> for ExecutionStage {
    fn from(stage: ActionStage) -> Self {
        match stage {
            ActionStage::Unknown => Self::Unknown,
            ActionStage::CacheCheck => Self::CacheCheck,
            ActionStage::Queued => Self::Queued,
            ActionStage::Executing => Self::Executing,
            ActionStage::Completed(_) | ActionStage::CompletedFromCache(_) => Self::Completed,
        }
    }
}

impl From<&ActionStage> for ExecutionStage {
    fn from(stage: &ActionStage) -> Self {
        match stage {
            ActionStage::Unknown => Self::Unknown,
            ActionStage::CacheCheck => Self::CacheCheck,
            ActionStage::Queued => Self::Queued,
            ActionStage::Executing => Self::Executing,
            ActionStage::Completed(_) | ActionStage::CompletedFromCache(_) => Self::Completed,
        }
    }
}

/// Results of remote execution operations.
#[derive(Debug, Clone, Copy)]
pub enum ExecutionResult {
    /// Execution completed successfully
    Success,
    /// Execution failed
    Failure,
    /// Execution was cancelled
    Cancelled,
    /// Execution timed out
    Timeout,
    /// Result was found in cache
    CacheHit,
}

impl From<ExecutionResult> for Value {
    fn from(result: ExecutionResult) -> Self {
        match result {
            ExecutionResult::Success => Self::from("success"),
            ExecutionResult::Failure => Self::from("failure"),
            ExecutionResult::Cancelled => Self::from("cancelled"),
            ExecutionResult::Timeout => Self::from("timeout"),
            ExecutionResult::CacheHit => Self::from("cache_hit"),
        }
    }
}

/// Pre-allocated attribute combinations for efficient cache metrics collection.
///
/// Avoids runtime allocation by pre-computing common attribute combinations
/// for cache operations and results.
#[derive(Debug)]
pub struct CacheMetricAttrs {
    // Read operation attributes
    read_hit: Vec<KeyValue>,
    read_miss: Vec<KeyValue>,
    read_expired: Vec<KeyValue>,
    read_error: Vec<KeyValue>,

    // Write operation attributes
    write_success: Vec<KeyValue>,
    write_error: Vec<KeyValue>,

    // Delete operation attributes
    delete_success: Vec<KeyValue>,
    delete_miss: Vec<KeyValue>,
    delete_error: Vec<KeyValue>,

    // Evict operation attributes
    evict_success: Vec<KeyValue>,
    evict_expired: Vec<KeyValue>,
}

impl CacheMetricAttrs {
    /// Creates a new set of pre-computed attributes.
    ///
    /// The `base_attrs` are included in all attribute combinations (e.g., cache
    /// type, instance ID).
    #[must_use]
    pub fn new(base_attrs: &[KeyValue]) -> Self {
        let make_attrs = |op: CacheOperationName, result: CacheOperationResult| {
            let mut attrs = base_attrs.to_vec();
            attrs.push(KeyValue::new(CACHE_OPERATION, op));
            attrs.push(KeyValue::new(CACHE_RESULT, result));
            attrs
        };

        Self {
            read_hit: make_attrs(CacheOperationName::Read, CacheOperationResult::Hit),
            read_miss: make_attrs(CacheOperationName::Read, CacheOperationResult::Miss),
            read_expired: make_attrs(CacheOperationName::Read, CacheOperationResult::Expired),
            read_error: make_attrs(CacheOperationName::Read, CacheOperationResult::Error),

            write_success: make_attrs(CacheOperationName::Write, CacheOperationResult::Success),
            write_error: make_attrs(CacheOperationName::Write, CacheOperationResult::Error),

            delete_success: make_attrs(CacheOperationName::Delete, CacheOperationResult::Success),
            delete_miss: make_attrs(CacheOperationName::Delete, CacheOperationResult::Miss),
            delete_error: make_attrs(CacheOperationName::Delete, CacheOperationResult::Error),

            evict_success: make_attrs(CacheOperationName::Evict, CacheOperationResult::Success),
            evict_expired: make_attrs(CacheOperationName::Evict, CacheOperationResult::Expired),
        }
    }

    // Attribute accessors
    #[must_use]
    pub fn read_hit(&self) -> &[KeyValue] {
        &self.read_hit
    }
    #[must_use]
    pub fn read_miss(&self) -> &[KeyValue] {
        &self.read_miss
    }
    #[must_use]
    pub fn read_expired(&self) -> &[KeyValue] {
        &self.read_expired
    }
    #[must_use]
    pub fn read_error(&self) -> &[KeyValue] {
        &self.read_error
    }
    #[must_use]
    pub fn write_success(&self) -> &[KeyValue] {
        &self.write_success
    }
    #[must_use]
    pub fn write_error(&self) -> &[KeyValue] {
        &self.write_error
    }
    #[must_use]
    pub fn delete_success(&self) -> &[KeyValue] {
        &self.delete_success
    }
    #[must_use]
    pub fn delete_miss(&self) -> &[KeyValue] {
        &self.delete_miss
    }
    #[must_use]
    pub fn delete_error(&self) -> &[KeyValue] {
        &self.delete_error
    }
    #[must_use]
    pub fn evict_success(&self) -> &[KeyValue] {
        &self.evict_success
    }
    #[must_use]
    pub fn evict_expired(&self) -> &[KeyValue] {
        &self.evict_expired
    }
}

/// Pre-allocated attribute combinations for efficient remote execution metrics collection.
#[derive(Debug)]
pub struct ExecutionMetricAttrs {
    // Stage transition attributes
    unknown: Vec<KeyValue>,
    cache_check: Vec<KeyValue>,
    queued: Vec<KeyValue>,
    executing: Vec<KeyValue>,
    completed_success: Vec<KeyValue>,
    completed_failure: Vec<KeyValue>,
    completed_cancelled: Vec<KeyValue>,
    completed_timeout: Vec<KeyValue>,
    completed_cache_hit: Vec<KeyValue>,
}

impl ExecutionMetricAttrs {
    /// Creates a new set of pre-computed attributes.
    ///
    /// The `base_attrs` are included in all attribute combinations (e.g., instance
    /// name, worker ID).
    #[must_use]
    pub fn new(base_attrs: &[KeyValue]) -> Self {
        let make_attrs = |stage: ExecutionStage, result: Option<ExecutionResult>| {
            let mut attrs = base_attrs.to_vec();
            attrs.push(KeyValue::new(EXECUTION_STAGE, stage));
            if let Some(result) = result {
                attrs.push(KeyValue::new(EXECUTION_RESULT, result));
            }
            attrs
        };

        Self {
            unknown: make_attrs(ExecutionStage::Unknown, None),
            cache_check: make_attrs(ExecutionStage::CacheCheck, None),
            queued: make_attrs(ExecutionStage::Queued, None),
            executing: make_attrs(ExecutionStage::Executing, None),
            completed_success: make_attrs(
                ExecutionStage::Completed,
                Some(ExecutionResult::Success),
            ),
            completed_failure: make_attrs(
                ExecutionStage::Completed,
                Some(ExecutionResult::Failure),
            ),
            completed_cancelled: make_attrs(
                ExecutionStage::Completed,
                Some(ExecutionResult::Cancelled),
            ),
            completed_timeout: make_attrs(
                ExecutionStage::Completed,
                Some(ExecutionResult::Timeout),
            ),
            completed_cache_hit: make_attrs(
                ExecutionStage::Completed,
                Some(ExecutionResult::CacheHit),
            ),
        }
    }

    // Attribute accessors
    #[must_use]
    pub fn unknown(&self) -> &[KeyValue] {
        &self.unknown
    }
    #[must_use]
    pub fn cache_check(&self) -> &[KeyValue] {
        &self.cache_check
    }
    #[must_use]
    pub fn queued(&self) -> &[KeyValue] {
        &self.queued
    }
    #[must_use]
    pub fn executing(&self) -> &[KeyValue] {
        &self.executing
    }
    #[must_use]
    pub fn completed_success(&self) -> &[KeyValue] {
        &self.completed_success
    }
    #[must_use]
    pub fn completed_failure(&self) -> &[KeyValue] {
        &self.completed_failure
    }
    #[must_use]
    pub fn completed_cancelled(&self) -> &[KeyValue] {
        &self.completed_cancelled
    }
    #[must_use]
    pub fn completed_timeout(&self) -> &[KeyValue] {
        &self.completed_timeout
    }
    #[must_use]
    pub fn completed_cache_hit(&self) -> &[KeyValue] {
        &self.completed_cache_hit
    }
}

/// Global cache metrics instruments.
pub static CACHE_METRICS: LazyLock<CacheMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    CacheMetrics {
        cache_operation_duration: meter
            .f64_histogram("cache.operation.duration")
            .with_description("Duration of cache operations in milliseconds")
            .with_unit("ms")
            // The range of these is quite large as a cache might be backed by
            // memory, a filesystem, or network storage. The current values were
            // determined empirically and might need adjustment.
            .with_boundaries(vec![
                // Microsecond range
                0.001, // 1μs
                0.005, // 5μs
                0.01,  // 10μs
                0.05,  // 50μs
                0.1,   // 100μs
                // Sub-millisecond range
                0.2, // 200μs
                0.5, // 500μs
                1.0, // 1ms
                // Low millisecond range
                2.0,   // 2ms
                5.0,   // 5ms
                10.0,  // 10ms
                20.0,  // 20ms
                50.0,  // 50ms
                100.0, // 100ms
                // Higher latency range
                200.0,  // 200ms
                500.0,  // 500ms
                1000.0, // 1 second
                2000.0, // 2 seconds
                5000.0, // 5 seconds
            ])
            .build(),

        cache_operations: meter
            .u64_counter("cache.operations")
            .with_description("Total cache operations by type and result")
            .build(),

        cache_io: meter
            .u64_counter("cache.io")
            .with_description("Total bytes processed by cache operations")
            .with_unit("By")
            .build(),

        cache_size: meter
            .i64_up_down_counter("cache.size")
            .with_description("Current total size of cached data")
            .with_unit("By")
            .build(),

        cache_entries: meter
            .i64_up_down_counter("cache.entries")
            .with_description("Current number of cached entries")
            .with_unit("{entry}")
            .build(),

        cache_entry_size: meter
            .u64_histogram("cache.item.size")
            .with_description("Size distribution of cached entries")
            .with_unit("By")
            .build(),
    }
});

/// OpenTelemetry metrics instruments for cache monitoring.
#[derive(Debug)]
pub struct CacheMetrics {
    /// Histogram of cache operation durations in milliseconds
    pub cache_operation_duration: metrics::Histogram<f64>,
    /// Counter of cache operations by type and result
    pub cache_operations: metrics::Counter<u64>,
    /// Counter of bytes read/written during cache operations
    pub cache_io: metrics::Counter<u64>,
    /// Current total size of all cached data in bytes
    pub cache_size: metrics::UpDownCounter<i64>,
    /// Current number of entries in cache
    pub cache_entries: metrics::UpDownCounter<i64>,
    /// Histogram of individual cache entry sizes in bytes
    pub cache_entry_size: metrics::Histogram<u64>,
}

/// Records a net change in a cache's contents, for `cache.size` and
/// `cache.entries`. Deltas are signed: entries leaving a cache, whether
/// evicted, replaced or deleted, pass negative values.
pub fn record_cache_entries_delta(size_delta: i64, entries_delta: i64, attrs: &[KeyValue]) {
    CACHE_METRICS.cache_size.add(size_delta, attrs);
    CACHE_METRICS.cache_entries.add(entries_delta, attrs);
}

/// Converts a size to the signed type the cache instruments take, clamping
/// rather than wrapping on a value too large to represent.
pub fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Global remote execution metrics instruments.
pub static EXECUTION_METRICS: LazyLock<ExecutionMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    ExecutionMetrics {
        execute_stream_heartbeats: meter
            .u64_counter("execution.stream.heartbeats")
            .with_description(
                "Operation states re-sent on idle Execute/WaitExecution streams by the stream heartbeat",
            )
            .with_unit("{message}")
            .build(),

        execute_stream_drops: meter
            .u64_counter("execution.stream.drops")
            .with_description(
                "Execute/WaitExecution response streams dropped before the operation finished: client disconnects, plus streams torn down by a server shutdown or an intermediary",
            )
            .with_unit("{stream}")
            .build(),

        execution_stage_duration: meter
            .f64_histogram("execution.stage.duration")
            .with_description("Duration of each execution stage in seconds")
            .with_unit("s")
            .with_boundaries(vec![
                // Sub-second range
                0.001, // 1ms
                0.01,  // 10ms
                0.1,   // 100ms
                0.5,   // 500ms
                1.0,   // 1s
                // Multi-second range
                2.0,    // 2s
                5.0,    // 5s
                10.0,   // 10s
                30.0,   // 30s
                60.0,   // 1 minute
                120.0,  // 2 minutes
                300.0,  // 5 minutes
                600.0,  // 10 minutes
                1800.0, // 30 minutes
                3600.0, // 1 hour
            ])
            .build(),

        execution_total_duration: meter
            .f64_histogram("execution.total.duration")
            .with_description(
                "Total duration of action execution from submission to completion in seconds",
            )
            .with_unit("s")
            .with_boundaries(vec![
                // Sub-second range
                0.01, // 10ms
                0.1,  // 100ms
                0.5,  // 500ms
                1.0,  // 1s
                // Multi-second range
                5.0,    // 5s
                10.0,   // 10s
                30.0,   // 30s
                60.0,   // 1 minute
                300.0,  // 5 minutes
                600.0,  // 10 minutes
                1800.0, // 30 minutes
                3600.0, // 1 hour
                7200.0, // 2 hours
            ])
            .build(),

        execution_queue_time: meter
            .f64_histogram("execution.queue.time")
            .with_description("Time spent waiting in queue before execution in seconds")
            .with_unit("s")
            .with_boundaries(vec![
                0.001, // 1ms
                0.01,  // 10ms
                0.1,   // 100ms
                0.5,   // 500ms
                1.0,   // 1s
                2.0,   // 2s
                5.0,   // 5s
                10.0,  // 10s
                30.0,  // 30s
                60.0,  // 1 minute
                300.0, // 5 minutes
                600.0, // 10 minutes
            ])
            .build(),

        execution_active_count: meter
            .i64_up_down_counter("execution.active.count")
            .with_description("Number of actions currently in each stage")
            .with_unit("{action}")
            .build(),

        execution_completed_count: meter
            .u64_counter("execution.completed.count")
            .with_description("Total number of completed executions by result")
            .with_unit("{action}")
            .build(),

        execution_stage_transitions: meter
            .u64_counter("execution.stage.transitions")
            .with_description("Number of stage transitions")
            .with_unit("{transition}")
            .build(),

        execution_cpu_time: meter
            .f64_histogram("execution.cpu.time")
            .with_description("CPU time consumed by an action in seconds")
            .with_unit("s")
            .with_boundaries(vec![
                0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0, 600.0, 1800.0, 3600.0, 7200.0,
            ])
            .build(),

        execution_peak_memory: meter
            .u64_histogram("execution.peak.memory")
            .with_description("Peak resident memory observed while running an action in bytes")
            .with_unit("By")
            .with_boundaries(vec![
                1_048_576.0,      // 1MiB
                16_777_216.0,     // 16MiB
                67_108_864.0,     // 64MiB
                268_435_456.0,    // 256MiB
                1_073_741_824.0,  // 1GiB
                4_294_967_296.0,  // 4GiB
                17_179_869_184.0, // 16GiB
                68_719_476_736.0, // 64GiB
            ])
            .build(),

        execution_output_size: meter
            .u64_histogram("execution.output.size")
            .with_description("Size of execution outputs in bytes")
            .with_unit("By")
            .with_boundaries(vec![
                1_024.0,          // 1KB
                10_240.0,         // 10KB
                102_400.0,        // 100KB
                1_048_576.0,      // 1MB
                10_485_760.0,     // 10MB
                104_857_600.0,    // 100MB
                1_073_741_824.0,  // 1GB
                10_737_418_240.0, // 10GB
            ])
            .build(),

        execution_retry_count: meter
            .u64_counter("execution.retry.count")
            .with_description("Number of execution retries")
            .with_unit("{retry}")
            .build(),
    }
});

/// OpenTelemetry metrics instruments for remote execution monitoring.
#[derive(Debug)]
pub struct ExecutionMetrics {
    /// Operation states re-sent on idle `Execute`/`WaitExecution` streams
    /// by the stream heartbeat.
    pub execute_stream_heartbeats: metrics::Counter<u64>,
    /// `Execute`/`WaitExecution` response streams dropped before the
    /// operation finished, whichever side tore the stream down.
    pub execute_stream_drops: metrics::Counter<u64>,
    /// Histogram of stage durations in seconds
    pub execution_stage_duration: metrics::Histogram<f64>,
    /// Histogram of total execution durations in seconds
    pub execution_total_duration: metrics::Histogram<f64>,
    /// Histogram of queue wait times in seconds
    pub execution_queue_time: metrics::Histogram<f64>,
    /// Current number of actions in each stage
    pub execution_active_count: metrics::UpDownCounter<i64>,
    /// Total number of completed executions
    pub execution_completed_count: metrics::Counter<u64>,
    /// Number of stage transitions
    pub execution_stage_transitions: metrics::Counter<u64>,
    /// Histogram of output sizes in bytes
    pub execution_output_size: metrics::Histogram<u64>,
    /// Counter for execution retries
    pub execution_retry_count: metrics::Counter<u64>,
    /// Peak memory an action used, as sampled by the worker.
    pub execution_peak_memory: metrics::Histogram<u64>,
    /// CPU time an action used, as sampled by the worker.
    pub execution_cpu_time: metrics::Histogram<f64>,
}

/// Records the CPU time a worker observed for an action.
///
/// Wall time is already covered by `execution.stage.duration`. This is the
/// other half: an action pinning eight cores for a minute and one sleeping
/// for a minute look identical by wall time and nothing alike here.
pub fn record_execution_cpu_time(
    cpu_time_ms: u64,
    instance_name: &str,
    action_mnemonic: &str,
    outcome: &str,
) {
    #[expect(clippy::cast_precision_loss)] // Milliseconds; f64 is exact well past any real action.
    let seconds = cpu_time_ms as f64 / 1000.0;
    EXECUTION_METRICS.execution_cpu_time.record(
        seconds,
        &execution_sample_attributes(instance_name, action_mnemonic, outcome),
    );
}

/// Records the peak memory a worker observed while running an action.
///
/// The worker samples this, so it is only present when sampling ran. #2614
/// listed `execution_memory_usage` as unimplementable because
/// `ExecutionMetadata` carries no memory figure; `ActionResourceUsage` does,
/// and this is that number.
pub fn record_execution_peak_memory(
    peak_memory_kb: u64,
    instance_name: &str,
    action_mnemonic: &str,
    outcome: &str,
) {
    EXECUTION_METRICS.execution_peak_memory.record(
        peak_memory_sample(peak_memory_kb),
        &execution_sample_attributes(instance_name, action_mnemonic, outcome),
    );
}

/// Attributes for a per-action resource sample. The mnemonic is attached only
/// when known: an empty value on every sample from an unattributed client
/// would read as a real mnemonic named "".
fn execution_sample_attributes(
    instance_name: &str,
    action_mnemonic: &str,
    outcome: &str,
) -> Vec<KeyValue> {
    let mut attrs = vec![KeyValue::new(EXECUTION_INSTANCE, instance_name.to_string())];
    if !action_mnemonic.is_empty() {
        attrs.push(KeyValue::new(
            EXECUTION_ACTION_MNEMONIC,
            action_mnemonic.to_string(),
        ));
    }
    if !outcome.is_empty() {
        attrs.push(KeyValue::new(EXECUTION_OUTCOME, outcome.to_string()));
    }
    attrs
}

/// Ceiling on a recorded peak-memory sample.
///
/// Well above any real action and far below the point where a histogram's
/// `u64` sum can wrap, so it filters a garbage reading without touching a
/// plausible one. Everything past the largest bucket already shares the same
/// bucket, so this changes no bucket count.
const PEAK_MEMORY_MAX_BYTES: u64 = 1 << 50; // 1 PiB.

/// Converts a worker's peak-memory reading to bytes, bounded.
///
/// The figure crosses a gRPC boundary from a worker, so a malfunctioning one
/// could report something absurd. An unbounded value overflows the
/// histogram's `u64` sum, which panics a debug build and takes the thread
/// with it. Kept separate so it is directly testable: the overflow only
/// happens once a meter provider is installed, which no unit test does.
#[must_use]
pub fn peak_memory_sample(peak_memory_kb: u64) -> u64 {
    peak_memory_kb
        .saturating_mul(1024)
        .min(PEAK_MEMORY_MAX_BYTES)
}

/// Helper function to create attributes for execution metrics
#[must_use]
pub fn make_execution_attributes(
    instance_name: &str,
    worker_id: Option<&str>,
    priority: Option<i32>,
) -> Vec<KeyValue> {
    let mut attrs = vec![KeyValue::new(EXECUTION_INSTANCE, instance_name.to_string())];

    if let Some(worker_id) = worker_id {
        attrs.push(KeyValue::new(EXECUTION_WORKER_ID, worker_id.to_string()));
    }

    if let Some(priority) = priority {
        attrs.push(KeyValue::new(EXECUTION_PRIORITY, i64::from(priority)));
    }

    attrs
}

/// Records the histogram metrics derivable from a completed action's result.
pub fn record_completed_execution_metrics(
    action_result: &ActionResult,
    instance_name: &str,
    worker_id: Option<&str>,
    priority: Option<i32>,
) {
    let m = &*EXECUTION_METRICS;
    let md = &action_result.execution_metadata;
    let base = make_execution_attributes(instance_name, worker_id, priority);

    let record_secs =
        |hist: &metrics::Histogram<f64>, start: SystemTime, end: SystemTime, attrs: &[KeyValue]| {
            if start > SystemTime::UNIX_EPOCH
                && let Ok(d) = end.duration_since(start)
            {
                hist.record(d.as_secs_f64(), attrs);
            }
        };

    // Queue wait (queued -> worker picked it up) and end-to-end duration.
    record_secs(
        &m.execution_queue_time,
        md.queued_timestamp,
        md.worker_start_timestamp,
        &base,
    );
    record_secs(
        &m.execution_total_duration,
        md.queued_timestamp,
        md.worker_completed_timestamp,
        &base,
    );

    // Per-phase stage durations, labeled by phase on the stage attribute.
    for (phase, start, end) in [
        (
            "input_fetch",
            md.input_fetch_start_timestamp,
            md.input_fetch_completed_timestamp,
        ),
        (
            "execution",
            md.execution_start_timestamp,
            md.execution_completed_timestamp,
        ),
        (
            "output_upload",
            md.output_upload_start_timestamp,
            md.output_upload_completed_timestamp,
        ),
    ] {
        let mut attrs = base.clone();
        attrs.push(KeyValue::new(EXECUTION_STAGE, phase));
        record_secs(&m.execution_stage_duration, start, end, &attrs);
    }

    // Total bytes produced: output files plus stdout/stderr.
    m.execution_output_size
        .record(execution_output_bytes(action_result), &base);
}

/// Total output bytes produced by an action: the output file digests plus the
/// stdout and stderr digests.
#[must_use]
pub fn execution_output_bytes(action_result: &ActionResult) -> u64 {
    action_result
        .output_files
        .iter()
        .map(|f| f.digest.size_bytes())
        .sum::<u64>()
        + action_result.stdout_digest.size_bytes()
        + action_result.stderr_digest.size_bytes()
}

/// Input mount counters, emitted by workers rather than schedulers.
pub static INPUT_MOUNT_METRICS: LazyLock<InputMountMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());
    InputMountMetrics {
        cache_hits: meter
            .u64_counter("worker.input_mount.cache_hits")
            .with_description("Cached directories reused for input mount preparation")
            .build(),
        cache_misses: meter
            .u64_counter("worker.input_mount.cache_misses")
            .with_description("Input mount directories requiring cache construction")
            .build(),
        fallbacks: meter
            .u64_counter("worker.input_mount.fallbacks")
            .with_description(
                "Actions using ordinary input preparation despite configured input mounts",
            )
            .build(),
        prepare_failures: meter
            .u64_counter("worker.input_mount.prepare_failures")
            .with_description("Failed input mount preparations retried without mounts")
            .build(),
    }
});

#[derive(Debug)]
pub struct InputMountMetrics {
    /// Cached directories reused for input mount preparation.
    pub cache_hits: metrics::Counter<u64>,
    /// Input mount directories requiring cache construction.
    pub cache_misses: metrics::Counter<u64>,
    /// Actions using ordinary input preparation despite configured input mounts.
    pub fallbacks: metrics::Counter<u64>,
    /// Failed input mount preparations retried without mounts.
    pub prepare_failures: metrics::Counter<u64>,
}

/// Global worker fleet metrics instruments.
pub static WORKER_METRICS: LazyLock<WorkerMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    WorkerMetrics {
        worker_connected_count: meter
            .i64_up_down_counter("worker.connected.count")
            .with_description("Number of workers currently connected to this scheduler instance")
            .with_unit("{worker}")
            .build(),

        worker_connections: meter
            .u64_counter("worker.connections")
            .with_description("Total number of workers that have joined the pool")
            .with_unit("{worker}")
            .build(),

        worker_disconnections: meter
            .u64_counter("worker.disconnections")
            .with_description("Total number of workers that have left the pool, by reason")
            .with_unit("{worker}")
            .build(),

        input_relinks: meter
            .u64_counter("worker.input.relinks")
            .with_description("Input hardlinks made again because the fast store evicted their source while the tree was staged, by kind: plain, executable, or exhausted when the retries ran out")
            .build(),

        prepare_retries: meter
            .u64_counter("worker.prepare.retries")
            .with_description("Input fetches tried again on the same worker after a transient store failure: retried per attempt made again, then one of recovered, exhausted when the download deadline ran out, failed when a later attempt failed for good, or abandoned when a kill or the download timeout ended the fetch mid-retry")
            .build(),

        dispatch_requeues: meter
            .u64_counter("scheduler.dispatch.requeues")
            .with_description("Dispatches sent back to the queue untried, by reason: declined, channel_full, unacknowledged")
            .build(),

        worker_keepalives: meter
            .u64_counter("worker.keepalives")
            .with_description("Total worker keepalives received")
            .with_unit("{keepalive}")
            .build(),

        worker_keepalive_gap: meter
            .f64_histogram("worker.keepalive.gap")
            .with_description(
                "Seconds since the previous message from the same worker, at each message",
            )
            .with_unit("s")
            .with_boundaries(vec![
                1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 15.0, 20.0, 30.0, 60.0,
            ])
            .build(),

        worker_state_count: meter
            .i64_up_down_counter("worker.state.count")
            .with_description("Number of connected workers in each non-default state")
            .with_unit("{worker}")
            .build(),

        disk_floor_vetoes: meter
            .u64_counter("scheduler.worker.disk_floor_vetoes")
            .with_description("Times a worker was passed over for an action because it reported less free disk than the floor")
            .with_unit("{veto}")
            .build(),

        worker_tripwire: meter
            .u64_counter("scheduler.worker.tripwire")
            .with_description("Workers the outcome tripwire acted on, by outcome: drained, or held when as many workers were already drained as it may drain")
            .with_unit("{worker}")
            .build(),
    }
});

/// Worker fleet metrics.
///
/// These are per-scheduler-instance. A worker only appears in the registry of
/// the instance holding its stream, so with several schedulers behind a load
/// balancer the fleet total is the sum across instances, not any one of them.
///
/// Deliberately not attributed by worker id. Ids are per connection, so a
/// fleet that churns would grow the label set without bound, and the
/// autoscaling and fleet-health questions these answer are all aggregate.
#[derive(Debug)]
pub struct WorkerMetrics {
    /// Workers currently connected.
    pub worker_connected_count: metrics::UpDownCounter<i64>,
    /// Workers that have joined, cumulative.
    pub worker_connections: metrics::Counter<u64>,
    /// Workers that have left, cumulative, by reason.
    pub worker_disconnections: metrics::Counter<u64>,
    /// Input hardlinks made again after their source was evicted mid-staging, by kind.
    pub input_relinks: metrics::Counter<u64>,
    /// Input fetches tried again on the worker after a transient store failure: `retried` per attempt made again, then one of `recovered`, `exhausted`, `failed` or `abandoned`.
    pub prepare_retries: metrics::Counter<u64>,
    /// Dispatches requeued untried, by reason.
    pub dispatch_requeues: metrics::Counter<u64>,
    /// Keepalives received, cumulative.
    pub worker_keepalives: metrics::Counter<u64>,
    /// Seconds between consecutive messages from a worker.
    pub worker_keepalive_gap: metrics::Histogram<f64>,
    /// Connected workers currently paused or draining.
    pub worker_state_count: metrics::UpDownCounter<i64>,
    /// Workers the outcome tripwire drained, or held back from draining.
    pub worker_tripwire: metrics::Counter<u64>,
    /// Workers passed over for reporting less free disk than the floor.
    pub disk_floor_vetoes: metrics::Counter<u64>,
}

/// Records a worker joining the pool.
pub fn record_worker_connected() {
    WORKER_METRICS.worker_connected_count.add(1, &[]);
    WORKER_METRICS.worker_connections.add(1, &[]);
}

/// Records a worker leaving the pool.
///
/// `was_draining` and `was_paused` unwind the state gauges, which would
/// otherwise keep counting a worker that is already gone.
pub fn record_worker_disconnected(
    reason: WorkerDisconnectReason,
    was_draining: bool,
    was_paused: bool,
) {
    WORKER_METRICS.worker_connected_count.add(-1, &[]);
    WORKER_METRICS.worker_disconnections.add(
        1,
        &[KeyValue::new(WORKER_DISCONNECT_REASON, reason.as_str())],
    );
    if was_draining {
        record_worker_state("draining", false);
    }
    if was_paused {
        record_worker_state("paused", false);
    }
}

/// Records a worker entering or leaving `state`.
pub fn record_worker_state(state: &'static str, entered: bool) {
    WORKER_METRICS.worker_state_count.add(
        if entered { 1 } else { -1 },
        &[KeyValue::new(WORKER_STATE, state)],
    );
}

/// Records the outcome tripwire acting on a worker: `drained`, or `held`
/// when as many workers were already drained as it may drain at once.
pub fn record_worker_tripwire(outcome: &'static str) {
    WORKER_METRICS
        .worker_tripwire
        .add(1, &[KeyValue::new("outcome", outcome)]);
}

/// Records a worker passed over because it reported less free disk than
/// the floor.
pub fn record_disk_floor_veto() {
    WORKER_METRICS.disk_floor_vetoes.add(1, &[]);
}

/// Records a dispatch going back to the queue untried: the worker declined
/// it, its channel was full, or it never acknowledged it.
pub fn record_dispatch_requeue(reason: &'static str) {
    WORKER_METRICS
        .dispatch_requeues
        .add(1, &[KeyValue::new("reason", reason)]);
}

/// Records an input hardlink made again because the fast store evicted its
/// source between resolving the tree and linking it, or `exhausted` when the
/// fetch retries ran out. A steady rate says the store runs at its ceiling.
pub fn record_input_relink(kind: &'static str) {
    WORKER_METRICS
        .input_relinks
        .add(1, &[KeyValue::new(WORKER_RELINK_KIND, kind)]);
}

/// Records an input fetch the worker tried again after a transient store
/// failure: `retried` per attempt made again, then one terminal outcome,
/// `recovered`, `exhausted` (the download deadline ran out), `failed` (a
/// later attempt failed for good) or `abandoned` (a kill or the download
/// timeout ended it mid-retry).
pub fn record_prepare_retry(outcome: &'static str) {
    WORKER_METRICS
        .prepare_retries
        .add(1, &[KeyValue::new(WORKER_PREPARE_OUTCOME, outcome)]);
}

/// Records a keepalive from a worker.
pub fn record_worker_keepalive() {
    WORKER_METRICS.worker_keepalives.add(1, &[]);
}

/// Records the gap since the worker's previous message. The distribution
/// is what the eviction margin is judged against.
pub fn record_worker_keepalive_gap(seconds: u64) {
    #[expect(
        clippy::cast_precision_loss,
        reason = "seconds; exact well past any real gap"
    )]
    WORKER_METRICS
        .worker_keepalive_gap
        .record(seconds as f64, &[]);
}

/// Global gRPC serving metrics.
///
/// One duration histogram covers rate, errors and latency: the count gives
/// rate, the status attribute separates errors, and the buckets give latency.
pub static RPC_METRICS: LazyLock<RpcMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    RpcMetrics {
        rpc_server_duration: meter
            .f64_histogram("rpc.server.duration")
            .with_description("Duration of inbound gRPC calls in seconds")
            .with_unit("s")
            .with_boundaries(vec![
                0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
                300.0,
            ])
            .build(),
    }
});

/// gRPC serving metrics.
#[derive(Debug)]
pub struct RpcMetrics {
    /// Duration of inbound gRPC calls, by service, method and status.
    pub rpc_server_duration: metrics::Histogram<f64>,
}

/// Records a served gRPC call.
///
/// `full_path` is the HTTP path tonic routes on, `/package.Service/Method`.
pub fn record_rpc_served(full_path: &str, grpc_status: i32, duration_secs: f64) {
    let (service, method) = split_grpc_path(full_path);
    RPC_METRICS.rpc_server_duration.record(
        duration_secs,
        &[
            KeyValue::new(RPC_SERVICE, service.to_string()),
            KeyValue::new(RPC_METHOD, method.to_string()),
            KeyValue::new(RPC_STATUS_CODE, i64::from(grpc_status)),
        ],
    );
}

/// Splits `/package.Service/Method` into its service and method halves.
///
/// Anything that does not look like a gRPC path is reported whole under an
/// `unknown` method, so an unexpected route still shows up rather than
/// silently vanishing. Both halves come from the route table, not user input,
/// so the label set stays bounded.
#[must_use]
pub fn split_grpc_path(full_path: &str) -> (&str, &str) {
    let trimmed = full_path.strip_prefix('/').unwrap_or(full_path);
    trimmed
        .split_once('/')
        .map_or((trimmed, "unknown"), |(service, method)| (service, method))
}

/// Global scheduler metrics.
pub static SCHEDULER_METRICS: LazyLock<SchedulerOtlpMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    SchedulerOtlpMetrics {
        matching_duration: meter
            .f64_histogram("scheduler.matching.duration")
            .with_description("Duration of one queued-action to worker matching pass in seconds")
            .with_unit("s")
            .with_boundaries(vec![
                0.0001, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
            ])
            .build(),

        matching_passes: meter
            .u64_counter("scheduler.matching.passes")
            .with_description("Matching passes run, by result")
            .with_unit("{pass}")
            .build(),

        matching_worker_lock_wait: meter
            .f64_histogram("scheduler.matching.worker_lock_wait")
            .with_description(
                "How long a matching pass waited for the worker lock to place one action, in seconds",
            )
            .with_unit("s")
            .with_boundaries(vec![
                0.000_01, 0.0001, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
                10.0,
            ])
            .build(),

        unsatisfiable_queued: meter
            .u64_gauge("scheduler.unsatisfiable.queued")
            .with_description(
                "Queued actions that no worker connected to this scheduler could run even when idle",
            )
            .with_unit("{action}")
            .build(),

        unsatisfiable_remembered: meter
            .u64_gauge("scheduler.unsatisfiable.remembered")
            .with_description(
                "Queued actions that no connected worker could run but a shape of worker the scheduler has had could; they wait for it and are never failed",
            )
            .with_unit("{action}")
            .build(),

        unsatisfiable_failed: meter
            .u64_counter("scheduler.unsatisfiable.failed")
            .with_description("Queued actions failed because no worker could ever run them")
            .with_unit("{action}")
            .build(),

        queue_depth: meter
            .u64_gauge("scheduler.queue.depth")
            .with_description("Queued actions the last matching pass read")
            .with_unit("{action}")
            .build(),

        queue_age: meter
            .u64_gauge("scheduler.queue.age")
            .with_description(
                "Queued actions the last matching pass read, by how long ago their client submitted them",
            )
            .with_unit("{action}")
            .build(),

        queue_oldest_age: meter
            .f64_gauge("scheduler.queue.oldest_age")
            .with_description(
                "Seconds since the client submitted the oldest action the last matching pass read",
            )
            .with_unit("s")
            .build(),

        executing_age: meter
            .u64_gauge("scheduler.executing.age")
            .with_description(
                "Executing actions the last executing sweep read, by how long they have been executing",
            )
            .with_unit("{action}")
            .build(),

        executing_oldest_age: meter
            .f64_gauge("scheduler.executing.oldest_age")
            .with_description(
                "Seconds the longest-executing action the last executing sweep read has been executing",
            )
            .with_unit("s")
            .build(),

        queue_retired: meter
            .u64_counter("scheduler.queue.retired")
            .with_description("Queued actions retired because no client was listening any more")
            .with_unit("{action}")
            .build(),

        upload_releases: meter
            .u64_counter("scheduler.upload.releases")
            .with_description(
                "Actions whose memory and CPU went back to their worker's free room when the worker showed every process of the action had ended, while its outputs uploaded",
            )
            .with_unit("{action}")
            .build(),

        upload_release_dispatches: meter
            .u64_counter("scheduler.upload.release_dispatches")
            .with_description(
                "Actions sent to a worker while another of its actions uploaded with its memory and CPU given back: new work in the room the release made",
            )
            .with_unit("{action}")
            .build(),

        parked_dispatched: meter
            .u64_counter("scheduler.matching.parked_dispatched")
            .with_description(
                "Queued actions dispatched onto room that opened while the matching pass was past them, taken ahead of the newer actions the pass was reading",
            )
            .with_unit("{action}")
            .build(),

        worker_holds: meter
            .u64_counter("scheduler.worker.holds")
            .with_description(
                "Workers held for a queued action that kept finding no room, by outcome: held when the hold began, placed when a worker took the action, released when the action or the worker left, declined when the held worker declined the action idle, expired when max_hold_s passed first",
            )
            .with_unit("{hold}")
            .build(),

        held_workers: meter
            .u64_gauge("scheduler.worker.held")
            .with_description("Workers this scheduler holds for a queued action right now")
            .with_unit("{worker}")
            .build(),

        awaited_action_orphans: meter
            .u64_counter("scheduler.awaited_action.orphans")
            .with_description(
                "Operations the queue listed whose record was gone on read, by site; non-zero means the scheduler's store is losing records, usually to eviction",
            )
            .with_unit("{operation}")
            .build(),

        lease_sentinels_unreached: meter
            .u64_counter("scheduler.lease.sentinels_unreached")
            .with_description(
                "Checks of the scheduler lease's primary that reached no majority of the sentinels it knows; the leader goes on leading, and a promotion beyond the sentinels out of reach is not seen until they answer",
            )
            .with_unit("{check}")
            .build(),

        lease_unreplicated_renewals: meter
            .u64_counter("scheduler.lease.unreplicated_renewals")
            .with_description(
                "Takes and renewals of the scheduler lease that the store's primary applied and no replica had within half a renewal; the leader goes on leading, and a store failover now could lose the lease",
            )
            .with_unit("{renewal}")
            .build(),

        journal_unjournaled_acks: meter
            .u64_counter("scheduler.journal.unjournaled_acks")
            .with_description(
                "Scheduler transitions answered before their journal record was durable, past the reply bound or while the journal was degraded; a failover now runs them again",
            )
            .with_unit("{record}")
            .build(),

        journal_degraded: meter
            .u64_gauge("scheduler.journal.degraded")
            .with_description(
                "1 while the scheduler's journal appends nothing because its store is full or too slow, 0 otherwise; scheduling goes on from memory",
            )
            .build(),

        journal_missing_batches: meter
            .u64_counter("scheduler.journal.missing_records")
            .with_description(
                "Journal batches a new leader found missing from the log it replayed; the operations they touched stay at their previous state",
            )
            .with_unit("{batch}")
            .build(),

        journal_skipped_records: meter
            .u64_counter("scheduler.journal.skipped_records")
            .with_description(
                "Journal fact records of a kind this scheduler does not know, as a rollback from a newer image leaves; skipped, and nothing else depends on them",
            )
            .with_unit("{record}")
            .build(),

        steady_minus_wall: meter
            .i64_gauge("scheduler.clock.steady_minus_wall")
            .with_description(
                "The steady clock liveness is judged on less the system wall clock; it moves when the wall clock is stepped or slewed",
            )
            .with_unit("ms")
            .build(),

        liveness_backstop: meter
            .u64_counter("scheduler.liveness.backstop")
            .with_description(
                "Liveness judgements a backstop scan made more than 2 s after their deadline, by kind; the timer wheel should have made them, so any is a defect",
            )
            .with_unit("{judgement}")
            .build(),

        journal_undecodable_records: meter
            .u64_counter("scheduler.journal.undecodable_records")
            .with_description(
                "Journal records a new leader could not read; their operations are forgotten, so their clients are told NotFound and execute again",
            )
            .with_unit("{record}")
            .build(),

        admin_view_builds: meter
            .u64_counter("scheduler.admin.view_builds")
            .with_description(
                "Views the admin API built; reads within a second of one are answered from it",
            )
            .with_unit("{view}")
            .build(),

        admin_view_lock_hold: meter
            .f64_histogram("scheduler.admin.view_lock_hold")
            .with_description(
                "How long building an admin view held the worker scheduler's lock",
            )
            .with_unit("ms")
            .build(),

        journal_evicting_store: meter
            .u64_gauge("scheduler.journal.evicting_store")
            .with_description(
                "1 when the scheduler's state store may evict keys (its maxmemory-policy is not noeviction), 0 when it may not",
            )
            .build(),

        journal_import_skipped: meter
            .u64_counter("scheduler.journal.import_skipped")
            .with_description(
                "Operations of the previous scheduler backend left out of the journal because importing them ran past its bound",
            )
            .with_unit("{operation}")
            .build(),

        sweep_failures: meter
            .u64_counter("scheduler.sweep.failures")
            .with_description("Abandoned-queue sweeps that ended in an error before finishing")
            .with_unit("{sweep}")
            .build(),

        hint_resolutions: meter
            .u64_counter("scheduler.hints.resolutions")
            .with_description(
                "Actions the historical resource scheduler sized, by where the numbers came from: a learned hint keyed by target, command digest or mnemonic, a seed, a file-backed hint, the cold start, or nothing",
            )
            .with_unit("{action}")
            .build(),

        hints_undeclared: meter
            .u64_counter("scheduler.hints.undeclared")
            .with_description(
                "Sizes the historical resource scheduler did not write because no worker shape able to run the action declares the dimension above zero, by dimension",
            )
            .with_unit("{action}")
            .build(),

        hints_entries: meter
            .u64_gauge("scheduler.hints.entries")
            .with_description("Keys the scheduler holds a measured resource profile for, by family")
            .with_unit("{key}")
            .build(),

        hints_capacity: meter
            .u64_gauge("scheduler.hints.capacity")
            .with_description("Keys a family can hold before it evicts the least recently seen")
            .with_unit("{key}")
            .build(),

        hints_evictions: meter
            .u64_counter("scheduler.hints.evictions")
            .with_description("Keys evicted from a full family; climbing means the budget is too small or a client puts something unbounded in target_id")
            .with_unit("{key}")
            .build(),

        hints_samples: meter
            .u64_counter("scheduler.hints.samples")
            .with_description("Sampled usage reports the sketch recorded, by family")
            .with_unit("{sample}")
            .build(),

        hints_snapshot_bytes: meter
            .u64_gauge("scheduler.hints.snapshot.bytes")
            .with_description("Size of the last sketch snapshot written")
            .with_unit("By")
            .build(),

        hints_snapshot_age: meter
            .u64_gauge("scheduler.hints.snapshot.age")
            .with_description("Seconds since the sketch was last snapshotted; zero before the first write")
            .with_unit("s")
            .build(),

        hints_snapshot_failures: meter
            .u64_counter("scheduler.hints.snapshot.failures")
            .with_description("Sketch snapshot writes that failed; the sketch in memory is unaffected")
            .with_unit("{write}")
            .build(),
    }
});

/// Scheduler matching metrics.
///
/// Named to avoid colliding with the existing `#[metric]` component struct of
/// the same idea in the scheduler crate.
#[derive(Debug)]
pub struct SchedulerOtlpMetrics {
    /// How long a matching pass takes. The saturation signal: this climbing
    /// while the queue is non-empty means matching is the bottleneck.
    pub matching_duration: metrics::Histogram<f64>,
    /// Matching passes, by result.
    pub matching_passes: metrics::Counter<u64>,
    /// How long a matching pass waited for the worker lock to place an
    /// action. Long waits are the pass queued behind worker events holding
    /// that lock.
    pub matching_worker_lock_wait: metrics::Histogram<f64>,
    /// Queued actions seen in the last matching pass that no worker
    /// connected to this scheduler could run even when idle. Per scheduler
    /// instance, judged against that instance's own workers.
    pub unsatisfiable_queued: metrics::Gauge<u64>,
    /// Queued actions seen in the last matching pass that no connected
    /// worker could run but a shape of worker the scheduler has had could.
    pub unsatisfiable_remembered: metrics::Gauge<u64>,
    /// Queued actions failed because no worker could ever run them, by
    /// the properties that could not be satisfied.
    pub unsatisfiable_failed: metrics::Counter<u64>,
    /// Queued actions the last matching pass read.
    pub queue_depth: metrics::Gauge<u64>,
    /// Queued actions the last matching pass read, by age bucket.
    pub queue_age: metrics::Gauge<u64>,
    /// Age of the oldest action the last matching pass read, in seconds.
    pub queue_oldest_age: metrics::Gauge<f64>,
    /// Executing actions the last executing sweep read, by age bucket.
    pub executing_age: metrics::Gauge<u64>,
    /// How long the longest-executing action the last sweep read has been
    /// executing, in seconds.
    pub executing_oldest_age: metrics::Gauge<f64>,
    /// Queued actions retired for having no client.
    pub queue_retired: metrics::Counter<u64>,
    /// Actions whose memory and CPU were given back at the end of their
    /// processes, while their outputs uploaded.
    pub upload_releases: metrics::Counter<u64>,
    /// Actions sent to a worker that had such a release outstanding.
    pub upload_release_dispatches: metrics::Counter<u64>,
    /// Actions a pass parked for want of room and dispatched when room
    /// opened before the pass ended, ahead of the newer actions it was reading.
    pub parked_dispatched: metrics::Counter<u64>,
    /// Workers held for a queued action that kept finding no room, by what
    /// began or ended the hold.
    pub worker_holds: metrics::Counter<u64>,
    /// Workers held for such an action right now.
    pub held_workers: metrics::Gauge<u64>,
    /// Listed operations whose record was gone on read, by site.
    pub awaited_action_orphans: metrics::Counter<u64>,
    /// Lease master checks that reached no majority of the sentinels.
    pub lease_sentinels_unreached: metrics::Counter<u64>,
    /// Lease writes the primary applied and no replica acknowledged in time.
    pub lease_unreplicated_renewals: metrics::Counter<u64>,
    /// Transitions answered before their journal record was durable.
    pub journal_unjournaled_acks: metrics::Counter<u64>,
    /// 1 while the journal appends nothing.
    pub journal_degraded: metrics::Gauge<u64>,
    /// Batches missing from a replayed log.
    pub journal_missing_batches: metrics::Counter<u64>,
    /// Fact records of a kind a replay does not know.
    pub journal_skipped_records: metrics::Counter<u64>,
    /// The steady clock less the wall clock, in milliseconds.
    pub steady_minus_wall: metrics::Gauge<i64>,
    /// Liveness judgements a backstop scan made that the wheel had not.
    pub liveness_backstop: metrics::Counter<u64>,
    /// Records a replay could not read.
    pub journal_undecodable_records: metrics::Counter<u64>,
    /// Admin views built.
    pub admin_view_builds: metrics::Counter<u64>,
    /// How long an admin view held the worker scheduler's lock.
    pub admin_view_lock_hold: metrics::Histogram<f64>,
    /// 1 when the state store may evict keys.
    pub journal_evicting_store: metrics::Gauge<u64>,
    /// Operations of the previous backend not imported.
    pub journal_import_skipped: metrics::Counter<u64>,
    /// Abandoned-queue sweeps that failed before finishing.
    pub sweep_failures: metrics::Counter<u64>,
    /// Actions sized by the historical resource scheduler, by source.
    pub hint_resolutions: metrics::Counter<u64>,
    /// Sizes not written for a dimension no capable worker shape declares,
    /// by dimension.
    pub hints_undeclared: metrics::Counter<u64>,
    /// Keys the scheduler's resource sketch holds, by family.
    pub hints_entries: metrics::Gauge<u64>,
    /// Keys a sketch family can hold, by family.
    pub hints_capacity: metrics::Gauge<u64>,
    /// Keys evicted from a full sketch family, by family.
    pub hints_evictions: metrics::Counter<u64>,
    /// Usage reports the sketch recorded, by family.
    pub hints_samples: metrics::Counter<u64>,
    /// Bytes of the last sketch snapshot.
    pub hints_snapshot_bytes: metrics::Gauge<u64>,
    /// Seconds since the last sketch snapshot.
    pub hints_snapshot_age: metrics::Gauge<u64>,
    /// Sketch snapshot writes that failed.
    pub hints_snapshot_failures: metrics::Counter<u64>,
}

/// Records the sketch's size for one family: what it holds, what it can
/// hold, and the running totals of evictions and samples since start
/// (counters take the delta from the last report).
pub fn record_hints_family(
    family: &'static str,
    entries: u64,
    capacity: u64,
    evictions_delta: u64,
    samples_delta: u64,
) {
    let attrs = [KeyValue::new("family", family)];
    SCHEDULER_METRICS.hints_entries.record(entries, &attrs);
    SCHEDULER_METRICS.hints_capacity.record(capacity, &attrs);
    if evictions_delta > 0 {
        SCHEDULER_METRICS
            .hints_evictions
            .add(evictions_delta, &attrs);
    }
    if samples_delta > 0 {
        SCHEDULER_METRICS.hints_samples.add(samples_delta, &attrs);
    }
}

/// Records a sketch snapshot write.
pub fn record_hints_snapshot(bytes: u64, age_s: u64) {
    SCHEDULER_METRICS.hints_snapshot_bytes.record(bytes, &[]);
    SCHEDULER_METRICS.hints_snapshot_age.record(age_s, &[]);
}

/// Records a sketch snapshot write that failed.
pub fn record_hints_snapshot_failure() {
    SCHEDULER_METRICS.hints_snapshot_failures.add(1, &[]);
}

/// Records how long a matching pass waited for the worker lock to place an
/// action.
pub fn record_matching_worker_lock_wait(seconds: f64) {
    SCHEDULER_METRICS
        .matching_worker_lock_wait
        .record(seconds, &[]);
}

/// Records a completed matching pass.
pub fn record_matching_pass(duration_secs: f64, succeeded: bool) {
    SCHEDULER_METRICS
        .matching_duration
        .record(duration_secs, &[]);
    SCHEDULER_METRICS.matching_passes.add(
        1,
        &[KeyValue::new(
            SCHEDULER_MATCH_RESULT,
            if succeeded { "ok" } else { "error" },
        )],
    );
}

/// Records how many unsatisfiable queued actions a matching pass saw.
pub fn record_unsatisfiable_queued(count: u64) {
    SCHEDULER_METRICS.unsatisfiable_queued.record(count, &[]);
}

/// Records how many queued actions a matching pass saw waiting for a shape
/// of worker the scheduler has had.
pub fn record_unsatisfiable_remembered(count: u64) {
    SCHEDULER_METRICS
        .unsatisfiable_remembered
        .record(count, &[]);
}

/// Records how many queued actions a matching pass read.
pub fn record_queue_depth(count: u64) {
    SCHEDULER_METRICS.queue_depth.record(count, &[]);
}

/// Upper bounds of the action age buckets; anything older falls in the last,
/// open bucket. Matches how an operator asks about a backlog: how much has
/// waited over a minute, five, fifteen, thirty, an hour.
const AGE_BUCKET_BOUNDS: [core::time::Duration; 5] = [
    core::time::Duration::from_mins(1),
    core::time::Duration::from_mins(5),
    core::time::Duration::from_mins(15),
    core::time::Duration::from_mins(30),
    core::time::Duration::from_hours(1),
];

/// The `age` attribute values, one per bucket, in bound order.
pub const AGE_BUCKET_LABELS: [&str; 6] =
    ["lt_1m", "1m_5m", "5m_15m", "15m_30m", "30m_60m", "ge_60m"];

/// Counts actions into age buckets as a pass reads them, for one gauge
/// sample per bucket at the end of the pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AgeBuckets {
    counts: [u64; AGE_BUCKET_LABELS.len()],
    oldest: core::time::Duration,
}

impl AgeBuckets {
    /// Counts one action of the given age.
    pub fn observe(&mut self, age: core::time::Duration) {
        let bucket = AGE_BUCKET_BOUNDS
            .iter()
            .position(|bound| age < *bound)
            .unwrap_or(AGE_BUCKET_BOUNDS.len());
        self.counts[bucket] += 1;
        self.oldest = self.oldest.max(age);
    }

    /// Counts one action from the time its age is measured from. A time
    /// after `now` (clock skew between replicas) counts as no age at all.
    pub fn observe_since(&mut self, since: SystemTime, now: SystemTime) {
        self.observe(now.duration_since(since).unwrap_or_default());
    }

    /// The count in each bucket, in [`AGE_BUCKET_LABELS`] order.
    #[must_use]
    pub const fn counts(&self) -> [u64; AGE_BUCKET_LABELS.len()] {
        self.counts
    }

    /// The oldest age counted, zero when nothing was.
    #[must_use]
    pub const fn oldest(&self) -> core::time::Duration {
        self.oldest
    }
}

/// Records the ages of the queued actions a matching pass read. Every bucket
/// is written, empty ones as zero, so a gauge never holds a count from a
/// backlog that has since drained.
pub fn record_queue_ages(ages: &AgeBuckets) {
    record_age_buckets(
        &SCHEDULER_METRICS.queue_age,
        &SCHEDULER_METRICS.queue_oldest_age,
        ages,
    );
}

/// Records the ages of the executing actions an executing sweep read, the
/// same way as [`record_queue_ages`].
pub fn record_executing_ages(ages: &AgeBuckets) {
    record_age_buckets(
        &SCHEDULER_METRICS.executing_age,
        &SCHEDULER_METRICS.executing_oldest_age,
        ages,
    );
}

fn record_age_buckets(
    by_bucket: &metrics::Gauge<u64>,
    oldest: &metrics::Gauge<f64>,
    ages: &AgeBuckets,
) {
    for (label, count) in AGE_BUCKET_LABELS.iter().zip(ages.counts()) {
        by_bucket.record(count, &[KeyValue::new(SCHEDULER_ACTION_AGE, *label)]);
    }
    oldest.record(ages.oldest().as_secs_f64(), &[]);
}

/// Records queued actions retired by the abandoned sweep.
pub fn record_queue_retired(count: u64) {
    if count > 0 {
        SCHEDULER_METRICS.queue_retired.add(count, &[]);
    }
}

/// Records an action's memory and CPU given back at the end of its
/// processes, while its outputs upload.
pub fn record_upload_release() {
    SCHEDULER_METRICS.upload_releases.add(1, &[]);
}

/// Records an action sent to a worker with an upload release outstanding.
pub fn record_upload_release_dispatch() {
    SCHEDULER_METRICS.upload_release_dispatches.add(1, &[]);
}

/// Records parked actions a pass sent to a worker onto room that opened
/// mid-pass: confirmed sends, not attempts. A dispatch that failed or lost
/// the assignment race to another scheduler is not counted.
pub fn record_parked_dispatched(count: u64) {
    if count > 0 {
        SCHEDULER_METRICS.parked_dispatched.add(count, &[]);
    }
}

/// Records a worker hold beginning (`held`) or ending: `placed` when a
/// worker took the action, `released` when the action left the queue or
/// the worker left or drained, `declined` when the held worker declined
/// the action idle and another is held instead, `expired` when `max_hold_s`
/// passed first.
pub fn record_worker_hold(outcome: &'static str) {
    SCHEDULER_METRICS
        .worker_holds
        .add(1, &[KeyValue::new(SCHEDULER_HOLD_OUTCOME, outcome)]);
}

/// Records how many workers are held right now.
pub fn record_held_workers(count: usize) {
    SCHEDULER_METRICS
        .held_workers
        .record(u64::try_from(count).unwrap_or(u64::MAX), &[]);
}

/// Records an operation state re-sent on an idle `Execute`/`WaitExecution`
/// stream by the stream heartbeat.
pub fn record_execute_stream_heartbeat() {
    EXECUTION_METRICS.execute_stream_heartbeats.add(1, &[]);
}

/// Records an `Execute`/`WaitExecution` response stream dropped before its
/// operation finished, whichever side tore the stream down.
pub fn record_execute_stream_drop() {
    EXECUTION_METRICS.execute_stream_drops.add(1, &[]);
}

/// Records an operation the queue listed whose record was gone when read;
/// `site` is where it was met (`matching`, `sweep`).
pub fn record_awaited_action_orphan(site: &'static str) {
    SCHEDULER_METRICS
        .awaited_action_orphans
        .add(1, &[KeyValue::new("site", site)]);
}

/// Records a check of the scheduler lease's primary that reached no
/// majority of the sentinels it knows.
pub fn record_lease_sentinels_unreached() {
    SCHEDULER_METRICS.lease_sentinels_unreached.add(1, &[]);
}

/// Records a take or renewal of the scheduler lease that no replica of the
/// store acknowledged in time.
pub fn record_unreplicated_lease_renewal() {
    SCHEDULER_METRICS.lease_unreplicated_renewals.add(1, &[]);
}

/// Records transitions answered before their journal records were durable.
pub fn record_unjournaled_acks(records: u64) {
    SCHEDULER_METRICS.journal_unjournaled_acks.add(records, &[]);
}

/// Whether the scheduler's journal is degraded, appending nothing.
pub fn set_journal_degraded(degraded: bool) {
    SCHEDULER_METRICS
        .journal_degraded
        .record(u64::from(degraded), &[]);
}

/// Records a batch missing from the log a new leader replayed.
pub fn record_missing_journal_batch() {
    SCHEDULER_METRICS.journal_missing_batches.add(1, &[]);
}

/// Records a journal record a new leader could not read.
pub fn record_skipped_journal_record() {
    SCHEDULER_METRICS.journal_skipped_records.add(1, &[]);
}

/// Records how far `steady` is ahead of `wall`, in milliseconds.
pub fn record_steady_minus_wall(steady: SystemTime, wall: SystemTime) {
    let ms = match steady.duration_since(wall) {
        Ok(ahead) => i64::try_from(ahead.as_millis()).unwrap_or(i64::MAX),
        Err(behind) => i64::try_from(behind.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
    };
    SCHEDULER_METRICS.steady_minus_wall.record(ms, &[]);
}

/// Records a liveness judgement a backstop scan made late: `kind` names the
/// timer the wheel should have fired (`lease`, `kill`, `hold_end`, `client`,
/// `ceiling`).
pub fn record_liveness_backstop(kind: &'static str) {
    SCHEDULER_METRICS
        .liveness_backstop
        .add(1, &[KeyValue::new("kind", kind)]);
}

/// Records a journal record a replay could not read.
pub fn record_undecodable_journal_record() {
    SCHEDULER_METRICS.journal_undecodable_records.add(1, &[]);
}

/// Records an admin view built, and how long it held the worker lock.
pub fn record_admin_view_build(workers_hold: core::time::Duration) {
    SCHEDULER_METRICS.admin_view_builds.add(1, &[]);
    SCHEDULER_METRICS
        .admin_view_lock_hold
        .record(workers_hold.as_secs_f64() * 1000.0, &[]);
}

/// Whether the scheduler's state store may evict keys.
pub fn set_journal_store_evicts(evicts: bool) {
    SCHEDULER_METRICS
        .journal_evicting_store
        .record(u64::from(evicts), &[]);
}

/// Records operations of the previous backend left out of the journal.
pub fn record_import_skipped(operations: u64) {
    SCHEDULER_METRICS
        .journal_import_skipped
        .add(operations, &[]);
}

/// Records an abandoned-queue sweep that failed before finishing.
pub fn record_sweep_failure() {
    SCHEDULER_METRICS.sweep_failures.add(1, &[]);
}

/// Records where an action's reservation came from: `target`,
/// `action_digest`, `command_digest`, `mnemonic`, `cold_start` or `none`.
/// The cold-start share of a run is `cold_start` over the total.
pub fn record_hint_resolution(source: &'static str) {
    SCHEDULER_METRICS
        .hint_resolutions
        .add(1, &[KeyValue::new("source", source)]);
}

/// Records a size not written on `dimension`, which no worker shape able
/// to run the action declares. The label set is bounded by the configured
/// property names.
pub fn record_hint_undeclared(dimension: &str) {
    SCHEDULER_METRICS
        .hints_undeclared
        .add(1, &[KeyValue::new("dimension", dimension.to_string())]);
}

/// Records a queued action failed for being unsatisfiable. `properties`
/// names the ones no worker could satisfy, sorted and comma separated, so
/// the label set is bounded by the declared platform properties.
pub fn record_unsatisfiable_failed(properties: String) {
    SCHEDULER_METRICS.unsatisfiable_failed.add(
        1,
        &[KeyValue::new(
            SCHEDULER_UNSATISFIABLE_PROPERTIES,
            properties,
        )],
    );
}

/// Global object-store metrics.
pub static STORE_METRICS: LazyLock<StoreMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    StoreMetrics {
        object_throttles: meter
            .u64_counter("store.object.throttles")
            .with_description("Object store responses that asked the client to slow down (HTTP 503 ServerBusy or 429), by provider and operation")
            .with_unit("{response}")
            .build(),

        object_read_limit: meter
            .u64_gauge("store.object.read_limit")
            .with_description("Reads this process keeps in flight against an object store at most, as the adaptive permit pool stands: halved on a throttled response, raised by one after a run of successes")
            .with_unit("{request}")
            .build(),

        object_read_waits: meter
            .u64_counter("store.object.read_waits")
            .with_description("Object store reads that found every read permit taken and waited for one, by provider")
            .with_unit("{request}")
            .build(),

        object_request_waits: meter
            .u64_counter("store.object.request_waits")
            .with_description("Object store requests of any kind that found every request permit taken (max_concurrent_requests) and waited for one, by provider")
            .with_unit("{request}")
            .build(),
        transfer_waits: meter
            .u64_counter("cas.transfer_budget.waits")
            .with_description("Transfers that found the transfer byte budget short, by outcome: served after waiting, timed_out, or refused as larger than the whole budget")
            .with_unit("{request}")
            .build(),

        room_wait_duration: meter
            .f64_histogram("store.room_wait.duration")
            .with_description("How long a write into a filesystem store waited for evicted files still being removed to make room under max_bytes, in seconds; only writes that waited")
            .with_unit("s")
            .with_boundaries(vec![
                0.001, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
            ])
            .build(),

        room_wait_timeouts: meter
            .u64_counter("store.room_wait.timeouts")
            .with_description("Writes into a filesystem store that waited the whole bound for evicted files to be removed and went on over max_bytes")
            .with_unit("{write}")
            .build(),
    }
});

/// Object-store metrics shared by the cloud backends.
#[derive(Debug)]
pub struct StoreMetrics {
    /// Throttled responses, by provider and operation.
    pub object_throttles: metrics::Counter<u64>,
    /// The adaptive read limit as it stands, by provider.
    pub object_read_limit: metrics::Gauge<u64>,
    /// Reads that waited for a read permit, by provider.
    pub object_read_waits: metrics::Counter<u64>,
    /// Requests that waited for a request permit, by provider.
    pub object_request_waits: metrics::Counter<u64>,
    /// Transfers that waited for, or were refused, a transfer budget charge.
    pub transfer_waits: metrics::Counter<u64>,
    /// Writes that waited for evicted files to make room, by how long.
    pub room_wait_duration: metrics::Histogram<f64>,
    /// Writes that waited the whole bound and went on over the budget.
    pub room_wait_timeouts: metrics::Counter<u64>,
}

/// Records the read limit an object store's permit pool settled on.
pub fn record_object_store_read_limit(provider: &'static str, limit: usize) {
    STORE_METRICS.object_read_limit.record(
        u64::try_from(limit).unwrap_or(u64::MAX),
        &[KeyValue::new(STORE_OBJECT_PROVIDER, provider)],
    );
}

/// Records a read that found no permit free and waited for one.
pub fn record_object_store_read_wait(provider: &'static str) {
    STORE_METRICS
        .object_read_waits
        .add(1, &[KeyValue::new(STORE_OBJECT_PROVIDER, provider)]);
}

/// Records a request that found no request permit free and waited for one.
pub fn record_object_store_request_wait(provider: &'static str) {
    STORE_METRICS
        .object_request_waits
        .add(1, &[KeyValue::new(STORE_OBJECT_PROVIDER, provider)]);
}

/// Records a write that waited for evicted files to make room, and whether
/// it waited the whole bound.
pub fn record_room_wait(waited_secs: f64, timed_out: bool) {
    STORE_METRICS.room_wait_duration.record(waited_secs, &[]);
    if timed_out {
        STORE_METRICS.room_wait_timeouts.add(1, &[]);
    }
}

/// Records a transfer that waited for the transfer budget, or was refused.
pub fn record_transfer_wait(outcome: &'static str) {
    STORE_METRICS
        .transfer_waits
        .add(1, &[KeyValue::new("outcome", outcome)]);
}

/// Records a response from an object store that asked the client to slow down.
pub fn record_object_store_throttle(provider: &'static str, op: &'static str) {
    STORE_METRICS.object_throttles.add(
        1,
        &[
            KeyValue::new(STORE_OBJECT_PROVIDER, provider),
            KeyValue::new(STORE_OBJECT_OPERATION, op),
        ],
    );
}

/// Global tiered-store metrics.
pub static STORE_TIER_METRICS: LazyLock<StoreTierMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    StoreTierMetrics {
        tier_operations: meter
            .u64_counter("store.tier.operations")
            .with_description("Reads served by each tier of a tiered store, by result")
            .with_unit("{operation}")
            .build(),

        tier_io: meter
            .u64_counter("store.tier.io")
            .with_description("Bytes moved through each tier of a tiered store")
            .with_unit("By")
            .build(),
    }
});

/// Tiered-store metrics. The hit ratio is `tier_operations{result="hit"}` over
/// the sum, which is the number worth alerting on for a fast/slow store.
#[derive(Debug)]
pub struct StoreTierMetrics {
    /// Reads served per tier, by result.
    pub tier_operations: metrics::Counter<u64>,
    /// Bytes moved per tier and direction.
    pub tier_io: metrics::Counter<u64>,
}

/// Records a read served, or not served, by a tier.
pub fn record_store_tier_read(tier: &'static str, result: &'static str) {
    STORE_TIER_METRICS.tier_operations.add(
        1,
        &[
            KeyValue::new(STORE_TIER, tier),
            KeyValue::new(STORE_RESULT, result),
        ],
    );
}

/// Records bytes moved through a tier.
pub fn record_store_tier_io(tier: &'static str, direction: &'static str, bytes: u64) {
    STORE_TIER_METRICS.tier_io.add(
        bytes,
        &[
            KeyValue::new(STORE_TIER, tier),
            KeyValue::new(STORE_DIRECTION, direction),
        ],
    );
}

/// Global health-check metrics.
pub static HEALTH_METRICS: LazyLock<HealthMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    HealthMetrics {
        health_checks: meter
            .u64_counter("health.checks")
            .with_description("Health check results, by component and status")
            .with_unit("{check}")
            .build(),
    }
});

/// Health-check metrics.
#[derive(Debug)]
pub struct HealthMetrics {
    /// Health check results, by namespace and status.
    pub health_checks: metrics::Counter<u64>,
}

/// Records one component's health check result.
pub fn record_health_check(namespace: &str, status: &'static str) {
    HEALTH_METRICS.health_checks.add(
        1,
        &[
            KeyValue::new(HEALTH_NAMESPACE, namespace.to_string()),
            KeyValue::new(HEALTH_STATUS, status),
        ],
    );
}

/// Global connection-pool metrics.
pub static CONNECTION_METRICS: LazyLock<ConnectionMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    ConnectionMetrics {
        pool_available: meter
            .u64_histogram("connection.pool.available")
            .with_description("Free slots in a connection pool, sampled when one is taken")
            .with_unit("{connection}")
            .with_boundaries(vec![
                0.0, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0,
            ])
            .build(),

        pool_acquisitions: meter
            .u64_counter("connection.pool.acquisitions")
            .with_description("Connection acquisitions, by pool and whether one was free")
            .with_unit("{acquisition}")
            .build(),

        reconnects: meter
            .u64_counter("connection.reconnects")
            .with_description("Reconnects performed, by pool")
            .with_unit("{reconnect}")
            .build(),
    }
});

/// Connection-pool metrics.
///
/// `pool_available` is the saturation signal: a pool that keeps reporting zero
/// free slots is the bottleneck, whatever the latency elsewhere says. Counting
/// queued acquisitions gives the same answer from the other direction.
#[derive(Debug)]
pub struct ConnectionMetrics {
    /// Free slots at the moment a connection was taken.
    pub pool_available: metrics::Histogram<u64>,
    /// Acquisitions, by pool and result.
    pub pool_acquisitions: metrics::Counter<u64>,
    /// Reconnects, by pool.
    pub reconnects: metrics::Counter<u64>,
}

/// Ceiling on a recorded free-slot count.
///
/// An unbounded pool is a semaphore holding `Semaphore::MAX_PERMITS`, around
/// 2.3e18. Recording that overflows the histogram's `u64` sum after a handful
/// of samples, which panics a debug build. Callers pass `None` for an
/// unbounded pool, and this clamp is the backstop if one ever does not: it
/// sits above the largest bucket boundary, so bucket counts are unchanged.
const POOL_AVAILABLE_MAX: u64 = 1024;

/// Records a connection being taken from `pool`.
///
/// `available` is the free-slot count, or `None` when the pool is unbounded
/// and the figure would be meaningless. `queued` means nothing was free and
/// the caller had to wait, which is the case worth alerting on.
/// Clamps a free-slot count to something a histogram can accumulate.
///
/// Kept separate so it is directly testable: the failure this guards against
/// only appears once a meter provider is installed, so a test that merely
/// calls `record_connection_acquired` cannot catch it.
#[must_use]
pub fn pool_available_sample(available: usize) -> u64 {
    u64::try_from(available)
        .unwrap_or(POOL_AVAILABLE_MAX)
        .min(POOL_AVAILABLE_MAX)
}

pub fn record_connection_acquired(pool: &'static str, available: Option<usize>, queued: bool) {
    if let Some(available) = available {
        CONNECTION_METRICS.pool_available.record(
            pool_available_sample(available),
            &[KeyValue::new(CONNECTION_POOL, pool)],
        );
    }
    CONNECTION_METRICS.pool_acquisitions.add(
        1,
        &[
            KeyValue::new(CONNECTION_POOL, pool),
            KeyValue::new(
                CONNECTION_RESULT,
                if queued { "queued" } else { "immediate" },
            ),
        ],
    );
}

/// Records a reconnect. A rising count means the backend is flapping, which
/// on Redis usually means a failover.
pub fn record_connection_reconnect(pool: &'static str) {
    CONNECTION_METRICS
        .reconnects
        .add(1, &[KeyValue::new(CONNECTION_POOL, pool)]);
}

// Metric attribute keys for retried operations.
pub const RETRY_CLIENT: &str = "retry.client";
pub const RETRY_OUTCOME: &str = "retry.outcome";

/// Global metrics for operations run under a [`crate::retry::Retrier`].
pub static RETRY_METRICS: LazyLock<RetryMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    RetryMetrics {
        outcomes: meter
            .u64_counter("retry.outcomes")
            .with_description(
                "Retried operations by client and outcome: each retry (retried), a success after at least one retry (recovered), retries run out (exhausted), or an error that is never retried, NotFound aside (permanent)",
            )
            .with_unit("{event}")
            .build(),
    }
});

/// Metrics for operations run under a [`crate::retry::Retrier`].
#[derive(Debug)]
pub struct RetryMetrics {
    /// Retry events, by client and outcome.
    pub outcomes: metrics::Counter<u64>,
}

/// Records one retry event. `client` names what is retrying (`azure`, `s3`,
/// `grpc_store`, ...), `outcome` is one of `retried`, `recovered`,
/// `exhausted` or `permanent`. An `exhausted` count rising is a backend that
/// stayed down, or throttled, for longer than the retry policy waits.
pub fn record_retry_outcome(client: &'static str, outcome: &'static str) {
    RETRY_METRICS.outcomes.add(
        1,
        &[
            KeyValue::new(RETRY_CLIENT, client),
            KeyValue::new(RETRY_OUTCOME, outcome),
        ],
    );
}

// Metric attribute keys for build telemetry delivery.
pub const TELEMETRY_DROP_REASON: &str = "telemetry.drop.reason";
pub const TELEMETRY_EVENT_KIND: &str = "telemetry.event.kind";
pub const TELEMETRY_SEGMENT_RESULT: &str = "telemetry.segment.result";

/// Global metrics for the delivery of build telemetry (build events and
/// scheduler origin events) to its store.
pub static TELEMETRY_METRICS: LazyLock<TelemetryMetrics> = LazyLock::new(|| {
    let meter = global::meter_with_scope(InstrumentationScope::builder("nativelink").build());

    TelemetryMetrics {
        origin_events_dropped: meter
            .u64_counter("telemetry.origin_events.dropped")
            .with_description(
                "Origin events that were not published, by kind (scheduler_start_execute, action_resource_usage, action_attempt_ended, other) and reason: the queue was full (full), the publisher had stopped (closed), or the event store refused the batch after every retry (store_failed)",
            )
            .with_unit("{event}")
            .build(),

        spool_bytes: meter
            .i64_up_down_counter("telemetry.spool.bytes")
            .with_description(
                "Bytes of build events held in the telemetry spool: acknowledged and not yet in a stored segment",
            )
            .with_unit("By")
            .build(),

        spool_records: meter
            .i64_up_down_counter("telemetry.spool.records")
            .with_description("Build events held in the telemetry spool")
            .with_unit("{record}")
            .build(),

        truncated_events: meter
            .u64_counter("telemetry.spool.truncated.events")
            .with_description(
                "Build events acknowledged and dropped because the telemetry spool was full",
            )
            .with_unit("{event}")
            .build(),

        truncated_bytes: meter
            .u64_counter("telemetry.spool.truncated.bytes")
            .with_description(
                "Bytes of build events acknowledged and dropped because the telemetry spool was full",
            )
            .with_unit("By")
            .build(),

        refused_events: meter
            .u64_counter("telemetry.spool.refused.events")
            .with_description(
                "Build events the telemetry spool refused because it had stopped at shutdown; the producer is told, so it does not acknowledge them as stored",
            )
            .with_unit("{event}")
            .build(),

        lost_events: meter
            .u64_counter("telemetry.spool.lost.events")
            .with_description(
                "Build events acknowledged, held in the telemetry spool, and lost when their segment was given up: at shutdown with the segment store failing or out of time",
            )
            .with_unit("{event}")
            .build(),

        lost_bytes: meter
            .u64_counter("telemetry.spool.lost.bytes")
            .with_description(
                "Bytes, as counted in telemetry.spool.bytes, of build events lost when their segment was given up",
            )
            .with_unit("By")
            .build(),

        unpersisted_events: meter
            .u64_counter("telemetry.spool.unpersisted.events")
            .with_description(
                "Build events in segments sealed without a whole copy in the spool directory, because a write failed or the directory was full: a kill before the segment is stored loses them",
            )
            .with_unit("{event}")
            .build(),

        segments: meter
            .u64_counter("telemetry.segments")
            .with_description(
                "Telemetry segments by result: written to the segment store (stored), one failed write attempt (write_failed), given up with their records (lost), or found in the spool directory, left by an earlier start (recovered)",
            )
            .with_unit("{segment}")
            .build(),

        pointers_dropped: meter
            .u64_counter("telemetry.pointers.dropped")
            .with_description(
                "Stored telemetry segments that were not announced; a reader finds them by listing the segment store",
            )
            .with_unit("{pointer}")
            .build(),
    }
});

/// Metrics for the delivery of build telemetry.
#[derive(Debug)]
pub struct TelemetryMetrics {
    /// Origin events that were not published, by reason and kind.
    pub origin_events_dropped: metrics::Counter<u64>,
    /// Bytes held in the spool.
    pub spool_bytes: metrics::UpDownCounter<i64>,
    /// Records held in the spool.
    pub spool_records: metrics::UpDownCounter<i64>,
    /// Build events dropped at a full spool.
    pub truncated_events: metrics::Counter<u64>,
    /// Bytes of build events dropped at a full spool.
    pub truncated_bytes: metrics::Counter<u64>,
    /// Build events refused by a spool that had stopped.
    pub refused_events: metrics::Counter<u64>,
    /// Build events lost with a segment that was given up.
    pub lost_events: metrics::Counter<u64>,
    /// Bytes of build events lost with a segment that was given up.
    pub lost_bytes: metrics::Counter<u64>,
    /// Build events of segments with no whole copy in the spool directory.
    pub unpersisted_events: metrics::Counter<u64>,
    /// Segments, by result.
    pub segments: metrics::Counter<u64>,
    /// Stored segments that were not announced.
    pub pointers_dropped: metrics::Counter<u64>,
}

/// Records a change in what the telemetry spool holds. The byte figure
/// staying near the spool's bound means the segment store is not keeping up.
pub fn record_spool_held(bytes_delta: i64, records_delta: i64) {
    TELEMETRY_METRICS.spool_bytes.add(bytes_delta, &[]);
    TELEMETRY_METRICS.spool_records.add(records_delta, &[]);
}

/// Records build events dropped because the spool had no room. Any rate
/// above zero is builds whose telemetry is incomplete.
pub fn record_spool_truncated(events: u64, bytes: u64) {
    TELEMETRY_METRICS.truncated_events.add(events, &[]);
    TELEMETRY_METRICS.truncated_bytes.add(bytes, &[]);
}

/// Records a build event refused because the spool had stopped, at
/// shutdown. Not a loss by itself: the producer was told.
pub fn record_spool_refused() {
    TELEMETRY_METRICS.refused_events.add(1, &[]);
}

/// Records the build events of a segment that was given up. Unlike events
/// dropped at a full spool, these have no marker: a reader sees a gap.
pub fn record_spool_lost(events: u64, bytes: u64) {
    TELEMETRY_METRICS.lost_events.add(events, &[]);
    TELEMETRY_METRICS.lost_bytes.add(bytes, &[]);
}

/// Records the build events of a segment sealed with no whole copy in the
/// spool directory: held in memory only until it is stored.
pub fn record_spool_unpersisted(events: u64) {
    TELEMETRY_METRICS.unpersisted_events.add(events, &[]);
}

/// Records what became of a telemetry segment: `stored`, `write_failed`
/// (one attempt), `lost` or `recovered`.
pub fn record_segment(result: &'static str) {
    TELEMETRY_METRICS
        .segments
        .add(1, &[KeyValue::new(TELEMETRY_SEGMENT_RESULT, result)]);
}

/// Records a stored segment that was not announced to readers.
pub fn record_pointer_dropped() {
    TELEMETRY_METRICS.pointers_dropped.add(1, &[]);
}

/// Records origin events of one kind that were not published: `full` and
/// `closed` at the queue, `store_failed` when the publisher gave a batch up.
/// A rising `full` count means the event store is slower than the scheduler
/// emits. The kind says what readers lose: a start event is the parent of
/// an attempt's later events, a usage event is what sizing learns from.
pub fn record_origin_events_dropped(reason: &'static str, kind: &'static str, events: u64) {
    TELEMETRY_METRICS.origin_events_dropped.add(
        events,
        &[
            KeyValue::new(TELEMETRY_DROP_REASON, reason),
            KeyValue::new(TELEMETRY_EVENT_KIND, kind),
        ],
    );
}
