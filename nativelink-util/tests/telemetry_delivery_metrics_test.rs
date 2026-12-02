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

//! The metrics of telemetry delivery are recorded where they say, with the
//! values they say. One test, in a binary of its own: the meter provider is
//! process wide and the instruments bind to it on first use.

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::Arc;

use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    BepEvent, Event, OriginEvent, ResponseEvent, event, response_event, segment_record,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::ActionResourceUsage;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::health_utils::HealthStatusIndicator;
use nativelink_util::origin_event::{publish_origin_event, reserve_origin_event};
use nativelink_util::origin_event_publisher::OriginEventPublisher;
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::store_trait::{RemoveCallback, Store, StoreDriver, StoreKey, UploadSizeInfo};
use nativelink_util::telemetry_spool::{
    Refused, SegmentPointer, SegmentPointers, SpoolLimits, TelemetrySpool,
};
use nativelink_util::{background_spawn, default_health_status_indicator};
use opentelemetry::metrics::{
    Counter, InstrumentBuilder, InstrumentProvider, Meter, MeterProvider, SyncInstrument,
    UpDownCounter,
};
use opentelemetry::{InstrumentationScope, KeyValue, global};
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;
use tonic::async_trait;

/// Sums every measurement by instrument name and attributes.
#[derive(Clone, Default)]
struct Recorded(Arc<Mutex<BTreeMap<String, i64>>>);

impl Recorded {
    /// The sum for `name` with exactly `attributes`, written `key=value`.
    fn get(&self, name: &str, attributes: &str) -> i64 {
        self.0
            .lock()
            .get(&format!("{name}{{{attributes}}}"))
            .copied()
            .unwrap_or(0)
    }
}

struct Instrument {
    name: String,
    recorded: Recorded,
}

impl Instrument {
    fn add(&self, change: i64, attributes: &[KeyValue]) {
        let attributes: Vec<_> = attributes
            .iter()
            .map(|attribute| format!("{}={}", attribute.key, attribute.value))
            .collect();
        *self
            .recorded
            .0
            .lock()
            .entry(format!("{}{{{}}}", self.name, attributes.join(",")))
            .or_default() += change;
    }
}

impl SyncInstrument<u64> for Instrument {
    fn measure(&self, change: u64, attributes: &[KeyValue]) {
        self.add(i64::try_from(change).unwrap(), attributes);
    }
}

impl SyncInstrument<i64> for Instrument {
    fn measure(&self, change: i64, attributes: &[KeyValue]) {
        self.add(change, attributes);
    }
}

impl MeterProvider for Recorded {
    fn meter_with_scope(&self, _scope: InstrumentationScope) -> Meter {
        Meter::new(Arc::new(self.clone()))
    }
}

impl InstrumentProvider for Recorded {
    fn u64_counter(&self, builder: InstrumentBuilder<'_, Counter<u64>>) -> Counter<u64> {
        Counter::new(Arc::new(Instrument {
            name: builder.name.to_string(),
            recorded: self.clone(),
        }))
    }

    fn i64_up_down_counter(
        &self,
        builder: InstrumentBuilder<'_, UpDownCounter<i64>>,
    ) -> UpDownCounter<i64> {
        UpDownCounter::new(Arc::new(Instrument {
            name: builder.name.to_string(),
            recorded: self.clone(),
        }))
    }
}

/// Fails every write while told to; keeps nothing.
#[derive(Debug, MetricsComponent)]
struct SwitchStore {
    fail: AtomicBool,
}

