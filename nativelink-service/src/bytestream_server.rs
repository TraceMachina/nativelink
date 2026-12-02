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

use core::convert::Into;
use core::fmt::{Debug, Formatter};
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bytes::BytesMut;
use futures::future::pending;
use futures::stream::unfold;
use futures::{Future, Stream, try_join};
use nativelink_config::cas_server::{ByteStreamConfig, InstanceName, WithInstanceName};
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_metric::{
    MetricFieldData, MetricKind, MetricPublishKnownKindData, MetricsComponent, group, publish,
};
use nativelink_proto::build::bazel::remote::execution::v2::compressor;
use nativelink_proto::google::bytestream::byte_stream_server::{
    ByteStream, ByteStreamServer as Server,
};
use nativelink_proto::google::bytestream::{
    QueryWriteStatusRequest, QueryWriteStatusResponse, ReadRequest, ReadResponse, WriteRequest,
    WriteResponse,
};
use nativelink_store::grpc_store::GrpcStore;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::admission::{TransferBudget, TransferCharge};
use nativelink_util::buf_channel::{
    DropCloserReadHalf, DropCloserWriteHalf, make_buf_channel_pair,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::{
    DigestHasherFunc, default_digest_hasher_func, make_ctx_for_hash_func,
};
use nativelink_util::proto_stream_utils::WriteRequestStreamWrapper;
use nativelink_util::resource_info::ResourceInfo;
use nativelink_util::store_trait::{
    Store, StoreLike, StoreOptimizations, UploadSizeInfo, blob_presence,
};
use nativelink_util::task::JoinHandleDropGuard;
use nativelink_util::{background_spawn, spawn};
use opentelemetry::context::FutureExt;
use parking_lot::Mutex;
use tokio::time::sleep;
use tonic::{Request, Response, Status, Streaming};
use tracing::{Instrument, Level, debug, error, error_span, info, instrument, trace, warn};

use crate::wire_compression::RemoteCacheCompressionInstances;

/// How long an upload whose client went away is kept for that client to
/// resume, and the most a configuration may ask for. A parked upload holds
/// whatever its store write acquired, and a client that reconnects does so
/// after a retry backoff of seconds; past this it restarts the blob. If this
/// value changes update the documentation in the config definition.
const MAX_IDLE_STREAM: Duration = Duration::from_secs(10);

/// If this value changes update the documentation in the config definition.
const DEFAULT_MAX_BYTES_PER_STREAM: usize = 64 * 1024;

/// How long an upload abandoned after its last byte gets to commit on its
/// own task. Generous, since a large blob can take minutes to reach a slow
/// store; the bound only keeps a stuck store from collecting one task per
/// abandoned upload with no end.
const BACKGROUND_COMMIT_TIMEOUT: Duration = Duration::from_mins(15);

/// Metrics for `ByteStream` server operations.
/// Tracks upload/download activity, throughput, and latency.
#[derive(Debug, Default)]
pub struct ByteStreamMetrics {
    /// Number of currently active uploads (includes idle streams waiting for resume)
    pub active_uploads: AtomicU64,
    /// Total number of write requests received
    pub write_requests_total: AtomicU64,
    /// Total number of successful write requests
    pub write_requests_success: AtomicU64,
    /// Total number of failed write requests
    pub write_requests_failure: AtomicU64,
    /// Total number of read requests received
    pub read_requests_total: AtomicU64,
    /// Total number of successful read requests
    pub read_requests_success: AtomicU64,
    /// Total number of failed read requests
    pub read_requests_failure: AtomicU64,
    /// Total number of `query_write_status` requests
    pub query_write_status_total: AtomicU64,
    /// Total bytes written via `ByteStream`
    pub bytes_written_total: AtomicU64,
    /// Total bytes read via `ByteStream`
    pub bytes_read_total: AtomicU64,
    /// Sum of write durations in nanoseconds (for average latency calculation)
    pub write_duration_ns: AtomicU64,
    /// Sum of read durations in nanoseconds (for average latency calculation)
    pub read_duration_ns: AtomicU64,
    /// Number of UUID collisions detected
    pub uuid_collisions: AtomicU64,
    /// Number of resumed uploads (client reconnected to existing stream)
    pub resumed_uploads: AtomicU64,
    /// Number of idle streams that timed out
    pub idle_stream_timeouts: AtomicU64,
    /// Uploads whose client went away after the last byte; their commit
    /// finished on a task of its own.
    pub uploads_finished_in_background: AtomicU64,
    /// Resumes for a UUID this instance did not hold whose blob already
    /// existed, answered as complete.
    pub unknown_uuid_resumes_completed: AtomicU64,
    /// Resumes for a UUID this instance did not hold whose blob did not
    /// exist, answered UNAVAILABLE so the client re-queries and restarts.
    pub unknown_uuid_resumes_restarted: AtomicU64,
}

impl MetricsComponent for ByteStreamMetrics {
    fn publish(
        &self,
        _kind: MetricKind,
        field_metadata: MetricFieldData,
    ) -> Result<MetricPublishKnownKindData, nativelink_metric::Error> {
        let _enter = group!(field_metadata.name).entered();

        publish!(
            "active_uploads",
            &self.active_uploads,
            MetricKind::Counter,
            "Number of currently active uploads"
        );
        publish!(
            "write_requests_total",
            &self.write_requests_total,
            MetricKind::Counter,
            "Total write requests received"
        );
        publish!(
            "write_requests_success",
            &self.write_requests_success,
            MetricKind::Counter,
            "Total successful write requests"
        );
        publish!(
            "write_requests_failure",
            &self.write_requests_failure,
            MetricKind::Counter,
            "Total failed write requests"
        );
        publish!(
            "read_requests_total",
            &self.read_requests_total,
            MetricKind::Counter,
            "Total read requests received"
        );
        publish!(
            "read_requests_success",
            &self.read_requests_success,
            MetricKind::Counter,
            "Total successful read requests"
        );
        publish!(
            "read_requests_failure",
            &self.read_requests_failure,
            MetricKind::Counter,
            "Total failed read requests"
        );
        publish!(
            "query_write_status_total",
            &self.query_write_status_total,
            MetricKind::Counter,
            "Total query_write_status requests"
        );
        publish!(
            "bytes_written_total",
            &self.bytes_written_total,
            MetricKind::Counter,
            "Total bytes written via ByteStream"
        );
        publish!(
            "bytes_read_total",
            &self.bytes_read_total,
            MetricKind::Counter,
            "Total bytes read via ByteStream"
        );
        publish!(
            "write_duration_ns",
            &self.write_duration_ns,
            MetricKind::Counter,
            "Sum of write durations in nanoseconds"
        );
        publish!(
            "read_duration_ns",
            &self.read_duration_ns,
            MetricKind::Counter,
            "Sum of read durations in nanoseconds"
        );
        publish!(
            "uuid_collisions",
            &self.uuid_collisions,
            MetricKind::Counter,
            "Number of UUID collisions detected"
        );
        publish!(
            "resumed_uploads",
            &self.resumed_uploads,
            MetricKind::Counter,
            "Number of resumed uploads"
        );
        publish!(
            "idle_stream_timeouts",
            &self.idle_stream_timeouts,
            MetricKind::Counter,
            "Number of idle streams that timed out"
        );
        publish!(
            "uploads_finished_in_background",
            &self.uploads_finished_in_background,
            MetricKind::Counter,
            "Uploads whose client went away after the last byte and whose commit finished on its own task"
        );
        publish!(
            "unknown_uuid_resumes_completed",
            &self.unknown_uuid_resumes_completed,
            MetricKind::Counter,
            "Resumes for a UUID this instance did not hold whose blob already existed, answered as complete"
        );
        publish!(
            "unknown_uuid_resumes_restarted",
            &self.unknown_uuid_resumes_restarted,
            MetricKind::Counter,
            "Resumes for a UUID this instance did not hold whose blob did not exist, answered UNAVAILABLE for a restart"
        );

        Ok(MetricPublishKnownKindData::Component)
    }
}

type BytesWrittenAndIdleStream = (Arc<AtomicU64>, Option<IdleStream>);

/// Type alias for the UUID key used in `active_uploads` `HashMap`.
/// Using u128 instead of String reduces memory allocations and improves
/// cache locality for `HashMap` operations.
type UuidKey = u128;

/// Parse a UUID string to a u128 for use as a `HashMap` key.
/// This avoids heap allocation for String keys and improves `HashMap` performance.
/// Falls back to hashing the string if it's not a valid hex UUID.
#[inline]
fn parse_uuid_to_key(uuid_str: &str) -> UuidKey {
    // UUIDs are typically 32 hex chars (128 bits) or 36 chars with dashes.
    // We'll try to parse as hex first, then fall back to hashing.
    let clean: String = uuid_str.chars().filter(char::is_ascii_hexdigit).collect();
    if clean.len() >= 16 {
        // Take up to 32 hex chars (128 bits)
        let hex_str = if clean.len() > 32 {
            &clean[..32]
        } else {
            &clean
        };
        u128::from_str_radix(hex_str, 16).unwrap_or_else(|_| {
            // Hash fallback for non-hex strings
            use core::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            uuid_str.hash(&mut hasher);
            u128::from(hasher.finish())
        })
    } else {
        // Short strings: use hash
        use core::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        uuid_str.hash(&mut hasher);
        u128::from(hasher.finish())
    }
}

pub struct InstanceInfo {
    store: Store,
    // Max number of bytes to send on each grpc stream chunk.
    max_bytes_per_stream: usize,
    /// Active uploads keyed by UUID as u128 for better performance.
    /// Using u128 keys instead of String reduces heap allocations
    /// and improves `HashMap` lookup performance.
    active_uploads: Arc<Mutex<HashMap<UuidKey, BytesWrittenAndIdleStream>>>,
    /// How long to keep idle streams before timing them out.
    idle_stream_timeout: Duration,
    metrics: Arc<ByteStreamMetrics>,
    /// Handle to the global sweeper task. Kept alive for the lifetime of the instance.
    _sweeper_handle: Arc<JoinHandleDropGuard<()>>,
    /// Whether this instance supports Bazel remote cache compression.
    remote_cache_compression_enabled: bool,
    /// The store uploads go to, by name.
    cas_store: String,
    /// The most of the transfer budget one upload takes.
    write_charge_cap: u64,
    /// See [`ByteStreamConfig::recover_unknown_uuid_resumes`].
    recover_unknown_uuid_resumes: bool,
}

impl Debug for InstanceInfo {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InstanceInfo")
            .field("store", &self.store)
            .field("max_bytes_per_stream", &self.max_bytes_per_stream)
            .field("active_uploads", &self.active_uploads)
            .field("idle_stream_timeout", &self.idle_stream_timeout)
            .field("metrics", &self.metrics)
            .field(
                "remote_cache_compression_enabled",
                &self.remote_cache_compression_enabled,
            )
            .finish()
    }
}

