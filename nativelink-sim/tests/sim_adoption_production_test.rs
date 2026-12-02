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

//! The adoption scenarios with the production `LocalWorker`, against the
//! production scheduler: a worker that keeps its actions across a lost
//! connection, a cut, a partition with no reset, a scheduler or replica
//! that dies or stops, and a worker process restarted in place.

use core::time::Duration;
use std::collections::{BTreeMap, HashMap};

use nativelink_error::Error;
use nativelink_sim::{
    Action, Backend, Event, Link, Outcome, Record, Report, Run, Scenario, Step, WorkerSpec, check,
};

const WORKER_TIMEOUT_MS: u64 = 10_000;
const WINDOW_MS: u64 = 60_000;
const CUT_AT_MS: u64 = 5_000;

fn production() -> WorkerSpec {
    WorkerSpec::default().max_inflight(2)
}

/// As in the stand-in's test: for a worker that keeps its actions the
/// connection's end ends nothing, and what it stops itself is a kill.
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

/// Holds `report` to the invariants as they read workers that keep their
/// actions.
fn assert_clean(scenario: &Scenario, report: &Report, keepers: &[&str]) {
    let violations = check(&as_kept(&report.records, keepers), &report.facts);
    assert!(
        violations.is_empty(),
        "{} on {:?}: {violations:?}\n{}",
        scenario.name(),
        report.backend,
        report.tail(80)
    );
}

/// Runs on both backends, each trace held to the invariants.
fn run(scenario: &Scenario, keepers: &[&str]) -> Result<Vec<Report>, Error> {
    let mut reports = Vec::new();
    for backend in [Backend::Memory, Backend::FakeRedis] {
        let report = scenario.run_on(backend)?;
        assert_clean(scenario, &report, keepers);
        reports.push(report);
    }
    Ok(reports)
}

fn count(report: &Report, action: &str, of: impl Fn(&Event) -> Option<&str>) -> usize {
    report
        .records
        .iter()
        .filter(|r| of(&r.event) == Some(action))
        .count()
}

fn dispatches(report: &Report, action: &str) -> usize {
    count(report, action, |e| match e {
        Event::Dispatch { action, .. } => Some(action),
        _ => None,
    })
}

fn executions(report: &Report, action: &str) -> usize {
    count(report, action, |e| match e {
        Event::ExecStart { action, .. } => Some(action),
        _ => None,
    })
}

fn kills(report: &Report) -> usize {
    report.count(|e| matches!(e, Event::Kill { .. }))
}

fn dispatched_at(report: &Report, action: &str) -> Vec<u64> {
    report
        .records
        .iter()
        .filter(|r| matches!(&r.event, Event::Dispatch { action: a, .. } if a == action))
        .map(|r| r.at_ms)
        .collect()
}

