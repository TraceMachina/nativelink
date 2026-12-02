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

//! The day-one catalogue (RFC-0060 §7): one test per scenario, each with
//! an expectation per backend. A test fails when the verdict and the
//! expectation differ in either direction, so a fix flips its expectation
//! in the same change. Each expectation started from the review (the LLD's
//! §7 table); where the first run disagreed, the comment on the scenario
//! says which was wrong.

use core::time::Duration;

use nativelink_config::schedulers::PropertyType;
use nativelink_error::{Code, Error};
use nativelink_sim::{
    Action, Backend, Event, Expect, Fault, LEADER, Link, Outcome, Report, Run, Scenario, Step,
    WorkerSpec,
};

fn report(reports: &[Report], backend: Backend) -> &Report {
    reports
        .iter()
        .find(|r| r.backend == backend)
        .expect("the backend ran")
}

fn executions(report: &Report, action: &str) -> usize {
    report.count(|e| matches!(e, Event::ExecStart { action: a, .. } if a == action))
}

fn property_spec(
    name: &'static str,
    kind: PropertyType,
) -> impl Fn(&mut nativelink_config::schedulers::SimpleSpec) + Send + Sync {
    move |spec| {
        let mut properties = spec
            .supported_platform_properties
            .take()
            .unwrap_or_default();
        properties.insert(name.to_string(), kind);
        spec.supported_platform_properties = Some(properties);
    }
}

// Rows of the LLD's §7 table.

#[test]
fn empty_queue() -> Result<(), Error> {
    Scenario::new("empty-queue", 1)
        .workers(4, WorkerSpec::default())
        .settle(Duration::from_secs(30))
        .run()
        .map(drop)
}

/// The LLD's one million queued actions, at a size a push can afford,
/// behind one worker that a long action holds. A pass with nothing it can
/// dispatch should cost a bounded number of store commands; the Redis
/// backend reads the whole queue every pass. With no worker at all neither
/// backend reads the queue, which is why the worker is here.
#[test]
fn queue_1k_behind_a_busy_worker() -> Result<(), Error> {
    let mut scenario = Scenario::new("queue-1k", 2)
        .workers(1, WorkerSpec::default())
        .at(0, Step::execute("busy", Action::new(9_999).run_ms(30_000)))
        .command_bound(500)
        .settle(Duration::from_mins(2));
    for i in 0..1_000u32 {
        let op = format!("c{i}");
        scenario = scenario
            .at(100 + u64::from(i), Step::execute(&op, Action::new(i)))
            .at(10_000, Step::client_gone(&op));
    }
    scenario.run().map(drop)
}

/// The review expected the Redis backend to hold the action for the
/// one-hour executing ceiling. With one scheduler the worker's eviction
/// requeues it; the ceiling bites when the worker belongs to another
/// scheduler replica, which T1 does not run yet.
fn no_action_timeout() -> Scenario {
    Scenario::new("no-action-timeout", 3)
        .workers(2, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(120_000)))
        .silence(0, 1_000, 600_000)
        .settle(Duration::from_mins(15))
}

#[test]
fn no_action_timeout_and_the_worker_goes_silent() -> Result<(), Error> {
    no_action_timeout()
        .backends(&[Backend::Memory])
        .run()
        .map(drop)
}

/// L3 in RFC-0060 §11 was about one run in three on Redis: the completed
/// write succeeded and the client never heard of it. It was the harness
/// clock (the keepalive was never refreshed); with `SimInstant` fixed it
/// passes every run.
#[test]
fn no_action_timeout_on_redis() -> Result<(), Error> {
    no_action_timeout()
        .backends(&[Backend::FakeRedis])
        .run()
        .map(drop)
}

/// An action no worker the scheduler has had could run waits for the
/// unsatisfiable timeout, which is off by default and set here, and then
/// fails, so its client is answered.
#[test]
fn unsatisfiable_reservation_waits() -> Result<(), Error> {
    let reports = Scenario::new("unsatisfiable", 4)
        .spec(property_spec("pool", PropertyType::Exact))
        .spec(|spec| spec.unsatisfiable_action_timeout_s = 60)
        .workers(2, WorkerSpec::default().property("pool", "cpu"))
        .at(
            0,
            Step::execute("c1", Action::new(1).property("pool", "gpu")),
        )
        .settle(Duration::from_mins(3))
        .run()?;
    for r in &reports {
        assert_eq!(
            r.outcomes()["c1"],
            Some(Outcome::Failed(Code::FailedPrecondition as i32)),
            "{:?}",
            r.backend
        );
    }
    Ok(())
}

