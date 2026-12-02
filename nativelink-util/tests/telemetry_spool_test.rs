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

use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    BepEvent, OriginEvent, SegmentRecord, Truncated, segment_record,
};
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::health_utils::HealthStatusIndicator;
use nativelink_util::origin_event_publisher::OriginEventPublisher;
use nativelink_util::shutdown_guard::{Priority, ShutdownGuard};
use nativelink_util::store_trait::{RemoveCallback, Store, StoreDriver, StoreKey, UploadSizeInfo};
use nativelink_util::telemetry_segment::{SegmentInfo, decode_segment};
use nativelink_util::telemetry_spool::{
    Refused, SegmentPointer, SegmentPointers, SpoolLimits, TelemetrySpool,
};
use nativelink_util::{background_spawn, default_health_status_indicator, spawn_blocking};
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use prost::Message;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};
use tonic::async_trait;

/// Far past every timer in the spool. The clock is paused, so a wait this
/// long costs nothing and only ends early or as a failure.
const LONG: Duration = Duration::from_hours(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behaviour {
    Store,
    Fail,
    Hang,
    Sleep(Duration),
}

/// An object store a test steers: what the next writes do, and what was
/// written.
#[derive(Debug, MetricsComponent)]
struct ScriptedStore {
    behaviour: Mutex<Behaviour>,
    /// Applied to the first writes, one each, before `behaviour`.
    script: Mutex<Vec<Behaviour>>,
    attempts: Mutex<Vec<String>>,
    written: Mutex<Vec<(String, Bytes)>>,
    written_count: watch::Sender<usize>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl ScriptedStore {
    fn new(behaviour: Behaviour) -> Arc<Self> {
        Arc::new(Self {
            behaviour: Mutex::new(behaviour),
            script: Mutex::new(Vec::new()),
            attempts: Mutex::new(Vec::new()),
            written: Mutex::new(Vec::new()),
            written_count: watch::Sender::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
        })
    }

    fn set(&self, behaviour: Behaviour) {
        *self.behaviour.lock() = behaviour;
    }

    /// Waits until `count` segments are stored.
    async fn stored(&self, count: usize) {
        let mut rx = self.written_count.subscribe();
        timeout(LONG, rx.wait_for(|written| *written >= count))
            .await
            .unwrap_or_else(|_| panic!("{count} segments were not stored"))
            .unwrap();
    }

    /// Every stored segment, decoded, in segment order per boot.
    fn segments(&self) -> Vec<(SegmentInfo, Vec<SegmentRecord>)> {
        let mut segments: Vec<_> = self
            .written
            .lock()
            .iter()
            .map(|(key, file)| {
                let (info, records) = decode_segment(file, 1 << 30, 1 << 20).unwrap();
                assert_eq!(&info.key(), key, "a segment is stored under its own key");
                (info, records)
            })
            .collect();
        segments.sort_by_key(|(info, _)| (info.boot_id, info.number));
        segments
    }

    fn records(&self) -> Vec<SegmentRecord> {
        self.segments()
            .into_iter()
            .flat_map(|(_, records)| records)
            .collect()
    }
}

#[async_trait]
impl StoreDriver for ScriptedStore {
    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Ok(false)
    }

    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        results.fill(None);
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        _upload_size: UploadSizeInfo,
    ) -> Result<u64, Error> {
        let key = key.as_str().into_owned();
        self.attempts.lock().push(key.clone());
        let data = reader.consume(None).await?;
        let behaviour = {
            let mut script = self.script.lock();
            if script.is_empty() {
                *self.behaviour.lock()
            } else {
                script.remove(0)
            }
        };
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        let result = match behaviour {
            Behaviour::Store => Ok(()),
            Behaviour::Sleep(duration) => {
                tokio::time::sleep(duration).await;
                Ok(())
            }
            Behaviour::Fail => Err(make_err!(Code::Unavailable, "the segment store is down")),
            Behaviour::Hang => core::future::pending().await,
        };
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result?;
        let len = data.len() as u64;
        self.written.lock().push((key, data));
        self.written_count.send_modify(|written| *written += 1);
        Ok(len)
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        Err(make_err!(Code::NotFound, "ScriptedStore is write only"))
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(ScriptedStore);

/// Remembers what was announced; fails or never answers while told to.
#[derive(Debug, Default)]
struct RecordingPointers {
    fail: Mutex<bool>,
    hang: Mutex<bool>,
    attempts: AtomicUsize,
    announced: Mutex<Vec<SegmentPointer>>,
    announced_count: watch::Sender<usize>,
}

#[async_trait]
impl SegmentPointers for RecordingPointers {
    async fn announce(&self, pointer: &SegmentPointer) -> Result<(), Error> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if *self.hang.lock() {
            return core::future::pending().await;
        }
        if *self.fail.lock() {
            return Err(make_err!(Code::Unavailable, "the pointer stream is down"));
        }
        self.announced.lock().push(pointer.clone());
        self.announced_count
            .send_modify(|announced| *announced += 1);
        Ok(())
    }
}

const SMALL: SpoolLimits = SpoolLimits {
    spool_bytes: 64 * 1024,
    segment_bytes: 8 * 1024,
    seal_age: Duration::from_secs(2),
};

struct Running {
    spool: TelemetrySpool,
    store: Arc<ScriptedStore>,
    shutdown_tx: broadcast::Sender<ShutdownGuard>,
    sealer: JoinHandle<()>,
}

fn start_on(
    store: &Arc<ScriptedStore>,
    pointers: Option<Arc<dyn SegmentPointers>>,
    limits: SpoolLimits,
) -> Running {
    let (spool, sealer) =
        TelemetrySpool::new(Store::new(store.clone()), pointers, "gateway-0", limits);
    let (shutdown_tx, _) = broadcast::channel(1);
    let sealer = background_spawn!("telemetry_sealer", sealer.run(&shutdown_tx));
    Running {
        spool,
        store: store.clone(),
        shutdown_tx,
        sealer,
    }
}

fn start(behaviour: Behaviour, limits: SpoolLimits) -> Running {
    start_on(&ScriptedStore::new(behaviour), None, limits)
}

/// A build event of `stream` with `sequence`, padded so the whole record is
/// about `size` bytes.
fn event(stream: &str, sequence: i64, size: usize) -> segment_record::Body {
    let tag = format!("{stream}:{sequence}:");
    let padding = size.saturating_sub(tag.len());
    segment_record::Body::Bep(BepEvent {
        version: 0,
        identity: format!("{tag}{}", "x".repeat(padding)),
        event: None,
    })
}

/// The `(stream, sequence)` of a record made by [`event`], or the marker.
fn read(record: &SegmentRecord) -> Result<(String, i64), Truncated> {
    match record.body.as_ref().unwrap() {
        segment_record::Body::Bep(bep) => {
            let mut parts = bep.identity.split(':');
            let stream = parts.next().unwrap().to_string();
            Ok((stream, parts.next().unwrap().parse().unwrap()))
        }
        segment_record::Body::Truncated(truncated) => Err(truncated.clone()),
        segment_record::Body::Origin(_) => panic!("no test pushes origin events"),
    }
}

/// A seeded generator, so a failing seed can be run again.
struct Seeded(u64);

impl Seeded {
    const fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

fn sequences(records: &[SegmentRecord]) -> Vec<i64> {
    records
        .iter()
        .filter_map(|record| read(record).ok())
        .map(|(_, sequence)| sequence)
        .collect()
}

fn markers(records: &[SegmentRecord]) -> Vec<Truncated> {
    records
        .iter()
        .filter_map(|record| read(record).err())
        .collect()
}

#[nativelink_test(start_paused = true)]
async fn records_are_sealed_once_the_segment_is_old_enough() {
    let running = start(Behaviour::Store, SMALL);
    let began = Instant::now();
    for sequence in 1..=3 {
        running.spool.try_push(event("a", sequence, 100)).unwrap();
    }
    assert!(running.spool.held_bytes() > 300);
    assert!(running.store.written.lock().is_empty());

    running.store.stored(1).await;
    assert_eq!(began.elapsed(), SMALL.seal_age);
    let segments = running.store.segments();
    assert_eq!(segments.len(), 1);
    let (info, records) = &segments[0];
    assert_eq!(info.pod, "gateway-0");
    assert_eq!(info.number, 0);
    assert_eq!(info.records, 3);
    assert_eq!(sequences(records), vec![1, 2, 3]);
    assert!(records.iter().all(|record| record.received_unix_nanos
        >= info.first_received_unix_nanos
        && record.received_unix_nanos <= info.last_received_unix_nanos));
    // Stored, so nothing is held.
    assert_eq!(running.spool.held_bytes(), 0);
}

#[nativelink_test(start_paused = true)]
async fn nothing_is_written_while_nothing_is_pushed() {
    let running = start(Behaviour::Store, SMALL);
    tokio::time::sleep(SMALL.seal_age * 10).await;
    assert!(running.store.attempts.lock().is_empty());
}

#[nativelink_test(start_paused = true)]
async fn a_full_segment_is_sealed_without_waiting_for_its_age() {
    let running = start(Behaviour::Store, SMALL);
    let began = Instant::now();
    // 40 KiB of records against 8 KiB segments.
    for sequence in 1..=40 {
        running.spool.try_push(event("a", sequence, 1024)).unwrap();
    }
    running.store.stored(4).await;
    assert_eq!(began.elapsed(), Duration::ZERO);
    running.store.stored(6).await;

    let segments = running.store.segments();
    assert_eq!(
        sequences(&running.store.records()),
        (1..=40).collect::<Vec<_>>()
    );
    for (number, (info, _)) in segments.iter().enumerate() {
        assert_eq!(info.number, number as u64, "segment numbers have no gap");
    }
    assert_eq!(running.spool.held_bytes(), 0);
}

#[nativelink_test(start_paused = true)]
async fn a_record_larger_than_a_segment_is_a_segment_of_its_own() {
    let running = start(Behaviour::Store, SMALL);
    running.spool.try_push(event("a", 1, 100)).unwrap();
    running.spool.try_push(event("a", 2, 20 * 1024)).unwrap();
    running.spool.try_push(event("a", 3, 100)).unwrap();
    running.store.stored(3).await;
    let per_segment: Vec<_> = running
        .store
        .segments()
        .iter()
        .map(|(_, records)| sequences(records))
        .collect();
    assert_eq!(per_segment, vec![vec![1], vec![2], vec![3]]);
}

// The largest record there is room for is the whole budget less the fixed
// charge of one record; one byte more can never be admitted.
#[nativelink_test(start_paused = true)]
async fn the_largest_record_is_bounded_by_the_budget() {
    // The encoded size of a record with this payload. The receive time
    // takes from no bytes (zero is not encoded) to eleven (a tag and a ten
    // byte varint), so the test brackets the size instead of reading a clock.
    let encoded_len = |payload: usize, received_unix_nanos: u64| {
        SegmentRecord {
            body: Some(event("a", 1, payload)),
            received_unix_nanos,
        }
        .encoded_len()
    };
    // 64 bytes are charged for a record besides its own.
    let room = SMALL.spool_bytes - 64;
    // Measured at a payload of this size: the length prefixes grow with it.
    let framing = encoded_len(room, u64::MAX) - room;
    let largest = room - framing;
    assert_eq!(encoded_len(largest, u64::MAX), room);

    let running = start(Behaviour::Store, SMALL);
    running.spool.try_push(event("a", 1, largest)).unwrap();
    assert!(running.spool.held_bytes() <= SMALL.spool_bytes);
    assert!(running.spool.held_bytes() > SMALL.spool_bytes - 16);
    running.store.stored(1).await;
    assert_eq!(sequences(&running.store.records()), vec![1]);
    assert_eq!(running.spool.held_bytes(), 0);

    // Twelve bytes more is past the budget whatever the receive time
    // encodes to: refused though the spool is empty, and at once.
    assert!(encoded_len(largest + 12, 0) > room);
    let Err(Refused::Full(dropped)) = running.spool.try_push(event("a", 2, largest + 12)) else {
        panic!("a record past the budget was not refused for room");
    };
    assert!(dropped > room as u64);
    assert_eq!(running.spool.held_bytes(), 0);
    tokio::time::sleep(SMALL.seal_age * 2).await;
    assert_eq!(running.store.written.lock().len(), 1);
}

#[nativelink_test(start_paused = true)]
async fn the_spool_stays_under_its_bound_while_the_store_hangs() {
    let running = start(Behaviour::Hang, SMALL);
    let began = Instant::now();
    let mut admitted = 0u64;
    let mut dropped = 0u64;
    for sequence in 1..=1000 {
        match running.spool.try_push(event("a", sequence, 1024)) {
            Ok(()) => admitted += 1,
            Err(refused) => {
                let Refused::Full(bytes) = refused else {
                    panic!("{refused:?}");
                };
                dropped += 1;
                running
                    .spool
                    .truncated("build", "a", false, sequence, bytes);
            }
        }
        assert!(running.spool.held_bytes() <= SMALL.spool_bytes);
        // Let the sealer take what it can between pushes.
        tokio::task::yield_now().await;
    }
    // No push waited for the store.
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert!(admitted > 0 && admitted * 1024 <= SMALL.spool_bytes as u64);
    assert_eq!(admitted + dropped, 1000);

    // However long the store hangs, nothing more is admitted.
    tokio::time::sleep(Duration::from_mins(10)).await;
    assert!(matches!(
        running.spool.try_push(event("a", 1001, 1024)),
        Err(Refused::Full(_))
    ));
    assert!(running.spool.held_bytes() <= SMALL.spool_bytes);
    assert!(running.store.written.lock().is_empty());
}

// Random stretches of a store that is down, slow or healthy: at the end
// every event that was pushed is in a stored segment, or its stream's
// markers account for it.
#[nativelink_test(start_paused = true)]
async fn every_pushed_event_is_stored_or_marked() {
    for seed in 0..8u64 {
        let mut rng = Seeded((seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let running = start(Behaviour::Store, SMALL);
        let streams = ["a", "b", "c"];
        let mut next = [1i64; 3];
        let mut refused: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
        let mut pushed = 0u64;
        for _ in 0..40 {
            running.store.set(match rng.below(4) {
                0 => Behaviour::Fail,
                1 => Behaviour::Sleep(Duration::from_millis(1 + rng.below(3000))),
                _ => Behaviour::Store,
            });
            for _ in 0..=rng.below(60) {
                let which = usize::try_from(rng.below(3)).unwrap();
                let (stream, sequence) = (streams[which], next[which]);
                next[which] += 1;
                pushed += 1;
                let size = 16 + usize::try_from(rng.below(2048)).unwrap();
                if let Err(Refused::Full(bytes)) =
                    running.spool.try_push(event(stream, sequence, size))
                {
                    refused.entry(stream).or_default().push(sequence);
                    running
                        .spool
                        .truncated("build", stream, false, sequence, bytes);
                }
            }
            tokio::time::sleep(Duration::from_millis(rng.below(1500))).await;
        }
        // The store recovers; everything held drains.
        running.store.set(Behaviour::Store);
        drop(running.spool);
        timeout(LONG, running.sealer).await.unwrap().unwrap();

        let records = running.store.records();
        let mut stored: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        for (stream, sequence) in records.iter().filter_map(|record| read(record).ok()) {
            stored.entry(stream).or_default().push(sequence);
        }
        let mut marked = 0u64;
        for stream in streams {
            let refused = refused.remove(stream).unwrap_or_default();
            let stored = stored.remove(stream).unwrap_or_default();
            // In order, and none twice.
            assert!(stored.is_sorted_by(|a, b| a < b), "seed {seed}");
            let stream_markers: Vec<_> = markers(&records)
                .into_iter()
                .filter(|marker| marker.invocation_id == stream)
                .collect();
            let events: u64 = stream_markers.iter().map(|marker| marker.events).sum();
            assert_eq!(events, refused.len() as u64, "seed {seed} stream {stream}");
            for sequence in &refused {
                assert!(
                    stream_markers
                        .iter()
                        .any(|marker| marker.build_id == "build"
                            && !marker.lifecycle
                            && marker.first_sequence <= *sequence
                            && *sequence <= marker.last_sequence),
                    "seed {seed}: {stream} {sequence} was dropped without a marker"
                );
                assert!(!stored.contains(sequence));
            }
            marked += events;
        }
        let stored_events = records.iter().filter(|record| read(record).is_ok()).count() as u64;
        assert_eq!(stored_events + marked, pushed, "seed {seed}");
    }
}

#[nativelink_test(start_paused = true)]
async fn a_failed_write_is_tried_again_with_the_same_key_and_bytes() {
    let running = start(Behaviour::Store, SMALL);
    *running.store.script.lock() = vec![Behaviour::Fail, Behaviour::Fail, Behaviour::Fail];
    running.spool.try_push(event("a", 1, 100)).unwrap();
    let began = Instant::now();
    running.store.stored(1).await;

    // The seal age, then waits of 100, 200 and 400 ms.
    assert_eq!(began.elapsed(), SMALL.seal_age + Duration::from_millis(700));
    let attempts = running.store.attempts.lock().clone();
    assert_eq!(attempts.len(), 4);
    assert_eq!(attempts.iter().collect::<HashSet<_>>().len(), 1);
    assert_eq!(running.store.written.lock().len(), 1);
    assert_eq!(sequences(&running.store.records()), vec![1]);
    assert_eq!(running.spool.held_bytes(), 0);
}

#[nativelink_test(start_paused = true)]
async fn the_wait_between_attempts_stops_growing() {
    let running = start(Behaviour::Fail, SMALL);
    running.spool.try_push(event("a", 1, 100)).unwrap();
    tokio::time::sleep(SMALL.seal_age + Duration::from_mins(1)).await;
    let attempts = running.store.attempts.lock().len();
    // 100 ms doubling to 5 s is 6.3 s for seven attempts, then one per 5 s.
    assert!(
        (16..=19).contains(&attempts),
        "{attempts} attempts in a minute"
    );
    // Held for as long as it is not stored.
    assert!(running.spool.held_bytes() > 100);
}

// A store that keeps refusing is an error an operator has to see, with
// what the store said; the first few failures are not.
#[nativelink_test(start_paused = true)]
async fn a_store_that_keeps_refusing_is_logged_as_an_error() {
    let running = start(Behaviour::Fail, SMALL);
    running.spool.try_push(event("a", 1, 100)).unwrap();
    // The seal age, then four attempts 100, 200 and 400 ms apart.
    tokio::time::sleep(SMALL.seal_age + Duration::from_secs(1)).await;
    assert_eq!(running.store.attempts.lock().len(), 4);
    assert!(logs_contain("Could not write a telemetry segment"));
    assert!(!logs_contain("keeps refusing writes"));

    // The fifth, 800 ms after the fourth.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(running.store.attempts.lock().len(), 5);
    logs_assert(|lines: &[&str]| {
        let errors = lines
            .iter()
            .filter(|line| {
                line.contains("ERROR")
                    && line.contains("keeps refusing writes")
                    && line.contains("the segment store is down")
            })
            .count();
        if errors == 1 {
            Ok(())
        } else {
            Err(format!("{errors} error lines naming the store's error"))
        }
    });
}

#[nativelink_test(start_paused = true)]
async fn a_write_that_hangs_is_given_up_and_tried_again() {
    let running = start(Behaviour::Store, SMALL);
    *running.store.script.lock() = vec![Behaviour::Hang];
    running.spool.try_push(event("a", 1, 100)).unwrap();
    let began = Instant::now();
    running.store.stored(1).await;
    assert_eq!(
        began.elapsed(),
        SMALL.seal_age + Duration::from_mins(1) + Duration::from_millis(100)
    );
    assert_eq!(running.store.attempts.lock().len(), 2);
    assert_eq!(sequences(&running.store.records()), vec![1]);
}

#[nativelink_test(start_paused = true)]
async fn segments_are_written_one_at_a_time_in_order() {
    let running = start(Behaviour::Sleep(Duration::from_millis(500)), SMALL);
    for sequence in 1..=40 {
        running.spool.try_push(event("a", sequence, 1024)).unwrap();
    }
    running.store.stored(6).await;
    assert_eq!(running.store.max_in_flight.load(Ordering::SeqCst), 1);
    let numbers: Vec<_> = running
        .store
        .written
        .lock()
        .iter()
        .map(|(_, file)| decode_segment(file, 1 << 30, 1 << 20).unwrap().0.number)
        .collect();
    assert_eq!(numbers, (0..6).collect::<Vec<_>>());
}

#[nativelink_test(start_paused = true)]
async fn interleaved_producers_keep_their_own_order() {
    let running = start(Behaviour::Sleep(Duration::from_millis(50)), SMALL);
    let mut producers = Vec::new();
    for stream in ["a", "b", "c", "d"] {
        let spool = running.spool.clone();
        producers.push(tokio::spawn(async move {
            let mut pushed = Vec::new();
            for sequence in 1..=200 {
                if spool.try_push(event(stream, sequence, 200)).is_ok() {
                    pushed.push(sequence);
                }
                tokio::task::yield_now().await;
                if sequence % 50 == 0 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
            (stream, pushed)
        }));
    }
    let mut expected = BTreeMap::new();
    for producer in producers {
        let (stream, pushed) = producer.await.unwrap();
        assert!(!pushed.is_empty());
        expected.insert(stream.to_string(), pushed);
    }
    drop(running.spool);
    timeout(LONG, running.sealer).await.unwrap().unwrap();

    let mut stored: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for (stream, sequence) in running
        .store
        .records()
        .iter()
        .filter_map(|record| read(record).ok())
    {
        stored.entry(stream).or_default().push(sequence);
    }
    assert_eq!(stored, expected);
}

// Many producers against a store that takes nothing: together they are
// admitted one budget, and none of them waits.
#[nativelink_test(start_paused = true)]
async fn many_producers_share_one_budget() {
    const PRODUCERS: usize = 64;
    const EACH: i64 = 100;
    let running = start(Behaviour::Hang, SMALL);
    let began = Instant::now();
    let mut producers = Vec::new();
    for producer in 0..PRODUCERS {
        let spool = running.spool.clone();
        producers.push(tokio::spawn(async move {
            let stream = format!("s{producer}");
            let mut admitted = 0u64;
            let mut highest_held = 0;
            for sequence in 1..=EACH {
                match spool.try_push(event(&stream, sequence, 512)) {
                    Ok(()) => admitted += 512,
                    Err(Refused::Full(bytes)) => {
                        spool.truncated("build", &stream, false, sequence, bytes);
                    }
                    Err(Refused::Closed) => panic!("the spool stopped while running"),
                }
                highest_held = highest_held.max(spool.held_bytes());
                tokio::task::yield_now().await;
            }
            (admitted, highest_held)
        }));
    }
    let mut admitted = 0u64;
    for producer in producers {
        let (bytes, highest_held) = producer.await.unwrap();
        admitted += bytes;
        assert!(highest_held <= SMALL.spool_bytes);
    }
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert!(admitted > 0);
    assert!(admitted <= SMALL.spool_bytes as u64);
    // 3.2 MiB was offered to a 64 KiB budget.
    assert!(running.spool.held_bytes() <= SMALL.spool_bytes);
}

#[nativelink_test(start_paused = true)]
async fn a_marker_is_written_when_no_record_follows_it() {
    let running = start(Behaviour::Store, SMALL);
    running.spool.truncated("build", "a", false, 7, 100);
    running.spool.truncated("build", "a", false, 9, 100);
    running.spool.truncated("build", "a", true, 2, 50);
    let began = Instant::now();
    running.store.stored(1).await;
    assert_eq!(began.elapsed(), SMALL.seal_age);

    let mut found = markers(&running.store.records());
    found.sort_by_key(|marker| marker.lifecycle);
    assert_eq!(
        found,
        vec![
            Truncated {
                invocation_id: "a".to_string(),
                first_sequence: 7,
                last_sequence: 9,
                events: 2,
                bytes: 200,
                build_id: "build".to_string(),
                lifecycle: false,
                overflow: false,
            },
            Truncated {
                invocation_id: "a".to_string(),
                first_sequence: 2,
                last_sequence: 2,
                events: 1,
                bytes: 50,
                build_id: "build".to_string(),
                lifecycle: true,
                overflow: false,
            },
        ]
    );
    // Written once: nothing more follows.
    tokio::time::sleep(SMALL.seal_age * 5).await;
    assert_eq!(running.store.written.lock().len(), 1);
}

// Ids are client input: one too long to keep, or one stream too many, gets
// no marker of its own and the map does not grow. Their drops are summed in
// one marker that names no stream, so nothing is dropped without a record.
#[nativelink_test(start_paused = true)]
async fn markers_are_bounded_and_the_overflow_is_summed() {
    let running = start(Behaviour::Store, SMALL);
    let long = "x".repeat(129);
    running.spool.truncated("build", &long, false, 1, 10);
    running.spool.truncated(&long, "a", false, 1, 10);
    for stream in 0..5000 {
        running
            .spool
            .truncated("build", &format!("s{stream}"), false, 1, 10);
    }
    running.store.stored(1).await;
    let found = markers(&running.store.records());
    let (overflow, named): (Vec<_>, Vec<_>) = found.into_iter().partition(|m| m.overflow);
    assert_eq!(named.len(), 4096);
    assert!(named.iter().all(|marker| marker.invocation_id.len() < 129));
    // The 904 streams past the bound and the two with long ids.
    assert_eq!(
        overflow,
        vec![Truncated {
            events: 906,
            bytes: 9060,
            overflow: true,
            ..Default::default()
        }]
    );
    let events: u64 = named.iter().chain(&overflow).map(|m| m.events).sum();
    assert_eq!(events, 5002, "every drop is in exactly one marker");

    // Only unlisted drops: the marker is still written, by itself.
    running.spool.truncated(&long, "a", true, 3, 7);
    running.store.stored(2).await;
    let found = markers(&running.store.records());
    assert_eq!(found.len(), 4098);
    assert_eq!(
        found.last(),
        Some(&Truncated {
            events: 1,
            bytes: 7,
            overflow: true,
            ..Default::default()
        })
    );
}

/// What the binary does on SIGTERM: it keeps its own guard, announces
/// shutdown with a clone, waits for every holder of a lower priority, and
/// exits the process. This returns at the point of that exit, with the
/// binary's guard still held as it is there.
async fn shut_down_as_the_binary_does(
    shutdown_tx: &broadcast::Sender<ShutdownGuard>,
) -> ShutdownGuard {
    let mut binary_guard = ShutdownGuard::default();
    shutdown_tx.send(binary_guard.clone()).unwrap();
    binary_guard.wait_for(Priority::P0).await;
    binary_guard
}

#[nativelink_test(start_paused = true)]
async fn shutdown_writes_what_it_holds() {
    let running = start(Behaviour::Store, SMALL);
    for sequence in 1..=5 {
        running.spool.try_push(event("a", sequence, 100)).unwrap();
    }
    let began = Instant::now();
    let _binary_guard = shut_down_as_the_binary_does(&running.shutdown_tx).await;

    // Without waiting for the segment to be old enough.
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert_eq!(sequences(&running.store.records()), vec![1, 2, 3, 4, 5]);
    assert_eq!(running.spool.held_bytes(), 0);
    // The sealer is gone: a late record is refused, not lost quietly.
    timeout(LONG, running.sealer).await.unwrap().unwrap();
    assert_eq!(
        running.spool.try_push(event("a", 6, 100)),
        Err(Refused::Closed)
    );
}

// The process exits as soon as the binary's wait returns, so what is held
// has to be in the store by then, not some time after.
#[nativelink_test(start_paused = true)]
async fn what_is_held_is_stored_before_the_binary_exits() {
    for behaviour in [Behaviour::Store, Behaviour::Sleep(Duration::from_secs(3))] {
        let running = start(behaviour, SMALL);
        // Three segments: two full and one open.
        for sequence in 1..=20 {
            running.spool.try_push(event("a", sequence, 1024)).unwrap();
        }
        let _binary_guard = shut_down_as_the_binary_does(&running.shutdown_tx).await;
        // `process::exit` runs here.
        assert_eq!(
            sequences(&running.store.records()),
            (1..=20).collect::<Vec<_>>(),
            "{behaviour:?}"
        );
        assert_eq!(running.spool.held_bytes(), 0);
    }
}

// While the last segment is being sealed and written at shutdown, a record
// handed over would never be read. The producer has to be told, so that it
// counts the drop, instead of being told the record was taken.
#[nativelink_test(start_paused = true)]
async fn a_record_pushed_during_the_final_seal_is_refused() {
    // One sealed segment may wait, so the final seal waits behind it.
    let limits = SpoolLimits {
        segment_bytes: SMALL.spool_bytes,
        ..SMALL
    };
    let running = start(Behaviour::Sleep(Duration::from_secs(10)), limits);
    // One segment being written, one waiting, one open.
    running.spool.try_push(event("a", 1, 100)).unwrap();
    tokio::time::sleep(limits.seal_age + Duration::from_millis(100)).await;
    running.spool.try_push(event("a", 2, 100)).unwrap();
    tokio::time::sleep(limits.seal_age + Duration::from_millis(100)).await;
    running.spool.try_push(event("a", 3, 100)).unwrap();
    assert_eq!(running.store.attempts.lock().len(), 1);

    let shutdown_tx = running.shutdown_tx.clone();
    let exit = tokio::spawn(async move { shut_down_as_the_binary_does(&shutdown_tx).await });
    // The sealer has taken what was handed over and is sealing the last of it.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        running.spool.try_push(event("a", 4, 100)),
        Err(Refused::Closed),
        "a record nothing will read was accepted, or taken for one there was no room for"
    );

    let _binary_guard = timeout(LONG, exit).await.unwrap().unwrap();
    // The three taken before shutdown are accounted for: stored, or their
    // segment ran out of time and was counted lost. The fourth is in neither.
    let stored = sequences(&running.store.records());
    assert!(stored.starts_with(&[1, 2]), "{stored:?}");
    assert!(!stored.contains(&4));
    assert_eq!(running.spool.held_bytes(), 0);
}

/// The whole flush at shutdown is given this long, whatever the store does.
const FLUSH_LIMIT: Duration = Duration::from_secs(20);

// A full spool that has stopped refuses a record as closed, not as full: a
// marker for it would never be sealed, and its producer would acknowledge it.
#[nativelink_test(start_paused = true)]
async fn a_full_spool_that_has_stopped_refuses_as_closed() {
    let running = start(Behaviour::Hang, SMALL);
    while running.spool.try_push(event("a", 1, 1024)).is_ok() {}
    assert!(matches!(
        running.spool.try_push(event("a", 2, 1024)),
        Err(Refused::Full(_))
    ));
    let shutdown_tx = running.shutdown_tx.clone();
    let exit = tokio::spawn(async move { shut_down_as_the_binary_does(&shutdown_tx).await });
    // The flush holds the budget until its limit.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!exit.is_finished());
    assert_eq!(
        running.spool.try_push(event("a", 3, 1024)),
        Err(Refused::Closed)
    );
    drop(timeout(LONG, exit).await.unwrap().unwrap());
}

// A write that never returns is cut off at the flush limit, not at its own
// one minute, and the rest is given up with it.
#[nativelink_test(start_paused = true)]
async fn the_shutdown_flush_gives_up_a_hanging_store_at_its_limit() {
    let running = start(Behaviour::Hang, SMALL);
    let admitted = (1..=60)
        .filter(|sequence| running.spool.try_push(event("a", *sequence, 1024)).is_ok())
        .count();
    assert!(admitted >= 50);
    // A write is in flight and the rest wait behind it.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(running.store.attempts.lock().len(), 1);

    let began = Instant::now();
    let _binary_guard = timeout(LONG, shut_down_as_the_binary_does(&running.shutdown_tx))
        .await
        .unwrap();
    assert_eq!(began.elapsed(), FLUSH_LIMIT);
    assert_eq!(running.store.attempts.lock().len(), 1);
    assert!(running.store.written.lock().is_empty());
    assert_eq!(running.spool.held_bytes(), 0);
}

// A store that works, slowly: it is written to until the limit and what is
// left is given up, instead of every segment taking its turn.
#[nativelink_test(start_paused = true)]
async fn the_shutdown_flush_stops_a_slow_store_at_its_limit() {
    let running = start(Behaviour::Sleep(Duration::from_secs(15)), SMALL);
    // Six segments.
    for sequence in 1..=40 {
        running.spool.try_push(event("a", sequence, 1024)).unwrap();
    }
    let began = Instant::now();
    let _binary_guard = timeout(LONG, shut_down_as_the_binary_does(&running.shutdown_tx))
        .await
        .unwrap();
    // One write of 15 s fits; the second is cut off 5 s in.
    assert_eq!(began.elapsed(), FLUSH_LIMIT);
    assert_eq!(running.store.written.lock().len(), 1);
    assert_eq!(running.store.attempts.lock().len(), 2);
    assert_eq!(running.spool.held_bytes(), 0);
}

// Once stopping, the first announcement that fails ends the announcing:
// the ones behind it are not each given their own five seconds.
#[nativelink_test(start_paused = true)]
async fn announcements_stop_at_the_first_failure_once_stopping() {
    let store = ScriptedStore::new(Behaviour::Store);
    let pointers = Arc::new(RecordingPointers::default());
    *pointers.hang.lock() = true;
    let running = start_on(&store, Some(pointers.clone()), SMALL);
    for sequence in 1..=40 {
        running.spool.try_push(event("a", sequence, 1024)).unwrap();
    }
    store.stored(6).await;
    // The first pointer has been tried for a while; five wait behind it.
    tokio::time::sleep(Duration::from_secs(30)).await;
    let attempts = pointers.attempts.load(Ordering::SeqCst);
    assert!(attempts >= 2);

    let began = Instant::now();
    let _binary_guard = timeout(LONG, shut_down_as_the_binary_does(&running.shutdown_tx))
        .await
        .unwrap();
    // At most the attempt that was in flight is waited for.
    assert!(
        began.elapsed() <= Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(pointers.attempts.load(Ordering::SeqCst), attempts);
    assert!(pointers.announced.lock().is_empty());
}

// A segment the blocking pool has not built by the flush's limit is given up
// with the rest, so the binary exits at the limit and not some time later.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test needs a runtime with a one-thread blocking pool it can hold; no util wrapper exposes max_blocking_threads"
)]
fn a_segment_not_built_by_the_flush_limit_is_given_up_at_the_limit() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        // Ticks enough for every task woken to run; nothing here waits on I/O.
        async fn settle() {
            for _ in 0..1000 {
                tokio::task::yield_now().await;
            }
        }
        let running = start(Behaviour::Store, SMALL);
        // The pool's one thread is taken, so no segment can be built. A
        // blocking task also stops the paused clock from moving by itself.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let held = spawn_blocking!("hold_the_blocking_pool", move || release_rx.recv().is_ok());
        for sequence in 1..=3 {
            running.spool.try_push(event("a", sequence, 100)).unwrap();
        }
        let began = Instant::now();
        let shutdown_tx = running.shutdown_tx.clone();
        let exit = tokio::spawn(async move { shut_down_as_the_binary_does(&shutdown_tx).await });
        settle().await;
        tokio::time::advance(FLUSH_LIMIT.saturating_sub(Duration::from_millis(1))).await;
        settle().await;
        assert!(!exit.is_finished(), "the flush gave up before its limit");
        assert!(running.spool.held_bytes() > 0);

        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        assert!(exit.is_finished(), "the flush outlasted its limit");
        assert_eq!(began.elapsed(), FLUSH_LIMIT);
        assert!(running.store.attempts.lock().is_empty());
        assert_eq!(running.spool.held_bytes(), 0);
        release_tx.send(()).unwrap();
        assert!(held.await.unwrap());
    });
}

