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

//! The build event service acknowledging from a spool: a client's upload
//! finishes on time whatever the segment store does, and what could not be
//! kept is marked.

use core::pin::Pin;
use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use hyper::body::Frame;
use nativelink_config::cas_server::{BepConfig, BepSegmentsConfig};
use nativelink_config::stores::{MemorySpec, StoreSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    BepEvent, SegmentRecord, Truncated, bep_event, segment_record,
};
use nativelink_proto::google::devtools::build::v1::build_event::console_output::Output;
use nativelink_proto::google::devtools::build::v1::build_event::{ConsoleOutput, Event};
use nativelink_proto::google::devtools::build::v1::publish_build_event_server::PublishBuildEvent;
use nativelink_proto::google::devtools::build::v1::publish_lifecycle_event_request::ServiceLevel;
use nativelink_proto::google::devtools::build::v1::stream_id::BuildComponent;
use nativelink_proto::google::devtools::build::v1::{
    BuildEvent, ConsoleOutputStream, OrderedBuildEvent, PublishBuildToolEventStreamRequest,
    PublishLifecycleEventRequest, StreamId,
};
use nativelink_service::bep_server::{BepServer, segment_spool};
use nativelink_store::default_store_factory::store_factory;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::channel_body_for_tests::ChannelBody;
use nativelink_util::common::encode_stream_proto;
use nativelink_util::health_utils::HealthStatusIndicator;
use nativelink_util::shutdown_guard::{Priority, ShutdownGuard};
use nativelink_util::store_trait::{RemoveCallback, Store, StoreDriver, StoreKey, UploadSizeInfo};
use nativelink_util::telemetry_segment::decode_segment;
use nativelink_util::telemetry_spool::{SpoolLimits, TelemetrySpool};
use nativelink_util::{background_spawn, default_health_status_indicator};
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};
use tonic::codec::Codec;
use tonic::{Request, Status, Streaming, async_trait};
use tonic_prost::ProstCodec;

const KEY_STORE: &str = "bep_keys";
const SEGMENT_STORE: &str = "bep_segments";
/// The clock is paused: this only ends early or as a failure.
const LONG: Duration = Duration::from_hours(1);