fn pool(name: &str) -> WorkerSpec {
    WorkerSpec::default().property("pool", name)
}

fn on_pool(seed: u32, name: &str) -> Action {
    Action::new(seed).property("pool", name)
}

/// Every client of the run finished with exit 0.
fn all_exited_0(r: &Report) {
    let outcomes = r.outcomes();
    assert!(
        outcomes.values().all(|o| *o == Some(Outcome::Exited(0))),
        "{:?}: {outcomes:?}",
        r.backend
    );
}

/// A pool scaled to zero: its one worker ran an action and left. An action
/// only that pool can run, submitted then, is not failed at the
/// unsatisfiable timeout: the scheduler has had a worker that could run it,
/// so it waits, and runs once a worker of the pool comes back a quarter of
/// an hour later.
fn pool_at_zero(name: &str) -> Scenario {
    Scenario::new(name, 48)
        .spec(property_spec("pool", PropertyType::Exact))
        .spec(|spec| spec.unsatisfiable_action_timeout_s = 60)
        .workers(1, pool("cpu"))
        .workers(1, pool("gpu"))
        .at(0, Step::execute("g1", on_pool(1, "gpu")))
        .at(5_000, Step::StopWorker { worker: 1 })
        .at(10_000, Step::execute("g2", on_pool(2, "gpu")))
        .at(10_000 + 15 * 60_000, Step::add_workers(1, pool("gpu")))
        .settle(Duration::from_mins(2))
}

#[test]
fn a_pool_at_zero_scales_up_after_fifteen_minutes() -> Result<(), Error> {
    for r in &pool_at_zero("pool-at-zero").run()? {
        all_exited_0(r);
        assert_eq!(executions(r, "a2"), 1, "{:?}", r.backend);
    }
    Ok(())
}

/// The same with the leader failing over while the pool is at zero: the
/// next leader replays the journaled census and still waits. The memory
/// backend's census goes with its process, as its queue does.
#[test]
fn a_pool_at_zero_is_still_waited_for_after_a_failover() -> Result<(), Error> {
    let reports = pool_at_zero("pool-at-zero-failover")
        .backends(&[Backend::FakeRedis, Backend::Replicas(2)])
        .at(60_000, Step::SchedulerRestart.on(LEADER))
        .run()?;
    for r in &reports {
        all_exited_0(r);
        assert_eq!(executions(r, "a2"), 1, "{:?}", r.backend);
    }
    Ok(())
}

/// A pool's only worker drains while it runs an action, and its replacement
/// registers twelve minutes later. The action queued behind the drain waits
/// for it rather than failing at the unsatisfiable timeout.
#[test]
fn a_drained_pool_replaced_after_twelve_minutes() -> Result<(), Error> {
    let reports = Scenario::new("drained-pool-replaced", 49)
        .spec(property_spec("pool", PropertyType::Exact))
        .spec(|spec| spec.unsatisfiable_action_timeout_s = 60)
        .workers(1, pool("cpu"))
        .workers(1, pool("gpu"))
        .at(0, Step::execute("g1", on_pool(1, "gpu").run_ms(30_000)))
        .at(10_000, Step::StopWorker { worker: 1 })
        .at(15_000, Step::execute("g2", on_pool(2, "gpu")))
        .at(10_000 + 12 * 60_000, Step::add_workers(1, pool("gpu")))
        .settle(Duration::from_mins(2))
        .run()?;
    for r in &reports {
        all_exited_0(r);
        assert_eq!(executions(r, "a1"), 1, "{:?}", r.backend);
        assert_eq!(executions(r, "a2"), 1, "{:?}", r.backend);
    }
    Ok(())
}

#[test]
fn zero_dimension_worker() -> Result<(), Error> {
    Scenario::new("zero-dimension", 5)
        .spec(property_spec("memory_kb", PropertyType::Minimum))
        .workers(1, WorkerSpec::default().property("memory_kb", "0"))
        .at(0, Step::execute("c1", Action::new(1)))
        .run()
        .map(drop)
}

/// Back right as the eviction tick takes it: the worker is evicted, its
/// reconnect waits out the rest of the silence, and the action runs on the
/// new connection.
#[test]
fn reconnect_during_eviction() -> Result<(), Error> {
    Scenario::new("reconnect-during-eviction", 6)
        .workers(1, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(30_000)))
        .silence(0, 1_000, 11_500)
        .settle(Duration::from_mins(3))
        .run()
        .map(drop)
}

