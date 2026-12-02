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

//! A bounded queue of telemetry records in memory, drained into segment
//! files on an object store.
//!
//! The producer side never waits: [`TelemetrySpool::try_push`] takes the
//! record's bytes from one byte budget shared by every producer, or says
//! there was no room, or, once the sealer has stopped at shutdown, that
//! nothing will store the record. The caller reports a record dropped for
//! room with [`TelemetrySpool::truncated`], and the loss is written into the
//! next segment as a `Truncated` record, so a reader can tell a build with
//! missing events from a complete one. A record refused at shutdown has no
//! marker, so the caller must not acknowledge it as stored.
//!
//! Invariants kept here:
//! - Nothing a producer calls touches the store, the network or a blocking
//!   lock that is held across an await.
//! - A record's bytes stay charged to the budget until the segment holding
//!   it is stored or given up, so the budget bounds queued records, the open
//!   segment and every sealed segment not yet stored, whatever the store
//!   does.
//! - Records pushed in order by one producer are written in that order.
//! - A segment key is written with one content: a retry sends the same bytes.
//!
//! Nothing is kept across a restart. On shutdown the sealer seals and writes
//! what is held, and keeps the process alive while it does by holding its
//! shutdown guard one priority below the binary's. That flush has one time
//! limit; what a slow or failing store has not taken by then is given up and
//! counted. What is given up, and what a killed process held, is lost without
//! a `Truncated` record: a reader sees a gap in a stream's sequence numbers.
//!
//! Cost: a push is one semaphore operation, one encode and one channel send,
//! independent of how many records are held. Sealing is linear in the
//! segment's bytes, once per segment, on the blocking pool.

use core::time::Duration;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use nativelink_error::{Code, Error, make_err};
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    SegmentRecord, Truncated, segment_record,
};
use parking_lot::Mutex;
use prost::Message;
use rand::RngCore;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{error, info, warn};

use crate::metrics::{
    record_pointer_dropped, record_segment, record_spool_held, record_spool_lost,
    record_spool_refused, record_spool_truncated,
};
use crate::shutdown_guard::{Priority, ShutdownGuard};
use crate::spawn_blocking;
use crate::store_trait::{Store, StoreLike};
use crate::telemetry_segment::{SegmentInfo, encode_segment};

/// Charged for each record on top of its bytes: its slot in the queue. It
/// also bounds how many records the budget admits, however small they are.
const RECORD_OVERHEAD: usize = 64;
/// Records taken from the queue per wake of the sealer.
const BATCH: usize = 1024;
/// One attempt to write a segment. A segment is at most a few megabytes
/// after compression; a store that needs longer than this for one is down.
const WRITE_TIMEOUT: Duration = Duration::from_mins(1);
/// From this many failed writes of one segment on, each further failure is
/// logged as an error with the store's own: by then it has outlasted a
/// blip, and the usual cause is one that does not pass by itself, such as
/// a missing permission or a bucket that is not there.
const ERROR_AFTER_FAILURES: u32 = 5;
/// One attempt to announce a segment.
const POINTER_TIMEOUT: Duration = Duration::from_secs(5);
/// The whole flush at shutdown, from its start to the guard's release. A
/// Kubernetes pod has 30 s by default between SIGTERM and SIGKILL; this
/// leaves a third of that for the services that stop first and for the
/// process to exit, so what could not be written in time is given up and
/// counted here instead of being cut off by the kill.
const SHUTDOWN_FLUSH_LIMIT: Duration = Duration::from_secs(20);
/// The wait after the first failed attempt; it doubles with each further
/// failure, up to the second value.
const FIRST_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
/// Streams whose dropped events are remembered one by one between two
/// segments. The drops of a stream past this are summed into one `Truncated`
/// record that names no stream; a reader then knows events were lost and
/// finds whose by the gap. One entry is about 300 bytes at the longest ids,
/// so the map stays under 1.5 MiB.
const MAX_TRUNCATED_STREAMS: usize = 4096;
/// Build and invocation ids are client input. Longer ones are not kept as
/// map keys; their drops go into the same sum.
const MAX_TRACKED_ID_LEN: usize = 128;
/// Pointers waiting to be announced, about 200 bytes each. Past this the
/// newest is not announced; a reader finds its segment by listing.
const MAX_PENDING_POINTERS: usize = 1024;
/// A Kubernetes pod name is at most this long.
const MAX_POD_LEN: usize = 253;

