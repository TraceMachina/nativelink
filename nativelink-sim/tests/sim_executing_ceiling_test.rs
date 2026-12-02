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

//! The executing ceiling through the production worker and gRPC path.

use core::time::Duration;
use std::collections::HashMap;

use nativelink_error::Error;
use nativelink_sim::{Action, Event, Outcome, Rejoin, Report, Run, Scenario, Step, WorkerSpec};

const CEILING_S: u64 = 60;

/// Actions some worker ran two copies of at once.
fn ran_twice_at_once(report: &Report) -> Vec<String> {
    let mut running: HashMap<&str, usize> = HashMap::new();
    let mut twice = Vec::new();
    for record in &report.records {
        match &record.event {
            Event::ExecStart { action, .. } => {
                let count = running.entry(action).or_default();
                *count += 1;
                if *count > 1 {
                    twice.push(action.clone());
                }
            }
            Event::ExecEnd { action, .. } => {
                if let Some(count) = running.get_mut(action.as_str()) {
                    *count = count.saturating_sub(1);
                }
            }
            _ => {}
        }
    }
    twice
}

fn executions(report: &Report, action: &str) -> usize {
    report.count(|e| matches!(e, Event::ExecStart { action: a, .. } if a == action))
}

/// An action that hangs past the executing ceiling on a live worker. The
/// worker is told to stop it, and only once it has does the action run
/// again, here on the same worker, which has a slot to spare, or on the
/// other one. Two copies never run at once.
fn hangs_past_the_ceiling(name: &str, workers: usize, max_inflight: u64) -> Scenario {
    Scenario::new(name, 81)
        .spec(|spec| spec.max_action_executing_timeout_s = CEILING_S)
        .workers(workers, WorkerSpec::default().max_inflight(max_inflight))
        .at(
            0,
            Step::execute("c1", Action::new(1).attempts(&[Run::Hang, Run::Succeed])),
        )
        .settle(Duration::from_mins(5))
}

#[test]
fn an_action_past_the_ceiling_is_stopped_before_it_runs_again_on_the_same_worker()
-> Result<(), Error> {
    for report in hangs_past_the_ceiling("ceiling-same-worker", 1, 2).run()? {
        assert_eq!(
            ran_twice_at_once(&report),
            Vec::<String>::new(),
            "{:?}",
            report.backend
        );
        assert_eq!(executions(&report, "a1"), 2, "{:?}", report.backend);
    }
    Ok(())
}

#[test]
fn an_action_past_the_ceiling_is_stopped_before_it_runs_again_elsewhere() -> Result<(), Error> {
    for report in hangs_past_the_ceiling("ceiling-other-worker", 2, 1).run()? {
        assert_eq!(
            ran_twice_at_once(&report),
            Vec::<String>::new(),
            "{:?}",
            report.backend
        );
        assert_eq!(executions(&report, "a1"), 2, "{:?}", report.backend);
    }
    Ok(())
}

/// The executing sweep off, the ceiling set, and a client timeout and a
/// retention longer than the client's absence, so nothing but the timer
/// wheel judges the action and its client finds it when it comes back.
fn sweep_off(name: &str, seed: u64) -> Scenario {
    Scenario::new(name, seed)
        .spec(|spec| {
            spec.max_action_executing_timeout_s = CEILING_S;
            spec.executing_sweep_interval_s = -1;
            spec.client_action_timeout_s = 600;
            spec.retain_completed_for_s = 600;
        })
        .workers(2, WorkerSpec::default())
        .settle(Duration::from_mins(5))
}

/// No client waits on the action while it hangs on a live worker: its
/// client stepped away for longer than the ceiling. The action is stopped
/// at the ceiling and runs once more, on the other worker, and the client
/// finds the result when it comes back.
#[test]
fn a_wedged_action_is_stopped_at_the_ceiling_with_no_client_waiting() -> Result<(), Error> {
    let reports = sweep_off("ceiling-no-client", 82)
        .at(
            0,
            Step::execute("c1", Action::new(1).attempts(&[Run::Hang, Run::Succeed])),
        )
        .at(
            1_000,
            Step::client_away("c1", CEILING_S * 1_500, Rejoin::WaitExecution),
        )
        .run()?;
    for report in &reports {
        let kills: Vec<u64> = report
            .records
            .iter()
            .filter(|r| matches!(&r.event, Event::Kill { .. }))
            .map(|r| r.at_ms)
            .collect();
        assert!(
            kills.len() == 1 && (CEILING_S * 1_000..CEILING_S * 1_000 + 2_000).contains(&kills[0]),
            "{:?}: kills at {kills:?}",
            report.backend
        );
        let workers: Vec<&str> = report
            .records
            .iter()
            .filter_map(|r| match &r.event {
                Event::ExecStart { worker, .. } => Some(worker.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            workers.len() == 2 && workers[0] != workers[1],
            "{:?}: ran on {workers:?}",
            report.backend
        );
        assert_eq!(
            report.outcomes()["c1"],
            Some(Outcome::Exited(0)),
            "{:?}",
            report.backend
        );
    }
    Ok(())
}

/// An action that states a timeout longer than the ceiling runs past the
/// ceiling to its end: the ceiling never cuts a timeout the action asked
/// for.
#[test]
fn an_action_with_a_timeout_past_the_ceiling_outlives_it() -> Result<(), Error> {
    let reports = sweep_off("ceiling-under-own-timeout", 83)
        .at(
            0,
            Step::execute(
                "c1",
                Action::new(1)
                    .run_ms(CEILING_S * 2_000)
                    .timeout_s(CEILING_S * 3),
            ),
        )
        .run()?;
    for report in &reports {
        assert_eq!(
            report.count(|e| matches!(e, Event::Kill { .. })),
            0,
            "{:?}",
            report.backend
        );
        assert_eq!(executions(report, "a1"), 1, "{:?}", report.backend);
        assert_eq!(
            report.outcomes()["c1"],
            Some(Outcome::Exited(0)),
            "{:?}",
            report.backend
        );
    }
    Ok(())
}