struct CompressedUploadGuard {
    uuid_key: u128,
    active_uploads: Arc<Mutex<HashMap<UuidKey, BytesWrittenAndIdleStream>>>,
    metrics: Arc<ByteStreamMetrics>,
}

impl Drop for CompressedUploadGuard {
    fn drop(&mut self) {
        self.active_uploads.lock().remove(&self.uuid_key);
        self.metrics.active_uploads.fetch_sub(1, Ordering::Relaxed);
    }
}

impl InstanceInfo {
    fn track_compressed_upload(
        &self,
        uuid_key: UuidKey,
    ) -> (Arc<AtomicU64>, CompressedUploadGuard) {
        let bytes_received = Arc::new(AtomicU64::new(0));
        let uuid_key = {
            let mut active_uploads = self.active_uploads.lock();
            match active_uploads.entry(uuid_key) {
                Entry::Occupied(entry) => {
                    // Another upload already owns this UUID; rekey instead of
                    // clobbering its entry (which would break its QueryWriteStatus
                    // visibility and double-decrement the metric on guard drop).
                    // Mirrors create_or_join_upload_stream's collision handling.
                    let original_key = *entry.key();
                    let unique_key = ByteStreamServer::generate_unique_uuid_key(original_key);
                    warn!(
                        msg = "UUID collision detected on compressed upload, generating unique UUID to prevent conflict",
                        original_uuid = format!("{original_key:032x}"),
                        unique_uuid = format!("{unique_key:032x}")
                    );
                    self.metrics.uuid_collisions.fetch_add(1, Ordering::Relaxed);
                    // Release the Occupied entry's borrow so we can insert on the same guard.
                    let _ = entry;
                    active_uploads.insert(unique_key, (bytes_received.clone(), None));
                    unique_key
                }
                Entry::Vacant(entry) => {
                    let key = *entry.key();
                    entry.insert((bytes_received.clone(), None));
                    key
                }
            }
        };
        self.metrics.active_uploads.fetch_add(1, Ordering::Relaxed);

        (
            bytes_received,
            CompressedUploadGuard {
                uuid_key,
                active_uploads: self.active_uploads.clone(),
                metrics: self.metrics.clone(),
            },
        )
    }
}

/// Pump compressed `ByteStream` upload chunks into the decoder.
///
/// Compressed uploads intentionally do not support the identity upload resume
/// protocol; offsets are validated against compressed wire bytes.
async fn process_compressed_client_stream(
    mut stream: WriteRequestStreamWrapper<impl Stream<Item = Result<WriteRequest, Status>> + Unpin>,
    mut tx: DropCloserWriteHalf,
    bytes_received: &Arc<AtomicU64>,
) -> Result<(), Error> {
    loop {
        let next = tokio::time::timeout(IDLE_CLIENT, stream.next())
            .await
            .map_err(|_| idle_writer())?;
        match next {
            Some(Ok(write_request)) => {
                if write_request.write_offset < 0 {
                    return Err(make_input_err!(
                        "Invalid negative compressed write offset in write request: {}",
                        write_request.write_offset
                    ));
                }
                let write_offset = u64::try_from(write_request.write_offset)
                    .err_tip(|| "Compressed write offset was not convertible to u64")?;
                let compressed_offset = tx.get_bytes_written();
                if write_offset != compressed_offset {
                    return Err(make_input_err!(
                        "Received out of order compressed data. Got {}, expected {}",
                        write_offset,
                        compressed_offset
                    ));
                }

                if !write_request.data.is_empty() {
                    tx.send(write_request.data)
                        .await
                        .err_tip(|| "Failed to forward compressed upload data")?;
                    bytes_received.store(tx.get_bytes_written(), Ordering::Release);
                }
                if write_request.finish_write {
                    tx.send_eof()
                        .err_tip(|| "Failed to send compressed upload EOF")?;
                    return Ok(());
                }
            }
            Some(Err(e)) => {
                return Err(e);
            }
            None => {
                return Err(make_err!(
                    Code::InvalidArgument,
                    "Compressed write stream ended without finish_write"
                ));
            }
        }
    }
}

type ReadStream = Pin<Box<dyn Stream<Item = Result<ReadResponse, Status>> + Send + 'static>>;
type StoreUpdateFuture = Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'static>>;

struct StreamState {
    uuid: UuidKey,
    tx: DropCloserWriteHalf,
    store_update_fut: StoreUpdateFuture,
    digest_function: DigestHasherFunc,
    /// Set once the client's final chunk has been handed to the store with
    /// EOF: from then on the store's update needs nothing more from the
    /// client, only time to commit.
    eof_sent: Arc<AtomicBool>,
    /// The upload's share of the transfer budget, kept while it is parked
    /// so a resume carries on with it.
    charge: Option<TransferCharge>,
}

impl Debug for StreamState {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StreamState")
            .field("uuid", &format!("{:032x}", self.uuid))
            .finish()
    }
}

/// If a stream is in this state, it will automatically be put back into an `IdleStream` and
/// placed back into the `active_uploads` map as an `IdleStream` after it is dropped.
/// To prevent it from being put back into an `IdleStream` you must call `.graceful_finish()`.
struct ActiveStreamGuard {
    stream_state: Option<StreamState>,
    bytes_received: Arc<AtomicU64>,
    active_uploads: Arc<Mutex<HashMap<UuidKey, BytesWrittenAndIdleStream>>>,
    metrics: Arc<ByteStreamMetrics>,
}

impl ActiveStreamGuard {
    /// Consumes the guard. The stream will be considered "finished", will
    /// remove it from the `active_uploads`.
    fn graceful_finish(mut self) {
        let stream_state = self.stream_state.take().unwrap();
        self.active_uploads.lock().remove(&stream_state.uuid);
        // Decrement active uploads counter on successful completion
        self.metrics.active_uploads.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        let Some(stream_state) = self.stream_state.take() else {
            return; // If None it means we don't want it put back into an IdleStream.
        };
        let mut active_uploads = self.active_uploads.lock();
        let uuid = stream_state.uuid; // u128 is Copy, no clone needed
        let Some(active_uploads_slot) = active_uploads.get_mut(&uuid) else {
            error!(
                err = "Failed to find active upload. This should never happen.",
                uuid = format!("{:032x}", uuid),
            );
            return;
        };
        // Mark stream as idle with current timestamp.
        // The global sweeper will clean it up after idle_stream_timeout.
        // This avoids spawning a task per stream, reducing overhead from O(n) to O(1).
        //
        // A stream that already handed the store its last byte is parked
        // only so a resumed client can collect the result: nothing is left
        // to resume. Its commit must finish regardless, so drive it on a
        // task of its own and park a future that waits for that task. Left
        // unpolled, the commit would sit in whatever queue it was in (a
        // filesystem store's write permits, say) holding its place, and
        // taking a permit when its turn came, until the sweeper dropped it:
        // enough of those and no upload on the instance commits at all.
        let stream_state = if stream_state.eof_sent.load(Ordering::Acquire) {
            self.metrics
                .uploads_finished_in_background
                .fetch_add(1, Ordering::Relaxed);
            let StreamState {
                uuid,
                tx,
                store_update_fut,
                digest_function,
                eof_sent,
                charge,
            } = stream_state;
            let commit = background_spawn!("bytestream_finish_upload", async move {
                tokio::time::timeout(BACKGROUND_COMMIT_TIMEOUT, store_update_fut)
                    .await
                    .unwrap_or_else(|_| {
                        warn!(
                            uuid = format!("{uuid:032x}"),
                            timeout_s = BACKGROUND_COMMIT_TIMEOUT.as_secs(),
                            "Abandoned upload did not commit in time; dropping it"
                        );
                        Err(make_err!(
                            Code::DeadlineExceeded,
                            "Upload commit did not finish within {} s",
                            BACKGROUND_COMMIT_TIMEOUT.as_secs()
                        ))
                    })
            });
            StreamState {
                uuid,
                tx,
                store_update_fut: Box::pin(async move {
                    commit.await.map_err(|err| {
                        make_err!(Code::Internal, "Upload commit task failed: {err:?}")
                    })?
                }),
                digest_function,
                eof_sent,
                charge,
            }
        } else {
            stream_state
        };
        active_uploads_slot.1 = Some(IdleStream {
            stream_state,
            idle_since: tokio::time::Instant::now(),
        });
    }
}