/// The sizes of a spool. Constants in production; a test passes small ones.
#[derive(Debug, Clone, Copy)]
pub struct SpoolLimits {
    /// The byte budget shared by every producer.
    pub spool_bytes: usize,
    /// A segment is sealed once it holds this many bytes of records. A
    /// single larger record is a segment of its own.
    pub segment_bytes: usize,
    /// A segment is sealed this long after its first record.
    pub seal_age: Duration,
}

impl SpoolLimits {
    /// For a process that spools no build events, only the scheduler's
    /// origin events: a few seconds of them at the busiest scheduler, in a
    /// process on the build path.
    #[must_use]
    pub fn without_build_events() -> Self {
        Self {
            spool_bytes: 8 * 1024 * 1024,
            segment_bytes: 1024 * 1024,
            ..Self::default()
        }
    }
}

impl Default for SpoolLimits {
    /// 64 MiB is eight full segments: at 10,000 events a second of about
    /// 600 bytes that is some ten seconds of a store that takes nothing
    /// before the first event is dropped. Two seconds is the delay a reader
    /// accepts for a live view.
    fn default() -> Self {
        Self {
            spool_bytes: 64 * 1024 * 1024,
            segment_bytes: 8 * 1024 * 1024,
            seal_age: Duration::from_secs(2),
        }
    }
}

/// Says that a segment is in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentPointer {
    /// The segment's key in the segment store.
    pub key: String,
    /// The size of the stored file.
    pub bytes: u64,
    pub records: u64,
    /// Receive time of the first and the last record, Unix milliseconds.
    pub first_ms: u64,
    pub last_ms: u64,
}

/// Where stored segments are announced, so a reader does not have to list
/// the store to find them. Losing an announcement loses no data.
#[async_trait]
pub trait SegmentPointers: Send + Sync + 'static {
    async fn announce(&self, pointer: &SegmentPointer) -> Result<(), Error>;
}

/// Why [`TelemetrySpool::try_push`] did not take a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// No room: the record's encoded size, for [`TelemetrySpool::truncated`].
    Full(u64),
    /// The sealer has stopped taking records, at shutdown. Nothing will
    /// store this one and no marker can say it was dropped, so it must not
    /// be acknowledged as stored.
    Closed,
}

#[derive(Debug)]
enum Spooled {
    Record {
        encoded: Bytes,
        received_unix_nanos: u64,
        charged: u32,
        permit: OwnedSemaphorePermit,
    },
    /// The first dropped event since the last seal: seal within the seal
    /// age even if no record arrives.
    Truncations,
}

type TruncationKey = (String, String, bool);

/// Dropped events since the last seal.
#[derive(Debug, Default)]
struct Truncations {
    /// One marker per stream, for up to `MAX_TRUNCATED_STREAMS` of them.
    streams: HashMap<TruncationKey, Truncated>,
    /// The drops of every stream that is not listed, summed into one marker
    /// that names none, so that a reader still learns events were lost.
    unlisted_events: u64,
    unlisted_bytes: u64,
}

impl Truncations {
    fn is_empty(&self) -> bool {
        self.streams.is_empty() && self.unlisted_events == 0
    }
}

#[derive(Debug)]
struct Shared {
    budget: Arc<Semaphore>,
    spool_bytes: usize,
    /// Dropped events since the last seal, one entry per stream. Taken in
    /// the drop arm of a producer and at each seal, never across an await.
    truncated: Mutex<Truncations>,
}

/// The producer side. Cheap to clone; every clone shares the one budget.
#[derive(Debug, Clone)]
pub struct TelemetrySpool {
    shared: Arc<Shared>,
    tx: mpsc::UnboundedSender<Spooled>,
}

fn unix_nanos_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        })
}

