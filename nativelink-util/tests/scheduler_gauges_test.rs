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

//! The scheduler's gauges carry the names and attributes dashboards read.
//! In a binary of its own: the meter provider is process wide and the
//! instruments bind to it on first use.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, UNIX_EPOCH};

use nativelink_util::instant_wrapper::sample_steady_clock;
use nativelink_util::metrics::{
    record_steady_minus_wall, record_unsatisfiable_queued, record_unsatisfiable_remembered,
};
use opentelemetry::metrics::{
    Gauge, InstrumentBuilder, InstrumentProvider, Meter, MeterProvider, SyncInstrument,
};
use opentelemetry::{InstrumentationScope, KeyValue, global};
use parking_lot::Mutex;
use pretty_assertions::assert_eq;

/// The last value of each gauge by name and attributes, `name{key=value}`.
#[derive(Clone, Default)]
struct Gauges(Arc<Mutex<BTreeMap<String, String>>>);

struct Recorder {
    name: String,
    gauges: Gauges,
}

impl Recorder {
    fn set(&self, value: String, attributes: &[KeyValue]) {
        let attributes: Vec<_> = attributes
            .iter()
            .map(|attribute| format!("{}={}", attribute.key, attribute.value))
            .collect();
        self.gauges
            .0
            .lock()
            .insert(format!("{}{{{}}}", self.name, attributes.join(",")), value);
    }
}

impl SyncInstrument<u64> for Recorder {
    fn measure(&self, value: u64, attributes: &[KeyValue]) {
        self.set(value.to_string(), attributes);
    }
}

impl SyncInstrument<i64> for Recorder {
    fn measure(&self, value: i64, attributes: &[KeyValue]) {
        self.set(value.to_string(), attributes);
    }
}

impl MeterProvider for Gauges {
    fn meter_with_scope(&self, _scope: InstrumentationScope) -> Meter {
        Meter::new(Arc::new(self.clone()))
    }
}

impl InstrumentProvider for Gauges {
    fn u64_gauge(&self, builder: InstrumentBuilder<'_, Gauge<u64>>) -> Gauge<u64> {
        Gauge::new(Arc::new(Recorder {
            name: builder.name.to_string(),
            gauges: self.clone(),
        }))
    }

    fn i64_gauge(&self, builder: InstrumentBuilder<'_, Gauge<i64>>) -> Gauge<i64> {
        Gauge::new(Arc::new(Recorder {
            name: builder.name.to_string(),
            gauges: self.clone(),
        }))
    }
}

/// One provider for every test here, set before any instrument binds.
static GAUGES: LazyLock<Gauges> = LazyLock::new(|| {
    let gauges = Gauges::default();
    global::set_meter_provider(gauges.clone());
    gauges
});

fn gauge(name: &str) -> Vec<(String, String)> {
    GAUGES
        .0
        .lock()
        .iter()
        .filter(|(key, _)| key.split('{').next() == Some(name))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// What a timeout would fail and what waits for a shape the scheduler has
/// had are two gauges, neither with attributes, so a sum of the first is
/// still what the timeout would fail.
#[test]
fn unsatisfiable_and_remembered_are_separate_gauges() {
    LazyLock::force(&GAUGES);
    record_unsatisfiable_queued(3);
    record_unsatisfiable_remembered(5);
    assert_eq!(
        gauge("scheduler.unsatisfiable.queued"),
        vec![(
            "scheduler.unsatisfiable.queued{}".to_string(),
            "3".to_string()
        )]
    );
    assert_eq!(
        gauge("scheduler.unsatisfiable.remembered"),
        vec![(
            "scheduler.unsatisfiable.remembered{}".to_string(),
            "5".to_string()
        )]
    );
}

/// The steady clock less the wall clock, signed, in milliseconds; sampled
/// as the two are read together.
#[test]
fn the_steady_clock_is_measured_against_the_wall_clock() {
    LazyLock::force(&GAUGES);
    let name = "scheduler.clock.steady_minus_wall";
    let at = |secs| UNIX_EPOCH + Duration::from_secs(secs);
    record_steady_minus_wall(at(1_000), at(997));
    assert_eq!(
        gauge(name),
        vec![(format!("{name}{{}}"), "3000".to_string())]
    );
    record_steady_minus_wall(at(1_000), at(1_002));
    assert_eq!(
        gauge(name),
        vec![(format!("{name}{{}}"), "-2000".to_string())]
    );

    let (steady, wall) = sample_steady_clock();
    let apart = match steady.duration_since(wall) {
        Ok(ahead) => i64::try_from(ahead.as_millis()).unwrap(),
        Err(behind) => -i64::try_from(behind.duration().as_millis()).unwrap(),
    };
    assert_eq!(
        gauge(name),
        vec![(format!("{name}{{}}"), apart.to_string())]
    );
}
