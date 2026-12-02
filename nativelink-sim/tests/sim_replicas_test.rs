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

//! Two or three scheduler replicas on one fake Redis, as production runs
//! them: each replica has its own workers, matcher and sweeps, and all of
//! them share the store. Workers are `w0`, `w1`, ... in the order they are
//! added and replicas are `r0`, `r1`, `r2`; a step happens at `r0` unless
//! it says `.on(replica)`. Nothing here stands in for a load balancer: a
//! scenario moves the workers and clients of a replica that dies. The
//! larger rows run nightly (`--ignored`).

use core::time::Duration;

use nativelink_error::{Code, Error};
use nativelink_sim::Invariant::{I2, I7, I11, I12};
use nativelink_sim::{
    Action, Backend, Event, Expect, Fault, Invariant, Outcome, Report, Scenario, Step, WorkerSpec,
};

const TWO: &[Backend] = &[Backend::Replicas(2)];
const THREE: &[Backend] = &[Backend::Replicas(3)];
const TWO_AND_THREE: &[Backend] = &[Backend::Replicas(2), Backend::Replicas(3)];

/// What closes the rows where work runs again because a worker lost its
/// scheduler connection.
const KEEPS_ITS_ACTIONS: &str = "a worker keeps its running actions when its scheduler connection closes, and the replica it reconnects to adopts them";
const STORE_LOSS_ENDS_STREAMS: &str = "a replica that cannot reach the store closes its workers' streams, so their actions end before a peer takes them over";
const QUEUE_READ: &str = "a matching pass stops reading every queued action from the store";

/// The scheduler's default worker timeout, which is also how long a worker
/// lease lasts and how long one must be missing before a peer acts on it.
const WORKER_TIMEOUT_MS: u64 = 10_000;
/// The lease's own time, the period it must be missing, one reuse of a
/// lease read and the wait for the next look at the action.
const LEASE_REQUEUE_BOUND_MS: u64 = 4 * WORKER_TIMEOUT_MS;
/// How long an action runs to outlive a peer's judgement of its worker's
/// lease. The peer's executing sweep runs every thirty seconds; it must see
/// the lease missing, then missing for a lease period, so a peer that wrongly
/// found it missing would act about sixty-five seconds in.
const PAST_A_PEERS_JUDGEMENT_MS: u64 = 8 * WORKER_TIMEOUT_MS;

fn worker() -> Step {
    Step::add_workers(1, WorkerSpec::default())
}

const fn move_worker(worker: usize, replica: usize) -> Step {
    Step::MoveWorker { worker, replica }
}

/// Runs on `backends` and expects the same known failure on each.
fn run_failing(
    scenario: Scenario,
    backends: &[Backend],
    invariants: &[Invariant],
    closed_by: &'static str,
) -> Result<Vec<Report>, Error> {
    let mut scenario = scenario.backends(backends);
    for &backend in backends {
        scenario = scenario.expect(backend, Expect::known_failure(invariants, closed_by));
    }
    scenario.run()
}

fn executions(report: &Report, action: &str) -> usize {
    report.count(|e| matches!(e, Event::ExecStart { action: a, .. } if a == action))
}

/// When each dispatch of `action` happened, and to which worker.
fn dispatches(report: &Report, action: &str) -> Vec<(u64, String)> {
    report
        .records
        .iter()
        .filter_map(|r| match &r.event {
            Event::Dispatch {
                worker, action: a, ..
            } if a == action => Some((r.at_ms, worker.clone())),
            _ => None,
        })
        .collect()
}

fn first_at(report: &Report, what: &str, matches: impl Fn(&Event) -> bool) -> u64 {
    report
        .records
        .iter()
        .find(|r| matches(&r.event))
        .unwrap_or_else(|| panic!("{:?}: no {what} in the trace", report.backend))
        .at_ms
}

fn assert_all_exit_zero(report: &Report) {
    for (op, outcome) in report.outcomes() {
        assert_eq!(
            outcome,
            Some(Outcome::Exited(0)),
            "{op} on {:?}",
            report.backend
        );
    }
}

// What a run refuses.

/// `.on(replica)` on a step that involves no replica is refused, not
/// ignored.
#[test]
fn a_replica_named_on_a_step_that_uses_none_is_refused() {
    for step in [
        Step::RedisLatency { ms: None },
        Step::redis_fail("HMSET", Fault::Oom, 1),
        Step::ClockJump { ms: 1_000 },
        Step::KillWorker { worker: 0 },
    ] {
        let code = step.to_code();
        let err = Scenario::new("replica-on-a-step-without-one", 1)
            .backends(TWO)
            .at(0, worker())
            .at(100, step.on(1))
            .run()
            .expect_err(&code);
        assert_eq!(err.code, Code::InvalidArgument, "{code}: {err:?}");
    }
}

#[test]
fn fewer_than_two_replicas_are_refused() {
    for count in [0, 1] {
        let err = Scenario::new("too-few-replicas", 1)
            .backends(&[Backend::Replicas(count)])
            .run()
            .expect_err("a run on fewer than two replicas");
        assert_eq!(err.code, Code::InvalidArgument, "{count}: {err:?}");
    }
}