impl TelemetrySpool {
    /// Makes a spool and the [`Sealer`] that drains it into `store`. Nothing
    /// is written until the sealer runs.
    pub fn new(
        store: Store,
        pointers: Option<Arc<dyn SegmentPointers>>,
        pod: &str,
        limits: SpoolLimits,
    ) -> (Self, Sealer) {
        let shared = Arc::new(Shared {
            budget: Arc::new(Semaphore::new(limits.spool_bytes)),
            spool_bytes: limits.spool_bytes,
            truncated: Mutex::new(Truncations::default()),
        });
        // Unbounded in count, bounded in fact: every message but the wake
        // holds permits of the budget.
        let (tx, rx) = mpsc::unbounded_channel();
        let mut pod: String = pod
            .chars()
            .take(MAX_POD_LEN)
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        if pod.is_empty() {
            pod.push_str("unknown");
        }
        let sealer = Sealer {
            rx,
            shared: shared.clone(),
            store,
            pointers,
            limits,
            pod,
            boot_id: rand::rng().next_u64(),
            next_number: 0,
            open: Open::default(),
        };
        (Self { shared, tx }, sealer)
    }

    /// Queues a record without waiting. For a record there was no room for,
    /// the caller says what it was with [`Self::truncated`].
    pub fn try_push(&self, body: segment_record::Body) -> Result<(), Refused> {
        let record = SegmentRecord {
            body: Some(body),
            received_unix_nanos: unix_nanos_now(),
        };
        let len = record.encoded_len();
        // Once stopped, a record is refused as closed whether or not there
        // was room: a marker for it would never be sealed.
        let dropped = || {
            if self.tx.is_closed() {
                record_spool_refused();
                Err(Refused::Closed)
            } else {
                Err(Refused::Full(u64::try_from(len).unwrap_or(u64::MAX)))
            }
        };
        let Ok(charged) = u32::try_from(len.saturating_add(RECORD_OVERHEAD)) else {
            return dropped();
        };
        // More than the whole budget fails here too, at once.
        let Ok(permit) = self.shared.budget.clone().try_acquire_many_owned(charged) else {
            return dropped();
        };
        let mut encoded = BytesMut::with_capacity(len + prost::length_delimiter_len(len));
        if record.encode_length_delimited(&mut encoded).is_err() {
            return dropped();
        }
        let spooled = Spooled::Record {
            encoded: encoded.freeze(),
            received_unix_nanos: record.received_unix_nanos,
            charged,
            permit,
        };
        // Fails once the sealer has stopped taking records, at shutdown.
        if self.tx.send(spooled).is_err() {
            record_spool_refused();
            return Err(Refused::Closed);
        }
        record_spool_held(i64::from(charged), 1);
        Ok(())
    }

    /// Notes one build event that was acknowledged and not kept.
    pub fn truncated(
        &self,
        build_id: &str,
        invocation_id: &str,
        lifecycle: bool,
        sequence: i64,
        bytes: u64,
    ) {
        record_spool_truncated(1, bytes);
        // Ids are client input: one too long to keep is not a map key.
        let listable =
            build_id.len() <= MAX_TRACKED_ID_LEN && invocation_id.len() <= MAX_TRACKED_ID_LEN;
        let first_since_seal = {
            let mut truncated = self.shared.truncated.lock();
            let first_since_seal = truncated.is_empty();
            let streams = truncated.streams.len();
            let listed = listable
                && match truncated.streams.entry((
                    build_id.to_string(),
                    invocation_id.to_string(),
                    lifecycle,
                )) {
                    Entry::Occupied(mut entry) => {
                        let entry = entry.get_mut();
                        entry.first_sequence = entry.first_sequence.min(sequence);
                        entry.last_sequence = entry.last_sequence.max(sequence);
                        entry.events += 1;
                        entry.bytes = entry.bytes.saturating_add(bytes);
                        true
                    }
                    Entry::Vacant(entry) if streams < MAX_TRUNCATED_STREAMS => {
                        entry.insert(Truncated {
                            invocation_id: invocation_id.to_string(),
                            first_sequence: sequence,
                            last_sequence: sequence,
                            events: 1,
                            bytes,
                            build_id: build_id.to_string(),
                            lifecycle,
                            overflow: false,
                        });
                        true
                    }
                    Entry::Vacant(_) => false,
                };
            if !listed {
                truncated.unlisted_events += 1;
                truncated.unlisted_bytes = truncated.unlisted_bytes.saturating_add(bytes);
            }
            first_since_seal
        };
        if first_since_seal {
            warn!(
                held_bytes = self.held_bytes(),
                "The telemetry spool is full; build events are acknowledged, dropped and marked truncated"
            );
            drop(self.tx.send(Spooled::Truncations));
        }
    }