/// Represents a stream that is in the "idle" state. this means it is not currently being used
/// by a client. If it is not used within a certain amount of time it will be removed from the
/// `active_uploads` map automatically by the global sweeper task.
#[derive(Debug)]
struct IdleStream {
    stream_state: StreamState,
    /// When this stream became idle. Used by the global sweeper to determine expiration.
    idle_since: tokio::time::Instant,
}

impl IdleStream {
    fn into_active_stream(
        self,
        bytes_received: Arc<AtomicU64>,
        instance_info: &InstanceInfo,
    ) -> ActiveStreamGuard {
        ActiveStreamGuard {
            stream_state: Some(self.stream_state),
            bytes_received,
            active_uploads: instance_info.active_uploads.clone(),
            metrics: instance_info.metrics.clone(),
        }
    }
}

#[derive(Debug)]
pub struct ByteStreamServer {
    instance_infos: HashMap<InstanceName, InstanceInfo>,
    reported_digest_function_mismatches: Mutex<HashSet<(DigestHasherFunc, DigestHasherFunc)>>,
    transfers: Arc<TransferBudget>,
}

/// A read that fills the memory tier holds the whole blob, and the tier
/// takes blobs up to this size; a larger one streams through a few chunks.
const MEMORY_TIER_BLOB_BYTES: u64 = 16 * 1024 * 1024;
/// What a streamed read holds: the channel's chunks, the one in flight and
/// the response being encoded.
const STREAMED_READ_BYTES: u64 = 256 * 1024;
/// How long a client may leave a transfer without moving it before the
/// transfer is dropped and its share of the budget given back. On HTTP/2 a
/// healthy client's stream can stall behind a sibling stream that holds the
/// connection's window (one waiting up to 30 s for its charge, then up to
/// 120 s on a throttled store), so the bound sits above both.
const IDLE_CLIENT: Duration = Duration::from_mins(3);

/// What an upload to an object store holds: ten parts or blocks of 5 MiB
/// in flight.
const OBJECT_STORE_WRITE_BYTES: u64 = 50 * 1024 * 1024;

const fn read_charge(size: u64) -> u64 {
    if size <= MEMORY_TIER_BLOB_BYTES {
        size
    } else {
        STREAMED_READ_BYTES
    }
}

fn idle_writer() -> Error {
    make_err!(
        Code::DeadlineExceeded,
        "The client sent nothing for {} s; the upload is kept for a resume",
        IDLE_CLIENT.as_secs()
    )
}

/// When a read last handed its client a message, and whether the client is
/// waiting on it now.
#[derive(Debug)]
struct ReadClock {
    start: tokio::time::Instant,
    last_ms: AtomicU64,
    waiting: AtomicBool,
}

impl ReadClock {
    fn mark(&self) {
        let elapsed = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_ms.store(elapsed, Ordering::Release);
    }

    fn idle_for(&self) -> Duration {
        self.start
            .elapsed()
            .saturating_sub(Duration::from_millis(self.last_ms.load(Ordering::Acquire)))
    }
}

type ChargedRead = Arc<Mutex<Option<(ReadStream, TransferCharge)>>>;

/// Passes a read's wake on, and marks the client as no longer waiting: a
/// read that has its next message waits on its client from the wake on,
/// whether or not the client ever polls again.
struct ClockWaker {
    clock: Arc<ReadClock>,
    inner: core::task::Waker,
}

impl futures::task::ArcWake for ClockWaker {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        arc_self.clock.waiting.store(false, Ordering::Release);
        arc_self.clock.mark();
        arc_self.inner.wake_by_ref();
    }
}

/// A read that holds its charge while its client keeps reading. Once the
/// client has asked for nothing for [`IDLE_CLIENT`], a watchdog drops the
/// read, its buffers and its charge, and the next poll answers
/// `DeadlineExceeded`. Time the client spends waiting on the store does not
/// count.
struct IdleBoundedRead {
    read: ChargedRead,
    clock: Arc<ReadClock>,
    /// The waker last passed on, reused while the task's waker is the same.
    waker: Option<Arc<ClockWaker>>,
    ended: bool,
    _watchdog: JoinHandleDropGuard<()>,
}

impl IdleBoundedRead {
    fn new(stream: ReadStream, charge: TransferCharge) -> Self {
        let read: ChargedRead = Arc::new(Mutex::new(Some((stream, charge))));
        let clock = Arc::new(ReadClock {
            start: tokio::time::Instant::now(),
            last_ms: AtomicU64::new(0),
            waiting: AtomicBool::new(false),
        });
        let watched = Arc::downgrade(&read);
        let watch_clock = Arc::clone(&clock);
        let watchdog = spawn!("bytestream_read_idle_watchdog", async move {
            loop {
                let idle = watch_clock.idle_for();
                if idle < IDLE_CLIENT {
                    sleep(IDLE_CLIENT.saturating_sub(idle)).await;
                    continue;
                }
                let Some(read) = watched.upgrade() else {
                    return;
                };
                // A client marks itself waiting before it takes the lock, so
                // one seen idle here cannot be parked on the read dropped.
                let mut read = read.lock();
                if watch_clock.waiting.load(Ordering::Acquire) {
                    drop(read);
                    sleep(IDLE_CLIENT).await;
                    continue;
                }
                drop(read.take());
                return;
            }
        });
        Self {
            read,
            clock,
            waker: None,
            ended: false,
            _watchdog: watchdog,
        }
    }
}

impl Stream for IdleBoundedRead {
    type Item = Result<ReadResponse, Status>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.ended {
            return core::task::Poll::Ready(None);
        }
        this.clock.waiting.store(true, Ordering::Release);
        let mut read = this.read.lock();
        let Some((stream, _charge)) = read.as_mut() else {
            this.ended = true;
            return core::task::Poll::Ready(Some(Err(Status::deadline_exceeded(format!(
                "The client read nothing for {} s; the read was dropped",
                IDLE_CLIENT.as_secs()
            )))));
        };
        let clock_waker = this
            .waker
            .take()
            .filter(|waker| waker.inner.will_wake(cx.waker()))
            .unwrap_or_else(|| {
                Arc::new(ClockWaker {
                    clock: Arc::clone(&this.clock),
                    inner: cx.waker().clone(),
                })
            });
        let waker = futures::task::waker_ref(this.waker.insert(clock_waker));
        let item = core::task::ready!(
            stream
                .as_mut()
                .poll_next(&mut core::task::Context::from_waker(&waker))
        );
        this.clock.waiting.store(false, Ordering::Release);
        this.clock.mark();
        if item.is_none() {
            *read = None;
            this.ended = true;
        }
        core::task::Poll::Ready(item)
    }
}

impl ByteStreamServer {
    /// Generate a unique UUID key by `XOR`ing the base key with a nanosecond timestamp.
    /// This ensures virtually zero collision probability while being O(1).
    fn generate_unique_uuid_key(base_key: UuidKey) -> UuidKey {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // XOR with timestamp to create unique key
        base_key ^ timestamp
    }

    pub fn new(
        configs: &[WithInstanceName<ByteStreamConfig>],
        store_manager: &StoreManager,
        remote_cache_compression_instances: &RemoteCacheCompressionInstances,
    ) -> Result<Self, Error> {
        let mut instance_infos: HashMap<String, InstanceInfo> = HashMap::new();
        for config in configs {
            let configured =
                Duration::from_secs(config.persist_stream_on_disconnect_timeout_s as u64);
            if configured > MAX_IDLE_STREAM {
                warn!(
                    instance_name = config.instance_name,
                    configured_s = configured.as_secs(),
                    max_s = MAX_IDLE_STREAM.as_secs(),
                    "persist_stream_on_disconnect_timeout_s is capped: an abandoned upload is kept for a resume at most this long"
                );
            }
            let idle_stream_timeout = if configured.is_zero() {
                MAX_IDLE_STREAM
            } else {
                configured.min(MAX_IDLE_STREAM)
            };
            let remote_cache_compression_enabled =
                remote_cache_compression_instances.enabled_for(&config.instance_name);
            let _old_value = instance_infos.insert(
                config.instance_name.clone(),
                Self::new_with_timeout(
                    config,
                    store_manager,
                    idle_stream_timeout,
                    remote_cache_compression_enabled,
                )?,
            );
        }
        Ok(Self {
            instance_infos,
            reported_digest_function_mismatches: Mutex::new(HashSet::new()),
            transfers: TransferBudget::shared(),
        })
    }