// An announcement still in flight when the flush runs out of time is cut
// at the limit, not at its own five seconds after it.
#[nativelink_test(start_paused = true)]
async fn an_announcement_in_flight_at_the_flush_limit_is_cut_there() {
    let store = ScriptedStore::new(Behaviour::Sleep(Duration::from_secs(18)));
    let pointers = Arc::new(RecordingPointers::default());
    *pointers.hang.lock() = true;
    let running = start_on(&store, Some(pointers.clone()), SMALL);
    running.spool.try_push(event("a", 1, 100)).unwrap();

    let began = Instant::now();
    let _binary_guard = timeout(LONG, shut_down_as_the_binary_does(&running.shutdown_tx))
        .await
        .unwrap();
    // Stored at 18 s, announced from then on, and cut at 20 s.
    assert_eq!(began.elapsed(), FLUSH_LIMIT);
    assert_eq!(store.written.lock().len(), 1);
    assert_eq!(pointers.attempts.load(Ordering::SeqCst), 1);
}

#[nativelink_test(start_paused = true)]
async fn shutdown_does_not_wait_for_a_store_that_is_down() {
    let running = start(Behaviour::Fail, SMALL);
    // More than the sealed segments that may wait, so the sealer is held.
    let admitted = (1..=60)
        .filter(|sequence| running.spool.try_push(event("a", *sequence, 1024)).is_ok())
        .count();
    assert!(admitted >= 50, "{admitted} of 60 admitted");
    tokio::time::sleep(Duration::from_secs(30)).await;
    let attempts_before = running.store.attempts.lock().len();
    let began = Instant::now();
    let _binary_guard = timeout(LONG, shut_down_as_the_binary_does(&running.shutdown_tx))
        .await
        .expect("the binary was kept from exiting by a store that is down");
    timeout(LONG, running.sealer).await.unwrap().unwrap();

    // Tried until the limit and no longer: at once, then with the waits it
    // had before, and only the oldest segment, since they go in order.
    assert_eq!(began.elapsed(), FLUSH_LIMIT);
    let attempts = running.store.attempts.lock()[attempts_before..].to_vec();
    assert!(attempts.len() > 1 && attempts.len() < 10, "{attempts:?}");
    assert!(
        attempts.iter().all(|key| *key == attempts[0]),
        "{attempts:?}"
    );
    assert!(running.store.written.lock().is_empty());
    assert_eq!(running.spool.held_bytes(), 0);
}

