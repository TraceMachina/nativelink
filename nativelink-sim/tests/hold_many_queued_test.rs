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
/// The fleet finishes 3.6 small actions a second; four arrive.
const SMALL_EVERY_MS: u64 = 250;
const SMALLS: u32 = 2_800;
const BIGS_QUEUED_AT_MS: u64 = 15_000;

fn scenario() -> Scenario {
    let mut scenario = Scenario::new("hold-many-queued", 77)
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
    scenario = scenario.at(0, Step::execute("big0", big(0)));
    for k in 1..=QUEUED_BIGS {
        scenario = scenario.at(
            BIGS_QUEUED_AT_MS + u64::from(k) * 100,
            Step::execute(&format!("big{k}"), big(k)),
        );
    }
    for i in 0..SMALLS {
        scenario = scenario.at(
            u64::from(i) * SMALL_EVERY_MS,
            Step::execute(
                &format!("s{i}"),
                Action::new(1_000 + i)
                    .run_ms(SMALL_RUN_MS)
                    .property("memory_kb", &SMALL_KB.to_string()),
            ),
        );
    }
    scenario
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
/// away, three at a time, the last waits 79 s. Held for on the workers
/// with the fewest actions, which are the ones already running a big
/// action, it waits 224 s.
#[test]
fn many_queued_big_actions_behind_a_full_fleet() -> Result<(), Error> {
    let report = scenario().run_on(Backend::Memory)?;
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
    let worst = big.iter().copied().max().unwrap_or_default();
    assert!(
        worst < 2 * BIG_RUN_MS,
        "the queued big actions waited, in queue order, {big:?} ms"
    );

    // The small actions pay for the holds with a longer wait, bounded by
    // the room the big actions take: 113 s at worst with no holds, 115 s
    // with them.
    let worst_small = (0..SMALLS)
        .filter_map(|i| waited.get(&format!("s{i}")).copied())
        .max()
        .unwrap_or_default();
    assert!(
        worst_small < 130_000,
        "a small action waited {worst_small} ms"
    );
    Ok(())
}