    /// Charges transfers to `transfers` instead of the process's budget.
    #[must_use]
    pub fn with_transfer_budget(mut self, transfers: Arc<TransferBudget>) -> Self {
        self.transfers = transfers;
        self
    }

    /// Charges an upload what an object store upload holds when
    /// `object_store_backed` says the instance's store has one in its tree,
    /// and no more than a memory tier fill otherwise, the default.
    #[must_use]
    pub fn with_object_store_backed(mut self, object_store_backed: impl Fn(&str) -> bool) -> Self {
        for instance in self.instance_infos.values_mut() {
            if object_store_backed(&instance.cas_store) {
                instance.write_charge_cap = OBJECT_STORE_WRITE_BYTES;
            }
        }
        self
    }

    pub fn new_with_timeout(
        config: &WithInstanceName<ByteStreamConfig>,
        store_manager: &StoreManager,
        idle_stream_timeout: Duration,
        remote_cache_compression_enabled: bool,
    ) -> Result<InstanceInfo, Error> {
        let store = store_manager
            .get_store(&config.cas_store)
            .ok_or_else(|| make_input_err!("'cas_store': '{}' does not exist", config.cas_store))?;
        let max_bytes_per_stream = if config.max_bytes_per_stream == 0 {
            DEFAULT_MAX_BYTES_PER_STREAM
        } else {
            config.max_bytes_per_stream
        };

        let active_uploads: Arc<Mutex<HashMap<UuidKey, BytesWrittenAndIdleStream>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let metrics = Arc::new(ByteStreamMetrics::default());

        // Spawn a single global sweeper task that periodically cleans up expired idle streams.
        // This replaces per-stream timeout tasks, reducing task spawn overhead from O(n) to O(1).
        let sweeper_active_uploads = Arc::downgrade(&active_uploads);
        let sweeper_metrics = Arc::downgrade(&metrics);
        let sweep_interval = idle_stream_timeout / 2; // Check every half-timeout period
        let sweeper_handle = spawn!("bytestream_idle_stream_sweeper", async move {
            loop {
                sleep(sweep_interval).await;

                let Some(active_uploads) = sweeper_active_uploads.upgrade() else {
                    // InstanceInfo has been dropped, exit the sweeper
                    break;
                };
                let metrics = sweeper_metrics.upgrade();

                let now = tokio::time::Instant::now();
                let mut expired_count = 0u64;

                // Lock and sweep expired entries
                {
                    let mut uploads = active_uploads.lock();
                    uploads.retain(|uuid, (_, maybe_idle)| {
                        if let Some(idle_stream) = maybe_idle
                            && now.duration_since(idle_stream.idle_since) >= idle_stream_timeout
                        {
                            info!(
                                msg = "Sweeping expired idle stream",
                                uuid = format!("{:032x}", uuid)
                            );
                            expired_count += 1;
                            return false; // Remove this entry
                        }
                        true // Keep this entry
                    });
                }

                // Update metrics outside the lock
                if expired_count > 0 {
                    if let Some(m) = &metrics {
                        m.idle_stream_timeouts
                            .fetch_add(expired_count, Ordering::Relaxed);
                        m.active_uploads.fetch_sub(expired_count, Ordering::Relaxed);
                    }
                    trace!(
                        msg = "Sweeper cleaned up expired streams",
                        count = expired_count
                    );
                }
            }
        });

        Ok(InstanceInfo {
            store,
            max_bytes_per_stream,
            active_uploads,
            idle_stream_timeout,
            metrics,
            _sweeper_handle: Arc::new(sweeper_handle),
            remote_cache_compression_enabled,
            cas_store: config.cas_store.clone(),
            write_charge_cap: MEMORY_TIER_BLOB_BYTES,
            recover_unknown_uuid_resumes: config.recover_unknown_uuid_resumes,
        })
    }

    pub fn into_service(self) -> Server<Self> {
        Server::new(self)
    }

    /// Creates or joins an upload stream for the given UUID.
    ///
    /// This function handles three scenarios:
    /// 1. UUID doesn't exist - creates a new upload stream
    /// 2. UUID exists but is idle - resumes the existing stream
    /// 3. UUID exists and is active - generates a unique UUID by appending a nanosecond
    ///    timestamp to avoid collision, then creates a new stream with that UUID
    ///
    /// The nanosecond timestamp ensures virtually zero probability of collision since
    /// two concurrent uploads would need to both collide on the original UUID AND
    /// generate the unique UUID in the exact same nanosecond.
    fn create_or_join_upload_stream(
        &self,
        uuid_str: &str,
        instance: &InstanceInfo,
        digest: DigestInfo,
        digest_function: DigestHasherFunc,
        write_offset: i64,
    ) -> Result<ActiveStreamGuard, Error> {
        // Bind the digest function to the retained store future itself. The
        // future can outlive this RPC while an upload is idle, so it must not
        // depend on the context of whichever request polls it next.
        let store_update_context = make_ctx_for_hash_func(digest_function)?;

        // Parse UUID string to u128 key for efficient HashMap operations
        let uuid_key = parse_uuid_to_key(uuid_str);

        let (uuid, bytes_received, is_collision) = {
            let mut active_uploads = instance.active_uploads.lock();
            match active_uploads.entry(uuid_key) {
                Entry::Occupied(mut entry) => {
                    let maybe_idle_stream = entry.get_mut();
                    if let Some(idle_stream) = maybe_idle_stream.1.as_ref()
                        && idle_stream.stream_state.digest_function != digest_function
                    {
                        return Err(make_input_err!(
                            "Cannot resume upload with digest function {} because it started with {}",
                            digest_function,
                            idle_stream.stream_state.digest_function,
                        ));
                    }
                    if let Some(idle_stream) = maybe_idle_stream.1.take() {
                        // Case 2: Stream exists but is idle, we can resume it
                        let bytes_received = maybe_idle_stream.0.clone();
                        info!(
                            msg = "Joining existing stream",
                            uuid = format!("{:032x}", entry.key())
                        );
                        // Track resumed upload
                        instance
                            .metrics
                            .resumed_uploads
                            .fetch_add(1, Ordering::Relaxed);
                        return Ok(idle_stream.into_active_stream(bytes_received, instance));
                    }
                    // Case 3a: Stream is active and the client is resuming (non-zero
                    // offset). Only the owner of this UUID resumes it: the client has
                    // given up on its previous stream (deadline, dropped connection) but
                    // we have not observed that stream ending yet. A fresh UUID would
                    // expect offset 0 and reject the resume as out of order, so ask the
                    // client to retry; by then the old stream is idle and the resume
                    // joins it (Case 2).
                    if write_offset > 0 {
                        return Err(make_err!(
                            Code::Unavailable,
                            "Upload {uuid_str} is still active on the server; retry resuming at offset {write_offset}"
                        ));
                    }
                    // Case 3b: Stream is active - generate a unique UUID to avoid collision.
                    // Using nanosecond timestamp makes collision probability essentially zero.
                    let original_key = *entry.key();
                    let unique_key = Self::generate_unique_uuid_key(original_key);
                    warn!(
                        msg = "UUID collision detected, generating unique UUID to prevent conflict",
                        original_uuid = format!("{:032x}", original_key),
                        unique_uuid = format!("{:032x}", unique_key)
                    );
                    // Release the Occupied entry's borrow so we can insert on the same guard.
                    let _ = entry;
                    let bytes_received = Arc::new(AtomicU64::new(0));
                    active_uploads.insert(unique_key, (bytes_received.clone(), None));
                    (unique_key, bytes_received, true)
                }
                Entry::Vacant(entry) => {
                    // Case 1: UUID doesn't exist, create new stream
                    let bytes_received = Arc::new(AtomicU64::new(0));
                    let uuid = *entry.key();
                    // Our stream is "in use" if the key is in the map, but the value is None.
                    entry.insert((bytes_received.clone(), None));
                    (uuid, bytes_received, false)
                }
            }
        };

        // Track metrics for new upload
        instance
            .metrics
            .active_uploads
            .fetch_add(1, Ordering::Relaxed);
        if is_collision {
            instance
                .metrics
                .uuid_collisions
                .fetch_add(1, Ordering::Relaxed);
        }

        // Important: Do not return an error from this point onwards without
        // removing the entry from the map, otherwise that UUID becomes
        // unusable.

        let (tx, rx) = make_buf_channel_pair();
        let store = instance.store.clone();
        let store_update_fut = Box::pin(
            async move {
                // We need to wrap `Store::update()` in a another future because we need to capture
                // `store` to ensure its lifetime follows the future and not the caller.
                store
                    // Bytestream always uses digest size as the actual byte size.
                    .update(digest, rx, UploadSizeInfo::ExactSize(digest.size_bytes()))
                    .await
                    .map(|_| ())
            }
            .with_context(store_update_context),
        );
        Ok(ActiveStreamGuard {
            stream_state: Some(StreamState {
                uuid,
                tx,
                store_update_fut,
                digest_function,
                eof_sent: Arc::new(AtomicBool::new(false)),
                charge: None,
            }),
            bytes_received,
            active_uploads: instance.active_uploads.clone(),
            metrics: instance.metrics.clone(),
        })
    }