const SMALL: SpoolLimits = SpoolLimits {
    spool_bytes: 64 * 1024,
    segment_bytes: 8 * 1024,
    seal_age: Duration::from_secs(2),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behaviour {
    Store,
    Fail,
    Hang,
    Sleep(Duration),
}

/// A store a test steers, standing in for the segment store or the key
/// store.
#[derive(Debug, MetricsComponent)]
struct ScriptedStore {
    behaviour: Mutex<Behaviour>,
    written: Mutex<Vec<(String, Bytes)>>,
    written_count: watch::Sender<usize>,
}

impl ScriptedStore {
    fn new(behaviour: Behaviour) -> Arc<Self> {
        Arc::new(Self {
            behaviour: Mutex::new(behaviour),
            written: Mutex::new(Vec::new()),
            written_count: watch::Sender::new(0),
        })
    }

    fn set(&self, behaviour: Behaviour) {
        *self.behaviour.lock() = behaviour;
    }

    async fn stored(&self, count: usize) {
        let mut rx = self.written_count.subscribe();
        timeout(LONG, rx.wait_for(|written| *written >= count))
            .await
            .unwrap_or_else(|_| panic!("{count} writes did not land"))
            .unwrap();
    }

    /// Every record of every stored segment, in segment order per boot.
    fn records(&self) -> Vec<SegmentRecord> {
        let mut segments: Vec<_> = self
            .written
            .lock()
            .iter()
            .map(|(key, file)| {
                let (info, records) = decode_segment(file, 1 << 30, 1 << 20).unwrap();
                assert_eq!(&info.key(), key);
                (info, records)
            })
            .collect();
        segments.sort_by_key(|(info, _)| (info.boot_id, info.number));
        segments
            .into_iter()
            .flat_map(|(_, records)| records)
            .collect()
    }

    fn boot_ids(&self) -> Vec<u64> {
        let mut ids: Vec<_> = self
            .written
            .lock()
            .iter()
            .map(|(_, file)| decode_segment(file, 1 << 30, 1 << 20).unwrap().0.boot_id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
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
        let data = reader.consume(None).await?;
        let behaviour = *self.behaviour.lock();
        match behaviour {
            Behaviour::Store => {}
            Behaviour::Sleep(duration) => tokio::time::sleep(duration).await,
            Behaviour::Fail => return Err(make_err!(Code::Unavailable, "the store is down")),
            Behaviour::Hang => core::future::pending().await,
        }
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

/// A build event service acknowledging from a spool that drains to
/// `segments`, and to `keys` as well when one is given.
struct Service {
    server: Arc<BepServer>,
    spool: TelemetrySpool,
    segments: Arc<ScriptedStore>,
    shutdown_tx: broadcast::Sender<ShutdownGuard>,
    sealer: JoinHandle<()>,
}

fn serve_on(
    segments: &Arc<ScriptedStore>,
    keys: Option<&Arc<ScriptedStore>>,
    limits: SpoolLimits,
) -> Service {
    let store_manager = StoreManager::new();
    if let Some(keys) = keys {
        store_manager
            .add_store(KEY_STORE, Store::new(keys.clone()))
            .unwrap();
    }
    let (spool, sealer) =
        TelemetrySpool::new(Store::new(segments.clone()), None, "gateway-0", limits);
    let (shutdown_tx, _) = broadcast::channel(1);
    let sealer = background_spawn!("telemetry_sealer", sealer.run(&shutdown_tx));
    let server = BepServer::new(
        &BepConfig {
            store: keys.map(|_| KEY_STORE.to_string()),
            segments: Some(BepSegmentsConfig {
                store: SEGMENT_STORE.to_string(),
                pointers: None,
                spool_directory: None,
            }),
        },
        &store_manager,
        Some(spool.clone()),
    )
    .unwrap();
    Service {
        server: Arc::new(server),
        spool,
        segments: segments.clone(),
        shutdown_tx,
        sealer,
    }
}

fn serve(behaviour: Behaviour, limits: SpoolLimits) -> Service {
    serve_on(&ScriptedStore::new(behaviour), None, limits)
}

fn stream_id(invocation: &str) -> StreamId {
    StreamId {
        build_id: "build".to_string(),
        invocation_id: invocation.to_string(),
        component: BuildComponent::Tool as i32,
    }
}

/// A build tool event carrying `size` bytes of console output.
fn tool_event(
    invocation: &str,
    sequence_number: i64,
    size: usize,
) -> PublishBuildToolEventStreamRequest {
    PublishBuildToolEventStreamRequest {
        ordered_build_event: Some(OrderedBuildEvent {
            stream_id: Some(stream_id(invocation)),
            sequence_number,
            event: Some(BuildEvent {
                event_time: None,
                event: Some(Event::ConsoleOutput(ConsoleOutput {
                    r#type: ConsoleOutputStream::Stdout as i32,
                    output: Some(Output::TextOutput("x".repeat(size))),
                })),
            }),
        }),
        notification_keywords: vec![],
        project_id: "project".to_string(),
        check_preceding_lifecycle_events_present: false,
    }
}

fn lifecycle_event(invocation: &str, sequence_number: i64) -> PublishLifecycleEventRequest {
    PublishLifecycleEventRequest {
        service_level: ServiceLevel::Interactive as i32,
        build_event: Some(OrderedBuildEvent {
            stream_id: Some(StreamId {
                component: BuildComponent::Controller as i32,
                ..stream_id(invocation)
            }),
            sequence_number,
            event: None,
        }),
        stream_timeout: None,
        notification_keywords: vec![],
        project_id: "project".to_string(),
        check_preceding_lifecycle_events_present: false,
    }
}

/// Uploads events `1..=events` of one invocation the way a client does, one
/// stream, and returns the sequence numbers acknowledged, or the status that
/// ended the stream.
async fn upload(
    server: &BepServer,
    invocation: &str,
    events: core::ops::RangeInclusive<i64>,
    size: usize,
) -> Result<Vec<i64>, Status> {
    let (tx, body) = ChannelBody::new();
    let mut codec = ProstCodec::<PublishBuildToolEventStreamRequest, _>::default();
    let stream = Streaming::new_request(codec.decoder(), body, None, None);
    let mut responses = server
        .publish_build_tool_event_stream(Request::new(stream))
        .await?
        .into_inner();
    let mut acknowledged = Vec::new();
    for sequence_number in events {
        let request = tool_event(invocation, sequence_number, size);
        tx.send(Frame::data(encode_stream_proto(&request).unwrap()))
            .await
            .unwrap();
        let response = responses.next().await.expect("an ack for every event")?;
        assert_eq!(response.stream_id, Some(stream_id(invocation)));
        acknowledged.push(response.sequence_number);
    }
    drop(tx);
    assert!(responses.next().await.is_none());
    Ok(acknowledged)
}

/// The tool event sequence numbers stored for `invocation`, in stored order.
fn stored_tool_events(records: &[SegmentRecord], invocation: &str) -> Vec<i64> {
    records
        .iter()
        .filter_map(|record| match record.body.as_ref()? {
            segment_record::Body::Bep(BepEvent {
                event: Some(bep_event::Event::BuildToolEvent(request)),
                ..
            }) => {
                let event = request.ordered_build_event.as_ref()?;
                (event.stream_id.as_ref()?.invocation_id == invocation)
                    .then_some(event.sequence_number)
            }
            _ => None,
        })
        .collect()
}

fn markers(records: &[SegmentRecord]) -> Vec<Truncated> {
    records
        .iter()
        .filter_map(|record| match record.body.as_ref()? {
            segment_record::Body::Truncated(truncated) => Some(truncated.clone()),
            _ => None,
        })
        .collect()
}

/// A whole build, lifecycle events around a tool event stream, against a
/// segment store doing `behaviour`: every call returns OK, in order, and
/// without one tick of the clock, so nothing on the client's path waited for
/// the store.
async fn a_build_finishes_on_time(behaviour: Behaviour) -> Service {
    const EVENTS: i64 = 400;
    // Room for the whole build, so the only thing under test is the wait.
    let limits = SpoolLimits {
        spool_bytes: 1024 * 1024,
        ..SMALL
    };
    let service = serve(behaviour, limits);
    let began = Instant::now();
    // Bounded, so a build that waits on the store fails here instead of
    // never returning.
    let acknowledged = timeout(LONG, async {
        service
            .server
            .publish_lifecycle_event(Request::new(lifecycle_event("a", 1)))
            .await
            .expect("a lifecycle event is never refused for telemetry");
        let acknowledged = upload(&service.server, "a", 1..=EVENTS, 256)
            .await
            .expect("a stream is never failed for telemetry");
        service
            .server
            .publish_lifecycle_event(Request::new(lifecycle_event("a", 2)))
            .await
            .expect("a lifecycle event is never refused for telemetry");
        acknowledged
    })
    .await
    .expect("the build waited on the segment store");
    assert_eq!(acknowledged, (1..=EVENTS).collect::<Vec<_>>());
    assert_eq!(began.elapsed(), Duration::ZERO);
    service
}

#[nativelink_test(start_paused = true)]
async fn a_build_finishes_on_time_when_the_segment_store_is_slow() {
    let service = a_build_finishes_on_time(Behaviour::Sleep(Duration::from_secs(30))).await;
    // Late, and all of it.
    drop(service.spool);
    drop(service.server);
    timeout(LONG, service.sealer).await.unwrap().unwrap();
    let records = service.segments.records();
    assert_eq!(
        stored_tool_events(&records, "a"),
        (1..=400).collect::<Vec<_>>()
    );
    assert!(markers(&records).is_empty());
    assert_eq!(records.len(), 402, "400 tool events and 2 lifecycle events");
}

#[nativelink_test(start_paused = true)]
async fn a_build_finishes_on_time_when_the_segment_store_is_down() {
    let service = a_build_finishes_on_time(Behaviour::Hang).await;
    tokio::time::sleep(Duration::from_mins(10)).await;
    assert!(service.segments.written.lock().is_empty());
    // The build's events are held for when the store answers again.
    assert!(service.spool.held_bytes() > 400 * 256);
}

#[nativelink_test(start_paused = true)]
async fn a_build_finishes_on_time_when_the_segment_store_returns_errors() {
    let service = a_build_finishes_on_time(Behaviour::Fail).await;
    tokio::time::sleep(Duration::from_mins(10)).await;
    assert!(service.segments.written.lock().is_empty());

    // The store recovers and the build's events arrive, none twice.
    service.segments.set(Behaviour::Store);
    drop(service.spool);
    drop(service.server);
    timeout(LONG, service.sealer).await.unwrap().unwrap();
    let records = service.segments.records();
    assert_eq!(
        stored_tool_events(&records, "a"),
        (1..=400).collect::<Vec<_>>()
    );
    assert!(markers(&records).is_empty());
}

// What the spool is for: the same faults on the key store, which is written
// before the acknowledgement, fail the client's upload or make it wait.
#[nativelink_test(start_paused = true)]
async fn the_key_store_is_on_the_clients_path() {
    for (behaviour, fails) in [
        (Behaviour::Fail, true),
        (Behaviour::Sleep(Duration::from_secs(30)), false),
    ] {
        let keys = ScriptedStore::new(behaviour);
        let store_manager = StoreManager::new();
        store_manager
            .add_store(KEY_STORE, Store::new(keys.clone()))
            .unwrap();
        let server = BepServer::new(
            &BepConfig {
                store: Some(KEY_STORE.to_string()),
                segments: None,
            },
            &store_manager,
            None,
        )
        .unwrap();
        let began = Instant::now();
        let result = upload(&server, "a", 1..=3, 256).await;
        assert_eq!(result.is_err(), fails);
        assert!(began.elapsed() > Duration::ZERO);
    }
}

#[nativelink_test(start_paused = true)]
async fn a_spooled_event_is_stored_as_the_key_store_would_hold_it() {
    let service = serve(Behaviour::Store, SMALL);
    service
        .server
        .publish_lifecycle_event(Request::new(lifecycle_event("a", 1)))
        .await
        .unwrap();
    upload(&service.server, "a", 1..=1, 16).await.unwrap();
    service.segments.stored(1).await;

    let bodies: Vec<_> = service
        .segments
        .records()
        .into_iter()
        .map(|record| {
            assert!(record.received_unix_nanos > 0);
            record.body.unwrap()
        })
        .collect();
    assert_eq!(
        bodies,
        vec![
            segment_record::Body::Bep(BepEvent {
                version: 0,
                identity: String::new(),
                event: Some(bep_event::Event::LifecycleEvent(lifecycle_event("a", 1))),
            }),
            segment_record::Body::Bep(BepEvent {
                version: 0,
                identity: String::new(),
                event: Some(bep_event::Event::BuildToolEvent(tool_event("a", 1, 16))),
            }),
        ]
    );
}

// The spool is full: every event is still acknowledged at once, and what
// was not kept is named in a marker once the store takes writes again.
#[nativelink_test(start_paused = true)]
async fn a_full_spool_acknowledges_drops_and_marks() {
    const EVENTS: i64 = 200;
    let service = serve(Behaviour::Hang, SMALL);
    let began = Instant::now();
    // 200 KiB of events against a 64 KiB spool.
    let acknowledged = upload(&service.server, "a", 1..=EVENTS, 1024)
        .await
        .unwrap();
    // A lifecycle event larger than what is left of the budget meets the
    // same full spool. A small one may still fit: full is counted in bytes.
    service
        .server
        .publish_lifecycle_event(Request::new(PublishLifecycleEventRequest {
            project_id: "p".repeat(2048),
            ..lifecycle_event("a", 7)
        }))
        .await
        .unwrap();
    service
        .server
        .publish_lifecycle_event(Request::new(lifecycle_event("a", 8)))
        .await
        .unwrap();
    assert_eq!(acknowledged, (1..=EVENTS).collect::<Vec<_>>());
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert!(service.spool.held_bytes() <= SMALL.spool_bytes);

    service.segments.set(Behaviour::Store);
    drop(service.spool);
    drop(service.server);
    timeout(LONG, service.sealer).await.unwrap().unwrap();

    let records = service.segments.records();
    let stored = stored_tool_events(&records, "a");
    // A stream that loses events across several segments has a marker in
    // each; a reader adds them up.
    let (lifecycle, tool): (Vec<_>, Vec<_>) = markers(&records)
        .into_iter()
        .partition(|marker| marker.lifecycle);
    assert!(!tool.is_empty());
    for marker in tool.iter().chain(&lifecycle) {
        assert_eq!(
            (marker.build_id.as_str(), marker.invocation_id.as_str()),
            ("build", "a")
        );
    }

    // Kept or marked, never neither and never both.
    let dropped: u64 = tool.iter().map(|marker| marker.events).sum();
    assert!(!stored.is_empty() && (stored.len() as u64) < EVENTS as u64);
    assert_eq!(stored.len() as u64 + dropped, EVENTS as u64);
    assert!(tool.iter().map(|marker| marker.bytes).sum::<u64>() >= dropped * 1024);
    let mut marked_and_not_stored = 0;
    for sequence_number in 1..=EVENTS {
        let marked = tool.iter().any(|marker| {
            marker.first_sequence <= sequence_number && sequence_number <= marker.last_sequence
        });
        if !stored.contains(&sequence_number) {
            assert!(
                marked,
                "event {sequence_number} was acknowledged and is neither stored nor marked"
            );
            marked_and_not_stored += 1;
        }
    }
    assert_eq!(marked_and_not_stored, dropped);

    // Lifecycle events have their own sequence numbers and their own marker.
    let stored_lifecycle: Vec<_> = records
        .iter()
        .filter_map(|record| match record.body.as_ref()? {
            segment_record::Body::Bep(BepEvent {
                event: Some(bep_event::Event::LifecycleEvent(request)),
                ..
            }) => Some(request.build_event.as_ref()?.sequence_number),
            _ => None,
        })
        .collect();
    assert!(!stored_lifecycle.contains(&7));
    let lifecycle_dropped: u64 = lifecycle.iter().map(|marker| marker.events).sum();
    assert_eq!(stored_lifecycle.len() as u64 + lifecycle_dropped, 2);
    assert!(
        lifecycle
            .iter()
            .any(|marker| marker.first_sequence <= 7 && 7 <= marker.last_sequence)
    );
    assert!(lifecycle.iter().all(|marker| marker.first_sequence >= 7));
}

// Many builds at once against a store that takes nothing: together they hold
// one budget, and every one of them finishes on time.
#[nativelink_test(start_paused = true)]
async fn many_streams_share_one_byte_budget() {
    const STREAMS: usize = 32;
    const EVENTS: i64 = 100;
    let service = serve(Behaviour::Hang, SMALL);
    let began = Instant::now();
    let mut uploads = Vec::new();
    for stream in 0..STREAMS {
        let server = service.server.clone();
        let spool = service.spool.clone();
        uploads.push(tokio::spawn(async move {
            let invocation = format!("i{stream}");
            let acknowledged = upload(&server, &invocation, 1..=EVENTS, 512).await.unwrap();
            assert_eq!(acknowledged.len() as u64, EVENTS as u64);
            spool.held_bytes()
        }));
    }
    for upload in uploads {
        assert!(upload.await.unwrap() <= SMALL.spool_bytes);
    }
    assert_eq!(began.elapsed(), Duration::ZERO);
    // 1.6 MiB was acknowledged; one budget is held.
    assert!(service.spool.held_bytes() <= SMALL.spool_bytes);
    assert!(service.spool.held_bytes() > SMALL.spool_bytes / 2);

    service.segments.set(Behaviour::Store);
    drop(service.spool);
    drop(service.server);
    timeout(LONG, service.sealer).await.unwrap().unwrap();
    let records = service.segments.records();
    // Added up: a stream has a marker in every segment it lost events in.
    let mut marked: BTreeMap<String, u64> = BTreeMap::new();
    for marker in markers(&records) {
        *marked.entry(marker.invocation_id).or_default() += marker.events;
    }
    let mut kept = 0;
    for stream in 0..STREAMS {
        let invocation = format!("i{stream}");
        let stored = stored_tool_events(&records, &invocation);
        assert!(
            stored.is_sorted_by(|a, b| a < b),
            "{invocation} out of order"
        );
        kept += stored.len();
        assert_eq!(
            stored.len() as u64 + marked.get(&invocation).copied().unwrap_or(0),
            EVENTS as u64,
            "{invocation}: stored and marked do not add up to what was acknowledged"
        );
    }
    // What was kept fits the budget that held it.
    assert!(kept * 512 <= SMALL.spool_bytes);
}

// The largest event there is room for is stored as a segment of its own; a
// larger one is acknowledged like any other, dropped and marked. Neither is
// an error to the client.
#[nativelink_test(start_paused = true)]
async fn the_largest_event_is_bounded_by_the_spool_and_never_refused() {
    let service = serve(Behaviour::Store, SMALL);
    // Just under the budget: the payload, some framing, and the fixed charge.
    let fits = SMALL.spool_bytes - 256;
    let acknowledged = upload(&service.server, "a", 1..=1, fits).await.unwrap();
    assert_eq!(acknowledged, vec![1]);
    service.segments.stored(1).await;
    assert_eq!(
        stored_tool_events(&service.segments.records(), "a"),
        vec![1]
    );

    let began = Instant::now();
    let acknowledged = upload(&service.server, "a", 2..=2, SMALL.spool_bytes)
        .await
        .unwrap();
    assert_eq!(acknowledged, vec![2]);
    assert_eq!(began.elapsed(), Duration::ZERO);
    service.segments.stored(2).await;
    let records = service.segments.records();
    assert_eq!(stored_tool_events(&records, "a"), vec![1]);
    let found = markers(&records);
    assert_eq!(found.len(), 1);
    assert_eq!(
        (
            found[0].first_sequence,
            found[0].last_sequence,
            found[0].events
        ),
        (2, 2, 1)
    );
    assert!(found[0].bytes > SMALL.spool_bytes as u64);
}

// The process is killed in the middle of a build with acknowledged events
// held, and the client carries on against its replacement.
#[nativelink_test(start_paused = true)]
async fn a_restart_in_the_middle_of_a_build() {
    let segments = ScriptedStore::new(Behaviour::Store);
    let first = serve_on(&segments, None, SMALL);
    upload(&first.server, "a", 1..=3, 64).await.unwrap();
    segments.stored(1).await;
    // Acknowledged, held, and gone with the process.
    upload(&first.server, "a", 4..=6, 64).await.unwrap();
    first.sealer.abort();
    drop(first.sealer.await);
    drop(first.server);

    // The client was acknowledged up to 6, so it sends on from 7.
    let second = serve_on(&segments, None, SMALL);
    upload(&second.server, "a", 7..=9, 64).await.unwrap();
    segments.stored(2).await;

    let records = segments.records();
    let mut stored = stored_tool_events(&records, "a");
    stored.sort_unstable();
    // Nothing is replayed, nothing is stored twice, and what was held is a
    // gap with no marker: the sequence numbers are how a reader sees it.
    assert_eq!(stored, vec![1, 2, 3, 7, 8, 9]);
    assert!(markers(&records).is_empty());
    assert_eq!(
        segments.boot_ids().len(),
        2,
        "each start writes under its own id"
    );
}

#[nativelink_test(start_paused = true)]
async fn a_clean_shutdown_in_the_middle_of_a_build_stores_what_was_acknowledged() {
    let service = serve(Behaviour::Store, SMALL);
    upload(&service.server, "a", 1..=6, 64).await.unwrap();
    // As the binary does on SIGTERM: it keeps its own guard, announces
    // shutdown with a clone, waits for every holder below it, and exits.
    let mut binary_guard = ShutdownGuard::default();
    service.shutdown_tx.send(binary_guard.clone()).unwrap();
    binary_guard.wait_for(Priority::P0).await;
    // `process::exit` runs here: what is not stored by now never is.
    assert_eq!(
        stored_tool_events(&service.segments.records(), "a"),
        vec![1, 2, 3, 4, 5, 6]
    );
}

/// Starts the binary's SIGTERM sequence, and returns once the spool has
/// stopped taking events.
async fn stop_taking_events(service: &Service) -> JoinHandle<ShutdownGuard> {
    let shutdown_tx = service.shutdown_tx.clone();
    let exit = background_spawn!("binary_exit", async move {
        let mut binary_guard = ShutdownGuard::default();
        shutdown_tx.send(binary_guard.clone()).unwrap();
        binary_guard.wait_for(Priority::P0).await;
        binary_guard
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    exit
}

// On a server that serves only build events nothing else holds the exit, so
// the spool stops at once on SIGTERM while streams carry on. An event that
// arrives after it would be acknowledged and never stored; the client is
// told to send it again instead, and does so to another server.
#[nativelink_test(start_paused = true)]
async fn an_event_after_the_spool_stops_is_refused_for_the_client_to_send_again() {
    let service = serve(Behaviour::Sleep(Duration::from_secs(2)), SMALL);
    assert_eq!(
        upload(&service.server, "a", 1..=3, 64).await.unwrap(),
        vec![1, 2, 3]
    );
    let exit = stop_taking_events(&service).await;
    assert!(
        !exit.is_finished(),
        "the last segment is still being written"
    );

    let status = upload(&service.server, "a", 4..=6, 64).await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    let status = service
        .server
        .publish_lifecycle_event(Request::new(lifecycle_event("a", 2)))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");

    let _binary_guard = timeout(LONG, exit).await.unwrap().unwrap();
    // `process::exit` runs here: every event acknowledged is stored.
    let records = service.segments.records();
    assert_eq!(stored_tool_events(&records, "a"), vec![1, 2, 3]);
    assert!(markers(&records).is_empty());
}

// With the key store as well, the key store still holds an event the
// stopped spool refuses, so it is acknowledged as before.
#[nativelink_test(start_paused = true)]
async fn an_event_after_the_spool_stops_is_still_written_to_the_key_store() {
    let segments = ScriptedStore::new(Behaviour::Sleep(Duration::from_secs(2)));
    let keys = ScriptedStore::new(Behaviour::Store);
    let service = serve_on(&segments, Some(&keys), SMALL);
    let exit = stop_taking_events(&service).await;

    assert_eq!(
        upload(&service.server, "a", 1..=2, 64).await.unwrap(),
        vec![1, 2]
    );
    let mut written: Vec<_> = keys
        .written
        .lock()
        .iter()
        .map(|(key, _)| key.clone())
        .collect();
    written.sort();
    assert_eq!(
        written,
        vec!["BepEvent:be:build:a:1", "BepEvent:be:build:a:2"]
    );
    drop(timeout(LONG, exit).await.unwrap().unwrap());
    assert!(segments.records().is_empty());
}

// Both destinations configured, as while a reader of segments is compared
// with the reader of keys: both are written, the acknowledgement waits for
// the key store as before, and the segment store still cannot fail a build.
#[nativelink_test(start_paused = true)]
async fn with_both_destinations_the_key_store_is_still_waited_for() {
    let segments = ScriptedStore::new(Behaviour::Hang);
    let keys = ScriptedStore::new(Behaviour::Sleep(Duration::from_millis(10)));
    let service = serve_on(&segments, Some(&keys), SMALL);
    let began = Instant::now();
    service
        .server
        .publish_lifecycle_event(Request::new(lifecycle_event("a", 1)))
        .await
        .unwrap();
    let acknowledged = upload(&service.server, "a", 1..=5, 64).await.unwrap();
    assert_eq!(acknowledged, vec![1, 2, 3, 4, 5]);
    assert!(began.elapsed() >= Duration::from_millis(60));

    let mut written: Vec<_> = keys
        .written
        .lock()
        .iter()
        .map(|(key, _)| key.clone())
        .collect();
    written.sort();
    assert_eq!(
        written,
        vec![
            "BepEvent:be:build:a:1",
            "BepEvent:be:build:a:2",
            "BepEvent:be:build:a:3",
            "BepEvent:be:build:a:4",
            "BepEvent:be:build:a:5",
            "BepEvent:le:build:a:1",
        ]
    );
    // The same six events are in the spool, for the segment store.
    assert!(service.spool.held_bytes() > 6 * 64);

    segments.set(Behaviour::Store);
    drop(service.spool);
    drop(service.server);
    timeout(LONG, service.sealer).await.unwrap().unwrap();
    assert_eq!(
        stored_tool_events(&segments.records(), "a"),
        vec![1, 2, 3, 4, 5]
    );
    assert_eq!(segments.records().len(), 6);
}

// An event the client sent wrong is still the client's error.
#[nativelink_test(start_paused = true)]
async fn a_malformed_event_is_still_refused() {
    let service = serve(Behaviour::Store, SMALL);
    let (tx, body) = ChannelBody::new();
    let mut codec = ProstCodec::<PublishBuildToolEventStreamRequest, _>::default();
    let stream = Streaming::new_request(codec.decoder(), body, None, None);
    let mut responses = service
        .server
        .publish_build_tool_event_stream(Request::new(stream))
        .await
        .unwrap()
        .into_inner();
    let request = PublishBuildToolEventStreamRequest {
        ordered_build_event: None,
        ..tool_event("a", 1, 16)
    };
    tx.send(Frame::data(encode_stream_proto(&request).unwrap()))
        .await
        .unwrap();
    let status = responses.next().await.unwrap().unwrap_err();
    // The status the key store path has always given for this; unchanged.
    assert_eq!(status.code(), Code::Internal);
    assert!(
        status
            .message()
            .contains("Expected ordered_build_event to be set")
    );
    assert_eq!(service.spool.held_bytes(), 0);

    let status = service
        .server
        .publish_lifecycle_event(Request::new(PublishLifecycleEventRequest {
            build_event: None,
            ..lifecycle_event("a", 1)
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Internal);
    assert!(status.message().contains("Expected build_event to be set"));
}

async fn memory_store_manager(names: &[&str]) -> Arc<StoreManager> {
    let store_manager = Arc::new(StoreManager::new());
    for name in names {
        let store = store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await
        .unwrap();
        store_manager.add_store(name, store).unwrap();
    }
    store_manager
}

#[nativelink_test]
async fn a_service_with_nowhere_to_put_events_is_refused() {
    let store_manager = memory_store_manager(&[]).await;
    let err = BepServer::new(
        &BepConfig {
            store: None,
            segments: None,
        },
        &store_manager,
        None,
    )
    .unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);
    assert!(
        err.to_string().contains("'store', 'segments' or both"),
        "{err}"
    );
}

#[nativelink_test]
async fn segments_and_the_spool_are_given_together() {
    let store_manager = memory_store_manager(&[KEY_STORE, SEGMENT_STORE]).await;
    let segments = BepSegmentsConfig {
        store: SEGMENT_STORE.to_string(),
        pointers: None,
        spool_directory: None,
    };
    // Configured, and no spool handed in: events would go nowhere.
    let err = BepServer::new(
        &BepConfig {
            store: Some(KEY_STORE.to_string()),
            segments: Some(segments.clone()),
        },
        &store_manager,
        None,
    )
    .unwrap_err();
    assert_eq!(err.code, Code::Internal);

    let (spool, _sealer) =
        segment_spool(&segments, &store_manager, SpoolLimits::default()).unwrap();
    let err = BepServer::new(
        &BepConfig {
            store: Some(KEY_STORE.to_string()),
            segments: None,
        },
        &store_manager,
        Some(spool.clone()),
    )
    .unwrap_err();
    assert_eq!(err.code, Code::Internal);

    BepServer::new(
        &BepConfig {
            store: None,
            segments: Some(segments),
        },
        &store_manager,
        Some(spool),
    )
    .unwrap();
}

#[nativelink_test]
async fn a_segments_block_naming_a_wrong_store_is_refused_by_name() {
    let store_manager = memory_store_manager(&[SEGMENT_STORE, "not_redis"]).await;
    let err = segment_spool(
        &BepSegmentsConfig {
            store: "missing".to_string(),
            pointers: None,
            spool_directory: None,
        },
        &store_manager,
        SpoolLimits::default(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("'segments.store': 'missing'"),
        "{err}"
    );

    let err = segment_spool(
        &BepSegmentsConfig {
            store: SEGMENT_STORE.to_string(),
            pointers: Some("missing".to_string()),
            spool_directory: None,
        },
        &store_manager,
        SpoolLimits::default(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("'segments.pointers': 'missing'"),
        "{err}"
    );

    let err = segment_spool(
        &BepSegmentsConfig {
            store: SEGMENT_STORE.to_string(),
            pointers: Some("not_redis".to_string()),
            spool_directory: None,
        },
        &store_manager,
        SpoolLimits::default(),
    )
    .unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);
    assert!(
        err.to_string()
            .contains("'segments.pointers': 'not_redis' must be a Redis store"),
        "{err}"
    );
}
