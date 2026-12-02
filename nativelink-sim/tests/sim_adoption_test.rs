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

//! A worker that keeps its actions running when it loses its scheduler
//! connection is not evicted: its operations stay executing while it may
//! reconnect, and the scheduler it reconnects to goes on with what it still
//! holds. The production worker does not keep its actions yet, so the
//! worker here is a stand-in that does (`Keeps`); everything on the other
//! side of the connection is production code.

use core::time::Duration;
use std::collections::{BTreeMap, HashMap};

use nativelink_error::Error;
use nativelink_sim::{
    Action, Backend, Event, Keeps, LEADER, Outcome, Record, Report, Run, Scenario, Step,
    WorkerSpec, check,
};

/// The scheduler's `worker_timeout_s` default, and the window it tells a
/// worker that keeps its actions.
const WORKER_TIMEOUT_MS: u64 = 10_000;
const WINDOW_MS: u64 = 60_000;
const CUT_AT_MS: u64 = 5_000;

fn keeper(keeps: Keeps) -> WorkerSpec {
    WorkerSpec::default().max_inflight(2).keeps_actions(keeps)
}

/// The trace as the invariants should read a worker that keeps its
/// actions. They model the production worker, for which a lost connection
/// ends everything it ran. For one that keeps its actions the connection's
/// end ends nothing, and what the worker stops itself (an action it lost,
/// or all of them once its window has passed) is a kill.
fn as_kept(records: &[Record], keepers: &[&str]) -> Vec<Record> {
    let mut out = Vec::with_capacity(records.len());
    for record in records {
        match &record.event {
            Event::WorkerDisconnected { worker } if keepers.contains(&worker.as_str()) => {}
            Event::ExecEnd {
                worker,
                action,
                killed: true,
                ..
            } if keepers.contains(&worker.as_str()) => {
                out.push(record.clone());
                out.push(Record {
                    at_ms: record.at_ms,
                    event: Event::Kill {
                        worker: worker.clone(),
                        action: action.clone(),
                    },
                });
            }
            _ => out.push(record.clone()),
        }
    }
    out
}

/// Runs on both backends and holds each trace to the invariants.
fn run(scenario: &Scenario, keepers: &[&str]) -> Result<Vec<Report>, Error> {
    let mut reports = Vec::new();
    for backend in [Backend::Memory, Backend::FakeRedis] {
        let report = scenario.run_on(backend)?;
        let violations = check(&as_kept(&report.records, keepers), &report.facts);
        assert!(
            violations.is_empty(),
            "{} on {backend:?}: {violations:?}\n{}",
            scenario.name(),
            report.tail(60)
        );
        reports.push(report);
    }
    Ok(reports)
}

fn dispatches(report: &Report, action: &str) -> usize {
    report.count(|e| matches!(e, Event::Dispatch { action: a, .. } if a == action))
}

fn executions(report: &Report, action: &str) -> usize {
    report.count(|e| matches!(e, Event::ExecStart { action: a, .. } if a == action))
}

fn kills(report: &Report) -> usize {
    report.count(|e| matches!(e, Event::Kill { .. }))
}

/// When each dispatch of `action` was sent.
fn dispatched_at(report: &Report, action: &str) -> Vec<u64> {
    report
        .records
        .iter()
        .filter(|r| matches!(&r.event, Event::Dispatch { action: a, .. } if a == action))
        .map(|r| r.at_ms)
        .collect()
}

/// Actions that at some moment ran in two places at once.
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

fn all_exited_zero(report: &Report) -> bool {
    let outcomes: BTreeMap<String, Option<Outcome>> = report.outcomes();
    !outcomes.is_empty()
        && outcomes
            .values()
            .all(|outcome| *outcome == Some(Outcome::Exited(0)))
}

/// Two 40 s actions on one worker that keeps them; its connection is cut
/// five seconds in.
fn two_running_then_a_cut(name: &str, seed: u64, keeps: Keeps) -> Scenario {
    Scenario::new(name, seed)
        .workers(1, keeper(keeps))
        .at(0, Step::execute("c1", Action::new(1).run_ms(40_000)))
        .at(0, Step::execute("c2", Action::new(2).run_ms(40_000)))
        .at(CUT_AT_MS, Step::CutWorker { worker: 0 })
        .settle(Duration::from_mins(3))
}