    async fn inner_read(
        &self,
        instance: &InstanceInfo,
        digest: DigestInfo,
        read_request: ReadRequest,
    ) -> Result<impl Stream<Item = Result<ReadResponse, Status>> + Send + use<>, Error> {
        struct ReaderState {
            max_bytes_per_stream: usize,
            rx: DropCloserReadHalf,
            maybe_get_part_result: Option<Result<(), Error>>,
            get_part_fut: Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>,
        }

        let read_limit = u64::try_from(read_request.read_limit)
            .err_tip(|| "Could not convert read_limit to u64")?;

        let (tx, rx) = make_buf_channel_pair();

        let read_limit = if read_limit != 0 {
            Some(read_limit)
        } else {
            None
        };

        // This allows us to call a destructor when the the object is dropped.
        let store = instance.store.clone();
        let state = Some(ReaderState {
            rx,
            max_bytes_per_stream: instance.max_bytes_per_stream,
            maybe_get_part_result: None,
            get_part_fut: Box::pin(async move {
                store
                    .get_part(
                        digest,
                        tx,
                        u64::try_from(read_request.read_offset)
                            .err_tip(|| "Could not convert read_offset to u64")?,
                        read_limit,
                    )
                    .await
            }),
        });

        let read_stream_span = error_span!("read_stream");

        Ok(Box::pin(unfold(state, move |state| {
            async {
            let mut state = state?; // If None our stream is done.
            let mut response = ReadResponse::default();
            {
                let consume_fut = state.rx.consume(Some(state.max_bytes_per_stream));
                tokio::pin!(consume_fut);
                loop {
                    tokio::select! {
                        read_result = &mut consume_fut => {
                            match read_result {
                                Ok(bytes) => {
                                    if bytes.is_empty() {
                                        // EOF.
                                        return None;
                                    }
                                    if bytes.len() > state.max_bytes_per_stream {
                                        let err = make_err!(Code::Internal, "Returned store size was larger than read size");
                                        return Some((Err(err.into()), None));
                                    }
                                    response.data = bytes;
                                    trace!(response.data = format!("<redacted len({})>", response.data.len()));
                                    break;
                                }
                                Err(mut e) => {
                                    // We may need to propagate the error from reading the data through first.
                                    // For example, the NotFound error will come through `get_part_fut`, and
                                    // will not be present in `e`, but we need to ensure we pass NotFound error
                                    // code or the client won't know why it failed.
                                    let get_part_result = if let Some(result) = state.maybe_get_part_result {
                                        result
                                    } else {
                                        // This should never be `future::pending()` if maybe_get_part_result is
                                        // not set.
                                        state.get_part_fut.await
                                    };
                                    if let Err(err) = get_part_result {
                                        e = err.merge(e);
                                    }
                                    if e.code == Code::NotFound {
                                        // Trim the error code. Not Found is quite common and we don't want to send a large
                                        // error (debug) message for something that is common. We resize to just the last
                                        // message as it will be the most relevant.
                                        e.messages.truncate(1);
                                    }
                                    error!(response = ?e);
                                    return Some((Err(e.into()), None))
                                }
                            }
                        },
                        result = &mut state.get_part_fut => {
                            state.maybe_get_part_result = Some(result);
                            // It is non-deterministic on which future will finish in what order.
                            // It is also possible that the `state.rx.consume()` call above may not be able to
                            // respond even though the publishing future is done.
                            // Because of this we set the writing future to pending so it never finishes.
                            // The `state.rx.consume()` future will eventually finish and return either the
                            // data or an error.
                            // An EOF will terminate the `state.rx.consume()` future, but we are also protected
                            // because we are dropping the writing future, it will drop the `tx` channel
                            // which will eventually propagate an error to the `state.rx.consume()` future if
                            // the EOF was not sent due to some other error.
                            state.get_part_fut = Box::pin(pending());
                        },
                    }
                }
            }
            Some((Ok(response), Some(state)))
        }.instrument(read_stream_span.clone())
        })))
    }