/// The review expected the old result to reach the new scheduler and be
/// dropped as unknown (I1). The worker keeps what it runs across the
/// restart and reconnects under its own id. On Redis the record survives as
/// Executing on that id, the new scheduler adopts it, and the action runs
/// once. On the memory backend the state goes with the process: the new
/// scheduler tells the worker to stop what it does not know, and the
/// client, asking again, has it run again.
#[test]
fn result_after_scheduler_restart() -> Result<(), Error> {
    let reports = Scenario::new("result-after-restart", 7)
        .workers(4, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(30_000)))
        .at(5_000, Step::SchedulerRestart)
        .settle(Duration::from_mins(3))
        .run()?;
    for r in &reports {
        let runs = if r.backend == Backend::FakeRedis {
            1
        } else {
            2
        };
        assert_eq!(executions(r, "a1"), runs, "{:?}", r.backend);
    }
    Ok(())
}

#[test]
fn result_arrives_twice() -> Result<(), Error> {
    Scenario::new("result-twice", 8)
        .workers(1, WorkerSpec::default())
        .at(
            0,
            Step::SetLink {
                worker: 0,
                link: Link::DuplicateResults,
            },
        )
        .at(100, Step::execute("c1", Action::new(1)))
        .at(200, Step::execute("c2", Action::new(2)))
        .run()
        .map(drop)
}

#[test]
fn result_after_client_gone() -> Result<(), Error> {
    let reports = Scenario::new("result-after-client-gone", 9)
        .workers(1, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(5_000)))
        .at(1_000, Step::client_gone("c1"))
        .run()?;
    for r in &reports {
        assert_eq!(executions(r, "a1"), 1, "{:?}", r.backend);
    }
    Ok(())
}

/// The re-subscription works: the client finds its operation on the new
/// scheduler. What it finds is the record of result-after-restart, which
/// is requeued once its worker's lease has been missing a lease period.
#[test]
fn wait_execution_after_failover() -> Result<(), Error> {
    let reports = Scenario::new("wait-execution-after-failover", 10)
        .workers(2, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(10_000)))
        .at(2_000, Step::SchedulerDown)
        .at(5_000, Step::SchedulerUp)
        .settle(Duration::from_mins(3))
        .expect(Backend::Memory, Expect::NotApplicable)
        .run()?;
    let redis = report(&reports, Backend::FakeRedis);
    assert!(
        redis.count(|e| matches!(e, Event::ClientResubmit { .. })) == 0,
        "the operation was found again, not executed anew"
    );
    Ok(())
}

/// The LLD's restart with ten thousand executing, at two hundred.
#[test]
fn restart_with_200_executing() -> Result<(), Error> {
    let mut scenario = Scenario::new("restart-200-executing", 11)
        .workers(200, WorkerSpec::default())
        .at(10_000, Step::SchedulerRestart)
        .settle(Duration::from_mins(10));
    for i in 0..200u32 {
        scenario = scenario.at(
            100,
            Step::execute(&format!("c{i}"), Action::new(i).run_ms(60_000)),
        );
    }
    // On Redis the executing records are requeued once their workers'
    // leases have been missing a lease period (result-after-restart). The
    // memory backend loses them with the process, so its clients execute
    // again and finish.
    scenario.run().map(drop)
}

/// The write lands and its reply is lost, as the results of this run land.
/// The review expected the version retry to recover, and it does. The
/// failure recorded on 2026-11-04 was the harness: `SimInstant::from_secs`
/// ignored its argument, the client keepalive was never refreshed, and the
/// attached client was retired as abandoned.
#[test]
fn journal_write_times_out_after_applying() -> Result<(), Error> {
    Scenario::new("journal-write-timeout", 12)
        .workers(1, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(3_000)))
        .at(
            2_990,
            Step::redis_fail("EVALSHA", Fault::AppliedThenError("timeout".into()), 1),
        )
        .run()
        .map(drop)
}