#[async_trait]
impl StoreDriver for SwitchStore {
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
        _key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        _upload_size: UploadSizeInfo,
    ) -> Result<u64, Error> {
        let data = reader.consume(None).await?;
        if self.fail.load(Ordering::SeqCst) {
            return Err(make_err!(Code::Unavailable, "the store is down"));
        }
        Ok(data.len() as u64)
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        Err(make_err!(Code::NotFound, "SwitchStore keeps nothing"))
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

default_health_status_indicator!(SwitchStore);

#[derive(Debug)]
struct DownPointers;

#[async_trait]
impl SegmentPointers for DownPointers {
    async fn announce(&self, _pointer: &SegmentPointer) -> Result<(), Error> {
        Err(make_err!(Code::Unavailable, "the pointer stream is down"))
    }
}

fn event(size: usize) -> segment_record::Body {
    segment_record::Body::Bep(BepEvent {
        version: 0,
        identity: "x".repeat(size),
        event: None,
    })
}

const LIMITS: SpoolLimits = SpoolLimits {
    spool_bytes: 64 * 1024,
    segment_bytes: 8 * 1024,
    seal_age: Duration::from_secs(2),
};
const LONG: Duration = Duration::from_hours(1);

fn shut_down(shutdown_tx: &broadcast::Sender<ShutdownGuard>) {
    shutdown_tx.send(ShutdownGuard::default()).unwrap();
}

#[nativelink_test(start_paused = true)]
async fn telemetry_delivery_metrics_are_recorded() {
    let recorded = Recorded::default();
    global::set_meter_provider(recorded.clone());

    // Origin events refused at the queue, by reason and by kind.
    let usage_event = || OriginEvent {
        event: Some(Event {
            event: Some(event::Event::Response(ResponseEvent {
                event: Some(response_event::Event::ActionResourceUsage(
                    ActionResourceUsage::default(),
                )),
            })),
        }),
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel::<OriginEvent>(1);
    assert!(publish_origin_event(&tx, OriginEvent::default()));
    assert!(!publish_origin_event(&tx, OriginEvent::default()));
    assert!(!publish_origin_event(&tx, usage_event()));
    assert!(reserve_origin_event(&tx, "scheduler_start_execute").is_none());
    drop(rx);
    assert!(!publish_origin_event(&tx, usage_event()));
    let dropped = "telemetry.origin_events.dropped";
    let by = |reason: &str, kind: &str| {
        recorded.get(
            dropped,
            &format!("telemetry.drop.reason={reason},telemetry.event.kind={kind}"),
        )
    };
    assert_eq!(by("full", "other"), 1);
    assert_eq!(by("full", "action_resource_usage"), 1);
    assert_eq!(by("full", "scheduler_start_execute"), 1);
    assert_eq!(by("closed", "action_resource_usage"), 1);

    // Origin events the publisher gave up: a batch of three, refused by the
    // store on every attempt.
    let down = Arc::new(SwitchStore {
        fail: AtomicBool::new(true),
    });
    let (tx, rx) = mpsc::channel::<OriginEvent>(8);
    let (shutdown_tx, _) = broadcast::channel(1);
    for _ in 0..2 {
        tx.send(usage_event()).await.unwrap();
    }
    tx.send(OriginEvent::default()).await.unwrap();
    drop(tx);
    let publisher = OriginEventPublisher::new(Store::new(down), rx, shutdown_tx);
    timeout(LONG, publisher.run()).await.unwrap();
    assert_eq!(by("store_failed", "action_resource_usage"), 2);
    assert_eq!(by("store_failed", "other"), 1);

    // The spool: what it holds goes up at a push and back down once stored.
    let store = Arc::new(SwitchStore {
        fail: AtomicBool::new(false),
    });
    let (spool, sealer) = TelemetrySpool::new(Store::new(store.clone()), None, "pod", LIMITS);
    let (shutdown_tx, _) = broadcast::channel(1);
    let running = background_spawn!("telemetry_sealer", sealer.run(&shutdown_tx));
    for _ in 0..3 {
        spool.try_push(event(100)).unwrap();
    }
    assert_eq!(recorded.get("telemetry.spool.records", ""), 3);
    assert_eq!(
        recorded.get("telemetry.spool.bytes", ""),
        i64::try_from(spool.held_bytes()).unwrap()
    );
    assert!(spool.held_bytes() > 300);
    tokio::time::sleep(LIMITS.seal_age * 2).await;
    assert_eq!(spool.held_bytes(), 0);
    assert_eq!(recorded.get("telemetry.spool.records", ""), 0);
    assert_eq!(recorded.get("telemetry.spool.bytes", ""), 0);
    let segments = "telemetry.segments";
    assert_eq!(recorded.get(segments, "telemetry.segment.result=stored"), 1);

    // Dropped at a full spool.
    spool.truncated("build", "invocation", false, 4, 700);
    spool.truncated("build", "invocation", false, 5, 300);
    assert_eq!(recorded.get("telemetry.spool.truncated.events", ""), 2);
    assert_eq!(recorded.get("telemetry.spool.truncated.bytes", ""), 1000);
    tokio::time::sleep(LIMITS.seal_age * 2).await;
    assert_eq!(
        recorded.get(segments, "telemetry.segment.result=stored"),
        2,
        "the marker's segment"
    );

    // Failed attempts, then given up at shutdown; still nothing held after.
    store.fail.store(true, Ordering::SeqCst);
    spool.try_push(event(100)).unwrap();
    tokio::time::sleep(LIMITS.seal_age * 2).await;
    let failed = recorded.get(segments, "telemetry.segment.result=write_failed");
    assert!(failed >= 1, "{failed} failed attempts");
    assert_eq!(recorded.get("telemetry.spool.records", ""), 1);
    let held = i64::try_from(spool.held_bytes()).unwrap();
    assert_eq!(recorded.get("telemetry.spool.lost.events", ""), 0);
    shut_down(&shutdown_tx);
    timeout(LONG, running).await.unwrap().unwrap();
    assert_eq!(recorded.get(segments, "telemetry.segment.result=lost"), 1);
    // The segment's one event, and its bytes as the spool charged them.
    assert_eq!(recorded.get("telemetry.spool.lost.events", ""), 1);
    assert_eq!(recorded.get("telemetry.spool.lost.bytes", ""), held);
    assert_eq!(recorded.get("telemetry.spool.records", ""), 0);
    assert_eq!(recorded.get("telemetry.spool.bytes", ""), 0);

    // Refused once stopped: not a drop for room, and not marked.
    assert_eq!(spool.try_push(event(100)), Err(Refused::Closed));
    assert_eq!(recorded.get("telemetry.spool.refused.events", ""), 1);
    assert_eq!(recorded.get("telemetry.spool.truncated.events", ""), 2);

    // A stored segment that was never announced.
    store.fail.store(false, Ordering::SeqCst);
    let (spool, sealer) = TelemetrySpool::new(
        Store::new(store.clone()),
        Some(Arc::new(DownPointers)),
        "pod",
        LIMITS,
    );
    let (shutdown_tx, _) = broadcast::channel(1);
    let running = background_spawn!("telemetry_sealer", sealer.run(&shutdown_tx));
    spool.try_push(event(100)).unwrap();
    tokio::time::sleep(LIMITS.seal_age * 2).await;
    assert_eq!(recorded.get(segments, "telemetry.segment.result=stored"), 3);
    assert_eq!(recorded.get("telemetry.pointers.dropped", ""), 0);
    shut_down(&shutdown_tx);
    timeout(LONG, running).await.unwrap().unwrap();
    assert_eq!(recorded.get("telemetry.pointers.dropped", ""), 1);

    // Origin events sent to a spool with no room: dropped, by kind.
    let (spool, _sealer) = TelemetrySpool::new(
        Store::new(store.clone()),
        None,
        "pod",
        SpoolLimits {
            spool_bytes: 64,
            ..LIMITS
        },
    );
    let (tx, rx) = mpsc::channel(4);
    tx.send(usage_event()).await.unwrap();
    drop(tx);
    let before = by("full", "action_resource_usage");
    let (shutdown_tx, _) = broadcast::channel(1);
    timeout(
        LONG,
        OriginEventPublisher::with_spool(spool, rx, shutdown_tx).run(),
    )
    .await
    .unwrap();
    assert_eq!(by("full", "action_resource_usage"), before + 1);
}