    /// Bytes charged to the budget now.
    pub fn held_bytes(&self) -> usize {
        self.shared
            .spool_bytes
            .saturating_sub(self.shared.budget.available_permits())
    }
}

/// Shutdown as the three loops see it: unset while running, then the time
/// the flush has to be over by.
#[derive(Debug, Clone)]
struct Stop(watch::Receiver<Option<Instant>>);

impl Stop {
    fn flush_by(&self) -> Option<Instant> {
        *self.0.borrow()
    }

    /// Resolves once shutdown has begun, with the flush's deadline.
    async fn begun(&mut self) -> Instant {
        loop {
            if let Some(flush_by) = self.flush_by() {
                return flush_by;
            }
            // The sender outlives the loops; without it nothing will stop.
            if self.0.changed().await.is_err() {
                return core::future::pending().await;
            }
        }
    }

    /// Resolves once the flush has run out of time.
    async fn out_of_time(&mut self) {
        let flush_by = self.begun().await;
        sleep_until(flush_by).await;
    }
}

/// The segment being filled.
#[derive(Debug, Default)]
struct Open {
    records: BytesMut,
    count: u64,
    /// Records that hold permits; markers do not.
    charged_records: i64,
    charged_bytes: i64,
    first_received_unix_nanos: u64,
    last_received_unix_nanos: u64,
    permit: Option<OwnedSemaphorePermit>,
    seal_at: Option<Instant>,
}

impl Open {
    fn add(&mut self, encoded: &[u8], received_unix_nanos: u64) {
        if self.count == 0 {
            self.first_received_unix_nanos = received_unix_nanos;
        }
        self.last_received_unix_nanos = received_unix_nanos;
        self.records.extend_from_slice(encoded);
        self.count += 1;
    }
}

/// A segment built and waiting for the store. Dropping it returns its
/// records' bytes to the budget.
#[derive(Debug)]
struct Sealed {
    info: SegmentInfo,
    file: Bytes,
    charged_records: i64,
    charged_bytes: i64,
    _permit: Option<OwnedSemaphorePermit>,
}

impl Sealed {
    /// Counts this segment as given up, with the events it held: a count of
    /// segments alone does not say how much a reader is missing.
    fn count_lost(&self) {
        record_segment("lost");
        record_spool_lost(
            u64::try_from(self.charged_records).unwrap_or(0),
            u64::try_from(self.charged_bytes).unwrap_or(0),
        );
    }
}

impl Drop for Sealed {
    fn drop(&mut self) {
        record_spool_held(-self.charged_bytes, -self.charged_records);
    }
}

/// The consumer side: seals what the spool holds into segments and writes
/// them. One per spool.
#[derive(Debug)]
pub struct Sealer {
    rx: mpsc::UnboundedReceiver<Spooled>,
    shared: Arc<Shared>,
    store: Store,
    pointers: Option<Arc<dyn SegmentPointers>>,
    limits: SpoolLimits,
    pod: String,
    boot_id: u64,
    next_number: u64,
    open: Open,
}

impl core::fmt::Debug for dyn SegmentPointers {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SegmentPointers")
    }
}

fn backoff(failures: u32) -> Duration {
    FIRST_BACKOFF
        .saturating_mul(
            1u32.checked_shl(failures.saturating_sub(1))
                .unwrap_or(u32::MAX),
        )
        .min(MAX_BACKOFF)
}

impl Sealer {
    /// Runs until every [`TelemetrySpool`] handle is gone, or until shutdown:
    /// then it writes what it holds, within one time limit, once the
    /// services that produce records have finished, and holds its shutdown
    /// guard until that is done.
    pub fn run(
        self,
        shutdown_tx: &broadcast::Sender<ShutdownGuard>,
    ) -> impl Future<Output = ()> + Send + use<> {
        // Subscribed here and not at the first poll, so a shutdown announced
        // in between is not missed.
        self.run_until(shutdown_tx.subscribe())
    }