/// The worker reconnects half a second after the cut, still running both
/// actions. Neither is dispatched or run a second time, nothing is told to
/// stop, and both clients get their result.
#[test]
fn a_cut_inside_the_window_runs_nothing_twice() -> Result<(), Error> {
    let scenario = two_running_then_a_cut("adoption-keeps-all", 71, Keeps::ALL);
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        for action in ["a1", "a2"] {
            assert_eq!(dispatches(&report, action), 1, "{backend:?} {action}");
            assert_eq!(executions(&report, action), 1, "{backend:?} {action}");
        }
        assert_eq!(kills(&report), 0, "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The worker's link goes silent 22.1 s into a 40 s action, for twice its
/// timeout and inside its window, with a second worker free. Its timeout
/// comes due as an executing sweep runs, at the moment its hold begins:
/// the action is left to the hold, not run on the other worker beside the
/// copy still running.
#[test]
fn a_silent_link_inside_the_window_runs_nothing_twice() -> Result<(), Error> {
    let scenario = Scenario::new("adoption-silent-link", 72)
        .workers(1, keeper(Keeps::ALL))
        .at(0, Step::execute("c1", Action::new(1).run_ms(40_000)))
        .at(
            1_000,
            Step::add_workers(1, WorkerSpec::default().max_inflight(2)),
        )
        .silence(0, 22_100, 2 * WORKER_TIMEOUT_MS)
        .settle(Duration::from_mins(3));
    // Not held to the invariants: they read a worker held after a silence
    // as one never evicted.
    for backend in [Backend::Memory, Backend::FakeRedis] {
        let report = scenario.run_on(backend)?;
        assert_eq!(
            dispatches(&report, "a1"),
            1,
            "{backend:?}\n{}",
            report.tail(40)
        );
        assert_eq!(
            ran_twice_at_once(&report),
            Vec::<String>::new(),
            "{backend:?}"
        );
    }
    Ok(())
}

/// The worker takes its live connection for dead and connects again before
/// the scheduler has seen the first one end. The second connection takes
/// over what the first held: nothing is dispatched or run a second time or
/// told to stop, and the results arrive on the second connection.
#[test]
fn a_second_connection_while_the_first_is_live_takes_over() -> Result<(), Error> {
    let scenario = Scenario::new("adoption-second-connection", 77)
        .workers(
            1,
            keeper(Keeps {
                overlap_at: Some(Duration::from_millis(CUT_AT_MS)),
                ..Keeps::ALL
            }),
        )
        .at(0, Step::execute("c1", Action::new(1).run_ms(40_000)))
        .at(0, Step::execute("c2", Action::new(2).run_ms(40_000)))
        .settle(Duration::from_mins(3));
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        assert_eq!(
            report.count(|e| matches!(e, Event::WorkerConnected { .. })),
            2,
            "{backend:?}"
        );
        for action in ["a1", "a2"] {
            assert_eq!(dispatches(&report, action), 1, "{backend:?} {action}");
            assert_eq!(executions(&report, action), 1, "{backend:?} {action}");
        }
        assert_eq!(kills(&report), 0, "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The worker is cut off for 30 s, and its 20 s action finishes meanwhile.
/// It reconnects holding the result, not the action: the scheduler takes
/// the result, and the action is not run again.
#[test]
fn a_result_finished_while_cut_off_is_delivered_on_reconnect() -> Result<(), Error> {
    let scenario = Scenario::new("adoption-result-while-away", 72)
        .workers(
            1,
            keeper(Keeps {
                away: Duration::from_secs(30),
                ..Keeps::ALL
            }),
        )
        .at(0, Step::execute("c1", Action::new(1).run_ms(20_000)))
        .at(CUT_AT_MS, Step::CutWorker { worker: 0 })
        .settle(Duration::from_mins(3));
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        assert_eq!(dispatches(&report, "a1"), 1, "{backend:?}");
        assert_eq!(executions(&report, "a1"), 1, "{backend:?}");
        assert_eq!(kills(&report), 0, "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The cut costs the worker one of its two actions. It reconnects with the
/// other: that one goes on, and the lost one is dispatched again as soon as
/// the worker has said so, not once the window has passed.
#[test]
fn a_cut_that_loses_one_action_reruns_only_that_one_at_once() -> Result<(), Error> {
    let scenario = two_running_then_a_cut(
        "adoption-keeps-some",
        73,
        Keeps {
            actions: 1,
            ..Keeps::ALL
        },
    );
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        let mut runs = [executions(&report, "a1"), executions(&report, "a2")];
        runs.sort_unstable();
        assert_eq!(runs, [1, 2], "{backend:?}: one action kept, one run again");
        let again: Vec<u64> = ["a1", "a2"]
            .iter()
            .filter_map(|action| dispatched_at(&report, action).get(1).copied())
            .collect();
        assert_eq!(again.len(), 1, "{backend:?}");
        assert!(
            again[0] < CUT_AT_MS + WORKER_TIMEOUT_MS,
            "{backend:?}: the lost action waited until {} ms",
            again[0]
        );
        assert_eq!(
            ran_twice_at_once(&report),
            Vec::<String>::new(),
            "{backend:?}"
        );
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The cut costs the worker both actions, as it costs the production
/// worker all of them today. It reconnects holding nothing, and both are
/// dispatched again then, not once the window has passed.
#[test]
fn a_cut_that_loses_every_action_reruns_them_at_once() -> Result<(), Error> {
    let scenario = two_running_then_a_cut(
        "adoption-keeps-none",
        74,
        Keeps {
            actions: 0,
            ..Keeps::ALL
        },
    );
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        for action in ["a1", "a2"] {
            assert_eq!(executions(&report, action), 2, "{backend:?} {action}");
            let again = dispatched_at(&report, action)[1];
            assert!(
                again < CUT_AT_MS + WORKER_TIMEOUT_MS,
                "{backend:?}: {action} waited until {again} ms"
            );
        }
        assert_eq!(
            ran_twice_at_once(&report),
            Vec::<String>::new(),
            "{backend:?}"
        );
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The worker stays away for 90 s, past the window. It stops its actions
/// when the window it was told ends; only after that are they requeued, and
/// another worker runs them. Each runs twice in all, never in two places
/// at once.
#[test]
fn a_worker_away_past_the_window_is_requeued_once_it_has_stopped() -> Result<(), Error> {
    let scenario = Scenario::new("adoption-past-the-window", 75)
        .workers(
            1,
            keeper(Keeps {
                away: Duration::from_secs(90),
                ..Keeps::ALL
            }),
        )
        .at(0, Step::execute("c1", Action::new(1).run_ms(200_000)))
        .at(0, Step::execute("c2", Action::new(2).run_ms(200_000)))
        .at(CUT_AT_MS, Step::CutWorker { worker: 0 })
        // The worker that takes them over, there before they are requeued.
        .at(10_000, Step::add_workers(1, keeper(Keeps::ALL)))
        .settle(Duration::from_mins(8));
    for report in run(&scenario, &["w0", "w1"])? {
        let backend = report.backend;
        for action in ["a1", "a2"] {
            assert_eq!(executions(&report, action), 2, "{backend:?} {action}");
            let again = dispatched_at(&report, action)[1];
            assert!(
                again >= CUT_AT_MS + WINDOW_MS,
                "{backend:?}: {action} was requeued at {again} ms, inside the window"
            );
            assert!(
                again <= CUT_AT_MS + WINDOW_MS + 3 * WORKER_TIMEOUT_MS,
                "{backend:?}: {action} waited until {again} ms"
            );
        }
        assert_eq!(
            ran_twice_at_once(&report),
            Vec::<String>::new(),
            "{backend:?}"
        );
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// Two workers that keep their actions, two actions each, stay away past
/// the window, and both holds end in the same sweep. What they held is
/// requeued the same way on every run, so the trace repeats.
#[test]
fn holds_that_end_together_requeue_the_same_way_every_run() -> Result<(), Error> {
    let away = keeper(Keeps {
        away: Duration::from_secs(90),
        ..Keeps::ALL
    });
    let mut scenario = Scenario::new("adoption-holds-end-together", 76).workers(2, away);
    for client in 1..=4 {
        scenario = scenario.at(
            0,
            Step::execute(&format!("c{client}"), Action::new(client).run_ms(200_000)),
        );
    }
    let scenario = scenario
        .at(CUT_AT_MS, Step::CutWorker { worker: 0 })
        .at(CUT_AT_MS, Step::CutWorker { worker: 1 })
        .at(
            10_000,
            Step::add_workers(1, WorkerSpec::default().max_inflight(1)),
        )
        .settle(Duration::from_mins(8));
    let first = scenario.run_on(Backend::Memory)?.canonical_trace();
    for run in 1..10 {
        let again = scenario.run_on(Backend::Memory)?.canonical_trace();
        assert_eq!(first, again, "run {run} differs");
    }
    Ok(())
}

/// After the cut the worker reaches a scheduler that does not adopt, as an
/// older one would treat it: it is told so and stops what it kept. The
/// scheduler it left requeues that at the end of the hold, and the worker,
/// on its new connection, runs it again then: twice in all, never in two
/// places at once.
#[test]
fn a_worker_that_meets_a_scheduler_that_does_not_adopt_stops_what_it_kept() -> Result<(), Error> {
    let scenario = two_running_then_a_cut(
        "adoption-older-scheduler",
        78,
        Keeps {
            meets_older_scheduler: true,
            ..Keeps::ALL
        },
    );
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        for action in ["a1", "a2"] {
            assert_eq!(executions(&report, action), 2, "{backend:?} {action}");
            let again = dispatched_at(&report, action)[1];
            assert!(
                again >= CUT_AT_MS + WINDOW_MS,
                "{backend:?}: {action} was requeued at {again} ms, inside the hold"
            );
        }
        assert_eq!(
            ran_twice_at_once(&report),
            Vec::<String>::new(),
            "{backend:?}"
        );
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// One action hangs past the scheduler's executing ceiling: it is requeued,
/// and the worker is told to stop it. The worker answers the kill with the
/// action's error, as the production worker does, so it is not evicted for
/// leaving the kill unanswered, and the other action it runs goes on.
#[test]
fn a_kill_the_worker_answers_costs_its_other_action_nothing() -> Result<(), Error> {
    let scenario = Scenario::new("adoption-answered-kill", 79)
        .spec(|spec| spec.max_action_executing_timeout_s = 200)
        .workers(1, keeper(Keeps::ALL))
        // Hangs until it is killed, then runs for a second.
        .at(
            0,
            Step::execute("c1", Action::new(1).attempts(&[Run::Hang, Run::Succeed])),
        )
        // Fills the worker's second slot before the first action's ceiling,
        // so its requeue cannot come straight back here; still running when
        // an unanswered kill would have the worker evicted, a minute after
        // the kill, and done before its own ceiling.
        .at(150_000, Step::execute("c2", Action::new(2).run_ms(140_000)))
        .settle(Duration::from_mins(3));
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        assert!(
            kills(&report) >= 1,
            "{backend:?}: the action was never killed"
        );
        assert_eq!(dispatches(&report, "a2"), 1, "{backend:?}");
        assert_eq!(executions(&report, "a2"), 1, "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The scheduler process dies mid-build and a new one starts. On the store
/// that outlives it, the new process finds the workers' operations still
/// theirs and goes on with them: nothing is dispatched or run a second
/// time. On the memory backend the queue died with the process: the
/// workers are told to stop what nobody knows, and the clients, asking
/// again, have it run again.
#[test]
fn a_scheduler_restart_mid_build_redispatches_nothing_the_store_kept() -> Result<(), Error> {
    let mut scenario = Scenario::new("adoption-scheduler-restart", 76)
        .workers(2, keeper(Keeps::ALL))
        .at(CUT_AT_MS, Step::SchedulerRestart)
        .settle(Duration::from_mins(3));
    let actions = ["a1", "a2", "a3", "a4"];
    for seed in 1..=4 {
        scenario = scenario.at(
            0,
            Step::execute(&format!("c{seed}"), Action::new(seed).run_ms(30_000)),
        );
    }
    for report in run(&scenario, &["w0", "w1"])? {
        let backend = report.backend;
        let runs = if backend == Backend::FakeRedis { 1 } else { 2 };
        for action in actions {
            assert_eq!(dispatches(&report, action), runs, "{backend:?} {action}");
            assert_eq!(executions(&report, action), runs, "{backend:?} {action}");
        }
        if backend == Backend::FakeRedis {
            assert_eq!(kills(&report), 0, "{backend:?}");
        }
        assert_eq!(
            ran_twice_at_once(&report),
            Vec::<String>::new(),
            "{backend:?}"
        );
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The worker process restarts in place five seconds into a ten-second
/// action, under the same id and holding nothing, with its old connection
/// closed or left half open. It reconnects to its scheduler, which requeues
/// the action at once.
#[test]
fn a_worker_restarted_in_place_has_its_action_requeued_at_once() -> Result<(), Error> {
    for half_open in [false, true] {
        let scenario = Scenario::new(&format!("adoption-restart-half-open-{half_open}"), 81)
            .workers(1, keeper(Keeps::ALL))
            .at(0, Step::execute("c1", Action::new(1).run_ms(10_000)))
            .at(
                CUT_AT_MS,
                Step::RestartWorker {
                    worker: 0,
                    half_open,
                },
            )
            .settle(Duration::from_mins(3));
        for report in run(&scenario, &["w0"])? {
            requeued_at_once(
                &report,
                &format!("half open {half_open}"),
                CUT_AT_MS + WORKER_TIMEOUT_MS,
            );
        }
    }
    Ok(())
}

/// As above as the leader dies: the restarted process reaches the next
/// leader once it has taken the lease, and that one holds nothing for the
/// worker. It requeues the action as the worker connects, long before its
/// hold of the last leader's workers would end.
#[test]
fn a_worker_restarted_as_its_leader_dies_has_its_action_requeued_at_once() -> Result<(), Error> {
    let scenario = Scenario::new("adoption-restart-as-the-leader-dies", 82)
        .backends(&[Backend::Replicas(2)])
        .workers(1, keeper(Keeps::ALL))
        .at(0, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(CUT_AT_MS, Step::SchedulerDown.on(LEADER))
        .at(
            CUT_AT_MS,
            Step::RestartWorker {
                worker: 0,
                half_open: false,
            },
        )
        .settle(Duration::from_mins(3));
    let report = scenario.run_on(Backend::Replicas(2))?;
    let violations = check(&as_kept(&report.records, &["w0"]), &report.facts);
    assert!(
        violations.is_empty(),
        "{}: {violations:?}\n{}",
        scenario.name(),
        report.tail(60)
    );
    // The lease lapses within two worker timeouts of the death.
    requeued_at_once(
        &report,
        "as the leader dies",
        CUT_AT_MS + 3 * WORKER_TIMEOUT_MS,
    );
    Ok(())
}

/// `a1` ran twice, the second time dispatched before `by_ms` and never
/// beside the first.
fn requeued_at_once(report: &Report, case: &str, by_ms: u64) {
    let backend = report.backend;
    assert_eq!(executions(report, "a1"), 2, "{backend:?} {case}");
    let again = dispatched_at(report, "a1")[1];
    assert!(
        again < by_ms,
        "{backend:?} {case}: dispatched again at {again} ms\n{}",
        report.tail(40)
    );
    assert_eq!(
        ran_twice_at_once(report),
        Vec::<String>::new(),
        "{backend:?} {case}"
    );
    assert!(all_exited_zero(report), "{backend:?} {case}");
}