fn ran_twice_at_once(report: &Report) -> Vec<String> {
    let mut running: HashMap<&str, usize> = HashMap::new();
    let mut twice = Vec::new();
    for record in &report.records {
        match &record.event {
            Event::ExecStart { action, .. } => {
                let count = running.entry(action).or_default();
                *count += 1;
                if *count > 1 {
                    twice.push(format!("{action}@{}", record.at_ms));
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

fn two_running_then(name: &str, seed: u64) -> Scenario {
    Scenario::new(name, seed)
        .workers(1, production())
        .at(0, Step::execute("c1", Action::new(1).run_ms(40_000)))
        .at(0, Step::execute("c2", Action::new(2).run_ms(40_000)))
        .settle(Duration::from_mins(3))
}

const fn link(link: Link) -> Step {
    Step::SetLink { worker: 0, link }
}

/// The connection is cut five seconds in; the worker reconnects on its own
/// backoff and is adopted.
#[test]
fn a_cut_inside_the_window_runs_nothing_twice() -> Result<(), Error> {
    let scenario =
        two_running_then("prod-cut-inside-window", 71).at(CUT_AT_MS, Step::CutWorker { worker: 0 });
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

/// Down for 30 s; the 20 s action finishes meanwhile and its result waits
/// for the next connection.
#[test]
fn a_result_finished_while_away_is_delivered_on_reconnect() -> Result<(), Error> {
    let scenario = Scenario::new("prod-result-while-away", 72)
        .workers(1, production())
        .at(0, Step::execute("c1", Action::new(1).run_ms(20_000)))
        .at(CUT_AT_MS, link(Link::Down))
        .at(CUT_AT_MS + 30_000, link(Link::Up))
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

/// Down for 90 s, past the window: the worker stops what it kept, the
/// scheduler requeues it once, and the second worker runs it.
#[test]
fn a_worker_away_past_the_window_is_requeued_once_it_has_stopped() -> Result<(), Error> {
    let scenario = Scenario::new("prod-past-the-window", 75)
        .workers(1, production())
        .at(0, Step::execute("c1", Action::new(1).run_ms(200_000)))
        .at(0, Step::execute("c2", Action::new(2).run_ms(200_000)))
        .at(CUT_AT_MS, link(Link::Down))
        .at(10_000, Step::add_workers(1, production()))
        .at(CUT_AT_MS + 90_000, link(Link::Up))
        .settle(Duration::from_mins(8));
    for report in run(&scenario, &["w0", "w1"])? {
        let backend = report.backend;
        for action in ["a1", "a2"] {
            assert_eq!(executions(&report, action), 2, "{backend:?} {action}");
            let again = dispatched_at(&report, action)[1];
            assert!(
                again >= CUT_AT_MS + WINDOW_MS,
                "{backend:?} {action} {again}"
            );
            assert!(
                again <= CUT_AT_MS + WINDOW_MS + 2 * WORKER_TIMEOUT_MS,
                "{backend:?} {action} {again}"
            );
        }
        assert!(ran_twice_at_once(&report).is_empty(), "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// A partition with no reset, shorter than the window: the scheduler times
/// the worker out and holds it, the worker hears of it when the link heals
/// and is adopted.
#[test]
fn a_short_silent_partition_runs_nothing_twice() -> Result<(), Error> {
    let scenario = two_running_then("prod-silent-short", 80)
        .at(CUT_AT_MS, link(Link::Partitioned))
        .at(CUT_AT_MS + 20_000, link(Link::Up));
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        for action in ["a1", "a2"] {
            assert_eq!(executions(&report, action), 1, "{backend:?} {action}");
        }
        assert!(ran_twice_at_once(&report).is_empty(), "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// A partition with no reset, longer than the window, with a second worker
/// to take the work. The scheduler keeps the worker alive and names a
/// silence, so the worker takes the connection for lost within it and
/// stops what it kept at the window's end, before the scheduler's hold
/// ends: the actions run again on the second worker, never in two places
/// at once.
#[test]
fn a_long_silent_partition_runs_nothing_twice_at_once() -> Result<(), Error> {
    let scenario = Scenario::new("prod-silent-long", 81)
        .workers(1, production())
        .at(0, Step::execute("c1", Action::new(1).run_ms(200_000)))
        .at(0, Step::execute("c2", Action::new(2).run_ms(200_000)))
        .at(CUT_AT_MS, link(Link::Partitioned))
        .at(10_000, Step::add_workers(1, production()))
        .at(CUT_AT_MS + 90_000, link(Link::Up))
        .settle(Duration::from_mins(8));
    for report in run(&scenario, &["w0", "w1"])? {
        let backend = report.backend;
        for action in ["a1", "a2"] {
            assert_eq!(executions(&report, action), 2, "{backend:?} {action}");
        }
        assert!(ran_twice_at_once(&report).is_empty(), "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// A partition with no reset, as a cut network makes: the worker's two
/// actions finish behind it, and it gives the connection up. The partition
/// heals and the worker reconnects and is adopted, but its old connection
/// still holds the keepalives the worker queued on it, naming only those
/// two. They reach the scheduler after the worker was given two more on the
/// new connection, and must not requeue what it runs.
#[test]
fn keepalives_from_before_a_reconnect_requeue_nothing() -> Result<(), Error> {
    let scenario = Scenario::new("prod-retransmit-after-adoption", 82)
        .workers(1, production())
        .at(0, Step::execute("c1", Action::new(1).run_ms(12_000)))
        .at(0, Step::execute("c2", Action::new(2).run_ms(12_000)))
        .at(CUT_AT_MS, link(Link::Partitioned))
        .at(20_000, link(Link::Retransmits))
        .at(25_000, Step::execute("c3", Action::new(3).run_ms(30_000)))
        .at(25_000, Step::execute("c4", Action::new(4).run_ms(30_000)))
        .at(27_000, Step::add_workers(1, production()))
        .at(30_000, link(Link::Up))
        .settle(Duration::from_mins(3));
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        for action in ["a1", "a2", "a3", "a4"] {
            assert_eq!(
                dispatches(&report, action),
                1,
                "{backend:?} {action}\n{}",
                report.tail(60)
            );
            assert_eq!(executions(&report, action), 1, "{backend:?} {action}");
        }
        assert!(ran_twice_at_once(&report).is_empty(), "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The worker is told to stop as the network is cut: its drain is held on
/// the connection, and so is its decline of a dispatch that reaches it once
/// the scheduler's side heals. It is restarted in place, reconnects, and is
/// given that action again. When the old connection's messages arrive they
/// must neither requeue what the worker runs nor drain it: the action runs
/// once more only, and the next one is still sent to the worker.
#[test]
fn a_drain_and_decline_from_before_a_restart_change_nothing() -> Result<(), Error> {
    let scenario = Scenario::new("prod-retransmit-drain-decline", 83)
        .workers(1, WorkerSpec::default().max_inflight(3))
        .at(0, Step::execute("c1", Action::new(1).run_ms(60_000)))
        .at(CUT_AT_MS, link(Link::Partitioned))
        .at(6_000, Step::StopWorker { worker: 0 })
        .at(7_000, Step::execute("c2", Action::new(2).run_ms(30_000)))
        .at(12_000, link(Link::Retransmits))
        .at(
            13_000,
            Step::RestartWorker {
                worker: 0,
                half_open: true,
            },
        )
        .at(20_000, link(Link::Up))
        .at(25_000, Step::execute("c3", Action::new(3).run_ms(5_000)))
        .settle(Duration::from_mins(3));
    for backend in [Backend::Memory, Backend::FakeRedis] {
        let report = scenario.run_on(backend)?;
        // The old process's decline reaches the trace when it is delivered,
        // under the worker's name: the invariants would read it as the
        // restarted process declining the dispatch it then ran.
        let records: Vec<Record> = report
            .records
            .iter()
            .filter(|r| !(r.at_ms >= 20_000 && matches!(&r.event, Event::Decline { .. })))
            .cloned()
            .collect();
        let violations = check(&as_kept(&records, &["w0"]), &report.facts);
        assert!(
            violations.is_empty(),
            "{backend:?}: {violations:?}\n{}",
            report.tail(80)
        );
        let declines =
            report.count(|e| matches!(e, Event::Decline { action, .. } if action == "a2"));
        assert_eq!(declines, 1, "{backend:?}\n{}", report.tail(80));
        assert_eq!(
            dispatches(&report, "a2"),
            2,
            "{backend:?}\n{}",
            report.tail(80)
        );
        assert_eq!(executions(&report, "a2"), 1, "{backend:?}");
        assert_eq!(executions(&report, "a3"), 1, "{backend:?}");
        assert!(ran_twice_at_once(&report).is_empty(), "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}\n{}", report.tail(80));
    }
    Ok(())
}

/// After the cut the worker meets a scheduler that does not adopt: it stops
/// what it kept and carries on; the scheduler it left requeues that at the
/// end of the hold.
#[test]
fn a_worker_that_meets_a_scheduler_that_does_not_adopt_stops_what_it_kept() -> Result<(), Error> {
    let scenario = two_running_then("prod-older-scheduler", 78)
        .at(CUT_AT_MS, link(Link::OlderScheduler))
        .at(CUT_AT_MS, Step::CutWorker { worker: 0 });
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        for action in ["a1", "a2"] {
            assert_eq!(executions(&report, action), 2, "{backend:?} {action}");
            let again = dispatched_at(&report, action)[1];
            assert!(
                again >= CUT_AT_MS + WINDOW_MS,
                "{backend:?} {action} {again}"
            );
        }
        assert!(ran_twice_at_once(&report).is_empty(), "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// One action hangs past the executing ceiling and is killed; the worker
/// answers the kill and its other action goes on.
#[test]
fn a_kill_the_worker_answers_costs_its_other_action_nothing() -> Result<(), Error> {
    let scenario = Scenario::new("prod-answered-kill", 79)
        .spec(|spec| spec.max_action_executing_timeout_s = 100)
        .workers(1, production())
        .at(
            0,
            Step::execute("c1", Action::new(1).attempts(&[Run::Hang, Run::Succeed])),
        )
        .at(110_000, Step::execute("c2", Action::new(2).run_ms(80_000)))
        .settle(Duration::from_mins(3));
    for report in run(&scenario, &["w0"])? {
        let backend = report.backend;
        assert!(kills(&report) >= 1, "{backend:?}");
        assert_eq!(dispatches(&report, "a2"), 1, "{backend:?}");
        assert_eq!(executions(&report, "a2"), 1, "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The scheduler process dies mid-build and a new one starts. On the store
/// that outlives it nothing runs a second time; on memory the queue died
/// with it.
#[test]
fn a_scheduler_restart_mid_build_redispatches_nothing_the_store_kept() -> Result<(), Error> {
    let mut scenario = Scenario::new("prod-scheduler-restart", 76)
        .workers(2, production())
        .at(CUT_AT_MS, Step::SchedulerRestart)
        .settle(Duration::from_mins(3));
    for seed in 1..=4 {
        scenario = scenario.at(
            0,
            Step::execute(&format!("c{seed}"), Action::new(seed).run_ms(30_000)),
        );
    }
    for report in run(&scenario, &["w0", "w1"])? {
        let backend = report.backend;
        let runs = if backend == Backend::FakeRedis { 1 } else { 2 };
        for action in ["a1", "a2", "a3", "a4"] {
            assert_eq!(dispatches(&report, action), runs, "{backend:?} {action}");
            assert_eq!(executions(&report, action), runs, "{backend:?} {action}");
        }
        if backend == Backend::FakeRedis {
            assert_eq!(kills(&report), 0, "{backend:?}");
        }
        assert!(ran_twice_at_once(&report).is_empty(), "{backend:?}");
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// Each of three replicas in turn is stopped (`stop`) for three seconds,
/// ten seconds apart, during a build of 20 s actions, so every stop finds
/// work executing. Its workers move to the next replica with what they
/// kept and come back when it is up; its clients move on and stay.
fn rolled_in_turn(name: &str, stop: &Step) -> Scenario {
    const REPLICAS: usize = 3;
    let down_at = |replica: usize| 5_000 + replica as u64 * 10_000;
    let mut scenario = Scenario::new(name, 19)
        .backends(&[Backend::Replicas(3)])
        .settle(Duration::from_mins(5));
    for replica in 0..REPLICAS {
        let next = (replica + 1) % REPLICAS;
        scenario = scenario
            .at(0, Step::add_workers(2, production()).on(replica))
            .at(down_at(replica), stop.clone().on(replica))
            .at(down_at(replica) + 3_000, Step::SchedulerUp.on(replica));
        for worker in [2 * replica, 2 * replica + 1] {
            scenario = scenario
                .at(
                    down_at(replica) + 200,
                    Step::MoveWorker {
                        worker,
                        replica: next,
                    },
                )
                .at(
                    down_at(replica) + 3_200,
                    Step::MoveWorker { worker, replica },
                );
        }
    }
    for i in 0..12u32 {
        let at = 100 + u64::from(i) * 300;
        let op = format!("c{i}");
        let home = i as usize % REPLICAS;
        scenario = scenario.at(
            at,
            Step::execute(&op, Action::new(i).run_ms(20_000)).on(home),
        );
        let mut now_home = home;
        for replica in 0..REPLICAS {
            if now_home == replica {
                now_home = (replica + 1) % REPLICAS;
                scenario = scenario.at(down_at(replica), Step::move_client(&op, now_home));
            }
        }
    }
    scenario
}

/// Each of the twelve actions runs once, nothing runs in two places at
/// once, and every client gets its answer.
fn rolled_runs_each_once(stop: &Step, name: &str) -> Result<(), Error> {
    let scenario = rolled_in_turn(name, stop);
    let keepers: Vec<String> = (0..6).map(|w| format!("w{w}")).collect();
    let keepers: Vec<&str> = keepers.iter().map(String::as_str).collect();
    let report = scenario.run_on(Backend::Replicas(3))?;
    assert_clean(&scenario, &report, &keepers);
    for i in 0..12 {
        assert_eq!(executions(&report, &format!("a{i}")), 1, "a{i}");
    }
    assert!(ran_twice_at_once(&report).is_empty());
    assert_eq!(report.outcomes().len(), 12);
    assert!(all_exited_zero(&report));
    Ok(())
}

#[test]
fn a_rolling_restart_of_replicas() -> Result<(), Error> {
    rolled_runs_each_once(&Step::SchedulerStop, "prod-rolling-restart")
}

#[test]
fn a_rolling_crash_of_replicas() -> Result<(), Error> {
    rolled_runs_each_once(&Step::SchedulerDown, "prod-rolling-crash")
}

/// Replica `r0` dies while its worker runs a 60 s action; `w1` waits on
/// `r1`. The worker either reaches `r1` 200 ms later, as it would through
/// the service in front of the replicas, or reaches no replica at all.
fn replica_dies_while_executing(name: &str, worker_moves: bool) -> Scenario {
    let mut scenario = Scenario::new(name, 21)
        .backends(&[Backend::Replicas(2)])
        .at(0, Step::add_workers(1, production()))
        .at(100, Step::execute("c1", Action::new(1).run_ms(60_000)))
        .at(1_000, Step::add_workers(1, production()).on(1))
        .at(3_000, Step::SchedulerDown.on(0))
        .at(3_000, Step::move_client("c1", 1))
        .settle(Duration::from_mins(4));
    scenario = if worker_moves {
        scenario.at(
            3_200,
            Step::MoveWorker {
                worker: 0,
                replica: 1,
            },
        )
    } else {
        // Its link is down from the death on, so it reaches no replica,
        // the new leader included.
        scenario.at(3_000, link(Link::Down))
    };
    scenario
}

fn run_replicas(scenario: &Scenario, keepers: &[&str]) -> Result<Report, Error> {
    let report = scenario.run_on(Backend::Replicas(2))?;
    assert_clean(scenario, &report, keepers);
    Ok(report)
}

#[test]
fn a_replica_dies_and_its_worker_reaches_the_peer() -> Result<(), Error> {
    let report = run_replicas(
        &replica_dies_while_executing("prod-replica-dies-worker-moves", true),
        &["w0", "w1"],
    )?;
    assert_eq!(executions(&report, "a1"), 1);
    assert!(ran_twice_at_once(&report).is_empty());
    Ok(())
}

/// Stranded, the worker keeps the action to its window's end and then
/// stops it; the new leader requeues it only once its hold of the workers
/// the old leader had, two worker timeouts and the window, has passed. It
/// runs twice, never in two places at once.
#[test]
fn a_replica_dies_and_its_worker_reaches_no_replica() -> Result<(), Error> {
    let report = run_replicas(
        &replica_dies_while_executing("prod-replica-dies-worker-stranded", false),
        &["w0", "w1"],
    )?;
    assert_eq!(executions(&report, "a1"), 2);
    assert!(ran_twice_at_once(&report).is_empty());
    assert!(all_exited_zero(&report));
    Ok(())
}

/// The worker process is killed while it runs an action and a new process
/// starts: the new one has a new id, so the scheduler holds the old one's
/// action, two worker timeouts and the window, before it runs it again.
#[test]
fn a_worker_process_killed_mid_action_is_requeued_after_the_hold() -> Result<(), Error> {
    let scenario = Scenario::new("prod-worker-process-killed", 13)
        .workers(1, production())
        .at(100, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(3_000, Step::KillWorker { worker: 0 })
        .at(5_000, Step::add_workers(1, production()))
        .settle(Duration::from_mins(4));
    for report in run(&scenario, &["w0", "w1"])? {
        let backend = report.backend;
        assert_eq!(executions(&report, "a1"), 2, "{backend:?}");
        let again = dispatched_at(&report, "a1")[1];
        assert!(
            (3_000 + WORKER_TIMEOUT_MS + WINDOW_MS..=3_000 + 4 * WORKER_TIMEOUT_MS + WINDOW_MS)
                .contains(&again),
            "{backend:?}: dispatched again at {again} ms"
        );
        assert!(all_exited_zero(&report), "{backend:?}");
    }
    Ok(())
}

/// The worker process dies mid-action and a new one starts in its place
/// under the same id, with the old connection closed (`half_open: false`)
/// or still open at the scheduler's end (`true`). The new process reports
/// nothing running, so the action is requeued at once.
fn restarted_in_place(name: &str, half_open: bool) -> Scenario {
    Scenario::new(name, 13)
        .workers(1, production())
        .at(100, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(
            3_000,
            Step::RestartWorker {
                worker: 0,
                half_open,
            },
        )
        .settle(Duration::from_mins(4))
}

#[test]
fn a_worker_process_restarted_in_place_has_its_action_requeued_at_once() -> Result<(), Error> {
    for half_open in [false, true] {
        let scenario =
            restarted_in_place(&format!("prod-restart-half-open-{half_open}"), half_open);
        for report in run(&scenario, &["w0"])? {
            let backend = report.backend;
            assert_eq!(executions(&report, "a1"), 2, "{backend:?} {half_open}");
            let again = dispatched_at(&report, "a1")[1];
            assert!(
                again < 3_000 + WORKER_TIMEOUT_MS,
                "{backend:?} half open {half_open}: dispatched again at {again} ms"
            );
            assert!(ran_twice_at_once(&report).is_empty(), "{backend:?}");
            assert!(all_exited_zero(&report), "{backend:?}");
        }
    }
    Ok(())
}

/// As above with two replicas: `r0`, the leader, dies with the worker
/// process, and the restarted process reaches `r1` under the same id once
/// `r1` has taken the lease. The action is requeued as soon as it does:
/// within one capped backoff of the takeover, the first connection the new
/// leader takes.
#[test]
fn a_worker_process_restarted_in_place_after_its_replica_died_is_requeued_at_once()
-> Result<(), Error> {
    let scenario = Scenario::new("prod-restart-replica-dies", 14)
        .backends(&[Backend::Replicas(2)])
        .at(0, Step::add_workers(1, production()))
        .at(100, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(1_000, Step::add_workers(1, production()).on(1))
        .at(3_000, Step::SchedulerDown.on(0))
        .at(3_000, Step::move_client("c1", 1))
        .at(
            3_000,
            Step::MoveWorker {
                worker: 0,
                replica: 1,
            },
        )
        .at(
            3_000,
            Step::RestartWorker {
                worker: 0,
                half_open: false,
            },
        )
        .settle(Duration::from_mins(4));
    let report = run_replicas(&scenario, &["w0", "w1"])?;
    assert_eq!(executions(&report, "a1"), 2);
    let takeover = report
        .records
        .iter()
        .find(|r| r.at_ms > 3_000 && matches!(r.event, Event::WorkerConnected { .. }))
        .map(|r| r.at_ms)
        .expect("the new leader takes a connection");
    assert!(
        takeover >= 3_000 + WORKER_TIMEOUT_MS,
        "a leader at {takeover} ms, before the lease lapsed"
    );
    let again = dispatched_at(&report, "a1")[1];
    assert!(
        again <= takeover + 6_000,
        "dispatched again at {again} ms, the new leader leading from {takeover} ms"
    );
    assert!(ran_twice_at_once(&report).is_empty());
    Ok(())
}

/// The restarted process reaches the peer `r1` under the same id while
/// `r0`, which it was connected to, stays up: the peer requeues the action
/// at once.
#[test]
fn a_worker_process_restarted_in_place_that_reaches_a_live_peer() -> Result<(), Error> {
    let scenario = Scenario::new("prod-restart-to-a-peer", 15)
        .backends(&[Backend::Replicas(2)])
        .at(0, Step::add_workers(1, production()))
        .at(100, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(1_000, Step::add_workers(1, production()).on(1))
        .at(
            3_000,
            Step::MoveWorker {
                worker: 0,
                replica: 1,
            },
        )
        .at(
            3_000,
            Step::RestartWorker {
                worker: 0,
                half_open: false,
            },
        )
        .settle(Duration::from_mins(4));
    let report = run_replicas(&scenario, &["w0", "w1"])?;
    assert_eq!(executions(&report, "a1"), 2);
    let again = dispatched_at(&report, "a1")[1];
    assert!(
        again < 3_000 + WORKER_TIMEOUT_MS,
        "dispatched again at {again} ms"
    );
    assert!(ran_twice_at_once(&report).is_empty());
    assert!(all_exited_zero(&report));
    Ok(())
}