// Clients and workers on different replicas.

/// The replica that accepts an `Execute` has no worker; a peer's matcher
/// finds the action in the store, and the client hears of the result its
/// own replica never handled as soon as it is published.
#[test]
fn an_action_accepted_by_one_replica_runs_on_a_peers_worker() -> Result<(), Error> {
    let reports = Scenario::new("peer-worker", 1)
        .backends(TWO_AND_THREE)
        .at(0, worker().on(1))
        .at(100, Step::execute("c1", Action::new(1).run_ms(2_000)))
        .run()?;
    for report in &reports {
        assert_all_exit_zero(report);
        assert_eq!(executions(report, "a1"), 1, "{:?}", report.backend);
        let result = first_at(report, "result", |e| matches!(e, Event::Result { .. }));
        let done = first_at(report, "done", |e| matches!(e, Event::ClientDone { .. }));
        assert!(
            done - result <= 1_000,
            "{:?}: the client heard {} ms after the result",
            report.backend,
            done - result
        );
    }
    Ok(())
}

/// The client's stream breaks and its `WaitExecution` reaches a replica
/// that never saw the `Execute`. That replica finds the operation in the
/// store and serves the rest of the stream; nothing is executed again. The
/// replica that took the `Execute` dies a second later, which a stream it
/// still served would not survive.
#[test]
fn wait_execution_is_served_by_a_replica_that_did_not_accept_the_execute() -> Result<(), Error> {
    let reports = Scenario::new("wait-execution-on-a-peer", 2)
        .backends(TWO_AND_THREE)
        .at(0, worker().on(1))
        .at(100, Step::execute("c1", Action::new(1).run_ms(5_000)))
        .at(2_000, Step::move_client("c1", 1))
        .at(3_000, Step::SchedulerDown.on(0))
        .run()?;
    for report in &reports {
        assert_all_exit_zero(report);
        assert_eq!(executions(report, "a1"), 1, "{:?}", report.backend);
        assert_eq!(
            report.count(|e| matches!(e, Event::ClientResubmit { .. })),
            0,
            "{:?}: the peer did not know the operation",
            report.backend
        );
        assert_eq!(
            report.count(|e| matches!(e, Event::ClientReconnect { .. })),
            1,
            "{:?}: the client's stream broke again after it moved",
            report.backend
        );
        let moved = first_at(report, "reconnect", |e| {
            matches!(e, Event::ClientReconnect { .. })
        });
        assert!(
            report
                .records
                .iter()
                .any(|r| r.at_ms >= moved && matches!(r.event, Event::ClientStage { .. })),
            "{:?}: no stage after the client moved",
            report.backend
        );
    }
    Ok(())
}

/// A worker's connection closes with both replicas up and its next one is
/// to the other replica. Today the worker kills what it runs when the
/// stream closes, so the action runs again. The replica the worker left
/// dies a second later, which costs the worker no second connection.
#[test]
fn a_worker_reconnects_to_a_different_replica() -> Result<(), Error> {
    let scenario = Scenario::new("worker-moves", 3)
        .at(0, worker())
        .at(
            100,
            Step::execute("c1", Action::new(1).run_ms(10_000)).on(1),
        )
        .at(3_000, move_worker(0, 1))
        .at(4_000, Step::SchedulerDown.on(0))
        .execution_budget(1);
    let reports = run_failing(scenario, TWO_AND_THREE, &[I7], KEEPS_ITS_ACTIONS)?;
    for report in &reports {
        assert_all_exit_zero(report);
        assert_eq!(
            report.count(|e| matches!(e, Event::WorkerConnected { .. })),
            2,
            "{:?}",
            report.backend
        );
        assert_eq!(
            report.count(|e| matches!(e, Event::WorkerDisconnected { .. })),
            1,
            "{:?}: the worker lost a second stream",
            report.backend
        );
    }
    Ok(())
}

// Several matchers on one queue.

/// `actions` arrive within half a second, spread over `replicas`, each of
/// which has `workers_each` workers and matches the one queue. A replica's
/// own store commands between two of its passes are held to 300: with a
/// hundred queued one of two replicas sends about 240, and both together
/// over 400.
fn burst(name: &str, replicas: u8, workers_each: usize, actions: u32) -> Scenario {
    let mut scenario = Scenario::new(name, 4)
        .backends(&[Backend::Replicas(replicas)])
        .command_bound(300)
        .settle(Duration::from_mins(10));
    for replica in 0..usize::from(replicas) {
        scenario = scenario.at(
            0,
            Step::add_workers(workers_each, WorkerSpec::default().max_inflight(2)).on(replica),
        );
    }
    for i in 0..actions {
        scenario = scenario.at(
            1_000 + u64::from(i % 500),
            Step::execute(&format!("c{i}"), Action::new(i).run_ms(2_000))
                .on(i as usize % usize::from(replicas)),
        );
    }
    scenario
}

