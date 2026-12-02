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

//! Best fit by summed leftover against best fit by shape, on a fleet of
//! mixed worker shapes taking lopsided actions and on a fleet of one shape
//! taking the same actions: how many workers each rule uses and how long
//! actions wait.

use core::time::Duration;
use std::collections::{BTreeSet, HashMap};

use nativelink_config::schedulers::{
    BestFitScore, PropertyType, SimpleSpec, WorkerAllocationStrategy,
};
use nativelink_error::Error;
use nativelink_scheduler::api_worker_scheduler::SHAPE_FIT_UNDER_DIMENSION;
use nativelink_sim::{Action, Backend, Event, Report, Scenario, Step, WorkerSpec};

const GIB: u64 = 1 << 20;

/// A worker of `cores` and `gib` of memory, packed by its numbers alone.
fn worker(cores: u64, gib: u64) -> WorkerSpec {
    WorkerSpec::default()
        .max_inflight(64)
        .property("cpu_count", &(cores * 1000).to_string())
        .property("memory_kb", &(gib * GIB).to_string())
}

/// The lopsided mix: memory heavy, CPU heavy and small, in turn.
fn action(seed: u32, run_ms: u64) -> Action {
    let (millicores, memory_kb) = match seed % 3 {
        0 => (500, 36 * GIB),
        1 => (6000, GIB),
        _ => (500, 1_310_720),
    };
    Action::new(seed)
        .run_ms(run_ms)
        .property("cpu_count", &millicores.to_string())
        .property("memory_kb", &memory_kb.to_string())
}

#[derive(Debug, Clone, Copy)]
struct Measured {
    workers_used: usize,
    mean_queue_ms: u64,
    max_queue_ms: u64,
    last_end_ms: u64,
}

impl core::fmt::Display for Measured {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{:>2} workers, queue mean {:>5} ms max {:>5} ms, last end {:>5} ms",
            self.workers_used, self.mean_queue_ms, self.max_queue_ms, self.last_end_ms
        )
    }
}

fn measure(report: &Report) -> Measured {
    let mut submitted: HashMap<String, u64> = HashMap::new();
    let mut started: HashMap<String, u64> = HashMap::new();
    let mut used = BTreeSet::new();
    let mut last_end_ms = 0;
    for record in &report.records {
        match &record.event {
            Event::Submit { action, .. } => {
                submitted.entry(action.clone()).or_insert(record.at_ms);
            }
            Event::ExecStart { worker, action, .. } => {
                started.entry(action.clone()).or_insert(record.at_ms);
                used.insert(worker.clone());
            }
            Event::ExecEnd { .. } => last_end_ms = last_end_ms.max(record.at_ms),
            _ => {}
        }
    }
    let waits: Vec<u64> = submitted
        .iter()
        .map(|(action, at)| started.get(action).map_or(u64::MAX, |start| start - at))
        .collect();
    assert!(
        waits.iter().all(|wait| *wait != u64::MAX),
        "an action never started\n{}",
        report.tail(80)
    );
    Measured {
        workers_used: used.len(),
        mean_queue_ms: waits.iter().sum::<u64>() / waits.len().max(1) as u64,
        max_queue_ms: waits.iter().copied().max().unwrap_or(0),
        last_end_ms,
    }
}

/// `count` actions arriving `every_ms` apart, on `fleet`, ranked by `score`.
fn run(
    fleet: &[(usize, WorkerSpec)],
    count: u32,
    every_ms: u64,
    run_ms: u64,
    score: BestFitScore,
) -> Result<Measured, Error> {
    let mut scenario = Scenario::new("shape-fit", 7)
        .settle(Duration::from_mins(10))
        .spec(move |spec: &mut SimpleSpec| {
            spec.allocation_strategy = WorkerAllocationStrategy::BestFit;
            spec.best_fit_score = Some(score);
            let properties = spec
                .supported_platform_properties
                .get_or_insert_with(Default::default);
            for name in ["cpu_count", "memory_kb"] {
                properties.insert(name.to_string(), PropertyType::Minimum);
            }
        });
    for (count, spec) in fleet {
        scenario = scenario.workers(*count, spec.clone());
    }
    for seed in 0..count {
        scenario = scenario.at(
            1_000 + u64::from(seed) * every_ms,
            Step::execute(&format!("op{seed}"), action(seed, run_ms)),
        );
    }
    let report = scenario.run_on(Backend::Memory)?;
    Ok(measure(&report))
}

fn mixed() -> Vec<(usize, WorkerSpec)> {
    vec![
        (4, worker(16, 64)),
        (4, worker(8, 128)),
        (4, worker(32, 32)),
    ]
}

fn one_shape() -> Vec<(usize, WorkerSpec)> {
    vec![(12, worker(16, 64))]
}

/// The comparison behind `SHAPE_FIT_UNDER_DIMENSION`: shape-aware fit is
/// the default under `shape: dimension` only if, on the mixed fleet, it is
/// no worse on workers used and queue time under every load and better on
/// one, and on the fleet of one shape it is no worse on either.
#[test]
fn shape_fit_against_leftover() -> Result<(), Error> {
    let no_worse = |shape: &Measured, leftover: &Measured| {
        shape.workers_used <= leftover.workers_used && shape.mean_queue_ms <= leftover.mean_queue_ms
    };
    let better = |shape: &Measured, leftover: &Measured| {
        shape.workers_used < leftover.workers_used || shape.mean_queue_ms < leftover.mean_queue_ms
    };
    let (mut mixed_gains, mut mixed_loses, mut one_shape_loses) = (false, false, false);
    for (fleet_name, fleet) in [("mixed", mixed()), ("one shape", one_shape())] {
        for (load, count, every_ms, run_ms) in [
            ("light", 60, 200, 4_000),
            ("medium", 120, 50, 5_000),
            ("heavy", 240, 20, 6_000),
        ] {
            let leftover = run(&fleet, count, every_ms, run_ms, BestFitScore::Leftover)?;
            let shape = run(&fleet, count, every_ms, run_ms, BestFitScore::Shape)?;
            eprintln!(
                "{fleet_name:>9} {load:>6}  leftover {leftover}\n{:>18}shape    {shape}",
                ""
            );
            if fleet_name == "mixed" {
                mixed_gains |= better(&shape, &leftover);
                mixed_loses |= !no_worse(&shape, &leftover);
            } else {
                one_shape_loses |= !no_worse(&shape, &leftover);
            }
        }
    }
    let verdict = mixed_gains && !mixed_loses && !one_shape_loses;
    assert_eq!(
        SHAPE_FIT_UNDER_DIMENSION, verdict,
        "the default under shape: dimension must follow the comparison"
    );
    Ok(())
}