/// The write that assigns the action lands and its reply is lost: an
/// error, or the connection drops and the store runs the write again. The
/// record names a worker that was never told; the action still runs once,
/// within the settle, not when the executing sweep gives it up.
#[test]
fn assignment_reply_lost_after_applying() -> Result<(), Error> {
    for (name, fault) in [
        ("error", Fault::AppliedThenError("timeout".into())),
        ("dropped", Fault::AppliedThenDropped),
    ] {
        let reports = Scenario::new(&format!("assignment-reply-lost-{name}"), 45)
            .at(0, Step::execute("c1", Action::new(1).run_ms(3_000)))
            // Queued with no worker, so the next write of its record is
            // the assignment.
            .at(1_000, Step::redis_fail("EVALSHA", fault, 1))
            .at(1_000, Step::add_workers(1, WorkerSpec::default()))
            .run()?;
        for r in &reports {
            assert_eq!(executions(r, "a1"), 1, "{name} on {:?}", r.backend);
        }
    }
    Ok(())
}

/// Found by the harness on 2026-11-04: a result whose store write was
/// refused was dropped, because `update_operation` retried only a version
/// conflict; the worker had already reported it and the client waited until
/// the executing ceiling. The update now retries a transient store error
/// within the same budget, so two refusals cost two backoffs and the result
/// lands.
#[test]
fn result_write_refused() -> Result<(), Error> {
    Scenario::new("result-write-refused", 27)
        .workers(1, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(3_000)))
        .at(
            2_990,
            Step::redis_fail("EVALSHA", Fault::Error("refused".into()), 2),
        )
        .settle(Duration::from_mins(2))
        .run()
        .map(drop)
}

/// The first action states a timeout, as a test's does, and runs on well
/// past the time a scheduler holds its judgements after a step: an hour's
/// step of the clock it judges on would put that timeout far behind it.
fn clock_jump() -> Scenario {
    Scenario::new("clock-jump", 13)
        .workers(2, WorkerSpec::default())
        .at(
            0,
            Step::execute("c1", Action::new(1).run_ms(60_000).timeout_s(120)),
        )
        .at(2_000, Step::ClockJump { ms: 3_600_000 })
        .at(3_000, Step::execute("c2", Action::new(2).run_ms(2_000)))
        .settle(Duration::from_mins(2))
}

/// Found by the harness on 2026-11-04: an hour's forward step of the wall
/// clock evicted both live workers, and the requeued action's client
/// keepalive then read an hour old. The scheduler and the worker API now
/// judge time on a steady clock, which the step does not move: no worker is
/// evicted, nothing is stopped or run again, and both clients get their
/// results.
#[test]
fn clock_jumps_an_hour() -> Result<(), Error> {
    let reports = clock_jump().run()?;
    for backend in [Backend::Memory, Backend::FakeRedis] {
        let r = report(&reports, backend);
        let outcomes = r.outcomes();
        assert_eq!(outcomes["c1"], Some(Outcome::Exited(0)), "{backend:?}");
        assert_eq!(outcomes["c2"], Some(Outcome::Exited(0)), "{backend:?}");
        assert_eq!(
            r.count(|e| matches!(e, Event::WorkerDisconnected { .. } | Event::Kill { .. })),
            0,
            "{backend:?}: the jump evicted a worker or stopped an action\n{}",
            r.trace()
        );
        assert_eq!(executions(r, "a1"), 1, "{backend:?}");
        assert_eq!(executions(r, "a2"), 1, "{backend:?}");
    }
    Ok(())
}

/// Refused for the update's whole budget, the result was thrown away: the
/// executing sweep found the record still Executing on a worker that no
/// longer ran it and requeued the action, which ran a second time and spent
/// one of its retries. The scheduler now keeps the refused result and the
/// sweep writes it, so the action runs once.
#[test]
fn result_write_refused_past_the_update_budget() -> Result<(), Error> {
    let reports = Scenario::new("result-write-refused-past-budget", 29)
        .workers(1, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(3_000)))
        .at(
            2_990,
            Step::redis_fail("EVALSHA", Fault::Error("refused".into()), 5),
        )
        .settle(Duration::from_mins(3))
        .run()?;
    for r in &reports {
        assert_eq!(executions(r, "a1"), 1, "{:?}", r.backend);
    }
    Ok(())
}

/// The review expected the refused result to spend an attempt (I7). It
/// spends nothing: a full server's `OOM` is retried within the update's
/// budget, so three refusals cost three backoffs and the result lands.
/// Before the retry it was dropped and the client waited (the
/// result-write-refused defect).
#[test]
fn redis_oom_during_results() -> Result<(), Error> {
    Scenario::new("redis-oom", 14)
        .workers(1, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(3_000)))
        .at(2_990, Step::redis_fail("EVALSHA", Fault::Oom, 3))
        .settle(Duration::from_mins(2))
        .run()
        .map(drop)
}