// One failed write before SIGTERM does not give up what is held: the store
// is back by then, and the flush stores all of it.
#[nativelink_test(start_paused = true)]
async fn a_write_that_failed_before_shutdown_is_tried_again_at_shutdown() {
    let running = start(Behaviour::Store, SMALL);
    running.store.script.lock().push(Behaviour::Fail);
    // Three segments: two full and one open.
    for sequence in 1..=20 {
        running.spool.try_push(event("a", sequence, 1024)).unwrap();
    }
    // The first write failed and is waiting to be tried again.
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(running.store.attempts.lock().len(), 1);

    let began = Instant::now();
    let _binary_guard = shut_down_as_the_binary_does(&running.shutdown_tx).await;
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert_eq!(
        sequences(&running.store.records()),
        (1..=20).collect::<Vec<_>>()
    );
    assert_eq!(running.spool.held_bytes(), 0);
}

// The process is killed with records held, and its replacement starts on the
// same store under the same name.
#[nativelink_test(start_paused = true)]
async fn a_restart_replays_nothing_and_collides_with_nothing() {
    let store = ScriptedStore::new(Behaviour::Store);
    let first = start_on(&store, None, SMALL);
    for sequence in 1..=3 {
        first.spool.try_push(event("a", sequence, 100)).unwrap();
    }
    store.stored(1).await;
    // Acknowledged and held when the process dies.
    for sequence in 4..=5 {
        first.spool.try_push(event("a", sequence, 100)).unwrap();
    }
    first.sealer.abort();
    drop(first.sealer.await);

    let second = start_on(&store, None, SMALL);
    for sequence in 6..=7 {
        second.spool.try_push(event("a", sequence, 100)).unwrap();
    }
    store.stored(2).await;

    let segments = store.segments();
    assert_eq!(segments.len(), 2);
    let records = store.records();
    // What was held is gone, with no marker: a reader sees the gap.
    let mut stored = sequences(&records);
    stored.sort_unstable();
    assert_eq!(stored, vec![1, 2, 3, 6, 7]);
    assert!(markers(&records).is_empty());
    // A new boot numbers from zero under another id, so no key is reused.
    assert_ne!(segments[0].0.boot_id, segments[1].0.boot_id);
    assert!(segments.iter().all(|(info, _)| info.number == 0));
    let keys: HashSet<_> = store
        .written
        .lock()
        .iter()
        .map(|(key, _)| key.clone())
        .collect();
    assert_eq!(keys.len(), 2);
}

