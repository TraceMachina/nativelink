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

//! Actions stamped for a dedicated pool of workers or for the general one,
//! with the dedicated stamp lapsing after a wait. The stamp is an undeclared
//! property, so a worker that advertises another value refuses the action
//! and one that advertises none takes it.

use core::time::Duration;
use std::collections::BTreeMap;

use nativelink_config::schedulers::ExpiringRequirement;
use nativelink_error::Error;
use nativelink_sim::{Action, Backend, Event, Outcome, Report, Scenario, Step, WorkerSpec};

const AFTER_S: u64 = 60;
const AFTER_MS: u64 = AFTER_S * 1_000;
const ROLE: &str = "pool-role";
const DEDICATED: &str = "persistent-workers";
const GENERAL: &str = "general";

fn scenario(name: &str, seed: u64) -> Scenario {
    Scenario::new(name, seed)
        .spec(|spec| {
            spec.expiring_requirements = vec![ExpiringRequirement {
                name: ROLE.to_string(),
                value: Some(DEDICATED.to_string()),
                after_s: AFTER_S,
            }];
        })
        .settle(Duration::from_mins(10))
}

fn worker(role: &str) -> WorkerSpec {
    WorkerSpec::default().property(ROLE, role)
}

fn action(seed: u32, role: &str) -> Action {
    Action::new(seed).property(ROLE, role)
}

/// Each action's first dispatch: the worker and when, by action.
fn first_dispatches(report: &Report) -> BTreeMap<String, (String, u64)> {
    let mut first = BTreeMap::new();
    for record in &report.records {
        if let Event::Dispatch { worker, action, .. } = &record.event {
            first
                .entry(action.clone())
                .or_insert_with(|| (worker.clone(), record.at_ms));
        }
    }
    first
}

fn assert_all_ran(report: &Report) {
    for (op, outcome) in report.outcomes() {
        assert_eq!(
            outcome,
            Some(Outcome::Exited(0)),
            "{op} on {:?}",
            report.backend
        );
    }
}

/// w0 is dedicated and w1 general. Ten general actions queue behind one
/// general worker, the last for over four minutes, and none goes to the
/// idle dedicated worker.
#[test]
fn general_work_never_on_dedicated_pool() -> Result<(), Error> {
    let mut scenario = scenario("general-work-never-on-dedicated-pool", 101)
        .workers(1, worker(DEDICATED))
        .workers(1, worker(GENERAL));
    for seed in 0..10 {
        scenario = scenario.at(
            100,
            Step::execute(&format!("g{seed}"), action(seed, GENERAL).run_ms(30_000)),
        );
    }
    for report in scenario.run()? {
        assert_all_ran(&report);
        for (action, (worker, _)) in first_dispatches(&report) {
            assert_eq!(worker, "w1", "{action} on {:?}", report.backend);
        }
        assert_eq!(
            report.count(|e| matches!(e, Event::Dispatch { worker, .. } if worker == "w0")),
            0
        );
    }
    Ok(())
}

/// The dedicated worker w0 is busy for five minutes and the general worker
/// w1 is idle. A second dedicated action waits for w0 until its stamp
/// lapses, then runs on w1.
fn dedicated_pool_full() -> Scenario {
    scenario("dedicated-pool-full", 102)
        .workers(1, worker(DEDICATED))
        .workers(1, worker(GENERAL))
        .at(
            0,
            Step::execute("busy", action(1, DEDICATED).run_ms(300_000)),
        )
        .at(1_000, Step::execute("waits", action(2, DEDICATED)))
}

#[test]
fn requirement_holds_before_expiry() -> Result<(), Error> {
    for report in dedicated_pool_full().run()? {
        assert_all_ran(&report);
        let first = first_dispatches(&report);
        assert_eq!(first["a1"].0, "w0");
        let (_, at) = &first["a2"];
        assert!(
            *at >= 1_000 + AFTER_MS,
            "dispatched at {at} ms on {:?}",
            report.backend
        );
    }
    Ok(())
}

/// The requirement lapsing starts a pass of its own: the fallback pass is
/// off here, and nothing else happens near that moment.
#[test]
fn requirement_expires() -> Result<(), Error> {
    let scenario = dedicated_pool_full().spec(|spec| spec.fallback_match_interval_s = 0);
    for report in scenario.run()? {
        assert_all_ran(&report);
        let (worker, at) = &first_dispatches(&report)["a2"];
        assert_eq!(worker, "w1", "{:?}", report.backend);
        assert!(
            *at < 1_000 + AFTER_MS + 1_000,
            "dispatched at {at} ms on {:?}",
            report.backend
        );
    }
    Ok(())
}

/// No dedicated worker at all, and an unsatisfiable timeout shorter than
/// the stamp's wait. The strict form is impossible on this fleet, but the
/// action is not failed for it: it runs on a general worker once the stamp
/// lapses.
#[test]
fn no_unsatisfiable_from_stamp() -> Result<(), Error> {
    let scenario = scenario("no-unsatisfiable-from-stamp", 103)
        .spec(|spec| spec.unsatisfiable_action_timeout_s = AFTER_S / 2)
        .workers(2, worker(GENERAL))
        .at(0, Step::execute("pw", action(1, DEDICATED)));
    for report in scenario.run()? {
        assert_all_ran(&report);
        let (_, at) = &first_dispatches(&report)["a1"];
        assert!(*at >= AFTER_MS, "dispatched at {at} ms");
    }
    Ok(())
}

/// The wait runs from when the action was queued, which the store keeps
/// across a scheduler restart, not from when the new scheduler first saw
/// it. Only the Redis backend keeps the queue across a restart.
#[test]
fn requirement_survives_scheduler_restart() -> Result<(), Error> {
    let scenario = scenario("requirement-survives-scheduler-restart", 104)
        .backends(&[Backend::FakeRedis])
        .workers(1, worker(GENERAL))
        .at(0, Step::execute("pw", action(1, DEDICATED)))
        .at(AFTER_MS / 2, Step::SchedulerRestart);
    for report in scenario.run()? {
        assert_all_ran(&report);
        let (_, at) = &first_dispatches(&report)["a1"];
        assert!(
            (AFTER_MS..AFTER_MS + AFTER_MS / 2).contains(at),
            "dispatched at {at} ms"
        );
    }
    Ok(())
}

/// What the clock reads steps forward past the wait: the stamp lapses at
/// once, which only lets the work run sooner. Trace times include the step.
/// A step back is covered by the scheduler's own tests; the simulated clock
/// only steps forward.
#[test]
fn requirement_lapses_on_a_clock_step_forward() -> Result<(), Error> {
    const JUMP_AT_MS: u64 = 10_000;
    let scenario = scenario("requirement-clock-step-forward", 105)
        .workers(1, worker(GENERAL))
        .at(0, Step::execute("pw", action(1, DEDICATED)))
        .at(JUMP_AT_MS, Step::ClockJump { ms: AFTER_MS });
    for report in scenario.run()? {
        assert_all_ran(&report);
        let (_, at) = &first_dispatches(&report)["a1"];
        assert!(
            *at < JUMP_AT_MS + AFTER_MS + 10_000,
            "dispatched at {at} ms on {:?}",
            report.backend
        );
    }
    Ok(())
}