/// Five writes answer `READONLY` after the failover and the last of them
/// meet c2's result. `READONLY` is `Unavailable`, retried within the
/// update's budget; both results land once the replica's replies are spent
/// (about seven seconds after the executions end on this trace). Before
/// the retry the result was dropped, the result-write-refused defect.
#[test]
fn redis_readonly_failover() -> Result<(), Error> {
    Scenario::new("redis-readonly-failover", 15)
        .workers(2, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(3_000)))
        .at(100, Step::execute("c2", Action::new(2).run_ms(3_000)))
        .at(1_000, Step::RedisFailover { readonly_writes: 5 })
        .settle(Duration::from_mins(2))
        .run()
        .map(drop)
}

/// The failover lands as the result does: retried like a refused write,
/// the result lands once the replica's `READONLY` replies are spent.
#[test]
fn redis_failover_as_results_land() -> Result<(), Error> {
    Scenario::new("redis-failover-at-results", 28)
        .workers(1, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(3_000)))
        .at(2_990, Step::RedisFailover { readonly_writes: 5 })
        .settle(Duration::from_mins(2))
        .run()
        .map(drop)
}

/// 2,000 attached clients, each refreshing its keepalive (a write and a
/// publish), do not starve the workers' keepalives: both backends run all
/// 2,000 actions.
#[test]
fn pubsub_storm() -> Result<(), Error> {
    let mut scenario = Scenario::new("pubsub-storm", 16)
        .workers(50, WorkerSpec::default())
        .settle(Duration::from_mins(5));
    for i in 0..2_000u32 {
        scenario = scenario.at(
            u64::from(i / 2),
            Step::execute(&format!("c{i}"), Action::new(i).run_ms(200)),
        );
    }
    scenario.run().map(drop)
}

#[test]
fn channel_full_at_one_worker() -> Result<(), Error> {
    let mut scenario = Scenario::new("channel-full", 17)
        .workers(1, WorkerSpec::default().max_inflight(300))
        .settle(Duration::from_mins(5));
    for i in 0..300u32 {
        scenario = scenario.at(
            0,
            Step::execute(&format!("c{i}"), Action::new(i).run_ms(1_000)),
        );
    }
    scenario.run().map(drop)
}

/// A worker that names itself acknowledges every dispatch, so with no
/// window configured it gets the worker timeout and a minute, 70 s here.
/// The link loses w0's acknowledgements while it runs a1 for longer than
/// that, but its keepalives list a1 as running, which acknowledges it: a1
/// is sent once and runs once.
#[test]
fn ack_never_arrives() -> Result<(), Error> {
    let reports = Scenario::new("ack-never", 18)
        .workers(2, WorkerSpec::default())
        .at(
            0,
            Step::SetLink {
                worker: 0,
                link: Link::DropAccepts,
            },
        )
        .at(100, Step::execute("c1", Action::new(1).run_ms(100_000)))
        .at(100, Step::execute("c2", Action::new(2).run_ms(2_000)))
        .settle(Duration::from_mins(2))
        .run()?;
    for r in &reports {
        assert!(
            r.records.iter().all(|rec| !matches!(
                rec.event,
                Event::WorkerConnected {
                    dispatch_ack: false,
                    ..
                }
            )),
            "{:?}: a worker that names itself acknowledges",
            r.backend
        );
        let sent: Vec<u64> = r
            .records
            .iter()
            .filter(|rec| matches!(&rec.event, Event::Dispatch { worker, action, .. } if worker == "w0" && action == "a1"))
            .map(|rec| rec.at_ms)
            .collect();
        assert_eq!(sent.len(), 1, "{:?}: a1 sent to w0 at {sent:?}", r.backend);
        assert_eq!(executions(r, "a1"), 1, "{:?}", r.backend);
        all_exited_0(r);
    }
    Ok(())
}