    // We instrument tracing here as well as below because `stream` has a hash on it
    // that is extracted from the first stream message. If we only implemented it below
    // we would not have the hash available to us.
    #[instrument(
        ret(level = Level::DEBUG),
        level = Level::ERROR,
        skip(self, instance_info),
    )]
    async fn inner_write(
        &self,
        instance_info: &InstanceInfo,
        digest: DigestInfo,
        digest_function: DigestHasherFunc,
        stream: WriteRequestStreamWrapper<impl Stream<Item = Result<WriteRequest, Status>> + Unpin>,
    ) -> Result<Response<WriteResponse>, Error> {
        async fn process_client_stream(
            mut stream: WriteRequestStreamWrapper<
                impl Stream<Item = Result<WriteRequest, Status>> + Unpin,
            >,
            tx: &mut DropCloserWriteHalf,
            outer_bytes_received: &Arc<AtomicU64>,
            eof_sent: &Arc<AtomicBool>,
            expected_size: u64,
        ) -> Result<(), Error> {
            loop {
                let next = tokio::time::timeout(IDLE_CLIENT, stream.next())
                    .await
                    .map_err(|_| idle_writer())?;
                let write_request = match next {
                    // Code path for when client tries to gracefully close the stream.
                    // If this happens it means there's a problem with the data sent,
                    // because we always close the stream from our end before this point
                    // by counting the number of bytes sent from the client. If they send
                    // less than the amount they said they were going to send and then
                    // close the stream, we know there's a problem.
                    None => {
                        return Err(make_input_err!(
                            "Client closed stream before sending all data"
                        ));
                    }
                    // Code path for client stream error. Probably client disconnect.
                    Some(Err(err)) => return Err(err),
                    // Code path for received chunk of data.
                    Some(Ok(write_request)) => write_request,
                };

                if write_request.write_offset < 0 {
                    return Err(make_input_err!(
                        "Invalid negative write offset in write request: {}",
                        write_request.write_offset
                    ));
                }
                let write_offset = write_request.write_offset as u64;

                // If we get duplicate data because a client didn't know where
                // it left off from, then we can simply skip it.
                let data = if write_offset < tx.get_bytes_written() {
                    if (write_offset + write_request.data.len() as u64) < tx.get_bytes_written() {
                        if write_request.finish_write {
                            return Err(make_input_err!(
                                "Resumed stream finished at {} bytes when we already received {} bytes.",
                                write_offset + write_request.data.len() as u64,
                                tx.get_bytes_written()
                            ));
                        }
                        continue;
                    }
                    write_request.data.slice(
                        usize::try_from(tx.get_bytes_written() - write_offset)
                            .unwrap_or(usize::MAX)..,
                    )
                } else {
                    if write_offset != tx.get_bytes_written() {
                        return Err(make_input_err!(
                            "Received out of order data. Got {}, expected {}",
                            write_offset,
                            tx.get_bytes_written()
                        ));
                    }
                    write_request.data
                };

                // Do not process EOF or weird stuff will happen.
                if !data.is_empty() {
                    // We also need to process the possible EOF branch, so we can't early return.
                    if let Err(mut err) = tx.send(data).await {
                        err.code = Code::Internal;
                        return Err(err);
                    }
                    outer_bytes_received.store(tx.get_bytes_written(), Ordering::Release);
                }

                if expected_size < tx.get_bytes_written() {
                    return Err(make_input_err!("Received more bytes than expected"));
                }
                if write_request.finish_write {
                    // Gracefully close our stream.
                    // REAPI requires the completed upload to match its digest:
                    // https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/execution/v2/remote_execution.proto
                    // Validate before EOF, which authorizes the store to commit.
                    UploadSizeInfo::ExactSize(expected_size)
                        .validate_size(tx.get_bytes_written())?;
                    // A resume after the last byte has nothing to send.
                    if !eof_sent.load(Ordering::Acquire) {
                        tx.send_eof()
                            .err_tip(|| "Failed to send EOF in ByteStream::write")?;
                        eof_sent.store(true, Ordering::Release);
                    }
                    return Ok(());
                }
                // Continue.
            }
            // Unreachable.
        }

        let uuid = stream
            .resource_info
            .uuid
            .as_ref()
            .ok_or_else(|| make_input_err!("UUID must be set if writing data"))?;
        let write_offset = stream.first_msg_write_offset().unwrap_or(0);
        let mut active_stream_guard = self.create_or_join_upload_stream(
            uuid,
            instance_info,
            digest,
            digest_function,
            write_offset,
        )?;
        let expected_size = stream.resource_info.expected_size as u64;
        if active_stream_guard
            .stream_state
            .as_ref()
            .is_some_and(|state| state.charge.is_none())
        {
            let charge = self
                .transfers
                .charge_at_most_all(expected_size.min(instance_info.write_charge_cap))
                .await
                .err_tip(|| "In ByteStreamServer::write")?;
            if let Some(state) = active_stream_guard.stream_state.as_mut() {
                state.charge = Some(charge);
            }
        }

        let active_stream = active_stream_guard.stream_state.as_mut().unwrap();
        let eof_sent = active_stream.eof_sent.clone();
        let store_done = AtomicBool::new(false);
        let store_committed = AtomicBool::new(false);
        let result = try_join!(
            process_client_stream(
                stream,
                &mut active_stream.tx,
                &active_stream_guard.bytes_received,
                &eof_sent,
                expected_size
            ),
            async {
                let result = (&mut active_stream.store_update_fut).await;
                store_done.store(true, Ordering::Relaxed);
                store_committed.store(result.is_ok(), Ordering::Relaxed);
                result.map_err(|err| err.append("Error updating inner store"))
            }
        );
        if let Err(err) = result {
            // A store update that already returned cannot be polled again.
            // A commit stays parked as its result, so a resume collects the
            // committed size; anything else is dropped, so a retry starts over.
            if store_done.load(Ordering::Relaxed) {
                if store_committed.load(Ordering::Relaxed) && eof_sent.load(Ordering::Acquire) {
                    active_stream.store_update_fut = Box::pin(core::future::ready(Ok(())));
                } else {
                    active_stream_guard.graceful_finish();
                }
            }
            return Err(err);
        }

        // Close our guard and consider the stream no longer active.
        active_stream_guard.graceful_finish();

        Ok(Response::new(WriteResponse {
            committed_size: expected_size.try_into().unwrap_or(i64::MAX),
        }))
    }

    /// Fast-path write that bypasses channel overhead for stores that support direct Bytes updates.
    /// This buffers all data in memory and calls `update_oneshot` directly.
    async fn inner_write_oneshot(
        &self,
        instance_info: &InstanceInfo,
        digest: DigestInfo,
        digest_function: DigestHasherFunc,
        mut stream: WriteRequestStreamWrapper<
            impl Stream<Item = Result<WriteRequest, Status>> + Unpin,
        >,
    ) -> Result<Response<WriteResponse>, Error> {
        let expected_size = stream.resource_info.expected_size as u64;

        // Pre-allocate buffer for expected size (capped at reasonable limit to prevent DoS)
        let capacity =
            usize::try_from(expected_size.min(64 * 1024 * 1024)).unwrap_or(64 * 1024 * 1024);
        let mut buffer = BytesMut::with_capacity(capacity);
        let mut bytes_received: u64 = 0;

        // Collect all data from client stream
        loop {
            let write_request = match stream.next().await {
                None => {
                    return Err(make_input_err!(
                        "Client closed stream before sending all data"
                    ));
                }
                Some(Err(err)) => return Err(err),
                Some(Ok(write_request)) => write_request,
            };

            if write_request.write_offset < 0 {
                return Err(make_input_err!(
                    "Invalid negative write offset in write request: {}",
                    write_request.write_offset
                ));
            }
            let write_offset = write_request.write_offset as u64;

            // Handle duplicate/resumed data
            let data = if write_offset < bytes_received {
                if (write_offset + write_request.data.len() as u64) < bytes_received {
                    if write_request.finish_write {
                        return Err(make_input_err!(
                            "Resumed stream finished at {} bytes when we already received {} bytes.",
                            write_offset + write_request.data.len() as u64,
                            bytes_received
                        ));
                    }
                    continue;
                }
                write_request
                    .data
                    .slice(usize::try_from(bytes_received - write_offset).unwrap_or(usize::MAX)..)
            } else {
                if write_offset != bytes_received {
                    return Err(make_input_err!(
                        "Received out of order data. Got {}, expected {}",
                        write_offset,
                        bytes_received
                    ));
                }
                write_request.data
            };

            if !data.is_empty() {
                buffer.extend_from_slice(&data);
                bytes_received += data.len() as u64;
            }

            if expected_size < bytes_received {
                return Err(make_input_err!("Received more bytes than expected"));
            }

            if write_request.finish_write {
                break;
            }
        }

        // Direct update without channel overhead
        UploadSizeInfo::ExactSize(expected_size).validate_size(bytes_received)?;
        let store = instance_info.store.clone();
        let store_update_context = make_ctx_for_hash_func(digest_function)?;
        store
            .update_oneshot(digest, buffer.freeze())
            .with_context(store_update_context)
            .await
            .err_tip(|| "Error in update_oneshot")?;

        // Note: bytes_written_total is updated in the caller (bytestream_write) based on result

        Ok(Response::new(WriteResponse {
            committed_size: expected_size.try_into().unwrap_or(i64::MAX),
        }))
    }

    /// Handle a compressed upload: stream compressed wire bytes through the
    /// decoder into the store update stream, validate the decoded size, and
    /// verify the decoded digest.
    async fn inner_write_compressed(
        &self,
        instance: &InstanceInfo,
        digest: DigestInfo,
        digest_function: DigestHasherFunc,
        wire_compressor: compressor::Value,
        stream: WriteRequestStreamWrapper<impl Stream<Item = Result<WriteRequest, Status>> + Unpin>,
    ) -> Result<Response<WriteResponse>, Error> {
        // Register the upload in active_uploads so QueryWriteStatus can report
        // compressed wire-byte progress while decoding. This mirrors what
        // create_or_join_upload_stream does for uncompressed uploads.
        let uuid_str = stream
            .resource_info
            .uuid
            .as_deref()
            .ok_or_else(|| make_input_err!("UUID must be set if writing compressed data"))?;
        let uuid_key = parse_uuid_to_key(uuid_str);
        let _charge = self
            .transfers
            .charge_at_most_all(digest.size_bytes().min(instance.write_charge_cap))
            .await
            .err_tip(|| "In ByteStreamServer::write_compressed")?;
        let (bytes_received, _guard) = instance.track_compressed_upload(uuid_key);

        let (compressed_tx, compressed_rx) = make_buf_channel_pair();
        let (decompressed_tx, decompressed_rx) = make_buf_channel_pair();
        let store = instance.store.clone();
        let store_update_context = make_ctx_for_hash_func(digest_function)?;
        let store_update_fut = async move {
            store
                .update(
                    digest,
                    decompressed_rx,
                    UploadSizeInfo::ExactSize(digest.size_bytes()),
                )
                .await
                .map(|_| ())
                .err_tip(|| "Failed to store decompressed data")
        }
        .with_context(store_update_context);
        // Plain async future: decode progresses at the pace of the client
        // upload and the store write without occupying a blocking-pool thread
        // for the stream's lifetime.
        let decode_fut = crate::wire_compression::stream_decode_compressed_upload(
            compressed_rx,
            wire_compressor,
            digest,
            digest_function,
            decompressed_tx,
        );
        let client_stream_fut =
            process_compressed_client_stream(stream, compressed_tx, &bytes_received);
        let (client_stream_result, decode_result, store_update_result) =
            tokio::join!(client_stream_fut, decode_fut, store_update_fut);

        if let Err(err) = &client_stream_result
            && err.code == Code::InvalidArgument
        {
            return Err(err.clone());
        }
        if let Err(err) = &decode_result
            && err.code == Code::InvalidArgument
        {
            return Err(err.clone());
        }
        let mut upload_error = store_update_result.err();
        if let Err(err) = decode_result {
            upload_error = Some(match upload_error {
                Some(existing) => existing.merge(err),
                None => err,
            });
        }
        if let Err(err) = client_stream_result {
            upload_error = Some(match upload_error {
                Some(existing) => existing.merge(err),
                None => err,
            });
        }
        if let Some(err) = upload_error {
            return Err(err);
        }

        let committed_size = i64::try_from(bytes_received.load(Ordering::Acquire))
            .err_tip(|| "Compressed upload size was not convertible to i64")?;
        Ok(Response::new(WriteResponse { committed_size }))
    }

    /// Read a blob from the store, compress it with the given wire compressor,
    /// and return it as a stream of chunked `ReadResponse`s.
    async fn inner_read_compressed(
        &self,
        instance: &InstanceInfo,
        digest: DigestInfo,
        wire_compressor: compressor::Value,
        read_request: ReadRequest,
    ) -> Result<ReadStream, Error> {
        struct ReaderState {
            max_bytes_per_stream: usize,
            rx: DropCloserReadHalf,
            maybe_get_part_result: Option<Result<(), Error>>,
            maybe_encode_result: Option<Result<(), Error>>,
            get_part_fut: Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>,
            encode_fut: Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>,
        }

        impl ReaderState {
            async fn finish(mut self, mut error: Option<Error>) -> Option<Error> {
                let encode_result = if let Some(result) = self.maybe_encode_result.take() {
                    result
                } else {
                    self.encode_fut.await
                };
                if let Err(err) = encode_result {
                    error = Some(match error {
                        Some(existing) => err.merge(existing),
                        None => err,
                    });
                }

                let get_part_result = if let Some(result) = self.maybe_get_part_result.take() {
                    result
                } else {
                    self.get_part_fut.await
                };
                if let Err(err) = get_part_result {
                    error = Some(match error {
                        Some(existing) => err.merge(existing),
                        None => err,
                    });
                }

                error
            }
        }

        if read_request.read_limit != 0 {
            return Err(make_input_err!(
                "read_limit must be 0 when reading compressed blobs"
            ));
        }
        if read_request.read_offset < 0 {
            return Err(make_input_err!(
                "read_offset must be non-negative when reading compressed blobs"
            ));
        }
        let read_offset = u64::try_from(read_request.read_offset)
            .err_tip(|| "Could not convert read_offset to u64")?;

        let (raw_tx, raw_rx) = make_buf_channel_pair();
        let (compressed_tx, compressed_rx) = make_buf_channel_pair();

        let store = instance.store.clone();
        let get_part_fut = Box::pin(async move {
            store
                .get_part(digest, raw_tx, read_offset, None)
                .await
                .err_tip(|| "Failed to read blob for wire compression")
        });
        // The encode runs as a plain async future: it must not occupy a
        // blocking-pool thread for the stream's lifetime, because it only
        // progresses at the client's drain rate. Dropping the returned
        // stream drops this future, which tears the encode down exactly
        // like the previous task-abort-on-drop did.
        let encode_fut = Box::pin(crate::wire_compression::stream_encode_compressed_download(
            raw_rx,
            wire_compressor,
            crate::wire_compression::ZSTD_COMPRESSION_LEVEL,
            compressed_tx,
        ));

        let state = Some(ReaderState {
            max_bytes_per_stream: instance.max_bytes_per_stream,
            rx: compressed_rx,
            maybe_get_part_result: None,
            maybe_encode_result: None,
            get_part_fut,
            encode_fut,
        });

        Ok(Box::pin(unfold(state, move |state| async {
            enum ReadStep {
                Response(ReadResponse),
                Finish(Option<Error>),
            }

            let mut state = state?;
            let step = {
                let mut response = ReadResponse::default();
                let consume_fut = state.rx.consume(Some(state.max_bytes_per_stream));
                tokio::pin!(consume_fut);
                loop {
                    tokio::select! {
                        read_result = &mut consume_fut => {
                            match read_result {
                                Ok(bytes) => {
                                    if bytes.is_empty() {
                                        break ReadStep::Finish(None);
                                    }
                                    if bytes.len() > state.max_bytes_per_stream {
                                        let err = make_err!(Code::Internal, "Returned compressed size was larger than read size");
                                        break ReadStep::Finish(Some(err));
                                    }
                                    response.data = bytes;
                                    trace!(
                                        response.data = format!("<redacted len({})>", response.data.len())
                                    );
                                    break ReadStep::Response(response);
                                }
                                Err(e) => {
                                    break ReadStep::Finish(Some(e));
                                }
                            }
                        }
                        get_part_result = &mut state.get_part_fut, if state.maybe_get_part_result.is_none() => {
                            state.maybe_get_part_result = Some(get_part_result);
                        }
                        encode_result = &mut state.encode_fut, if state.maybe_encode_result.is_none() => {
                            state.maybe_encode_result = Some(encode_result);
                        }
                    }
                }
            };

            match step {
                ReadStep::Response(response) => Some((Ok(response), Some(state))),
                ReadStep::Finish(error) => {
                    state.finish(error).await.map(|mut err| {
                        if err.code == Code::NotFound {
                            // Trim common NotFound details to match the identity read path.
                            err.messages.truncate(1);
                        }
                        error!(response = ?err);
                        (Err(err.into()), None)
                    })
                }
            }
        })))
    }

    async fn inner_query_write_status(
        &self,
        query_request: &QueryWriteStatusRequest,
    ) -> Result<Response<QueryWriteStatusResponse>, Error> {
        let mut resource_info = ResourceInfo::new(&query_request.resource_name, true)?;

        let instance = self
            .instance_infos
            .get(resource_info.instance_name.as_ref())
            .ok_or_else(|| {
                make_input_err!(
                    "'instance_name' not configured for '{}'",
                    resource_info.instance_name
                )
            })?;
        let store_clone = instance.store.clone();

        let digest = DigestInfo::try_new(resource_info.hash.as_ref(), resource_info.expected_size)?;

        // If we are a GrpcStore we shortcut here, as this is a special store.
        if let Some(grpc_store) = store_clone.downcast_ref::<GrpcStore>(Some(digest.into())) {
            return grpc_store
                .query_write_status(Request::new(query_request.clone()))
                .await;
        }

        let uuid_str = resource_info
            .uuid
            .take()
            .ok_or_else(|| make_input_err!("UUID must be set if querying write status"))?;
        let uuid_key = parse_uuid_to_key(&uuid_str);

        // Complete is the store's answer, whoever wrote the blob and through
        // whichever instance: an upload that committed while parked, or one
        // another client finished, is done.
        let stored = store_clone.has(digest).await;
        if let Ok(Some(size)) = stored.as_ref().map(|size| blob_presence(&digest, *size)) {
            return Ok(Response::new(QueryWriteStatusResponse {
                committed_size: size.try_into().unwrap_or(i64::MAX),
                complete: true,
            }));
        }
        // Otherwise a resume can continue only from the bytes this instance
        // holds for the upload. Anywhere else, or once the stream is gone,
        // that is nothing, and the client restarts the blob.
        let received = instance
            .active_uploads
            .lock()
            .get(&uuid_key)
            .map(|(received_bytes, _)| received_bytes.load(Ordering::Acquire));
        let received = match (stored, received) {
            (Ok(_), Some(received)) => received,
            (Err(err), Some(received)) => {
                warn!(
                    ?err,
                    uuid = format!("{uuid_key:032x}"),
                    "QueryWriteStatus could not ask the store; answering from this instance's stream"
                );
                received
            }
            (Ok(_), None) => 0,
            // With no stream here the store's answer is the only one, so a
            // failed check is the client's to retry.
            (Err(err), None) => {
                return Err(err.append("Failed to call .has() on store"));
            }
        };
        Ok(Response::new(QueryWriteStatusResponse {
            committed_size: received.try_into().unwrap_or(i64::MAX),
            complete: false,
        }))
    }
}