    async fn run_until(self, mut shutdown_rx: broadcast::Receiver<ShutdownGuard>) {
        let (stop_tx, stop_rx) = watch::channel(None);
        let stop = Stop(stop_rx);
        // Sealed segments not yet stored. With the open one, they can hold
        // the whole budget; the sealer waits here when the store is behind.
        let waiting = (self.limits.spool_bytes / self.limits.segment_bytes.max(1)).max(1);
        let (sealed_tx, sealed_rx) = mpsc::channel(waiting);
        let (pointer_tx, pointer_rx) = mpsc::channel(MAX_PENDING_POINTERS);
        let store = self.store.clone();
        let pointers = self.pointers.clone();
        info!(
            pod = %self.pod,
            boot_id = %format_args!("{:016x}", self.boot_id),
            spool_bytes = self.limits.spool_bytes,
            segment_bytes = self.limits.segment_bytes,
            seal_age_ms = self.limits.seal_age.as_millis(),
            "Telemetry spool started"
        );
        let work = async {
            tokio::join!(
                self.seal_loop(sealed_tx, stop.clone()),
                upload_loop(
                    store,
                    sealed_rx,
                    pointers.is_some().then_some(pointer_tx),
                    stop.clone()
                ),
                announce_loop(pointers, pointer_rx, stop),
            );
        };
        tokio::pin!(work);
        let shutdown = async {
            // A closed channel means no shutdown will be announced.
            let Ok(mut guard) = shutdown_rx.recv().await else {
                return core::future::pending().await;
            };
            // One step above the services that produce records, and one
            // below the binary, which exits the process as soon as nothing
            // below it holds a guard: held at this priority through the
            // flush, the guard is what keeps the process alive for it.
            guard.wait_for(Priority::P1).await;
            guard
        };
        let guard = tokio::select! {
            () = &mut work => return,
            guard = shutdown => guard,
        };
        info!(
            limit_s = SHUTDOWN_FLUSH_LIMIT.as_secs(),
            "Telemetry spool is writing what it holds before shutdown; records pushed from now on are refused"
        );
        let flush_by = Instant::now() + SHUTDOWN_FLUSH_LIMIT;
        stop_tx.send_modify(|stop| *stop = Some(flush_by));
        // Every wait in the three loops ends at `flush_by`, so this does too.
        work.await;
        drop(guard);
    }

    async fn seal_loop(mut self, sealed_tx: mpsc::Sender<Sealed>, mut stop: Stop) {
        let mut batch = Vec::with_capacity(BATCH);
        loop {
            let seal_at = self.open.seal_at;
            tokio::select! {
                biased;
                _ = stop.begun() => break,
                () = sleep_until(seal_at.unwrap_or_else(Instant::now)), if seal_at.is_some() => {
                    self.seal(&sealed_tx, &stop).await;
                }
                received = self.rx.recv_many(&mut batch, BATCH) => {
                    if received == 0 {
                        break;
                    }
                    for spooled in batch.drain(..) {
                        self.append(spooled, &sealed_tx, &stop).await;
                    }
                }
            }
        }
        // Closed before the last of it is taken: a producer that pushes from
        // here on is refused and counts the drop, instead of handing over a
        // record that nothing will read.
        self.rx.close();
        // Not `try_recv`: that says empty while a send is counted and not yet
        // queued, and the producer of that record is told it was taken.
        while let Some(spooled) = self.rx.recv().await {
            self.append(spooled, &sealed_tx, &stop).await;
        }
        self.seal(&sealed_tx, &stop).await;
    }

    async fn append(&mut self, spooled: Spooled, sealed_tx: &mpsc::Sender<Sealed>, stop: &Stop) {
        let Spooled::Record {
            encoded,
            received_unix_nanos,
            charged,
            permit,
        } = spooled
        else {
            self.open
                .seal_at
                .get_or_insert_with(|| Instant::now() + self.limits.seal_age);
            return;
        };
        if self.open.count > 0
            && self.open.records.len() + encoded.len() > self.limits.segment_bytes
        {
            self.seal(sealed_tx, stop).await;
        }
        self.open
            .seal_at
            .get_or_insert_with(|| Instant::now() + self.limits.seal_age);
        self.open.add(&encoded, received_unix_nanos);
        self.open.charged_records += 1;
        self.open.charged_bytes += i64::from(charged);
        match self.open.permit.as_mut() {
            Some(held) => held.merge(permit),
            None => self.open.permit = Some(permit),
        }
        if self.open.records.len() >= self.limits.segment_bytes {
            self.seal(sealed_tx, stop).await;
        }
    }