#[test]
fn evict_queued_record() -> Result<(), Error> {
    let mut scenario = Scenario::new("evict-queued-record", 19)
        .at(2_000, Step::redis_evict("sj_"))
        .at(2_000, Step::redis_evict("ss_"))
        .at(4_000, Step::add_workers(2, WorkerSpec::default()))
        .settle(Duration::from_mins(2));
    for i in 0..5u32 {
        scenario = scenario.at(0, Step::execute(&format!("c{i}"), Action::new(i)));
    }
    // The leader keeps its state in memory: evicting the journal costs a
    // successor what it would replay, never the leader what it runs. No
    // client has to execute again, and every action runs once.
    let reports = scenario.run()?;
    let redis = report(&reports, Backend::FakeRedis);
    assert_eq!(
        redis.count(|e| matches!(e, Event::ClientResubmit { .. })),
        0,
        "{}",
        redis.trace()
    );
    Ok(())
}

/// The journal is evicted and then the leader dies, before any worker
/// comes: the next leader replays nothing of the queue, so every client is
/// told its operation is gone and executes again, and each action runs
/// once. The loss costs a resubmission, never a wrong answer.
#[test]
fn evict_queued_record_then_fail_over() -> Result<(), Error> {
    let mut scenario = Scenario::new("evict-queued-record-then-fail-over", 19)
        .backends(&[Backend::Replicas(2)])
        .at(2_000, Step::redis_evict("sj_"))
        .at(2_000, Step::redis_evict("ss_"))
        .at(3_000, Step::SchedulerDown.on(LEADER))
        .at(4_000, Step::add_workers(2, WorkerSpec::default()))
        .settle(Duration::from_mins(2));
    for i in 0..5u32 {
        scenario = scenario.at(0, Step::execute(&format!("c{i}"), Action::new(i)));
    }
    let report = scenario.run_on(Backend::Replicas(2))?;
    assert_eq!(
        report.count(|e| matches!(e, Event::ClientResubmit { .. })),
        5,
        "{}",
        report.trace()
    );
    for i in 0..5u32 {
        assert_eq!(executions(&report, &format!("a{i}")), 1, "a{i}");
    }
    let outcomes = report.outcomes();
    assert!(
        outcomes
            .values()
            .all(|outcome| *outcome == Some(Outcome::Exited(0))),
        "{outcomes:?}"
    );
    Ok(())
}

// The worker rows the real worker makes possible: the stream cut and the
// kill in each phase of an action.

/// Two seconds fetching inputs, three running, two uploading.
fn phased() -> Action {
    Action::new(1)
        .prepare_ms(2_000)
        .run_ms(3_000)
        .upload_ms(2_000)
}

const PHASES: [(&str, u64); 3] = [("fetch", 1_000), ("run", 3_500), ("upload", 6_000)];

#[test]
fn stream_cut_in_each_phase() -> Result<(), Error> {
    for (phase, at) in PHASES {
        Scenario::new(&format!("cut-during-{phase}"), 20)
            .workers(2, WorkerSpec::default())
            .at(0, Step::execute("c1", phased()))
            .at(at, Step::CutWorker { worker: 0 })
            .settle(Duration::from_mins(2))
            .run()?;
    }
    Ok(())
}

#[test]
fn stream_silent_one_second_thirty_seconds_ten_minutes() -> Result<(), Error> {
    for (label, for_ms) in [("1s", 1_000), ("30s", 30_000), ("10m", 600_000)] {
        for (phase, at) in PHASES {
            Scenario::new(&format!("silent-{label}-during-{phase}"), 21)
                .workers(2, WorkerSpec::default())
                .at(0, Step::execute("c1", phased()))
                .silence(0, at, for_ms)
                .settle(Duration::from_mins(15))
                .run()?;
        }
    }
    Ok(())
}

#[test]
fn worker_killed_in_each_phase() -> Result<(), Error> {
    for (phase, at) in PHASES {
        Scenario::new(&format!("kill-during-{phase}"), 22)
            .workers(2, WorkerSpec::default())
            .at(0, Step::execute("c1", phased()))
            .at(at, Step::KillWorker { worker: 0 })
            .settle(Duration::from_mins(2))
            .run()?;
    }
    Ok(())
}

/// A dispatch lost with the connection it went out on never reaches the
/// worker, which reconnects without reporting it. The scheduler sends it
/// again, to the other worker here, which can happen before its answer to
/// the reconnect reaches the first; the action runs once.
#[test]
fn a_dispatch_lost_with_its_connection_runs_once() -> Result<(), Error> {
    let reports = Scenario::new("dispatch-lost-with-connection", 46)
        .workers(1, WorkerSpec::default().max_inflight(2))
        .at(0, Step::execute("c0", Action::new(0).run_ms(5_000)))
        .at(
            50,
            Step::SetLink {
                worker: 0,
                link: Link::LosesNextStart,
            },
        )
        .at(100, Step::execute("c1", Action::new(1).run_ms(2_000)))
        .at(200, Step::add_workers(1, WorkerSpec::default()))
        .run()?;
    for r in &reports {
        assert_eq!(executions(r, "a0"), 1, "{:?}", r.backend);
        assert_eq!(executions(r, "a1"), 1, "{:?}", r.backend);
    }
    Ok(())
}