/// Every action is placed once (I2, I12), every replica places some, and a
/// write loses a race for a record less often than once an action.
fn assert_burst(report: &Report, replicas: u8, workers_each: usize, actions: u32) {
    assert_all_exit_zero(report);
    let mut placed = std::collections::BTreeMap::new();
    for i in 0..actions {
        let dispatched = dispatches(report, &format!("a{i}"));
        assert_eq!(dispatched.len(), 1, "a{i} on {:?}", report.backend);
        let worker: usize = dispatched[0].1[1..].parse().expect("a worker is w<index>");
        *placed.entry(worker / workers_each).or_insert(0) += 1;
    }
    assert_eq!(
        placed.len(),
        usize::from(replicas),
        "actions placed by each replica: {placed:?}"
    );
    assert!(
        report.store_conflicts < u64::from(actions),
        "{:?}: {} writes lost a race over {actions} actions",
        report.backend,
        report.store_conflicts
    );
}

#[test]
fn replicas_match_one_queue_under_a_burst() -> Result<(), Error> {
    for replicas in [2, 3] {
        let reports = burst(&format!("burst-{replicas}x4"), replicas, 4, 100).run()?;
        assert_burst(&reports[0], replicas, 4, 100);
    }
    Ok(())
}

/// With a thousand queued, each replica's pass reads the whole queue.
#[test]
#[ignore = "nightly: 1,000 actions at 20 workers a replica"]
fn replicas_match_one_queue_under_a_burst_of_a_thousand() -> Result<(), Error> {
    for replicas in [2, 3] {
        let scenario = burst(&format!("burst-{replicas}x20"), replicas, 20, 1_000);
        let reports = run_failing(scenario, &[Backend::Replicas(replicas)], &[I11], QUEUE_READ)?;
        assert_burst(&reports[0], replicas, 20, 1_000);
    }
    Ok(())
}

// A replica dies.