    /// Turns the open segment, with a marker for every stream that lost
    /// events since the last seal, into a file and queues it for the store.
    async fn seal(&mut self, sealed_tx: &mpsc::Sender<Sealed>, stop: &Stop) {
        let markers = core::mem::take(&mut *self.shared.truncated.lock());
        let mut open = core::mem::take(&mut self.open);
        if open.count == 0 && markers.is_empty() {
            return;
        }
        let now = unix_nanos_now();
        let unlisted = (markers.unlisted_events > 0).then(|| Truncated {
            events: markers.unlisted_events,
            bytes: markers.unlisted_bytes,
            overflow: true,
            ..Default::default()
        });
        for truncated in markers.streams.into_values().chain(unlisted) {
            let marker = SegmentRecord {
                body: Some(segment_record::Body::Truncated(truncated)),
                received_unix_nanos: now,
            };
            open.add(&marker.encode_length_delimited_to_vec(), now);
        }
        let info = SegmentInfo {
            pod: self.pod.clone(),
            boot_id: self.boot_id,
            number: self.next_number,
            records: open.count,
            first_received_unix_nanos: open.first_received_unix_nanos,
            last_received_unix_nanos: open.last_received_unix_nanos,
        };
        self.next_number += 1;
        let records = open.records.freeze();
        let build_info = info.clone();
        // Dropping this, on any path, returns its records' bytes to the budget.
        let mut sealed = Sealed {
            info,
            file: Bytes::new(),
            charged_records: open.charged_records,
            charged_bytes: open.charged_bytes,
            _permit: open.permit,
        };
        let encoding = spawn_blocking!("seal_telemetry_segment", move || encode_segment(
            &build_info,
            &records
        ));
        let mut stop = stop.clone();
        // Not waited for past the flush's limit: a busy blocking pool would
        // otherwise hold the exit with nothing counted.
        let built = tokio::select! {
            biased;
            () = stop.out_of_time() => Err(make_err!(
                Code::DeadlineExceeded,
                "Sealing a telemetry segment was cut off by the shutdown flush limit"
            )),
            encoded = encoding => encoded
                .map_err(|e| make_err!(Code::Internal, "Sealing a telemetry segment panicked: {e}"))
                .and_then(|encoded| encoded),
        };
        match built {
            Ok(file) => sealed.file = file,
            Err(err) => {
                sealed.count_lost();
                error!(key = %sealed.info.key(), records = sealed.info.records, ?err, "Could not build a telemetry segment; its records are lost");
                return;
            }
        }
        // Waits while the store is behind by the whole budget. Producers do
        // not wait with it: they find the budget spent and drop.
        if let Err(mpsc::error::SendError(sealed)) = sealed_tx.send(sealed).await {
            sealed.count_lost();
            error!(key = %sealed.info.key(), records = sealed.info.records, "Telemetry segment writer stopped; its records are lost");
        }
    }
}

