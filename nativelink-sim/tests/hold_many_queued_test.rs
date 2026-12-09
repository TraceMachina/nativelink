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

//! Many large actions queued behind a fleet kept full by small ones, with
//! one large action already running. The real scheduler and real workers
//! run in virtual time; the test reads how long each large action waited.

use core::time::Duration;
use std::collections::BTreeMap;

use nativelink_config::schedulers::{PropertyType, ReservationHoldSpec};
use nativelink_error::Error;
use nativelink_sim::{Action, Backend, Event, Outcome, Report, Scenario, Step, WorkerSpec};

const WORKERS: usize = 12;
/// A worker fits six small actions; a big one takes four of the six.
const WORKER_KB: u64 = 60;
const SMALL_KB: u64 = 10;
const BIG_KB: u64 = 40;
const SMALL_RUN_MS: u64 = 20_000;
const BIG_RUN_MS: u64 = 60_000;
const HOLD_AFTER_S: u64 = 30;
const MAX_HELD_WORKERS: usize = 3;
/// Big actions queued behind the one that runs from the start.
const QUEUED_BIGS: u32 = 10;

/// When the queued big actions and the small ones are submitted.
struct Arrivals {
    name: &'static str,
    /// Small actions submitted with the first big one, older than the
    /// queued ones.
    smalls_first: u32,
    bigs_from_ms: u64,
    smalls: u32,
    smalls_from_ms: u64,
    smalls_every_ms: u64,
}

/// A steady stream: the fleet finishes 3.6 small actions a second and four
/// arrive, for 700 s. The big actions join 15 s in.
const DRIP: Arrivals = Arrivals {
    name: "hold-many-queued",
    smalls_first: 0,
    bigs_from_ms: 15_000,
    smalls: 2_800,
    smalls_from_ms: 0,
    smalls_every_ms: 250,
};

/// A build: enough small actions to fill the fleet beside the first big
/// one, the other big actions a second later, and 1,928 more small ones
/// over the next twenty seconds. Every one of those is behind the big
/// actions in the queue and joined it before they had waited
/// `hold_after_s`; the fleet is nine minutes placing them.
const BURST: Arrivals = Arrivals {
    name: "hold-many-queued-burst",
    smalls_first: 68,
    bigs_from_ms: 1_000,
    smalls: 1_928,
    smalls_from_ms: 2_500,
    smalls_every_ms: 10,
};

fn scenario(arrivals: &Arrivals) -> Scenario {
    let mut scenario = Scenario::new(arrivals.name, 77)
        .backends(&[Backend::Memory])
        .spec(|spec| {
            let mut properties = spec
                .supported_platform_properties
                .take()
                .unwrap_or_default();
            properties.insert("memory_kb".to_string(), PropertyType::Minimum);
            spec.supported_platform_properties = Some(properties);
            spec.reservation_hold = Some(ReservationHoldSpec {
                hold_after_s: HOLD_AFTER_S,
                max_hold_s: 600,
                max_held_workers: MAX_HELD_WORKERS,
            });
        })
        .workers(
            WORKERS,
            WorkerSpec::default()
                .max_inflight(6)
                .property("memory_kb", &WORKER_KB.to_string()),
        )
        .settle(Duration::from_mins(30));
    let big = |seed: u32| {
        Action::new(seed)
            .run_ms(BIG_RUN_MS)
            .property("memory_kb", &BIG_KB.to_string())
    };
    let small = |seed: u32| {
        Action::new(seed)
            .run_ms(SMALL_RUN_MS)
            .property("memory_kb", &SMALL_KB.to_string())
    };
    scenario = scenario.at(0, Step::execute("big0", big(0)));
    for i in 0..arrivals.smalls_first {
        scenario = scenario.at(
            1 + u64::from(i),
            Step::execute(&format!("f{i}"), small(100_000 + i)),
        );
    }
    for k in 1..=QUEUED_BIGS {
        scenario = scenario.at(
            arrivals.bigs_from_ms + u64::from(k) * 100,
            Step::execute(&format!("big{k}"), big(k)),
        );
    }
    for i in 0..arrivals.smalls {
        scenario = scenario.at(
            arrivals.smalls_from_ms + u64::from(i) * arrivals.smalls_every_ms,
            Step::execute(&format!("s{i}"), small(1_000 + i)),
        );
    }
    scenario
}

