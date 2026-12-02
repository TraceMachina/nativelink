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

//! Two scheduler replicas on one store, one leading under the lease and the
//! other standing by, reached as through a Service: each connection lands
//! on either, and a client or worker turned away as not the leader tries
//! again at once. The failovers are the three of the lease's timelines: the
//! leader killed, cut off from the store, and stopped. The workers are the
//! stand-in that keeps its actions, so in each nothing runs twice and
//! nothing is lost.

use core::time::Duration;
use std::collections::{BTreeMap, HashMap};

use nativelink_error::Error;
use nativelink_sim::{
    Action, Backend, Event, Invariant, Keeps, LEADER, Link, Outcome, Record, Report, Scenario,
    Step, WorkerSpec, check,
};

const ACTIONS: u32 = 4;
const FAILOVER_AT_MS: u64 = 5_000;
/// Long enough that a worker cut off at the failover still runs its
/// actions when a new leader without the hold would rerun them.
const LONG_RUN_MS: u64 = 60_000;

fn keeper() -> WorkerSpec {
    WorkerSpec::default()
        .max_inflight(2)
        .keeps_actions(Keeps::ALL)
}

/// The trace as the invariants should read workers that keep their
/// actions: a lost connection ends nothing they run, and what they stop
/// themselves is a kill.
fn as_kept(records: &[Record]) -> Vec<Record> {
    let mut out = Vec::with_capacity(records.len());
    for record in records {
        match &record.event {
            Event::WorkerDisconnected { .. } => {}
            Event::ExecEnd {
                worker,
                action,
                killed: true,
                ..
            } => {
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

fn executions(report: &Report, action: &str) -> usize {
    report.count(|e| matches!(e, Event::ExecStart { action: a, .. } if a == action))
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

/// A build of `ACTIONS` thirty-second actions on two workers that keep
/// what they run, through a leased pair, with `failover` applied to the
/// leader five seconds in.
fn build(name: &str, seed: u64, failover: Option<Step>) -> Scenario {
    build_running(name, seed, failover, 30_000)
}

/// `build` with actions that run `run_ms`.
fn build_running(name: &str, seed: u64, failover: Option<Step>, run_ms: u64) -> Scenario {
    let mut scenario = Scenario::new(name, seed)
        .backends(&[Backend::Replicas(2)])
        .workers(2, keeper())
        .settle(Duration::from_mins(4));
    for i in 0..ACTIONS {
        scenario = scenario.at(
            100,
            Step::execute(&format!("c{i}"), Action::new(i).run_ms(run_ms)),
        );
    }
    if let Some(failover) = failover {
        scenario = scenario.at(FAILOVER_AT_MS, failover.on(LEADER));
    }
    scenario
}

/// Every action ran exactly once, never in two places, every client got
/// its result, and the trace holds to the invariants.
fn nothing_twice_and_nothing_lost(scenario: &Scenario) -> Result<Report, Error> {
    let report = scenario.run_on(Backend::Replicas(2))?;
    let mut violations = check(&as_kept(&report.records), &report.facts);
    // A silent worker that keeps its actions is held, not evicted.
    violations.retain(|violation| {
        !(violation.invariant == Invariant::I6 && violation.detail.contains("went silent"))
    });
    assert!(
        violations.is_empty(),
        "{}: {violations:?}\n{}",
        scenario.name(),
        report.tail(80)
    );
    for i in 0..ACTIONS {
        let action = format!("a{i}");
        assert_eq!(
            executions(&report, &action),
            1,
            "{}: {action}\n{}",
            scenario.name(),
            report.tail(80)
        );
    }
    assert_eq!(ran_twice_at_once(&report), Vec::<String>::new());
    let outcomes: BTreeMap<String, Option<Outcome>> = report.outcomes();
    assert_eq!(outcomes.len(), ACTIONS as usize);
    assert!(
        outcomes
            .values()
            .all(|outcome| *outcome == Some(Outcome::Exited(0))),
        "{}: {outcomes:?}\n{}",
        scenario.name(),
        report.tail(80)
    );
    Ok(report)
}

/// With no fault, the standby turns away whoever reaches it and they find
/// the leader at once: every action runs once.
#[test]
fn a_leased_pair_runs_a_build_through_its_leader() -> Result<(), Error> {
    nothing_twice_and_nothing_lost(&build("lease-no-fault", 91, None)).map(drop)
}

/// The leader's process dies. Its lease lapses, the standby takes it, the
/// workers reconnect to the new leader with what they kept and it adopts
/// them, and the clients subscribe there again.
#[test]
fn the_leader_killed_mid_build_runs_nothing_twice() -> Result<(), Error> {
    nothing_twice_and_nothing_lost(&build("lease-leader-killed", 92, Some(Step::SchedulerDown)))
        .map(drop)
}

/// The leader loses the store for good. It cannot renew, steps down before
/// its gate falls and closes every connection; the standby takes the lease
/// once it lapses, and the workers and clients move there.
#[test]
fn the_leader_cut_off_from_the_store_runs_nothing_twice() -> Result<(), Error> {
    nothing_twice_and_nothing_lost(&build(
        "lease-leader-store-less",
        93,
        Some(Step::RedisPartition { partitioned: true }),
    ))
    .map(drop)
}

/// The leader is told to stop. It steps down and releases the lease, and
/// the standby takes it within a renewal.
#[test]
fn the_leader_stopped_mid_build_runs_nothing_twice() -> Result<(), Error> {
    nothing_twice_and_nothing_lost(&build(
        "lease-leader-stopped",
        94,
        Some(Step::SchedulerStop),
    ))
    .map(drop)
}

/// The leader's store traffic stops getting through at five seconds and
/// TCP keeps it, as across a partition, until the network heals at 90 s.
/// The leader steps down when no renewal is confirmed and the standby
/// takes the lease once it lapses. The journal writes only on a change, and
/// nothing changes while the actions run, so the old leader has nothing to
/// deliver late; `a_deposed_leaders_late_append_is_refused` has one.
#[test]
fn a_partition_that_heals_runs_nothing_twice() -> Result<(), Error> {
    let scenario = build(
        "lease-partition-heals",
        95,
        Some(Step::RedisHeld { held: true }),
    )
    .at(90_000, Step::RedisHeld { held: false });
    nothing_twice_and_nothing_lost(&scenario).map(drop)
}

/// The leader process freezes at five seconds and resumes at 40 s: nothing
/// it sends reaches the store or a worker meanwhile, and it finds, on
/// resuming, that its gate fell and the lease went to the standby.
#[test]
fn a_leader_frozen_and_resumed_runs_nothing_twice() -> Result<(), Error> {
    let mut scenario = build(
        "lease-leader-frozen",
        96,
        Some(Step::RedisHeld { held: true }),
    );
    for worker in 0..2 {
        scenario = scenario
            .at(
                FAILOVER_AT_MS,
                Step::SetLink {
                    worker,
                    link: Link::Silent,
                },
            )
            .at(
                40_000,
                Step::SetLink {
                    worker,
                    link: Link::Up,
                },
            );
    }
    nothing_twice_and_nothing_lost(&scenario.at(40_000, Step::RedisHeld { held: false }))?;
    Ok(())
}

/// The leader dies at five seconds and one worker hears from no scheduler
/// until 50 s, long after the new leader took over but inside its hold and
/// the worker's own window. The new leader holds what that worker runs
/// until it comes back, and goes on with it then: nothing runs twice.
#[test]
fn a_worker_back_late_inside_the_hold_runs_nothing_twice() -> Result<(), Error> {
    let scenario = build("lease-worker-late", 97, Some(Step::SchedulerDown))
        .at(
            FAILOVER_AT_MS,
            Step::SetLink {
                worker: 0,
                link: Link::Silent,
            },
        )
        .at(
            50_000,
            Step::SetLink {
                worker: 0,
                link: Link::Up,
            },
        );
    nothing_twice_and_nothing_lost(&scenario).map(drop)
}

/// The leader dies at five seconds and one worker hears from no scheduler
/// again. It runs what it has on until its window ends, so the new leader
/// holds that worker for the hold: only then is what it ran given to a
/// third worker, free all along, never while the first may still run it,
/// and every action still finishes.
#[test]
fn a_worker_that_never_returns_has_its_actions_rerun_after_the_hold() -> Result<(), Error> {
    let scenario = build_running(
        "lease-worker-gone",
        98,
        Some(Step::SchedulerDown),
        LONG_RUN_MS,
    )
    .at(1_000, Step::add_workers(1, keeper()))
    .at(
        FAILOVER_AT_MS,
        Step::SetLink {
            worker: 0,
            link: Link::Silent,
        },
    );
    let report = scenario.run_on(Backend::Replicas(2))?;
    assert_eq!(
        ran_twice_at_once(&report),
        Vec::<String>::new(),
        "{}",
        report.tail(80)
    );
    let outcomes = report.outcomes();
    assert_eq!(outcomes.len(), ACTIONS as usize);
    assert!(
        outcomes
            .values()
            .all(|outcome| *outcome == Some(Outcome::Exited(0))),
        "{outcomes:?}\n{}",
        report.tail(80)
    );
    Ok(())
}

/// Every replica of the store is lost five seconds in, for good. The
/// primary still applies the lease, so the leader leads on: from the loss
/// no worker or client is turned away, and every action runs once. Before
/// it, a client that calls before the first lease is taken can be.
#[test]
fn every_store_replica_lost_mid_build_stops_nothing() -> Result<(), Error> {
    let scenario =
        build("lease-replicas-lost", 99, None).at(FAILOVER_AT_MS, Step::RedisReplicas { count: 0 });
    let report = nothing_twice_and_nothing_lost(&scenario)?;
    let from_the_loss = |of: fn(&Event) -> bool| {
        report
            .records
            .iter()
            .filter(|r| r.at_ms >= FAILOVER_AT_MS && of(&r.event))
            .count()
    };
    assert_eq!(
        from_the_loss(|e| matches!(e, Event::WorkerDisconnected { .. })),
        0,
        "{}",
        report.tail(60)
    );
    assert_eq!(
        from_the_loss(|e| matches!(e, Event::ClientReconnect { .. })),
        0,
        "{}",
        report.tail(60)
    );
    Ok(())
}

/// The residual of leading on whatever the replicas: a zone partition
/// isolates the store's primary with the leader and one worker. The far
/// side promotes a copy of the store, and the standby takes the lease there
/// once its copied expiry passes: two leaders, each fenced on its own
/// primary. What the isolated primary took is lost when the partition
/// heals: an action submitted there meanwhile is not found afterwards, and
/// its client executes it again. An action whose client took its result on
/// one side is retired on the other once its client's lease runs out, so
/// only actions some client still waits on run again. Known failure, kept
/// so the cost stays in sight: actions run twice, and every client still
/// gets the right result.
#[test]
fn a_primary_isolated_with_its_leader_runs_two_leaders_until_it_heals() -> Result<(), Error> {
    let scenario = build(
        "lease-isolated-primary",
        100,
        Some(Step::IsolatePrimary { workers: vec![0] }),
    )
    .at(150_000, Step::HealIsolation)
    // Two hundred seconds each, and after the heal more of them than the
    // workers have room for: the last starts only as another ends.
    .settle(Duration::from_mins(8));
    // Submitted while both lead: some reach the isolated one.
    let mut scenario = scenario;
    for i in ACTIONS..ACTIONS * 2 {
        scenario = scenario.at(
            40_000,
            Step::execute(&format!("c{i}"), Action::new(i).run_ms(200_000)),
        );
    }
    let report = scenario.run_on(Backend::Replicas(2))?;
    assert!(
        report.count(|e| matches!(e, Event::ClientResubmit { .. })) > 0,
        "no client found its operation lost and executed it again\n{}",
        report.tail(120)
    );
    // Two leaders: some action's result taken twice.
    let mut taken: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for record in &report.records {
        if let Event::Result {
            worker,
            action,
            ok: true,
        } = &record.event
        {
            taken.entry(action).or_default().push(worker);
        }
    }
    assert!(
        taken.values().any(|workers| workers.len() > 1),
        "no action's result was taken twice; if the two-leader residual is gone, say so here and in the design\n{}",
        report.tail(120)
    );
    let outcomes: BTreeMap<String, Option<Outcome>> = report.outcomes();
    assert_eq!(outcomes.len(), 2 * ACTIONS as usize);
    assert!(
        outcomes
            .values()
            .all(|outcome| *outcome == Some(Outcome::Exited(0))),
        "{outcomes:?}\n{}",
        report.tail(120)
    );
    Ok(())
}

// The production worker across a leader's death.

/// The scheduler's worker timeout, and the adoption window it names.
const WORKER_TIMEOUT_MS: u64 = 10_000;
const WINDOW_MS: u64 = 60_000;
/// The longest a worker turned away waits before it connects again.
const KEPT_RETRY_MAX_DELAY_MS: u64 = 5_000;

/// When the new leader took its first connection after the old one died at
/// `died_at`. No replica takes one before it leads, and a worker turned
/// away reconnects within one capped backoff, 5 s, of the takeover.
fn first_connection_after(report: &Report, died_at: u64) -> u64 {
    report
        .records
        .iter()
        .find(|r| r.at_ms > died_at && matches!(r.event, Event::WorkerConnected { .. }))
        .map(|r| r.at_ms)
        .expect("the new leader takes a connection")
}

fn dispatched_at(report: &Report, action: &str) -> Vec<u64> {
    report
        .records
        .iter()
        .filter(|r| matches!(&r.event, Event::Dispatch { action: a, .. } if a == action))
        .map(|r| r.at_ms)
        .collect()
}

/// The trace holds to the invariants, nothing ran in two places at once,
/// and every client got its result.
fn clean_and_answered(scenario: &Scenario, report: &Report, actions: usize) {
    let violations = check(&report.records, &report.facts);
    assert!(
        violations.is_empty(),
        "{}: {violations:?}\n{}",
        scenario.name(),
        report.tail(80)
    );
    assert_eq!(ran_twice_at_once(report), Vec::<String>::new());
    let outcomes = report.outcomes();
    assert_eq!(outcomes.len(), actions);
    assert!(
        outcomes
            .values()
            .all(|outcome| *outcome == Some(Outcome::Exited(0))),
        "{}: {outcomes:?}\n{}",
        scenario.name(),
        report.tail(80)
    );
}

/// `count` minute-long actions execute on as many production workers when
/// the leader dies at `died_at`, once every one has started. The workers
/// keep them, reach the new leader through routing once it has taken the
/// lease, and are adopted: each action runs once.
fn executing_on_a_dead_leader(name: &str, count: u32, died_at: u64) -> Scenario {
    let mut scenario = Scenario::new(name, 6)
        .backends(&[Backend::Replicas(2)])
        .at(0, Step::add_workers(count as usize, WorkerSpec::default()))
        .at(died_at, Step::SchedulerDown.on(LEADER))
        .settle(Duration::from_mins(5));
    for i in 0..count {
        scenario = scenario.at(
            100,
            Step::execute(&format!("c{i}"), Action::new(i).run_ms(60_000)),
        );
    }
    scenario
}

fn assert_each_once_across_the_death(
    scenario: &Scenario,
    count: u32,
    died_at: u64,
) -> Result<(), Error> {
    let report = scenario.run_on(Backend::Replicas(2))?;
    clean_and_answered(scenario, &report, count as usize);
    let started_before = report
        .records
        .iter()
        .filter(|r| r.at_ms < died_at && matches!(r.event, Event::ExecStart { .. }))
        .count();
    assert_eq!(started_before, count as usize, "executing at the death");
    for i in 0..count {
        assert_eq!(executions(&report, &format!("a{i}")), 1, "a{i}");
    }
    Ok(())
}

#[test]
fn twenty_actions_executing_on_a_dead_leader_finish_on_the_new_leader() -> Result<(), Error> {
    assert_each_once_across_the_death(
        &executing_on_a_dead_leader("lease-dead-leader-20-executing", 20, FAILOVER_AT_MS),
        20,
        FAILOVER_AT_MS,
    )
}

#[test]
#[ignore = "nightly: 200 executing"]
fn two_hundred_actions_executing_on_a_dead_leader_finish_on_the_new_leader() -> Result<(), Error> {
    // Two hundred take longer to place than five seconds.
    assert_each_once_across_the_death(
        &executing_on_a_dead_leader("lease-dead-leader-200-executing", 200, 15_000),
        200,
        15_000,
    )
}

/// The leader dies five seconds in while a production worker runs a
/// `run_ms` action, and that worker's link is down from then on; a second
/// worker waits. `back_at` brings the link up again.
fn stranded_at_the_death(name: &str, run_ms: u64, back_at: Option<u64>) -> Scenario {
    let mut scenario = Scenario::new(name, 7)
        .backends(&[Backend::Replicas(2)])
        .at(0, Step::add_workers(1, WorkerSpec::default()))
        .at(100, Step::execute("c1", Action::new(1).run_ms(run_ms)))
        .at(1_000, Step::add_workers(1, WorkerSpec::default()))
        .at(FAILOVER_AT_MS, Step::SchedulerDown.on(LEADER))
        .at(
            FAILOVER_AT_MS,
            Step::SetLink {
                worker: 0,
                link: Link::Down,
            },
        )
        .settle(Duration::from_mins(6));
    if let Some(back_at) = back_at {
        scenario = scenario.at(
            back_at,
            Step::SetLink {
                worker: 0,
                link: Link::Up,
            },
        );
    }
    scenario
}

/// A worker that never returns stops what it kept at its window's end; the
/// new leader holds it for two worker timeouts and the window from the
/// takeover, and only then reruns its action, on the second worker, within
/// two worker timeouts of the hold's end. The takeover is up to one capped
/// backoff before the first connection the new leader takes.
#[test]
fn a_worker_that_never_returns_has_its_action_rerun_when_the_new_leaders_hold_ends()
-> Result<(), Error> {
    let scenario = stranded_at_the_death("lease-worker-never-returns", 60_000, None);
    let report = scenario.run_on(Backend::Replicas(2))?;
    clean_and_answered(&scenario, &report, 1);
    assert_eq!(executions(&report, "a1"), 2);
    let first = first_connection_after(&report, FAILOVER_AT_MS);
    let hold = 2 * WORKER_TIMEOUT_MS + WINDOW_MS;
    let again = dispatched_at(&report, "a1")[1];
    assert!(
        (first + hold - KEPT_RETRY_MAX_DELAY_MS..=first + hold + 2 * WORKER_TIMEOUT_MS)
            .contains(&again),
        "rerun at {again} ms, the new leader's first connection at {first} ms"
    );
    Ok(())
}

/// The stranded worker comes back while its action, rerun after the hold,
/// still runs on the second worker. It stopped what it kept at its window's
/// end, reports nothing, and runs no second copy: one result in all.
#[test]
fn a_worker_that_returns_after_its_action_was_rerun_runs_no_second_copy() -> Result<(), Error> {
    let scenario = stranded_at_the_death("lease-worker-returns-late", 150_000, Some(130_000));
    let report = scenario.run_on(Backend::Replicas(2))?;
    clean_and_answered(&scenario, &report, 1);
    assert_eq!(executions(&report, "a1"), 2);
    assert_eq!(
        report.count(|e| matches!(e, Event::Result { ok: true, .. })),
        1
    );
    assert!(
        report.records.iter().any(|r| r.at_ms >= 130_000
            && matches!(&r.event, Event::WorkerConnected { worker, .. } if worker == "w0")),
        "the worker never came back"
    );
    Ok(())
}

/// `ACTIONS` actions of `run_ms` submitted at `submit_at` to a leased pair
/// whose leader dies at ten seconds.
fn submitted_then_the_leader_dies(name: &str, seed: u64, submit_at: u64) -> Scenario {
    let mut scenario = Scenario::new(name, seed)
        .backends(&[Backend::Replicas(2)])
        .at(10_000, Step::SchedulerDown.on(LEADER))
        .settle(Duration::from_mins(4));
    for i in 0..ACTIONS {
        scenario = scenario.at(
            submit_at,
            Step::execute(&format!("c{i}"), Action::new(i).run_ms(30_000)),
        );
    }
    scenario
}

fn resubmits(report: &Report) -> usize {
    report.count(|e| matches!(e, Event::ClientResubmit { .. }))
}

/// Actions queued on a leader that dies before any worker comes are in its
/// journal: the next leader replays them, the clients find them by name,
/// and the workers that come later run each once.
#[test]
fn actions_queued_on_a_dead_leader_run_once_on_the_next() -> Result<(), Error> {
    let scenario = submitted_then_the_leader_dies("lease-queued-on-a-dead-leader", 101, 100)
        .at(15_000, Step::add_workers(2, keeper()));
    let report = nothing_twice_and_nothing_lost(&scenario)?;
    assert_eq!(resubmits(&report), 0, "{}", report.tail(80));
    Ok(())
}

/// The store runs out of memory before the actions come and has room again
/// before the leader dies. The journal appends nothing meanwhile, then
/// snapshots what it did not append and appends again, so the next leader
/// replays all of it: the clients find their operations, and the workers,
/// which keep what they run, are adopted with it. Nothing runs twice.
#[test]
fn a_journal_out_of_memory_that_recovers_loses_nothing_at_the_failover() -> Result<(), Error> {
    let scenario = submitted_then_the_leader_dies("lease-journal-out-of-memory", 102, 2_000)
        .workers(2, keeper())
        .at(
            1_000,
            Step::RedisOutOfMemory {
                out_of_memory: true,
            },
        )
        .at(
            4_000,
            Step::RedisOutOfMemory {
                out_of_memory: false,
            },
        );
    let report = nothing_twice_and_nothing_lost(&scenario)?;
    assert_eq!(resubmits(&report), 0, "{}", report.tail(80));
    Ok(())
}

/// The store runs out of memory before the actions come and the leader dies
/// inside the window, before the journal recovers. The journal holds none
/// of the actions, so the next leader replays without them: their clients
/// find them gone and execute them again, and what ran in the window runs
/// again. The cost RFC'd for a failover inside a degraded window, kept in
/// sight: every client is still answered, and nothing is lost.
#[test]
fn a_failover_inside_an_out_of_memory_window_reruns_what_ran_in_it() -> Result<(), Error> {
    let scenario = submitted_then_the_leader_dies("lease-failover-in-oom-window", 103, 2_000)
        .workers(2, keeper())
        .at(
            1_000,
            Step::RedisOutOfMemory {
                out_of_memory: true,
            },
        )
        .at(
            30_000,
            Step::RedisOutOfMemory {
                out_of_memory: false,
            },
        );
    let report = scenario.run_on(Backend::Replicas(2))?;
    assert_eq!(resubmits(&report), ACTIONS as usize, "{}", report.tail(80));
    assert!(
        (0..ACTIONS).any(|i| executions(&report, &format!("a{i}")) >= 2),
        "nothing that ran in the window ran again\n{}",
        report.tail(80)
    );
    let outcomes: BTreeMap<String, Option<Outcome>> = report.outcomes();
    assert!(
        outcomes
            .values()
            .all(|outcome| *outcome == Some(Outcome::Exited(0))),
        "{outcomes:?}\n{}",
        report.tail(80)
    );
    Ok(())
}