#[nativelink_test(start_paused = true)]
async fn a_stored_segment_is_announced() {
    let store = ScriptedStore::new(Behaviour::Store);
    let pointers = Arc::new(RecordingPointers::default());
    let running = start_on(&store, Some(pointers.clone()), SMALL);
    for sequence in 1..=3 {
        running.spool.try_push(event("a", sequence, 100)).unwrap();
    }
    let mut announced = pointers.announced_count.subscribe();
    timeout(LONG, announced.wait_for(|count| *count == 1))
        .await
        .unwrap()
        .unwrap();

    let (key, file) = store.written.lock()[0].clone();
    let (info, _) = decode_segment(&file, 1 << 30, 1 << 20).unwrap();
    assert_eq!(
        *pointers.announced.lock(),
        vec![SegmentPointer {
            key,
            bytes: file.len() as u64,
            records: 3,
            first_ms: info.first_received_unix_nanos / 1_000_000,
            last_ms: info.last_received_unix_nanos / 1_000_000,
        }]
    );
}

// The pointer stream is down: segments are still stored and nothing is held
// for it; the announcements arrive once it is back.
#[nativelink_test(start_paused = true)]
async fn segments_do_not_wait_for_their_announcement() {
    let store = ScriptedStore::new(Behaviour::Store);
    let pointers = Arc::new(RecordingPointers::default());
    *pointers.fail.lock() = true;
    let running = start_on(&store, Some(pointers.clone()), SMALL);
    for sequence in 1..=40 {
        running.spool.try_push(event("a", sequence, 1024)).unwrap();
    }
    store.stored(6).await;
    assert_eq!(running.spool.held_bytes(), 0);
    assert!(pointers.announced.lock().is_empty());
    assert!(pointers.attempts.load(Ordering::SeqCst) > 0);

    *pointers.fail.lock() = false;
    let mut announced = pointers.announced_count.subscribe();
    timeout(LONG, announced.wait_for(|count| *count == 6))
        .await
        .unwrap()
        .unwrap();
    let announced: Vec<_> = pointers
        .announced
        .lock()
        .iter()
        .map(|pointer| pointer.key.clone())
        .collect();
    let stored: Vec<_> = store
        .written
        .lock()
        .iter()
        .map(|(key, _)| key.clone())
        .collect();
    assert_eq!(announced, stored);
}