#[tonic::async_trait]
impl ByteStream for ByteStreamServer {
    type ReadStream = ReadStream;

    #[instrument(
        err,
        level = Level::ERROR,
        skip_all,
        fields(request = ?grpc_request.get_ref())
    )]
    async fn read(
        &self,
        grpc_request: Request<ReadRequest>,
    ) -> Result<Response<Self::ReadStream>, Status> {
        let start_time = Instant::now();

        let read_request = grpc_request.into_inner();
        let resource_name = read_request.resource_name.clone();
        let resource_info = ResourceInfo::new(&resource_name, false)?;
        let instance_name = resource_info.instance_name.as_ref();
        let expected_size = resource_info.expected_size as u64;
        let instance = self.instance_infos.get(instance_name).ok_or_else(|| {
            make_input_err!("'instance_name' not configured for '{instance_name}'")
        })?;

        trace!(
            resource_name,
            instance_name, expected_size, "Starting bytestream request"
        );

        // Track read request
        instance
            .metrics
            .read_requests_total
            .fetch_add(1, Ordering::Relaxed);

        let store = instance.store.clone();

        let digest = DigestInfo::try_new(resource_info.hash.as_ref(), resource_info.expected_size)?;

        // If we are a GrpcStore we shortcut here, as this is a special store.
        if let Some(grpc_store) = store.downcast_ref::<GrpcStore>(Some(digest.into())) {
            let stream = Box::pin(grpc_store.read(Request::new(read_request)).await?);
            return Ok(Response::new(stream));
        }

        let digest_function = resource_info.digest_function.as_deref().map_or_else(
            || Ok(default_digest_hasher_func()),
            DigestHasherFunc::try_from,
        )?;

        // Determine if the client requested wire-compressed data via compressed-blobs URI.
        let wire_compressor = crate::wire_compression::resolve_wire_compressor(
            resource_info.compressor.as_deref(),
            instance.remote_cache_compression_enabled,
        )?;

        let charge = self
            .transfers
            .charge_at_most_all(read_charge(expected_size))
            .await
            .err_tip(|| "In ByteStreamServer::read")?;
        let resp = if wire_compressor == compressor::Value::Identity {
            // Uncompressed path — use the existing streaming read.
            self.inner_read(instance, digest, read_request)
                .instrument(error_span!("bytestream_read"))
                .with_context(
                    make_ctx_for_hash_func(digest_function)
                        .err_tip(|| "In BytestreamServer::read")?,
                )
                .await
                .err_tip(|| "In ByteStreamServer::read")
                .map(|stream| -> Response<Self::ReadStream> {
                    Response::new(Box::pin(IdleBoundedRead::new(Box::pin(stream), charge)))
                })
        } else {
            // Compressed path — stream the requested raw range through zstd.
            self.inner_read_compressed(instance, digest, wire_compressor, read_request)
                .instrument(error_span!("bytestream_read_compressed"))
                .with_context(
                    make_ctx_for_hash_func(digest_function)
                        .err_tip(|| "In BytestreamServer::read_compressed")?,
                )
                .await
                .err_tip(|| "In ByteStreamServer::read_compressed")
                .map(|stream| -> Response<Self::ReadStream> {
                    Response::new(Box::pin(IdleBoundedRead::new(Box::pin(stream), charge)))
                })
        };

        // Track metrics based on result
        let elapsed = start_time.elapsed();
        #[allow(clippy::cast_possible_truncation)]
        let elapsed_ns = elapsed.as_nanos() as u64;
        instance
            .metrics
            .read_duration_ns
            .fetch_add(elapsed_ns, Ordering::Relaxed);

        trace!(
            ?elapsed,
            resource_name, instance_name, expected_size, "Completed bytestream request"
        );

        match &resp {
            Ok(_) => {
                instance
                    .metrics
                    .read_requests_success
                    .fetch_add(1, Ordering::Relaxed);
                instance
                    .metrics
                    .bytes_read_total
                    .fetch_add(expected_size, Ordering::Relaxed);
                debug!(return = "Ok(<stream>)");
            }
            Err(_) => {
                instance
                    .metrics
                    .read_requests_failure
                    .fetch_add(1, Ordering::Relaxed);
            }
        }

        resp.map_err(Into::into)
    }

    #[instrument(
        err,
        level = Level::ERROR,
        skip_all,
        fields(request = ?grpc_request.get_ref())
    )]
    async fn write(
        &self,
        grpc_request: Request<Streaming<WriteRequest>>,
    ) -> Result<Response<WriteResponse>, Status> {
        let start_time = Instant::now();

        let request = grpc_request.into_inner();
        let stream = WriteRequestStreamWrapper::from(request)
            .await
            .err_tip(|| "Could not unwrap first stream message")
            .map_err(Into::<Status>::into)?;

        let instance_name = stream.resource_info.instance_name.as_ref();
        let expected_size = stream.resource_info.expected_size as u64;
        let instance = self.instance_infos.get(instance_name).ok_or_else(|| {
            make_input_err!("'instance_name' not configured for '{instance_name}'")
        })?;

        // Track write request
        instance
            .metrics
            .write_requests_total
            .fetch_add(1, Ordering::Relaxed);

        let store = instance.store.clone();

        let digest = DigestInfo::try_new(
            &stream.resource_info.hash,
            stream.resource_info.expected_size,
        )
        .err_tip(|| "Invalid digest input in ByteStream::write")?;

        // If we are a GrpcStore we shortcut here, as this is a special store.
        if let Some(grpc_store) = store.downcast_ref::<GrpcStore>(Some(digest.into())) {
            let resp = grpc_store.write(stream).await.map_err(Into::into);
            return resp;
        }

        let default_digest_function = default_digest_hasher_func();
        let digest_function = match stream.resource_info.digest_function.as_deref() {
            Some(value) => {
                let digest_function = DigestHasherFunc::try_from(value)?;
                if digest_function != default_digest_function
                    && self
                        .reported_digest_function_mismatches
                        .lock()
                        .insert((digest_function, default_digest_function))
                {
                    warn!(
                        client_digest_function = %digest_function,
                        server_default_digest_function = %default_digest_function,
                        "ByteStream client declared a digest function that differs from the server default; the client-declared function will be used for this upload, but clients using different digest functions generate different cache keys and will not share cache hits; configure global.default_digest_hash_function and all clients to use the same digest function"
                    );
                }
                digest_function
            }
            None => default_digest_function,
        };

        // Determine if the client is sending wire-compressed data via compressed-blobs URI.
        let wire_compressor = crate::wire_compression::resolve_wire_compressor(
            stream.resource_info.compressor.as_deref(),
            instance.remote_cache_compression_enabled,
        )?;

        // A resume that reaches an instance holding no state for its UUID —
        // several instances behind a load balancer without session affinity
        // route each request independently — would otherwise fail the upload
        // with a non-retryable "out of order data" error, because the fresh
        // stream expects offset 0. Answer it so the client can finish: done
        // when the blob already exists, or retryable so the client re-queries
        // the write status (an instance holding the upload answers with its
        // offset, any other answers 0) and resumes or restarts from there.
        if instance.recover_unknown_uuid_resumes
            && wire_compressor == compressor::Value::Identity
            && stream.first_msg_write_offset().unwrap_or(0) > 0
            && let Some(resource_uuid) = stream.resource_info.uuid.as_deref()
            && !instance
                .active_uploads
                .lock()
                .contains_key(&parse_uuid_to_key(resource_uuid))
        {
            if blob_presence(
                &digest,
                store
                    .has(digest)
                    .await
                    .err_tip(|| "Checking blob existence for an unknown-UUID resume")?,
            )
            .is_some()
            {
                instance
                    .metrics
                    .unknown_uuid_resumes_completed
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(Response::new(WriteResponse {
                    committed_size: expected_size.try_into().unwrap_or(i64::MAX),
                }));
            }
            instance
                .metrics
                .unknown_uuid_resumes_restarted
                .fetch_add(1, Ordering::Relaxed);
            return Err(make_err!(
                Code::Unavailable,
                "No upload state for {resource_uuid} on this instance; query the write status and resume from the reported offset"
            )
            .into());
        }

        // For compressed uploads, stream compressed wire bytes through the
        // decoder and store the resulting raw bytes.
        if wire_compressor != compressor::Value::Identity {
            let result = self
                .inner_write_compressed(instance, digest, digest_function, wire_compressor, stream)
                .instrument(error_span!("bytestream_write_compressed"))
                .await
                .err_tip(|| "In ByteStreamServer::write_compressed");

            // Track metrics based on result
            #[allow(clippy::cast_possible_truncation)]
            let elapsed_ns = start_time.elapsed().as_nanos() as u64;
            instance
                .metrics
                .write_duration_ns
                .fetch_add(elapsed_ns, Ordering::Relaxed);

            match &result {
                Ok(_) => {
                    instance
                        .metrics
                        .write_requests_success
                        .fetch_add(1, Ordering::Relaxed);
                    instance
                        .metrics
                        .bytes_written_total
                        .fetch_add(expected_size, Ordering::Relaxed);
                }
                Err(_) => {
                    instance
                        .metrics
                        .write_requests_failure
                        .fetch_add(1, Ordering::Relaxed);
                }
            }

            return result.map_err(Into::into);
        }

        // Check if store supports direct oneshot updates (bypasses channel overhead).
        // Use fast-path only when:
        // 1. Store supports oneshot optimization
        // 2. UUID is provided
        // 3. Size is under 64MB (memory safety)
        // 4. This is a NEW upload (UUID not already in active_uploads)
        // 5. The first message has finish_write=true (single-shot upload)
        //
        // The oneshot path cannot be used for multi-message streams because:
        // - QueryWriteStatus won't work (no progress tracking)
        // - Resumed streams won't work (no partial progress)
        let use_oneshot = if store.optimized_for(StoreOptimizations::SubscribesToUpdateOneshot)
            && expected_size <= 64 * 1024 * 1024
            && let Some(ref resource_uuid) = stream.resource_info.uuid
        {
            // Check if first message completes the upload (single-shot)
            let is_single_shot = stream.is_first_msg_complete();

            if is_single_shot {
                let uuid_key = parse_uuid_to_key(resource_uuid);
                // Only use oneshot if this UUID is not already being tracked
                !instance.active_uploads.lock().contains_key(&uuid_key)
            } else {
                false
            }
        } else {
            false
        };

        let result = if use_oneshot {
            self.inner_write_oneshot(instance, digest, digest_function, stream)
                .instrument(error_span!("bytestream_write_oneshot"))
                .await
                .err_tip(|| "In ByteStreamServer::write (oneshot)")
        } else {
            self.inner_write(instance, digest, digest_function, stream)
                .instrument(error_span!("bytestream_write"))
                .await
                .err_tip(|| "In ByteStreamServer::write")
        };

        // Track metrics based on result
        #[allow(clippy::cast_possible_truncation)]
        let elapsed_ns = start_time.elapsed().as_nanos() as u64;
        instance
            .metrics
            .write_duration_ns
            .fetch_add(elapsed_ns, Ordering::Relaxed);

        match &result {
            Ok(_) => {
                instance
                    .metrics
                    .write_requests_success
                    .fetch_add(1, Ordering::Relaxed);
                instance
                    .metrics
                    .bytes_written_total
                    .fetch_add(expected_size, Ordering::Relaxed);
            }
            Err(_) => {
                instance
                    .metrics
                    .write_requests_failure
                    .fetch_add(1, Ordering::Relaxed);
            }
        }

        result.map_err(Into::into)
    }

    #[instrument(
        err,
        ret(level = Level::INFO),
        level = Level::ERROR,
        skip_all,
        fields(request = ?grpc_request.get_ref())
    )]
    async fn query_write_status(
        &self,
        grpc_request: Request<QueryWriteStatusRequest>,
    ) -> Result<Response<QueryWriteStatusResponse>, Status> {
        let request = grpc_request.into_inner();

        // Track query_write_status request - we need to parse the resource name to get the instance
        if let Ok(resource_info) = ResourceInfo::new(&request.resource_name, true)
            && let Some(instance) = self
                .instance_infos
                .get(resource_info.instance_name.as_ref())
        {
            instance
                .metrics
                .query_write_status_total
                .fetch_add(1, Ordering::Relaxed);
        }

        self.inner_query_write_status(&request)
            .await
            .err_tip(|| "Failed on query_write_status() command")
            .map_err(Into::into)
    }
}
