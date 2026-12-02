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

//! The scheduler places by the free disk production workers report, and a
//! worker whose disk filled between keepalives refuses rather than runs
//! into a full volume, without the action being lost or failed.

use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_error::Error;
use nativelink_sim::{Action, Event, Outcome, Scenario, Step, WorkerSpec};

const GIB: u64 = 1 << 20;

fn vetoes_on_disk(spec: &mut SimpleSpec) {
    spec.supported_platform_properties
        .get_or_insert_with(Default::default)
        .insert("disk_kb".to_string(), PropertyType::Minimum);
    spec.live_disk_veto = Some("disk_kb".to_string());
}

/// A worker advertising 100 GiB for actions, reporting `free_gib` free.
fn worker(free_gib: u64) -> WorkerSpec {
    WorkerSpec::default()
        .max_inflight(4)
        .property("disk_kb", &(100 * GIB).to_string())
        .free_disk_kb(free_gib * GIB)
}

fn reserving(seed: u32, gib: u64) -> Action {
    Action::new(seed)
        .run_ms(1_000)
        .property("disk_kb", &(gib * GIB).to_string())
}

fn exec_starts_on(report: &nativelink_sim::Report, worker: &str, action: &str) -> usize {
    report.count(|event| {
        matches!(event, Event::ExecStart { worker: w, action: a, .. } if w == worker && a == action)
    })
}

fn dispatches_to(report: &nativelink_sim::Report, worker: &str, action: &str) -> usize {
    report.count(|event| {
        matches!(event, Event::Dispatch { worker: w, action: a, .. } if w == worker && a == action)
    })
}

/// Both workers busy; one reports 2 GiB free. None of the 5 GiB actions
/// goes to it, and all of them complete on the other.
#[test]
fn a_worker_short_of_disk_gets_none_of_the_larger_actions() -> Result<(), Error> {
    let mut scenario = Scenario::new("disk-veto", 1)
        .spec(vetoes_on_disk)
        .workers(1, worker(2))
        .workers(1, worker(50))
        .at(100, Step::execute("busy0", Action::new(1).run_ms(15_000)))
        .at(200, Step::execute("busy1", Action::new(2).run_ms(15_000)));
    for (index, seed) in (10..14).enumerate() {
        scenario = scenario.at(
            6_000 + 100 * index as u64,
            Step::execute(&format!("large{seed}"), reserving(seed, 5)),
        );
    }
    for report in scenario.run()? {
        for seed in 10..14 {
            assert_eq!(
                report.outcomes().get(&format!("large{seed}")),
                Some(&Some(Outcome::Exited(0))),
                "{:?}\n{}",
                report.backend,
                report.trace()
            );
            // Not even sent: the scheduler skips it, so its guard never has
            // to refuse.
            assert_eq!(
                dispatches_to(&report, "w0", &format!("a{seed}")),
                0,
                "{:?}: a 5 GiB action sent to the worker reporting 2\n{}",
                report.backend,
                report.trace()
            );
        }
    }
    Ok(())
}

/// The worker's disk fills after its last keepalive: the scheduler sends
/// an action on the stale figure, the worker's guard refuses it as
/// backpressure, the next report keeps it away, and once the space returns
/// it runs, once, and succeeds.
#[test]
fn disk_filling_between_keepalives_ends_in_a_refusal_and_no_lost_action() -> Result<(), Error> {
    let scenario = Scenario::new("disk-fills", 2)
        .spec(vetoes_on_disk)
        .workers(1, worker(50))
        .at(100, Step::execute("busy", Action::new(1).run_ms(25_000)))
        .at(
            3_000,
            Step::SetDisk {
                worker: 0,
                free_kb: 2 * GIB,
            },
        )
        .at(3_100, Step::execute("large", reserving(7, 5)))
        .at(
            20_000,
            Step::SetDisk {
                worker: 0,
                free_kb: 50 * GIB,
            },
        );
    for report in scenario.run()? {
        assert_eq!(
            report.outcomes().get("large"),
            Some(&Some(Outcome::Exited(0))),
            "{:?}\n{}",
            report.backend,
            report.trace()
        );
        assert_eq!(
            exec_starts_on(&report, "w0", "a7"),
            1,
            "{:?}: ran once\n{}",
            report.backend,
            report.trace()
        );
        // Refused on the stale figure, then kept away by the next report
        // rather than offered and refused at every keepalive until 20 s.
        let refusals = report.count(
            |event| matches!(event, Event::Result { action, ok: false, .. } if action == "a7"),
        );
        assert!(
            (1..=2).contains(&refusals),
            "{:?}: {refusals} refusals\n{}",
            report.backend,
            report.trace()
        );
    }
    Ok(())
}

/// The scheduler's veto and the worker's guard decide from one figure, the
/// free disk the worker reports: on a busy worker an action is sent exactly
/// when the guard admits it, so a fresh report is never refused, and one
/// kept back is not one the guard would have taken. Once the worker is idle
/// both let it run alone, short of its reservation or not. Under the floor
/// the scheduler sends an idle worker nothing until its report rises, while
/// the guard would admit an action that runs alone: the one place the two
/// rules differ, and the scheduler's is the one that applies.
#[test]
fn veto_and_guard_agree() -> Result<(), Error> {
    const RESERVED_GIB: u64 = 5;
    for free_kb in [GIB / 2, 3 * GIB, RESERVED_GIB * GIB, 50 * GIB] {
        // The reservation is above the 1 GiB floor, so it alone decides.
        let admits = free_kb >= RESERVED_GIB * GIB;
        let scenario = Scenario::new("veto-and-guard", 3)
            .spec(vetoes_on_disk)
            .workers(
                1,
                WorkerSpec::default()
                    .max_inflight(4)
                    .property("disk_kb", &(100 * GIB).to_string())
                    .free_disk_kb(free_kb),
            )
            .at(100, Step::execute("busy", Action::new(1).run_ms(15_000)))
            .at(6_000, Step::execute("large", reserving(7, RESERVED_GIB)))
            .at(
                20_000,
                Step::SetDisk {
                    worker: 0,
                    free_kb: 50 * GIB,
                },
            );
        for report in scenario.run()? {
            let refusals = report.count(
                |event| matches!(event, Event::Result { action, ok: false, .. } if action == "a7"),
            );
            assert_eq!(
                refusals,
                0,
                "{:?} at {free_kb} KiB free: refused\n{}",
                report.backend,
                report.trace()
            );
            // Sent while the other action ran, or only once it ended.
            let busy_end = report
                .records
                .iter()
                .find(|r| matches!(&r.event, Event::ExecEnd { action, .. } if action == "a1"))
                .map(|r| r.at_ms)
                .expect("the busy action ended");
            let first_dispatch = report
                .records
                .iter()
                .find(|r| matches!(&r.event, Event::Dispatch { action, .. } if action == "a7"))
                .map(|r| r.at_ms)
                .expect("the large action was sent");
            assert_eq!(
                first_dispatch < busy_end,
                admits,
                "{:?} at {free_kb} KiB free\n{}",
                report.backend,
                report.trace()
            );
            assert_eq!(
                report.outcomes().get("large"),
                Some(&Some(Outcome::Exited(0))),
                "{:?}\n{}",
                report.backend,
                report.trace()
            );
        }
    }
    Ok(())
}