/// `r0` dies at three seconds with an action executing on its worker, which
/// reaches no replica afterwards. The peer leaves the action alone while
/// the worker's lease lasts, requeues it once the lease has been missing a
/// lease period, and runs it on its own worker.
#[test]
fn a_dead_replicas_executing_action_is_requeued_once_its_workers_lease_expires() -> Result<(), Error>
{
    let reports = Scenario::new("replica-dies-while-executing", 5)
        .backends(TWO_AND_THREE)
        .at(0, worker())
        .at(100, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(1_000, worker().on(1))
        .at(3_000, Step::SchedulerDown.on(0))
        .at(3_000, Step::move_client("c1", 1))
        .settle(Duration::from_mins(3))
        .run()?;
    for report in &reports {
        assert_all_exit_zero(report);
        let dispatched = dispatches(report, "a1");
        assert_eq!(dispatched.len(), 2, "{:?}: {dispatched:?}", report.backend);
        assert_eq!(dispatched[1].1, "w1", "{:?}", report.backend);
        let after_death = dispatched[1].0 - 3_000;
        assert!(
            (WORKER_TIMEOUT_MS..=LEASE_REQUEUE_BOUND_MS).contains(&after_death),
            "{:?}: requeued {after_death} ms after the replica died",
            report.backend
        );
    }
    Ok(())
}

/// `count` actions execute on `r0`'s workers when it dies at three seconds;
/// the workers and the clients go to `r1`, which requeues every action by
/// its lease.
fn executing_on_a_dead_replica(name: &str, count: u32) -> Scenario {
    let mut scenario = Scenario::new(name, 6)
        .at(0, Step::add_workers(count as usize, WorkerSpec::default()))
        .at(3_000, Step::SchedulerDown.on(0))
        .settle(Duration::from_mins(5));
    for i in 0..count {
        let op = format!("c{i}");
        scenario = scenario
            .at(100, Step::execute(&op, Action::new(i).run_ms(10_000)))
            .at(3_000, Step::move_client(&op, 1))
            .at(3_500, move_worker(i as usize, 1));
    }
    scenario
}

/// Every action was executing when the replica died, and every one was
/// started a second time.
fn assert_all_were_executing_at_the_death(report: &Report, count: u32) {
    assert_all_exit_zero(report);
    let started_before = report
        .records
        .iter()
        .filter(|r| r.at_ms < 3_000 && matches!(r.event, Event::ExecStart { .. }))
        .count();
    assert_eq!(
        started_before, count as usize,
        "{:?}: executions started before the replica died",
        report.backend
    );
    for i in 0..count {
        assert_eq!(
            executions(report, &format!("a{i}")),
            2,
            "a{i} on {:?}",
            report.backend
        );
    }
}

#[test]
fn twenty_actions_executing_on_a_dead_replica_finish_on_its_peer() -> Result<(), Error> {
    let reports = executing_on_a_dead_replica("dead-replica-20-executing", 20)
        .backends(TWO)
        .run()?;
    assert_all_were_executing_at_the_death(&reports[0], 20);
    Ok(())
}

#[test]
#[ignore = "nightly: 200 executing"]
fn two_hundred_actions_executing_on_a_dead_replica_finish_on_its_peer() -> Result<(), Error> {
    let reports = executing_on_a_dead_replica("dead-replica-200-executing", 200)
        .backends(TWO_AND_THREE)
        .run()?;
    for report in &reports {
        assert_all_were_executing_at_the_death(report, 200);
    }
    Ok(())
}

/// The replica dies and no worker is left anywhere: the peer requeues the
/// action by its lease, and the no-worker timeout then fails it rather
/// than leaving the client to wait.
#[test]
fn with_no_worker_left_a_dead_replicas_action_fails_at_the_no_worker_timeout() -> Result<(), Error>
{
    let reports = Scenario::new("replica-dies-no-worker-left", 7)
        .backends(TWO)
        .spec(|spec| spec.no_worker_action_timeout_s = 30)
        .at(0, worker())
        .at(100, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(3_000, Step::SchedulerDown.on(0))
        .at(3_000, Step::move_client("c1", 1))
        .settle(Duration::from_mins(5))
        .run()?;
    let report = &reports[0];
    assert_eq!(
        report.outcomes()["c1"],
        Some(Outcome::Failed(Code::FailedPrecondition as i32))
    );
    assert_eq!(executions(report, "a1"), 1);
    Ok(())
}

/// A build across the replicas, two workers on each. `r0` dies at five
/// seconds; its clients go to `r1` and its workers to `r1` and the last
/// replica. Clients that start later call a replica that is up.
fn build_with_a_replica_killed(name: &str, replicas: usize) -> Scenario {
    let mut scenario = Scenario::new(name, 9)
        .at(5_000, Step::SchedulerDown.on(0))
        .at(5_200, move_worker(0, 1))
        .at(5_200, move_worker(1, replicas - 1))
        .settle(Duration::from_mins(5));
    for replica in 0..replicas {
        scenario = scenario.at(
            0,
            Step::add_workers(2, WorkerSpec::default().max_inflight(2)).on(replica),
        );
    }
    for i in 0..24u32 {
        let at = 100 + u64::from(i) * 250;
        let op = format!("c{i}");
        let home = match i as usize % replicas {
            0 if at >= 5_000 => 1,
            home => home,
        };
        scenario = scenario.at(
            at,
            Step::execute(&op, Action::new(i).run_ms(4_000)).on(home),
        );
        if home == 0 {
            scenario = scenario.at(5_000, Step::move_client(&op, 1));
        }
    }
    scenario
}

/// No result is lost and every client is answered, at two and at three
/// replicas. What `r0`'s workers were running is run again, which the
/// budget of one execution an action counts.
#[test]
fn a_replica_killed_mid_build_loses_no_result_and_redispatches_nothing() -> Result<(), Error> {
    for replicas in [2u8, 3] {
        let scenario =
            build_with_a_replica_killed(&format!("build-kill-{replicas}"), replicas.into())
                .execution_budget(1);
        let reports = run_failing(
            scenario,
            &[Backend::Replicas(replicas)],
            &[I7],
            KEEPS_ITS_ACTIONS,
        )?;
        assert_all_exit_zero(&reports[0]);
        assert_eq!(reports[0].outcomes().len(), 24);
    }
    Ok(())
}

/// A replica dies, its peer serves alone, and the replica comes back as a
/// new process: its worker reconnects and it takes `Execute` calls again.
#[test]
fn a_replica_restarts_and_serves_again() -> Result<(), Error> {
    let reports = Scenario::new("replica-restarts", 10)
        .backends(TWO_AND_THREE)
        .at(0, worker())
        .at(0, worker().on(1))
        .at(100, Step::execute("c1", Action::new(1).run_ms(2_000)))
        .at(3_000, Step::SchedulerDown.on(0))
        .at(
            3_500,
            Step::execute("c2", Action::new(2).run_ms(2_000)).on(1),
        )
        .at(8_000, Step::SchedulerUp.on(0))
        .at(9_000, Step::execute("c3", Action::new(3).run_ms(2_000)))
        .at(9_100, Step::execute("c4", Action::new(4).run_ms(2_000)))
        .settle(Duration::from_mins(3))
        .run()?;
    for report in &reports {
        assert_all_exit_zero(report);
        for action in ["a1", "a2", "a3", "a4"] {
            assert_eq!(executions(report, action), 1, "{action}");
        }
        assert_eq!(
            report.count(|e| matches!(e, Event::WorkerConnected { worker, .. } if worker == "w0")),
            2,
            "{:?}: w0 reconnects to the restarted replica",
            report.backend
        );
    }
    Ok(())
}

/// Each of three replicas in turn goes down by `stop` for three seconds,
/// ten seconds apart, during a build. Its workers go to the next replica and
/// come back when it does; its clients go to the next and stay.
fn rolled_in_turn(name: &str, stop: &Step) -> Scenario {
    const REPLICAS: usize = 3;
    let down_at = |replica: usize| 5_000 + replica as u64 * 10_000;
    let mut scenario = Scenario::new(name, 19)
        .backends(THREE)
        .settle(Duration::from_mins(5));
    for replica in 0..REPLICAS {
        let next = (replica + 1) % REPLICAS;
        scenario = scenario
            .at(
                0,
                Step::add_workers(2, WorkerSpec::default().max_inflight(2)).on(replica),
            )
            .at(down_at(replica), stop.clone().on(replica))
            .at(down_at(replica) + 3_000, Step::SchedulerUp.on(replica));
        for worker in [2 * replica, 2 * replica + 1] {
            scenario = scenario
                .at(down_at(replica) + 200, move_worker(worker, next))
                .at(down_at(replica) + 3_200, move_worker(worker, replica));
        }
    }
    for i in 0..36u32 {
        let at = 100 + u64::from(i) * 800;
        let op = format!("c{i}");
        let mut home = i as usize % REPLICAS;
        if (down_at(home)..down_at(home) + 3_000).contains(&at) {
            home = (home + 1) % REPLICAS;
        }
        scenario = scenario.at(
            at,
            Step::execute(&op, Action::new(i).run_ms(4_000)).on(home),
        );
        // The replicas go down in order, so a client can be moved on twice.
        for replica in 0..REPLICAS {
            if home == replica && at < down_at(replica) {
                home = (replica + 1) % REPLICAS;
                scenario = scenario.at(down_at(replica), Step::move_client(&op, home));
            }
        }
    }
    scenario
}

/// A rolling restart: each replica is told to stop in turn.
#[test]
fn every_replica_is_restarted_in_turn_during_a_build() -> Result<(), Error> {
    let reports = rolled_in_turn("rolling-restart", &Step::SchedulerStop).run()?;
    assert_all_exit_zero(&reports[0]);
    assert_eq!(reports[0].outcomes().len(), 36);
    Ok(())
}

/// Each replica crashes in turn.
#[test]
fn every_replica_crashes_in_turn_during_a_build() -> Result<(), Error> {
    let reports = rolled_in_turn("rolling-crash", &Step::SchedulerDown).run()?;
    assert_all_exit_zero(&reports[0]);
    assert_eq!(reports[0].outcomes().len(), 36);
    Ok(())
}

// Graceful stops.

/// `r0` is told to stop with an action executing on its worker. Its
/// shutdown requeues the action at once rather than leaving it to the
/// lease, and a peer runs it on its own worker; the first copy is killed
/// when the worker's stream closes with the process.
#[test]
fn a_replica_told_to_stop_requeues_its_work_at_once() -> Result<(), Error> {
    let reports = Scenario::new("replica-stops", 22)
        .backends(TWO_AND_THREE)
        .at(0, worker())
        .at(100, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(1_000, worker().on(1))
        .at(3_000, Step::SchedulerStop.on(0))
        .at(3_000, Step::move_client("c1", 1))
        .settle(Duration::from_mins(3))
        .run()?;
    for report in &reports {
        assert_all_exit_zero(report);
        let dispatched = dispatches(report, "a1");
        assert_eq!(dispatched.len(), 2, "{:?}: {dispatched:?}", report.backend);
        assert!(
            dispatched[1].0 < 3_000 + WORKER_TIMEOUT_MS,
            "{:?}: dispatched again at {} ms",
            report.backend,
            dispatched[1].0
        );
    }
    Ok(())
}

/// `w0` is told to stop while it runs an action. It finishes that action,
/// takes no new one though it has room (the second waits for `w1`), and
/// exits once it is done.
#[test]
fn a_worker_told_to_stop_finishes_its_action_and_takes_no_more() -> Result<(), Error> {
    let reports = Scenario::new("worker-stops", 23)
        .backends(&[Backend::Memory, Backend::FakeRedis, Backend::Replicas(2)])
        .at(
            0,
            Step::add_workers(1, WorkerSpec::default().max_inflight(2)),
        )
        .at(100, Step::execute("c1", Action::new(1).run_ms(5_000)))
        .at(1_000, Step::StopWorker { worker: 0 })
        .at(2_000, Step::execute("c2", Action::new(2).run_ms(1_000)))
        .at(8_000, worker())
        .execution_budget(1)
        .run()?;
    for report in &reports {
        assert_all_exit_zero(report);
        let placed: Vec<String> = dispatches(report, "a2").into_iter().map(|d| d.1).collect();
        assert_eq!(placed, ["w1"], "{:?}", report.backend);
        let finished = first_at(
            report,
            "a1's end",
            |e| matches!(e, Event::ExecEnd { action, killed: false, .. } if action == "a1"),
        );
        let exited = first_at(
            report,
            "w0's exit",
            |e| matches!(e, Event::WorkerStopped { worker } if worker == "w0"),
        );
        assert!(
            exited >= finished,
            "{:?}: w0 exited at {exited} ms, before a1 ended at {finished} ms",
            report.backend
        );
    }
    Ok(())
}

// A replica and state it does not own.

/// Every worker is on `r0`; the peers hold no worker and only sweep. An
/// action that runs past a peer's judgement is never timed out, requeued or
/// recreated by a peer, with the executing ceiling off and with one the
/// action stays under.
#[test]
fn a_peer_never_times_out_a_live_action_it_does_not_own() -> Result<(), Error> {
    for (ceiling_s, run_ms, backends) in [
        (0, PAST_A_PEERS_JUDGEMENT_MS, TWO_AND_THREE),
        (120, PAST_A_PEERS_JUDGEMENT_MS, TWO),
    ] {
        let reports = Scenario::new(&format!("peer-leaves-live-{ceiling_s}-{run_ms}"), 6)
            .backends(backends)
            .spec(move |spec| spec.max_action_executing_timeout_s = ceiling_s)
            .at(0, worker())
            .at(100, Step::execute("c1", Action::new(1).run_ms(run_ms)))
            .execution_budget(1)
            .settle(Duration::from_mins(5))
            .run()?;
        for report in &reports {
            assert_all_exit_zero(report);
            assert_eq!(dispatches(report, "a1").len(), 1, "{:?}", report.backend);
        }
    }
    Ok(())
}

#[test]
#[ignore = "nightly: 200 executing"]
fn a_peer_never_times_out_two_hundred_live_actions_it_does_not_own() -> Result<(), Error> {
    let mut scenario = Scenario::new("peer-leaves-200-live", 6)
        .backends(TWO_AND_THREE)
        .at(0, Step::add_workers(200, WorkerSpec::default()))
        .execution_budget(1)
        .settle(Duration::from_mins(5));
    for i in 0..200u32 {
        scenario = scenario.at(
            100,
            Step::execute(
                &format!("c{i}"),
                Action::new(i).run_ms(10 * WORKER_TIMEOUT_MS),
            ),
        );
    }
    for report in &scenario.run()? {
        assert_all_exit_zero(report);
    }
    Ok(())
}

/// A second client asks a peer replica for an action the first replica
/// already has, at `at`. Its worker arrives at one second.
fn duplicate_execute(name: &str, action: Action, at: u64) -> Scenario {
    Scenario::new(name, 8)
        .backends(TWO)
        .at(100, Step::execute("c1", action))
        .at(1_000, worker())
        .at(at, Step::execute_same("c2", "c1").on(1))
        .settle(Duration::from_mins(3))
}

/// Queued or executing, a cacheable action is joined, not created again:
/// one operation, one execution and the same answer for both clients. Once
/// it has completed, or when it cannot be cached, the second client gets an
/// execution of its own.
#[test]
fn a_duplicate_execute_to_a_peer_joins_the_running_action() -> Result<(), Error> {
    for (name, action, at, expected) in [
        (
            "duplicate-while-queued",
            Action::new(1).run_ms(5_000),
            500,
            1,
        ),
        (
            "duplicate-while-executing",
            Action::new(1).run_ms(5_000),
            3_000,
            1,
        ),
        (
            "duplicate-after-completion",
            Action::new(1).run_ms(1_000),
            5_000,
            2,
        ),
        (
            "duplicate-uncacheable",
            Action::new(1).run_ms(5_000).uncacheable(),
            3_000,
            2,
        ),
    ] {
        let reports = duplicate_execute(name, action, at).run()?;
        assert_all_exit_zero(&reports[0]);
        assert_eq!(executions(&reports[0], "a1"), expected, "{name}");
    }
    Ok(())
}

/// The replica that dispatched the action died two seconds before the
/// duplicate arrives. The peer joins it to the operation the dead replica
/// left, and the lease requeues that one operation once.
#[test]
fn a_duplicate_execute_joins_an_action_whose_replica_just_died() -> Result<(), Error> {
    let reports = duplicate_execute(
        "duplicate-after-the-owner-died",
        Action::new(1).run_ms(10_000),
        5_000,
    )
    .at(2_000, worker().on(1))
    .at(3_000, Step::SchedulerDown.on(0))
    .at(3_000, Step::move_client("c1", 1))
    .run()?;
    let report = &reports[0];
    assert_all_exit_zero(report);
    assert_eq!(executions(report, "a1"), 2);
    assert_eq!(
        report.count(|e| matches!(e, Event::Dispatch { key, .. } if key != "a1#1")),
        0,
        "the duplicate created a second operation"
    );
    Ok(())
}

// A worker and its actions across a lost connection.

/// The worker's replica dies; the worker reaches no replica until long
/// after the peer requeued its action to another worker. When it does come
/// back it runs no second copy beside the one the peer placed.
#[test]
fn a_worker_that_returns_after_its_action_was_requeued_runs_no_second_copy() -> Result<(), Error> {
    let reports = Scenario::new("worker-returns-after-requeue", 11)
        .backends(TWO)
        .at(0, worker())
        .at(100, Step::execute("c1", Action::new(1).run_ms(60_000)))
        .at(1_000, worker().on(1))
        .at(3_000, Step::SchedulerDown.on(0))
        .at(3_000, Step::move_client("c1", 1))
        .at(40_000, move_worker(0, 1))
        .settle(Duration::from_mins(5))
        .run()?;
    let report = &reports[0];
    assert_all_exit_zero(report);
    assert_eq!(executions(report, "a1"), 2);
    assert_eq!(
        report.count(|e| matches!(e, Event::Result { ok: true, .. })),
        1
    );
    Ok(())
}

/// The action would finish two seconds after its worker's replica dies, and
/// the worker reaches the peer five seconds after the death. No result is
/// produced while the replica is gone: the worker kills the action when its
/// stream closes, at the death, and comes back under a new id. The peer runs
/// the action again once the old worker id's lease has lapsed, about twenty
/// seconds in, and that wait is the delay.
#[test]
fn an_action_killed_with_its_replica_runs_again_once_the_old_workers_lease_lapses()
-> Result<(), Error> {
    let scenario = Scenario::new("killed-with-its-replica", 12)
        .at(0, worker())
        .at(100, Step::execute("c1", Action::new(1).run_ms(3_000)))
        .at(1_000, Step::SchedulerDown.on(0))
        .at(1_000, Step::move_client("c1", 1))
        .at(6_000, move_worker(0, 1))
        .execution_budget(1)
        .settle(Duration::from_mins(3));
    let reports = run_failing(scenario, TWO, &[I7], KEEPS_ITS_ACTIONS)?;
    let report = &reports[0];
    assert_all_exit_zero(report);
    let killed = first_at(report, "kill", |e| {
        matches!(e, Event::ExecEnd { killed: true, .. })
    });
    assert!((1_000..1_100).contains(&killed), "killed at {killed} ms");
    assert_eq!(
        report.count(|e| matches!(e, Event::Result { ok: true, .. })),
        1
    );
    let again = dispatches(report, "a1")[1].0;
    assert!(
        again >= 1_000 + WORKER_TIMEOUT_MS,
        "dispatched again at {again} ms"
    );
    Ok(())
}

/// The worker process dies with an action running and a new process, with
/// a new id, connects to the other replica two seconds later. With its
/// replica up the action is requeued when the stream closes; with its
/// replica dead too, by the lease.
#[test]
fn a_restarted_worker_process_has_its_action_requeued() -> Result<(), Error> {
    for replica_dies in [false, true] {
        let mut scenario = Scenario::new(
            &format!("worker-process-restarts-replica-dies-{replica_dies}"),
            13,
        )
        .backends(TWO)
        .at(0, worker())
        .at(100, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(3_000, Step::KillWorker { worker: 0 })
        .at(5_000, worker().on(1))
        .settle(Duration::from_mins(3));
        if replica_dies {
            scenario = scenario
                .at(3_000, Step::SchedulerDown.on(0))
                .at(3_000, Step::move_client("c1", 1));
        }
        let reports = scenario.run()?;
        let report = &reports[0];
        assert_all_exit_zero(report);
        let dispatched = dispatches(report, "a1");
        assert_eq!(dispatched.len(), 2, "{dispatched:?}");
        let bound = if replica_dies {
            3_000 + LEASE_REQUEUE_BOUND_MS
        } else {
            // As soon as the new process is there.
            6_000
        };
        assert!(
            dispatched[1].0 <= bound,
            "replica dies {replica_dies}: dispatched again at {} ms",
            dispatched[1].0
        );
    }
    Ok(())
}

/// What the clock reads jumps an hour with an action executing on each
/// replica's worker. A lease is judged by its key's expiry in the store and
/// by a renewal the jump made look old only until the next one, so neither
/// replica requeues the other's action or evicts a worker.
#[test]
fn a_clock_jump_neither_requeues_nor_evicts_across_replicas() -> Result<(), Error> {
    let reports = Scenario::new("replicas-clock-jump", 14)
        .backends(TWO)
        .at(0, worker())
        .at(0, worker().on(1))
        .at(100, Step::execute("c1", Action::new(1).run_ms(60_000)))
        .at(
            100,
            Step::execute("c2", Action::new(2).run_ms(60_000)).on(1),
        )
        .at(5_000, Step::ClockJump { ms: 3_600_000 })
        .execution_budget(1)
        .settle(Duration::from_mins(5))
        .run()?;
    let report = &reports[0];
    assert_all_exit_zero(report);
    assert_eq!(
        report.count(|e| matches!(e, Event::WorkerDisconnected { .. })),
        0
    );
    Ok(())
}

// One replica loses the store.

/// The replica loses the store, so it cannot renew or hand over its
/// worker's lease, and dies two seconds later. The peer requeues the
/// action once the lease has lapsed.
#[test]
fn a_replica_that_loses_the_store_and_dies_has_its_action_requeued_by_the_lease()
-> Result<(), Error> {
    let reports = Scenario::new("store-lost-then-replica-dies", 15)
        .backends(TWO)
        .at(0, worker())
        .at(100, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(1_000, worker().on(1))
        .at(2_000, Step::RedisPartition { partitioned: true }.on(0))
        .at(4_000, Step::SchedulerDown.on(0))
        .at(4_000, Step::move_client("c1", 1))
        .settle(Duration::from_mins(3))
        .run()?;
    let report = &reports[0];
    assert_all_exit_zero(report);
    let dispatched = dispatches(report, "a1");
    assert_eq!(dispatched.len(), 2, "{dispatched:?}");
    assert!(
        dispatched[1].0 <= 2_000 + LEASE_REQUEUE_BOUND_MS,
        "dispatched again at {} ms",
        dispatched[1].0
    );
    Ok(())
}

/// `r0` loses the store from two seconds until `back_at` while its worker
/// runs a minute-long action for a client of `r1`. Its store connections
/// close, or with `silent` stay open and unanswered.
fn replica_loses_the_store(back_at: u64, silent: bool) -> Scenario {
    let cut = |cut: bool| {
        if silent {
            Step::RedisSilent { silent: cut }
        } else {
            Step::RedisPartition { partitioned: cut }
        }
    };
    let mode = if silent { "-silent" } else { "" };
    Scenario::new(
        &format!("replica-loses-the-store-until-{back_at}{mode}"),
        16,
    )
    .at(0, worker())
    .at(
        100,
        Step::execute("c1", Action::new(1).run_ms(60_000)).on(1),
    )
    .at(1_000, worker().on(1))
    .at(2_000, cut(true).on(0))
    .at(back_at, cut(false).on(0))
    .settle(Duration::from_mins(5))
}

/// An outage shorter than the lease, and one that outlasts the lease but
/// not the lease period it must then be missing, cost nothing. Twelve
/// seconds is the longest that is sure to: the lease can lapse under seven
/// seconds in, and from seventeen the peer may act.
#[test]
fn a_short_store_outage_at_one_replica_costs_nothing() -> Result<(), Error> {
    for back_at in [8_000, 14_000] {
        let reports = replica_loses_the_store(back_at, false)
            .backends(TWO)
            .execution_budget(1)
            .run()?;
        assert_all_exit_zero(&reports[0]);
    }
    Ok(())
}

/// The outage lasts a minute and a half. The replica keeps its worker's
/// stream, and the worker keeps running; the lease lapses, and the peer,
/// which was never told the worker is gone, runs the action on a second
/// worker beside it.
#[test]
fn a_replica_that_loses_the_store_keeps_its_worker_while_a_peer_reruns_its_action()
-> Result<(), Error> {
    let reports = run_failing(
        replica_loses_the_store(90_000, false),
        TWO_AND_THREE,
        &[I2, I12],
        STORE_LOSS_ENDS_STREAMS,
    )?;
    for report in &reports {
        assert_all_exit_zero(report);
        assert_eq!(executions(report, "a1"), 2, "{:?}", report.backend);
    }
    Ok(())
}

/// The same outage as a network that drops packets: the replica's store
/// commands wait for their timeout rather than failing at once. It ends the
/// same way.
#[test]
fn a_replica_whose_store_goes_silent_keeps_its_worker_while_a_peer_reruns_its_action()
-> Result<(), Error> {
    let reports = run_failing(
        replica_loses_the_store(90_000, true),
        TWO_AND_THREE,
        &[I2, I12],
        STORE_LOSS_ENDS_STREAMS,
    )?;
    for report in &reports {
        assert_all_exit_zero(report);
        assert_eq!(executions(report, "a1"), 2, "{:?}", report.backend);
    }
    Ok(())
}

/// A replica with nothing executing loses the store for nineteen seconds.
/// Its peer serves meanwhile, and afterwards the replica places and
/// answers work again.
#[test]
fn an_idle_replica_that_loses_the_store_serves_again_once_it_is_back() -> Result<(), Error> {
    let reports = Scenario::new("idle-replica-loses-the-store", 17)
        .backends(TWO)
        .at(0, worker())
        .at(0, worker().on(1))
        .at(1_000, Step::RedisPartition { partitioned: true }.on(0))
        .at(
            2_000,
            Step::execute("c1", Action::new(1).run_ms(2_000)).on(1),
        )
        .at(20_000, Step::RedisPartition { partitioned: false }.on(0))
        .at(30_000, Step::execute("c2", Action::new(2).run_ms(2_000)))
        .at(
            30_000,
            Step::execute("c3", Action::new(3).run_ms(2_000)).on(1),
        )
        .execution_budget(1)
        .settle(Duration::from_mins(3))
        .run()?;
    assert_all_exit_zero(&reports[0]);
    Ok(())
}

/// Every store reply takes one worker timeout, then one and a half, for
/// half a minute. Lease renewals land late, but a lease is never missing
/// for a whole period, so the peer leaves the live action alone, though it
/// runs past the peer's judgement.
#[test]
fn a_slow_store_does_not_make_a_peer_requeue_live_work() -> Result<(), Error> {
    for latency_ms in [9_999, 15_000] {
        let reports = Scenario::new(&format!("replicas-slow-store-{latency_ms}"), 20)
            .backends(TWO)
            .at(0, worker())
            .at(
                100,
                Step::execute("c1", Action::new(1).run_ms(PAST_A_PEERS_JUDGEMENT_MS)).on(1),
            )
            .at(1_000, worker().on(1))
            .at(
                4_000,
                Step::RedisLatency {
                    ms: Some(latency_ms),
                },
            )
            .at(34_000, Step::RedisLatency { ms: None })
            .execution_budget(1)
            .settle(Duration::from_mins(5))
            .run()?;
        assert_all_exit_zero(&reports[0]);
    }
    Ok(())
}