/// Writes segments in the order they were sealed, one at a time. A segment
/// is never given up while the process runs: its write is tried again, and
/// the budget it holds makes producers drop meanwhile. At shutdown it is
/// tried at once, then with the same waits until the flush runs out of time;
/// what is not stored by then is given up and counted.
async fn upload_loop(
    store: Store,
    mut sealed_rx: mpsc::Receiver<Sealed>,
    pointer_tx: Option<mpsc::Sender<SegmentPointer>>,
    mut stop: Stop,
) {
    while let Some(sealed) = sealed_rx.recv().await {
        let key = sealed.info.key();
        let mut failures = 0u32;
        let stored = loop {
            if stop
                .flush_by()
                .is_some_and(|flush_by| Instant::now() >= flush_by)
            {
                break false;
            }
            let result = tokio::select! {
                result = timeout(
                    WRITE_TIMEOUT,
                    store.update_oneshot(key.as_str(), sealed.file.clone()),
                ) => result.unwrap_or_else(|_| {
                    Err(make_err!(
                        Code::DeadlineExceeded,
                        "Telemetry segment write passed its one minute limit"
                    ))
                }),
                () = stop.out_of_time() => Err(make_err!(
                    Code::DeadlineExceeded,
                    "Telemetry segment write was cut off by the shutdown flush limit"
                )),
            };
            match result {
                Ok(()) => {
                    if failures > 0 {
                        info!(%key, failures, "Telemetry segment store is taking writes again");
                    }
                    break true;
                }
                Err(err) => {
                    failures = failures.saturating_add(1);
                    record_segment("write_failed");
                    if failures >= ERROR_AFTER_FAILURES {
                        error!(%key, failures, ?err, "The telemetry segment store keeps refusing writes; build events are dropped while it does");
                    } else {
                        warn!(%key, failures, ?err, "Could not write a telemetry segment, trying again");
                    }
                    if let Some(flush_by) = stop.flush_by() {
                        sleep_until((Instant::now() + backoff(failures)).min(flush_by)).await;
                    } else {
                        // Cut short when shutdown begins: a store that is back
                        // is tried at once.
                        tokio::select! {
                            () = sleep(backoff(failures)) => {}
                            _ = stop.begun() => {}
                        }
                    }
                }
            }
        };
        if !stored {
            sealed.count_lost();
            error!(%key, records = sealed.info.records, "Telemetry segment was not written before shutdown; its records are lost");
            continue;
        }
        record_segment("stored");
        let Some(pointer_tx) = pointer_tx.as_ref() else {
            continue;
        };
        let pointer = SegmentPointer {
            key,
            bytes: u64::try_from(sealed.file.len()).unwrap_or(u64::MAX),
            records: sealed.info.records,
            first_ms: sealed.info.first_received_unix_nanos / 1_000_000,
            last_ms: sealed.info.last_received_unix_nanos / 1_000_000,
        };
        if pointer_tx.try_send(pointer).is_err() {
            record_pointer_dropped();
        }
    }
}

/// Announces stored segments in order, trying each again until it is taken.
/// At shutdown each gets one attempt until one fails or the flush runs out
/// of time; the rest are given up and counted, and a reader finds their
/// segments by listing.
async fn announce_loop(
    pointers: Option<Arc<dyn SegmentPointers>>,
    mut pointer_rx: mpsc::Receiver<SegmentPointer>,
    mut stop: Stop,
) {
    let Some(pointers) = pointers else {
        return;
    };
    // Whether the last announcement failed, and how many were given up for it.
    let mut stream_failed = false;
    let mut given_up = 0u64;
    while let Some(pointer) = pointer_rx.recv().await {
        let mut failures = 0u32;
        loop {
            if let Some(flush_by) = stop.flush_by()
                && (stream_failed || Instant::now() >= flush_by)
            {
                record_pointer_dropped();
                given_up += 1;
                break;
            }
            let result = tokio::select! {
                result = timeout(POINTER_TIMEOUT, pointers.announce(&pointer)) => {
                    result.unwrap_or_else(|_| {
                        Err(make_err!(
                            Code::DeadlineExceeded,
                            "Telemetry segment announcement passed its five second limit"
                        ))
                    })
                }
                () = stop.out_of_time() => Err(make_err!(
                    Code::DeadlineExceeded,
                    "Telemetry segment announcement was cut off by the shutdown flush limit"
                )),
            };
            let Err(err) = result else {
                stream_failed = false;
                break;
            };
            stream_failed = true;
            failures = failures.saturating_add(1);
            if failures == 1 {
                warn!(key = %pointer.key, ?err, "Could not announce a telemetry segment, trying again; the segment itself is stored");
            }
            tokio::select! {
                () = sleep(backoff(failures)) => {}
                _ = stop.begun() => {}
            }
        }
    }
    if given_up > 0 {
        warn!(
            pointers = given_up,
            "Telemetry segments stored and not announced before shutdown; a reader finds them by listing the segment store"
        );
    }
}