// Rows the harness adds: retries, order, abandonment, coalescing.

#[test]
fn failed_attempts_are_retried() -> Result<(), Error> {
    let reports = Scenario::new("retries", 23)
        .workers(1, WorkerSpec::default())
        .at(
            0,
            Step::execute(
                "c1",
                Action::new(1).attempts(&[
                    Run::Error(Code::Internal),
                    Run::Error(Code::Internal),
                    Run::Succeed,
                ]),
            ),
        )
        .settle(Duration::from_mins(2))
        .run()?;
    for r in &reports {
        assert_eq!(
            r.outcomes()["c1"],
            Some(Outcome::Exited(0)),
            "{:?}",
            r.backend
        );
        assert_eq!(executions(r, "a1"), 3, "{:?}", r.backend);
    }
    Ok(())
}

#[test]
fn priority_then_age_at_one_worker() -> Result<(), Error> {
    let mut scenario = Scenario::new("order", 24)
        .ordered()
        .workers(1, WorkerSpec::default())
        .at(0, Step::execute("busy", Action::new(100).run_ms(5_000)))
        .settle(Duration::from_mins(2));
    for (i, priority) in [(1u32, 0), (2, 5), (3, 0), (4, 9), (5, 5), (6, 0)] {
        scenario = scenario.at(
            1_000 + u64::from(i) * 100,
            Step::execute(
                &format!("c{i}"),
                Action::new(i).priority(priority).run_ms(500),
            ),
        );
    }
    let reports = scenario.run()?;
    for r in &reports {
        assert_eq!(
            r.dispatch_order(),
            ["a100", "a4", "a2", "a5", "a1", "a3", "a6"],
            "{:?}",
            r.backend
        );
    }
    Ok(())
}

#[test]
fn abandoned_queued_actions_are_not_run() -> Result<(), Error> {
    let reports = Scenario::new("abandoned-queued", 25)
        .at(0, Step::execute("c1", Action::new(1)))
        .at(0, Step::execute("c2", Action::new(2)))
        .at(1_000, Step::client_gone("c1"))
        .at(1_000, Step::client_gone("c2"))
        .at(120_000, Step::add_workers(1, WorkerSpec::default()))
        .settle(Duration::from_mins(1))
        .run()?;
    for r in &reports {
        assert_eq!(
            r.count(|e| matches!(e, Event::Dispatch { .. })),
            0,
            "{:?}",
            r.backend
        );
    }
    Ok(())
}

/// A client starts an action that runs for ten minutes, then goes away.
/// The action is stopped on its worker at the client's lease, the client
/// timeout (60 s) after its last keepalive, and does not run again.
#[test]
fn an_abandoned_executing_action_is_stopped_at_its_lease() -> Result<(), Error> {
    const GONE_MS: u64 = 5_000;
    let reports = Scenario::new("abandoned-executing", 47)
        .workers(2, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(600_000)))
        .at(GONE_MS, Step::client_gone("c1"))
        .settle(Duration::from_mins(3))
        .run()?;
    for r in &reports {
        let kills: Vec<u64> = r
            .records
            .iter()
            .filter(|rec| matches!(&rec.event, Event::Kill { action, .. } if action == "a1"))
            .map(|rec| rec.at_ms)
            .collect();
        // The client refreshes its keepalive every ten seconds.
        assert!(
            kills.len() == 1 && (GONE_MS + 50_000..=GONE_MS + 62_000).contains(&kills[0]),
            "{:?}: kills at {kills:?}",
            r.backend
        );
        assert_eq!(executions(r, "a1"), 1, "{:?}", r.backend);
    }
    Ok(())
}

#[test]
fn two_clients_one_execution() -> Result<(), Error> {
    let reports = Scenario::new("coalesce", 26)
        .workers(2, WorkerSpec::default())
        .at(0, Step::execute("c1", Action::new(1).run_ms(3_000)))
        .at(500, Step::execute_same("c2", "c1"))
        .run()?;
    for r in &reports {
        assert_eq!(executions(r, "a1"), 1, "{:?}", r.backend);
        assert_eq!(
            r.outcomes()["c2"],
            Some(Outcome::Exited(0)),
            "{:?}",
            r.backend
        );
    }
    Ok(())
}