#[nativelink_test(start_paused = true)]
async fn the_writer_name_is_made_safe_for_a_key() {
    let store = ScriptedStore::new(Behaviour::Store);
    let (spool, sealer) = TelemetrySpool::new(Store::new(store.clone()), None, "a/b c", SMALL);
    let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
    let _sealer = tokio::spawn(sealer.run(&shutdown_tx));
    spool.try_push(event("a", 1, 100)).unwrap();
    store.stored(1).await;
    let key = store.written.lock()[0].0.clone();
    assert!(key.starts_with("telemetry/v1/"), "{key}");
    assert!(key.contains("/a-b-c-"), "{key}");
    assert_eq!(key.matches('/').count(), 3, "{key}");
}

// The scheduler's events go into the spool as one record a batch and are
// sealed with the rest; with no room they are dropped, and the publisher,
// which the scheduler feeds, never waits.
#[nativelink_test(start_paused = true)]
async fn origin_events_are_sealed_into_segments_and_never_wait() {
    let running = start(Behaviour::Store, SMALL);
    let (tx, rx) = mpsc::channel(16);
    for _ in 0..3 {
        tx.send(OriginEvent::default()).await.unwrap();
    }
    drop(tx);
    let publisher =
        OriginEventPublisher::with_spool(running.spool.clone(), rx, running.shutdown_tx.clone());
    timeout(LONG, publisher.run()).await.unwrap();
    running.store.stored(1).await;
    let records = running.store.records();
    assert_eq!(records.len(), 1, "one record for the batch");
    let Some(segment_record::Body::Origin(batch)) = &records[0].body else {
        panic!("{records:?}");
    };
    assert_eq!(batch.events.len(), 3);

    // A store that hangs fills the spool; the publisher still returns at once.
    let running = start(Behaviour::Hang, SMALL);
    let (tx, rx) = mpsc::channel(4096);
    for _ in 0..4000 {
        tx.send(OriginEvent {
            identity: "x".repeat(200),
            ..Default::default()
        })
        .await
        .unwrap();
    }
    drop(tx);
    let began = Instant::now();
    let publisher =
        OriginEventPublisher::with_spool(running.spool.clone(), rx, running.shutdown_tx.clone());
    timeout(LONG, publisher.run()).await.unwrap();
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert!(running.spool.held_bytes() <= SMALL.spool_bytes);
}