/// Runs `arrivals` and returns how long each queued big action waited, in
/// queue order, and the longest any small action submitted after them did,
/// in milliseconds. Every action has to have run.
fn run(arrivals: &Arrivals) -> Result<(Vec<u64>, u64), Error> {
    let report = scenario(arrivals).run_on(Backend::Memory)?;
    assert_eq!(report.violations, Vec::new());
    let unfinished = report
        .outcomes()
        .values()
        .filter(|outcome| **outcome != Some(Outcome::Exited(0)))
        .count();
    assert_eq!(unfinished, 0, "every action ran");

    let waited = waits(&report);
    let big: Vec<u64> = (1..=QUEUED_BIGS)
        .filter_map(|k| waited.get(&format!("big{k}")).copied())
        .collect();
    assert_eq!(big.len(), QUEUED_BIGS as usize, "every big action ran");
    let worst_small = (0..arrivals.smalls)
        .filter_map(|i| waited.get(&format!("s{i}")).copied())
        .max()
        .unwrap_or_default();
    Ok((big, worst_small))
}

/// Milliseconds from each action's submission to its first dispatch, by op.
fn waits(report: &Report) -> BTreeMap<String, u64> {
    let mut submitted: BTreeMap<String, (String, u64)> = BTreeMap::new();
    let mut waited = BTreeMap::new();
    for record in &report.records {
        match &record.event {
            Event::Submit { op, action, .. } => {
                submitted.insert(action.clone(), (op.clone(), record.at_ms));
            }
            Event::Dispatch { action, .. } => {
                if let Some((op, at)) = submitted.get(action) {
                    waited.entry(op.clone()).or_insert(record.at_ms - at);
                }
            }
            _ => {}
        }
    }
    waited
}

/// Ten big actions queue behind one that is running, on a fleet that
/// more small actions arrive for than it can run. One completion would
/// make room for each of the ten, so before they were held for as passed
/// over they ran one at a time on the first one's worker, the last after
/// nearly ten of their run times (584 s), while every other worker went on
/// taking small actions. Held for on the workers that gave their room
/// away, three at a time, the last waits 75 s. Held for on the workers
/// with the fewest actions, which are the ones already running a big
/// action, it waits 224 s.
#[test]
fn many_queued_big_actions_behind_a_full_fleet() -> Result<(), Error> {
    let (big, worst_small) = run(&DRIP)?;
    let worst = big.iter().copied().max().unwrap_or_default();
    assert!(
        worst < 2 * BIG_RUN_MS,
        "the queued big actions waited, in queue order, {big:?} ms"
    );
    // The small actions pay for the holds with a longer wait, bounded by
    // the room the big actions take: 113 s at worst with no holds, 115 s
    // with them.
    assert!(
        worst_small < 130_000,
        "a small action waited {worst_small} ms"
    );
    Ok(())
}

/// The same ten big actions behind a build's burst of small ones, all of
/// which joined the queue before the big actions had waited
/// `hold_after_s`. Counting only small actions that joined after that as
/// passing the big ones over, none ever did, no worker was held, and the
/// big actions ran one at a time on the first one's worker, the last
/// after 578 s. A small action passes them over when it is placed after
/// that moment, whenever it joined, and the last big action waits 78 s.
#[test]
fn many_queued_big_actions_behind_a_burst() -> Result<(), Error> {
    let (big, worst_small) = run(&BURST)?;
    let worst = big.iter().copied().max().unwrap_or_default();
    assert!(
        worst < 2 * BIG_RUN_MS,
        "the queued big actions waited, in queue order, {big:?} ms"
    );
    // The fleet is nine minutes running the burst whatever it holds: the
    // last small action waits 559 s with the holds and without.
    assert!(
        worst_small < 600_000,
        "a small action waited {worst_small} ms"
    );
    Ok(())
}