/// RFC-0017: an action that failed on the only worker that fits is kept
/// off it while another worker could take it, and offered back to it once
/// it has waited the fallback grace. With no periodic pass, as here, the
/// matcher wakes for that moment itself; the property test (seed 43) found
/// the retry left waiting until the settle budget ran out.
#[test]
fn lone_worker_retry_after_its_own_error() -> Result<(), Error> {
    Scenario::new("lone-worker-retry", 29)
        .workers(1, WorkerSpec::default().max_inflight(2))
        .at(
            0,
            Step::execute(
                "c1",
                Action::new(1)
                    .run_ms(3_000)
                    .attempts(&[Run::Error(Code::Internal), Run::Succeed]),
            ),
        )
        .settle(Duration::from_mins(2))
        .run()
        .map(drop)
}

/// A burst of results lands while every store reply is slow. The workers
/// keep their links up and keep sending keepalives throughout, so none of
/// them may be evicted and nothing may run twice, however slow the store is.
fn slow_store_burst(latency_ms: u64, workers: u32, per_worker: u32) -> Scenario {
    let mut scenario = Scenario::new(
        &format!("slow-store-burst-{latency_ms}ms-{workers}x{per_worker}"),
        41,
    )
    .workers(
        workers as usize,
        WorkerSpec::default().max_inflight(u64::from(per_worker)),
    );
    for action in 1..=workers * per_worker {
        scenario = scenario.at(
            0,
            Step::execute(&format!("c{action}"), Action::new(action).run_ms(5_000)),
        );
    }
    scenario
        // The store slows down just before the results arrive together,
        // and stays slow for half a minute, six worker timeouts.
        .at(
            4_000,
            Step::RedisLatency {
                ms: Some(latency_ms),
            },
        )
        .at(34_000, Step::RedisLatency { ms: None })
        // Long enough for the executing sweep. At the longest latency an
        // assignment can land after its reply timed out, so the action is
        // executing on a worker that was never sent it, until the sweep
        // requeues it as a lost result one and a half to two minutes later.
        .settle(Duration::from_mins(5))
}

/// One row for each way the burst can be shaped: every worker with a single
/// result at half the worker timeout, one worker with ten at the timeout, and
/// every worker with ten at twice the timeout.
#[test]
fn slow_store_burst_evicts_no_live_worker() -> Result<(), Error> {
    for (latency_ms, workers, per_worker) in [(2_499, 20, 1), (5_000, 1, 10), (9_999, 20, 10)] {
        let reports = slow_store_burst(latency_ms, workers, per_worker).run()?;
        for report in &reports {
            let case = format!(
                "{:?}, {latency_ms} ms, {workers} workers with {per_worker} each",
                report.backend
            );
            assert_eq!(
                report.count(|e| matches!(e, Event::WorkerDisconnected { .. })),
                0,
                "{case}: a worker whose link was up lost its stream"
            );
            for action in 1..=workers * per_worker {
                assert_eq!(executions(report, &format!("a{action}")), 1, "{case}");
            }
        }
    }
    Ok(())
}

/// Updates are published on Redis for subscribers to read; a publish that
/// fails must not cost a client its result. With every publish from half a
/// second in refused, each client still gets its result, its stream ends
/// with it, and nothing stalls.
fn publish_refused(times: u64) -> Scenario {
    let mut scenario =
        Scenario::new(&format!("publish-refused-{times}"), 43).workers(3, WorkerSpec::default());
    for action in 1..=10 {
        scenario = scenario.at(
            0,
            Step::execute(&format!("c{action}"), Action::new(action).run_ms(3_000)),
        );
    }
    scenario
        .at(
            500,
            Step::redis_fail("PUBLISH", Fault::Error("refused".into()), times),
        )
        .settle(Duration::from_mins(5))
}

#[test]
fn every_result_arrives_when_publishes_are_refused() -> Result<(), Error> {
    for times in [1, 50, 1_000_000] {
        let reports = publish_refused(times).run()?;
        for report in &reports {
            for action in 1..=10 {
                assert_eq!(
                    executions(report, &format!("a{action}")),
                    1,
                    "{:?}, {times} publishes refused",
                    report.backend
                );
            }
        }
    }
    Ok(())
}