/// A spool that also writes to `dir`, as a process with a boot of its own
/// would start it there.
fn start_in(store: &Arc<ScriptedStore>, dir: &std::path::Path, limits: SpoolLimits) -> Running {
    let (spool, sealer) = TelemetrySpool::new(Store::new(store.clone()), None, "gateway-0", limits);
    let sealer = sealer.with_directory(dir.to_path_buf());
    let (shutdown_tx, _) = broadcast::channel(1);
    let sealer = background_spawn!("telemetry_sealer", sealer.run(&shutdown_tx));
    Running {
        spool,
        store: store.clone(),
        shutdown_tx,
        sealer,
    }
}

/// The files in `dir` and their sizes.
fn spool_files(dir: &std::path::Path) -> Vec<(String, u64)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|entry| {
                    let entry = entry.unwrap();
                    let name = entry.file_name().into_string().unwrap();
                    (name, entry.metadata().unwrap().len())
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

/// Waits until `dir` holds `count` files that are not empty, or none when
/// `count` is 0.
async fn files_in(dir: &std::path::Path, count: usize) {
    for _ in 0..10_000 {
        let files = spool_files(dir);
        if files.len() == count && files.iter().all(|(_, len)| *len > 0) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!(
        "{} holds {:?}, not {count} files",
        dir.display(),
        spool_files(dir)
    );
}

/// The process is killed: no seal, no flush, no shutdown.
async fn kill(running: Running) {
    running.sealer.abort();
    drop(running.sealer.await);
}

const NEVER_SEALED_BY_AGE: SpoolLimits = SpoolLimits {
    seal_age: LONG,
    ..SMALL
};

// What a killed process held, sealed and waiting for the store or still in
// the open segment, is stored by the next start on its directory, under the
// killed start's numbers, and the files go once it is.
#[nativelink_test(start_paused = true)]
async fn a_killed_spool_leaves_its_records_for_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let killed = start_in(
        &ScriptedStore::new(Behaviour::Hang),
        dir.path(),
        NEVER_SEALED_BY_AGE,
    );
    // One full segment waiting for the store, and part of the next.
    for sequence in 1..=100 {
        killed.spool.try_push(event("a", sequence, 100)).unwrap();
    }
    files_in(dir.path(), 2).await;
    let left = spool_files(dir.path());
    kill(killed).await;

    let next = start_in(&ScriptedStore::new(Behaviour::Store), dir.path(), SMALL);
    next.store.stored(2).await;
    let segments = next.store.segments();
    assert_eq!(
        segments
            .iter()
            .map(|(info, _)| (info.pod.as_str(), info.number))
            .collect::<Vec<_>>(),
        vec![("gateway-0", 0), ("gateway-0", 1)]
    );
    assert_eq!(segments[0].0.boot_id, segments[1].0.boot_id);
    assert!(
        left[0]
            .0
            .starts_with(&format!("{:016x}-", segments[0].0.boot_id)),
        "stored as the killed start's: {left:?}"
    );
    assert_eq!(
        sequences(&next.store.records()),
        (1..=100).collect::<Vec<_>>()
    );
    files_in(dir.path(), 0).await;
    // The budget is given back as the writer moves on from the last one.
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(next.spool.held_bytes(), 0);
}

// Without a directory a killed spool's records are gone, as before, and
// nothing is written anywhere for a later start to find.
#[nativelink_test(start_paused = true)]
async fn without_a_directory_a_killed_spool_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let killed = start(Behaviour::Hang, NEVER_SEALED_BY_AGE);
    for sequence in 1..=5 {
        killed.spool.try_push(event("a", sequence, 100)).unwrap();
    }
    tokio::time::sleep(SMALL.seal_age).await;
    kill(killed).await;

    let next = start_in(&ScriptedStore::new(Behaviour::Store), dir.path(), SMALL);
    tokio::time::sleep(SMALL.seal_age * 2).await;
    assert!(next.store.written.lock().is_empty());
    assert_eq!(spool_files(dir.path()), Vec::new());
}

// A directory that cannot be written leaves the spool in memory: records
// are taken and stored as without one.
#[nativelink_test(start_paused = true)]
async fn a_directory_that_cannot_be_written_holds_nothing_up() {
    let not_a_dir = tempfile::NamedTempFile::new().unwrap();
    let running = start_in(
        &ScriptedStore::new(Behaviour::Store),
        not_a_dir.path(),
        SMALL,
    );
    for sequence in 1..=5 {
        running.spool.try_push(event("a", sequence, 100)).unwrap();
    }
    running.store.stored(1).await;
    assert_eq!(sequences(&running.store.records()), vec![1, 2, 3, 4, 5]);
    assert_eq!(running.spool.held_bytes(), 0);
}
