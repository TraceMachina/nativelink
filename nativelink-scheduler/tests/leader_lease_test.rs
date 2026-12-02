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

//! The lease task on tokio's paused clock, against a lease kept in memory:
//! when a standby takes over, when the gate moves, and the order a leader
//! steps down in.

use core::ops::Bound;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{
    ExperimentalRedisSchedulerBackend, ExperimentalSimpleSchedulerBackend, SchedulerSpec,
    SimpleSpec,
};
use nativelink_config::stores::{EvictionPolicy, RedisMode, RedisSpec};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_redis_tester::{
    FakeRedisBackend, Fault, add_to_response, fake_redis_sentinel_stream,
    make_fake_redis_with_responses,
};
use nativelink_scheduler::awaited_action_db::{
    AwaitedAction, AwaitedActionDb, AwaitedActionSubscriber, SortedAwaitedAction,
    SortedAwaitedActionState,
};
use nativelink_scheduler::default_scheduler_factory::scheduler_factory;
use nativelink_scheduler::journal::Journal;
use nativelink_scheduler::leader_lease::{
    LeaderDuties, LeaderLease, LeaseTiming, StateReplay, StoreLeaderLease, run_lease,
};
use nativelink_scheduler::liveness::{Due, LivenessWheel};
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_registry::{WorkerLiveness, WorkerRegistry};
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager, StandardRedisManager};
use nativelink_store::store_manager::StoreManager;
use nativelink_util::action_messages::{ActionInfo, ActionStage, OperationId, WorkerId};
use nativelink_util::background_spawn;
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::{InstantWrapper, MockInstantWrapped};
use nativelink_util::leadership::{Leadership, Role, is_not_leader};
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, OperationFilter,
};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::store_trait::{LeaseAnswer, SchedulerStore, Store, not_the_master};
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use redis::aio::ConnectionManager;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use utils::scheduler_utils::{make_base_action_info, on_the_mock_clock};

mod utils {
    pub(crate) mod scheduler_utils;
}

const WORKER_TIMEOUT: Duration = Duration::from_secs(10);

fn timing() -> LeaseTiming {
    LeaseTiming::for_worker_timeout(WORKER_TIMEOUT)
}

/// One log for the lease and the scheduler's duties, so a test reads the
/// order of what both did.
type Log = Arc<Mutex<Vec<String>>>;

#[derive(Default)]
struct State {
    /// The lease value and when it expires.
    held: Option<(String, Instant)>,
    generation: u64,
    /// What `WAIT` answers.
    replicas: i64,
    /// The next this many acquires land and then fail, as a lost reply.
    acquires_lost: u32,
    /// Renewals land and then fail.
    renewals_lost: bool,
    /// Renewals are answered with this error.
    renewals_fail: Option<Error>,
    /// What looking for evidence that the primary was demoted answers.
    master_check: Option<Error>,
    /// How long each renewal takes to be answered, and how many were sent.
    renewals_take: Option<Duration>,
    renewals: u32,
}

/// The lease in memory, on tokio's clock.
struct FakeLease {
    state: Mutex<State>,
    log: Log,
}

impl FakeLease {
    fn new(log: &Log) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                replicas: 1,
                ..State::default()
            }),
            log: log.clone(),
        })
    }

    fn live(state: &mut State) -> Option<String> {
        if state
            .held
            .as_ref()
            .is_some_and(|(_, until)| *until <= Instant::now())
        {
            state.held = None;
        }
        state.held.as_ref().map(|(value, _)| value.clone())
    }
}

fn lost() -> Error {
    make_err!(Code::DeadlineExceeded, "the reply was lost")
}

#[async_trait]
impl LeaderLease for FakeLease {
    async fn acquire(
        &self,
        token: &str,
        ttl: Duration,
        admin_address: &str,
        _confirm_within: Duration,
    ) -> Result<LeaseAnswer, Error> {
        let mut state = self.state.lock();
        let answer = match Self::live(&mut state) {
            Some(value) if value.starts_with(&format!("{token} ")) => {
                state.held = Some((value.clone(), Instant::now() + ttl));
                LeaseAnswer {
                    value,
                    ours: true,
                    replicas: state.replicas,
                }
            }
            Some(value) => LeaseAnswer {
                value,
                ours: false,
                replicas: 0,
            },
            None => {
                state.generation += 1;
                let value = format!("{token} {} {admin_address}", state.generation);
                state.held = Some((value.clone(), Instant::now() + ttl));
                LeaseAnswer {
                    value,
                    ours: true,
                    replicas: state.replicas,
                }
            }
        };
        if state.acquires_lost > 0 {
            state.acquires_lost -= 1;
            return Err(lost());
        }
        Ok(answer)
    }

    async fn renew(
        &self,
        value: &str,
        ttl: Duration,
        _confirm_within: Duration,
    ) -> Result<Option<i64>, Error> {
        let takes = {
            let mut state = self.state.lock();
            state.renewals += 1;
            state.renewals_take
        };
        if let Some(takes) = takes {
            // These tests run on tokio's paused clock.
            tokio::time::sleep_until(Instant::now() + takes).await;
        }
        let mut state = self.state.lock();
        if Self::live(&mut state).as_deref() != Some(value) {
            return Ok(None);
        }
        if let Some(err) = state.renewals_fail.clone() {
            return Err(err);
        }
        state.held = Some((value.to_string(), Instant::now() + ttl));
        if state.renewals_lost {
            return Err(lost());
        }
        Ok(Some(state.replicas))
    }

    async fn check_master(&self, _within: Duration) -> Result<(), Error> {
        self.state.lock().master_check.clone().map_or(Ok(()), Err)
    }

    async fn release(&self, value: &str) -> Result<(), Error> {
        let mut state = self.state.lock();
        if Self::live(&mut state).as_deref() == Some(value) {
            state.held = None;
        }
        self.log.lock().push("release".to_string());
        Ok(())
    }
}

/// Records what the lease task asks of the scheduler, and the gate and
/// role as each is asked.
struct Duties {
    leadership: Arc<Leadership>,
    log: Log,
    /// How long each replay takes, or `None` for one that fails; replays
    /// past these take no time and are not logged.
    replays: Mutex<Vec<Option<Duration>>>,
}

#[async_trait]
impl LeaderDuties for Duties {
    async fn prepare(&self) -> Result<(), Error> {
        let replay = {
            let mut replays = self.replays.lock();
            if replays.is_empty() {
                return Ok(());
            }
            replays.remove(0)
        };
        let Some(takes) = replay else {
            self.log.lock().push("replay failed".to_string());
            return Err(make_err!(Code::Unavailable, "the store did not answer"));
        };
        self.log.lock().push("replay".to_string());
        // These tests run on tokio's paused clock.
        tokio::time::sleep_until(Instant::now() + takes).await;
        self.log.lock().push(format!(
            "replayed role={:?} open={}",
            self.leadership.role(),
            self.leadership.is_open()
        ));
        Ok(())
    }

    async fn take_over(&self) {
        self.log.lock().push("take over".to_string());
    }

    async fn step_down(&self, reason: &str) {
        self.log.lock().push(format!(
            "step down ({reason}) role={:?} open={}",
            self.leadership.role(),
            self.leadership.is_open()
        ));
    }
}

struct Running {
    leadership: Arc<Leadership>,
    lease: Arc<FakeLease>,
    log: Log,
    task: JoinHandle<()>,
    _duties: Arc<dyn LeaderDuties>,
}

fn start(lease: Arc<FakeLease>, log: Log) -> Running {
    start_replaying(lease, log, Vec::new())
}

fn start_replaying(lease: Arc<FakeLease>, log: Log, replays: Vec<Option<Duration>>) -> Running {
    let leadership = Leadership::shared();
    let duties: Arc<dyn LeaderDuties> = Arc::new(Duties {
        leadership: leadership.clone(),
        log: log.clone(),
        replays: Mutex::new(replays),
    });
    let task = background_spawn!(
        "leader_lease_test",
        run_lease(
            lease.clone(),
            leadership.clone(),
            timing(),
            Arc::downgrade(&duties),
            "pod-a".to_string(),
            "10.0.0.5:9090".to_string(),
        ),
    );
    Running {
        leadership,
        lease,
        log,
        task,
        _duties: duties,
    }
}

/// Lets mock time pass in 100 ms steps, letting the task run at each.
async fn run_for(duration: Duration) {
    let step = Duration::from_millis(100);
    let mut gone = Duration::ZERO;
    loop {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        if gone >= duration {
            return;
        }
        tokio::time::advance(step).await;
        gone += step;
    }
}

fn log_of(log: &Log) -> Vec<String> {
    log.lock().clone()
}

/// The numbers of the lease follow the worker timeout, renewals capped at
/// 6 s apart; and the old leader's gate falls before the lease expires as
/// long as clocks run apart by less than `renew / (2 gate + renew)`.
#[nativelink_test]
async fn r_g_l_h_derive_from_the_worker_timeout() -> Result<(), Error> {
    let ms = |ms: u64| Duration::from_millis(ms);
    for (worker_timeout_s, renew, gate, ttl, hold) in [
        (2, ms(400), ms(8_800), ms(9_200), ms(64_000)),
        (10, ms(2_000), ms(12_000), ms(14_000), ms(80_000)),
        (30, ms(6_000), ms(20_000), ms(26_000), ms(120_000)),
        (60, ms(6_000), ms(20_000), ms(26_000), ms(180_000)),
    ] {
        let timing = LeaseTiming::for_worker_timeout(Duration::from_secs(worker_timeout_s));
        assert_eq!(
            timing,
            LeaseTiming {
                renew,
                gate,
                ttl,
                hold
            },
            "worker timeout {worker_timeout_s} s"
        );
        assert_eq!(timing.step_down_after(), gate.saturating_sub(renew));
    }
    let bound = |timing: LeaseTiming| {
        timing.renew.as_secs_f64()
            / timing
                .gate
                .as_secs_f64()
                .mul_add(2.0, timing.renew.as_secs_f64())
    };
    let default = bound(LeaseTiming::for_worker_timeout(WORKER_TIMEOUT));
    assert!((default - 0.0769).abs() < 0.0001, "{default}");
    let slow = bound(LeaseTiming::for_worker_timeout(Duration::from_secs(30)));
    assert!((slow - 0.1304).abs() < 0.0001, "{slow}");
    Ok(())
}

/// A free lease is taken on the first poll: the gate opens `gate` after
/// that poll was sent, and the scheduler opens.
#[nativelink_test(start_paused = true)]
async fn a_standby_takes_the_free_lease_and_opens() -> Result<(), Error> {
    let log = Log::default();
    let running = start(FakeLease::new(&log), log);
    let started = Instant::now();
    run_for(Duration::ZERO).await;
    assert_eq!(log_of(&running.log), vec!["take over"]);
    assert_eq!(running.leadership.role(), Role::Leader);
    assert_eq!(
        running
            .leadership
            .token()
            .as_deref()
            .map(|v| v.split(' ').nth(1)),
        Some(Some("1"))
    );
    // Renewals keep it open well past one gate.
    run_for(timing().gate * 3).await;
    assert!(running.leadership.is_open());
    assert!(Instant::now() >= started + timing().gate * 3);
    Ok(())
}

/// A replay that outlasts the lease's TTL keeps the lease: it runs beside
/// the lease task, which goes on renewing, and the role stays `Starting`
/// until it ends. Only then does the leader open, which starts its hold.
#[nativelink_test(start_paused = true)]
async fn a_replay_longer_than_the_lease_keeps_the_lease() -> Result<(), Error> {
    let log = Log::default();
    let running = start_replaying(FakeLease::new(&log), log, vec![Some(timing().ttl * 3)]);
    run_for(timing().ttl * 2).await;
    assert_eq!(running.leadership.role(), Role::Starting);
    assert!(
        running.leadership.is_open(),
        "the lease lapsed while replaying"
    );
    assert_eq!(log_of(&running.log), vec!["replay"]);
    run_for(timing().ttl * 2).await;
    assert_eq!(running.leadership.role(), Role::Leader);
    assert_eq!(
        log_of(&running.log),
        vec!["replay", "replayed role=Starting open=true", "take over"]
    );
    assert_eq!(
        running
            .leadership
            .token()
            .as_deref()
            .map(|v| v.split(' ').nth(1)),
        Some(Some("1")),
        "the lease was taken again"
    );
    Ok(())
}

/// A replay that fails gives the lease up, so this process or another
/// takes it again and replays from the start.
#[nativelink_test(start_paused = true)]
async fn a_replay_that_fails_steps_down_and_is_tried_again() -> Result<(), Error> {
    let log = Log::default();
    let running = start_replaying(FakeLease::new(&log), log, vec![None]);
    run_for(timing().renew * 2).await;
    assert_eq!(running.leadership.role(), Role::Leader);
    assert_eq!(
        log_of(&running.log),
        vec![
            "replay failed",
            "step down (the state could not be replayed) role=Starting open=false",
            "release",
            "take over"
        ]
    );
    Ok(())
}

/// Another process leads: this one stands by and keeps the leader's value.
#[nativelink_test(start_paused = true)]
async fn a_lease_another_holds_leaves_this_process_standing_by() -> Result<(), Error> {
    let log = Log::default();
    let lease = FakeLease::new(&log);
    lease.state.lock().held = Some((
        "pod-b/1 7 10.0.0.6:9090".to_string(),
        Instant::now() + Duration::from_hours(1),
    ));
    let running = start(lease, log);
    run_for(Duration::from_secs(5)).await;
    assert_eq!(running.leadership.role(), Role::Standby);
    assert_eq!(running.leadership.token(), None);
    assert_eq!(
        running.leadership.value().as_deref(),
        Some("pod-b/1 7 10.0.0.6:9090")
    );
    assert_eq!(log_of(&running.log), Vec::<String>::new());
    Ok(())
}

/// A standby asks again within a second of finding the lease another's,
/// not a renewal later: it takes a released lease within a second of the
/// release, and an expired one within a second of the expiry.
#[nativelink_test(start_paused = true)]
async fn a_standby_takes_a_released_or_expired_lease_within_a_second() -> Result<(), Error> {
    let step = Duration::from_millis(100);
    for released in [true, false] {
        let log = Log::default();
        let lease = FakeLease::new(&log);
        let expires = Instant::now() + timing().renew + step * 3;
        lease.state.lock().held = Some((
            "pod-b/1 7 10.0.0.6:9090".to_string(),
            if released {
                Instant::now() + Duration::from_hours(1)
            } else {
                expires
            },
        ));
        let running = start(lease, log);
        run_for(step).await;
        assert_eq!(running.leadership.role(), Role::Standby);
        let freed = if released {
            running.lease.state.lock().held = None;
            Instant::now()
        } else {
            expires
        };
        while running.leadership.role() != Role::Leader {
            assert!(
                Instant::now() <= freed + Duration::from_secs(1) + step,
                "released {released}: still standing by {:?} after the lease was free",
                Instant::now() - freed
            );
            run_for(step).await;
        }
    }
    Ok(())
}

/// A renewal no replica acknowledges still moves the gate: the primary
/// applied it, and losing the replicas must not stop scheduling. The leader
/// leads on long past `gate - renew`, and says so once a minute.
#[nativelink_test(start_paused = true)]
async fn an_unreplicated_renewal_moves_the_gate_and_the_leader_leads_on() -> Result<(), Error> {
    const UNREPLICATED: &str = "No replica of the store acknowledged the scheduler lease";
    let log = Log::default();
    let running = start(FakeLease::new(&log), log);
    run_for(Duration::ZERO).await;
    let opened = running.leadership.gate();
    running.lease.state.lock().replicas = 0;

    run_for(timing().renew * 2).await;
    assert!(
        running.leadership.gate() > opened,
        "an unreplicated renewal left the gate where it was"
    );
    run_for(timing().step_down_after() * 2).await;
    assert_eq!(running.leadership.role(), Role::Leader);
    assert_eq!(log_of(&running.log), vec!["take over".to_string()]);
    let warned = |expected: usize| {
        logs_assert(|lines: &[&str]| {
            let warnings = lines
                .iter()
                .filter(|line| line.contains(UNREPLICATED))
                .count();
            if warnings == expected {
                Ok(())
            } else {
                Err(format!("warned {warnings} times, not {expected}"))
            }
        });
    };
    warned(1);
    run_for(Duration::from_mins(1)).await;
    warned(2);
    Ok(())
}

/// A renewal lands but its reply is lost: the gate stays where the last
/// confirmed renewal put it.
#[nativelink_test(start_paused = true)]
async fn a_lost_renew_reply_does_not_move_the_gate() -> Result<(), Error> {
    let log = Log::default();
    let running = start(FakeLease::new(&log), log);
    run_for(Duration::ZERO).await;
    let opened = running.leadership.gate();
    running.lease.state.lock().renewals_lost = true;
    run_for(timing().renew * 3).await;
    assert_eq!(running.leadership.gate(), opened);
    Ok(())
}

/// The first acquire lands but its reply is lost. The next poll sends the
/// same token, finds the lease its own and leads under the value the first
/// try stored: generation 1, not 2.
#[nativelink_test(start_paused = true)]
async fn a_lost_acquire_reply_is_recovered_on_the_next_poll() -> Result<(), Error> {
    let log = Log::default();
    let lease = FakeLease::new(&log);
    lease.state.lock().acquires_lost = 1;
    let running = start(lease, log);
    run_for(Duration::ZERO).await;
    assert_eq!(running.leadership.role(), Role::Starting);
    run_for(timing().renew).await;
    assert_eq!(running.leadership.role(), Role::Leader);
    assert_eq!(running.lease.state.lock().generation, 1);
    Ok(())
}

/// A take no replica acknowledges is led on: the primary has it.
#[nativelink_test(start_paused = true)]
async fn an_acquire_no_replica_acknowledges_is_led_on() -> Result<(), Error> {
    let log = Log::default();
    let lease = FakeLease::new(&log);
    lease.state.lock().replicas = 0;
    let running = start(lease, log);
    run_for(Duration::ZERO).await;
    assert_eq!(log_of(&running.log), vec!["take over"]);
    assert!(running.leadership.token().is_some());
    assert_eq!(running.leadership.role(), Role::Leader);
    Ok(())
}

/// A write the store refused steps the leader down at once, in order: no
/// longer leading and the gate closed before its duties stop, standby
/// after, the lease released last.
#[nativelink_test(start_paused = true)]
async fn a_refused_write_steps_down_at_once_in_order() -> Result<(), Error> {
    let log = Log::default();
    let running = start(FakeLease::new(&log), log);
    run_for(Duration::ZERO).await;
    running.leadership.refuse();
    run_for(Duration::ZERO).await;
    assert_eq!(running.leadership.role(), Role::Standby);
    assert_eq!(
        log_of(&running.log),
        vec![
            "take over".to_string(),
            "step down (the store refused a write) role=Starting open=false".to_string(),
            "release".to_string(),
        ]
    );
    Ok(())
}

/// A refusal that comes while a renewal is out, however slow, is acted on
/// as that renewal ends, before another is sent; so every time.
#[nativelink_test(start_paused = true)]
async fn a_refusal_during_a_slow_renewal_steps_down_before_the_next() -> Result<(), Error> {
    for _ in 0..8 {
        let log = Log::default();
        let running = start(FakeLease::new(&log), log);
        run_for(timing().renew).await;
        assert!(running.leadership.is_leading());
        // Each renewal outlasts its attempt.
        let before = {
            let mut state = running.lease.state.lock();
            state.renewals_take = Some(timing().renew * 2);
            state.renewals
        };
        while running.lease.state.lock().renewals == before {
            run_for(Duration::from_millis(100)).await;
        }
        running.lease.state.lock().held = Some((
            "pod-b/1 9 10.0.0.6:9090".to_string(),
            Instant::now() + Duration::from_hours(1),
        ));
        running.leadership.refuse();
        run_for(timing().renew * 3).await;
        assert_eq!(running.leadership.role(), Role::Standby);
        assert_eq!(
            running.lease.state.lock().renewals,
            before + 1,
            "a renewal went out after the refusal"
        );
        assert!(
            log_of(&running.log)
                .iter()
                .any(|line| line.starts_with("step down (the store refused a write)")),
            "{:?}",
            log_of(&running.log)
        );
        running.task.abort();
    }
    Ok(())
}

/// Positive evidence that the primary is no longer the master, found
/// after a renewal, steps the leader down at once, long before its gate.
#[nativelink_test(start_paused = true)]
async fn evidence_the_primary_was_demoted_steps_the_leader_down() -> Result<(), Error> {
    let log = Log::default();
    let running = start(FakeLease::new(&log), log);
    run_for(Duration::ZERO).await;
    running.lease.state.lock().master_check = Some(not_the_master("ROLE reports it a slave"));
    run_for(timing().renew).await;
    assert_eq!(running.leadership.role(), Role::Standby);
    assert!(
        log_of(&running.log)[1].starts_with(
            "step down (The scheduler store's primary is no longer the master: ROLE reports it a slave"
        ),
        "{:?}",
        log_of(&running.log)
    );
    Ok(())
}

/// A renewal the primary answers `READONLY` or `NOREPLICAS` is evidence too.
#[nativelink_test(start_paused = true)]
async fn a_renewal_the_primary_refuses_as_demoted_steps_the_leader_down() -> Result<(), Error> {
    let log = Log::default();
    let running = start(FakeLease::new(&log), log);
    run_for(Duration::ZERO).await;
    running.lease.state.lock().renewals_fail = Some(not_the_master("it answered READONLY"));
    run_for(timing().renew).await;
    assert_eq!(running.leadership.role(), Role::Standby);
    Ok(())
}

/// A check that finds nothing out, as when no sentinel answers, is no
/// evidence: the leader leads on.
#[nativelink_test(start_paused = true)]
async fn a_master_check_that_finds_nothing_out_is_no_evidence() -> Result<(), Error> {
    let log = Log::default();
    let running = start(FakeLease::new(&log), log);
    run_for(Duration::ZERO).await;
    running.lease.state.lock().master_check =
        Some(make_err!(Code::Unavailable, "no sentinel answered"));
    run_for(timing().step_down_after() * 2).await;
    assert_eq!(running.leadership.role(), Role::Leader);
    assert_eq!(log_of(&running.log), vec!["take over".to_string()]);
    Ok(())
}

/// A leader that finds the lease is another's steps down.
#[nativelink_test(start_paused = true)]
async fn a_leader_whose_lease_was_taken_steps_down() -> Result<(), Error> {
    let log = Log::default();
    let running = start(FakeLease::new(&log), log);
    run_for(Duration::ZERO).await;
    running.lease.state.lock().held = Some((
        "pod-b/1 2 10.0.0.6:9090".to_string(),
        Instant::now() + Duration::from_hours(1),
    ));
    run_for(timing().renew).await;
    assert_eq!(running.leadership.role(), Role::Standby);
    assert_eq!(
        log_of(&running.log)[1],
        "step down (the lease is another's) role=Starting open=false"
    );
    Ok(())
}

/// Shutting down steps down and releases, so a standby takes over within
/// one poll rather than when the lease expires.
#[nativelink_test(start_paused = true)]
async fn shutdown_steps_down_and_releases() -> Result<(), Error> {
    let log = Log::default();
    let running = start(FakeLease::new(&log), log);
    run_for(Duration::ZERO).await;
    running.leadership.stop();
    run_for(Duration::ZERO).await;
    assert!(running.task.is_finished());
    assert_eq!(running.lease.state.lock().held, None);
    assert_eq!(
        log_of(&running.log),
        vec![
            "take over".to_string(),
            "step down (shutting down) role=Starting open=false".to_string(),
            "release".to_string(),
        ]
    );
    Ok(())
}

// The lease as the journaled db hands it out.

/// The memory db journaled to a store on a fake Redis of its own, as the
/// scheduler factory builds it, leading under the lease when `leads`.
async fn journaled_on(
    store: Arc<RedisStore<ConnectionManager, StandardRedisManager<ConnectionManager>>>,
    leadership: Arc<Leadership>,
    leads: bool,
) -> Result<MemoryAwaitedActionDb<MockInstantWrapped, fn() -> MockInstantWrapped>, Error> {
    store.fence_with(leadership.clone())?;
    let journal = Journal::new(
        store.clone(),
        Some(leadership.clone()),
        timing(),
        Arc::new(|duration| Box::pin(MockInstantWrapped::default().sleep(duration))),
    );
    let now: fn() -> MockInstantWrapped = MockInstantWrapped::default;
    let db = MemoryAwaitedActionDb::new_with_journal(
        &EvictionPolicy {
            max_seconds: 60,
            ..Default::default()
        },
        Arc::new(Notify::new()),
        now,
        OperationIdFn::default(),
        Some(journal),
    );
    Ok(if leads {
        db.with_leader_lease(
            leadership,
            Arc::new(StoreLeaderLease::new(store)),
            timing().hold,
        )
    } else {
        db
    })
}

async fn store_on_fake_redis() -> Result<
    (
        Arc<RedisStore<ConnectionManager, StandardRedisManager<ConnectionManager>>>,
        FakeRedisBackend<RedisSubscriptionManager>,
    ),
    Error,
> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    Ok((store, fake))
}

fn action() -> Arc<ActionInfo> {
    make_base_action_info(UNIX_EPOCH, DigestInfo::new([1; 32], 1))
}

/// A journaled db built to lead under the lease appends only under the
/// lease it hands out: nothing before the lease is taken and its state
/// replayed, every change while it is held, and once another holds it the
/// next append is refused and closes the gate.
#[nativelink_test]
async fn a_journaled_db_appends_only_under_the_lease_it_hands_out() -> Result<(), Error> {
    let (store, fake) = store_on_fake_redis().await?;
    let db = journaled_on(store, Leadership::shared(), true).await?;
    let (leadership, lease) = db.leader_lease().expect("a leasing db hands out its lease");
    drop(
        db.add_action(
            OperationId::from("before"),
            action(),
            Duration::from_mins(1),
        )
        .await?,
    );
    assert_eq!(fake.string("sj_head"), None, "appended before the lease");

    let answer = lease
        .acquire("pod-a/1", timing().ttl, "10.0.0.5:9090", timing().renew)
        .await?;
    assert!(answer.ours);
    assert!(leadership.extend(
        &Arc::from(answer.value.as_str()),
        leadership.gate(),
        Instant::now() + timing().gate
    ));
    db.state_replay()
        .expect("a journaled db replays")
        .replay(&Arc::default())
        .await?;
    drop(
        db.add_action(OperationId::from("held"), action(), Duration::from_mins(1))
            .await?,
    );
    assert!(
        fake.string("sj_head").is_some(),
        "nothing appended under the lease"
    );

    fake.set_string("sl_", "pod-b/1 9 10.0.0.6:9090");
    let head = fake.string("sj_head");
    let refused = on_the_mock_clock(
        db.add_action(
            OperationId::from("after"),
            make_base_action_info(UNIX_EPOCH, DigestInfo::new([2; 32], 1)),
            Duration::from_mins(1),
        ),
        timing().renew * 3,
    )
    .await;
    assert!(refused.is_some(), "the change waited past the reply bound");
    assert_eq!(leadership.token(), None, "the refusal left the gate open");
    assert_eq!(
        fake.string("sj_head"),
        head,
        "appended under another's lease"
    );
    Ok(())
}

/// Sends one client keepalive a minute on and takes what it armed.
async fn keepalive_armed<S: AwaitedActionSubscriber>(
    subscriber: &mut S,
    wheel: &LivenessWheel,
) -> Vec<Due> {
    MockClock::advance(Duration::from_mins(1));
    // The keepalive goes out before the wait, which is cut short.
    drop(tokio::time::timeout(Duration::from_millis(10), subscriber.changed()).await);
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    wheel.pop_due(UNIX_EPOCH + Duration::from_hours(1_000_000), 10)
}

/// A client keepalive arms its lease only while this process leads: a
/// standby's wheel stays empty, and its takeover arms every lease from the
/// replay.
#[nativelink_test]
async fn a_client_keepalive_arms_nothing_on_a_standby() -> Result<(), Error> {
    let (store, _fake) = store_on_fake_redis().await?;
    let db = journaled_on(store, Leadership::shared(), true).await?;
    let (leadership, _) = db.leader_lease().expect("a leasing db hands out its lease");
    let wheel = Arc::new(LivenessWheel::default());
    db.set_client_leases(wheel.clone(), Duration::from_mins(1));
    let mut subscriber = db
        .add_action(
            OperationId::from("watched"),
            action(),
            Duration::from_mins(1),
        )
        .await?;
    let operation_id = subscriber.borrow().await?.operation_id().clone();
    keepalive_armed(&mut subscriber, &wheel).await;

    leadership.set_role(Role::Standby);
    assert_eq!(
        keepalive_armed(&mut subscriber, &wheel).await,
        vec![],
        "armed on a standby"
    );
    leadership.set_role(Role::Leader);
    assert_eq!(
        keepalive_armed(&mut subscriber, &wheel).await,
        vec![Due::Client(operation_id)],
        "not armed on the leader"
    );
    Ok(())
}

/// Built without the lease, the journaled db hands out none.
#[nativelink_test]
async fn a_db_built_without_the_lease_hands_out_none() -> Result<(), Error> {
    let (store, _fake) = store_on_fake_redis().await?;
    let db = journaled_on(store, Leadership::shared(), false).await?;
    assert!(db.leader_lease().is_none());
    Ok(())
}

// Schedulers that lead under the lease.

async fn leasing_scheduler(
    fake: &FakeRedisBackend<RedisSubscriptionManager>,
) -> Result<Arc<SimpleScheduler>, Error> {
    Ok(leasing_pair(fake).await?.0)
}

/// The scheduler and the worker scheduler it hands out, which is what the
/// worker API and shutdown call in a running server.
async fn leasing_pair(
    fake: &FakeRedisBackend<RedisSubscriptionManager>,
) -> Result<(Arc<SimpleScheduler>, Arc<dyn WorkerScheduler>), Error> {
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    pair_on_store(store, &format!("http://replica-{port}:9091")).await
}

/// A leasing scheduler and the worker scheduler it hands out, on `store`.
async fn pair_on_store(
    store: Arc<RedisStore<ConnectionManager, StandardRedisManager<ConnectionManager>>>,
    admin_address: &str,
) -> Result<(Arc<SimpleScheduler>, Arc<dyn WorkerScheduler>), Error> {
    let db = journaled_on(store, Leadership::shared(), true).await?;
    let spec = SimpleSpec {
        worker_timeout_s: WORKER_TIMEOUT.as_secs(),
        admin_address: admin_address.to_string(),
        ..Default::default()
    };
    Ok(SimpleScheduler::new_with_callback(
        &spec,
        db,
        || async move {},
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        None,
    ))
}

/// Waits for `role`. Up to three seconds of real time: an attempt no
/// replica acknowledges waits out its `WAIT` on the real clock.
async fn until_role(scheduler: &SimpleScheduler, role: Role) -> Result<(), Error> {
    let mut roles = scheduler.leadership().watch_role();
    on_the_mock_clock(roles.wait_for(|now| *now == role), Duration::from_secs(30))
        .await
        .ok_or_else(|| make_err!(Code::DeadlineExceeded, "never became {role:?}"))?
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    Ok(())
}

fn a_worker(now: u64) -> (Worker, mpsc::Receiver<UpdateForWorker>) {
    let (tx, rx) = mpsc::channel(16);
    let worker = Worker::new(
        WorkerId("pool-0193a1f2".to_string()),
        PlatformProperties::default(),
        tx,
        now,
        2,
    );
    (worker, rx)
}

/// Two schedulers on one store: the first takes the lease and serves, the
/// second stands by and turns clients and workers away as not the leader.
#[nativelink_test]
async fn of_two_schedulers_on_one_store_one_leads_and_the_other_refuses() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let leader = leasing_scheduler(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    let standby = leasing_scheduler(&fake).await?;
    until_role(&standby, Role::Standby).await?;

    leader
        .add_action(OperationId::from("served"), action())
        .await?;
    let refused = standby
        .add_action(OperationId::from("refused"), action())
        .await
        .err()
        .expect("a standby took a client");
    assert!(is_not_leader(&refused), "{refused:?}");
    let (worker, _rx) = a_worker(1_000);
    let refused = standby.add_worker(worker).await.unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");
    assert!(leader.leadership().is_leading());
    // The standby knows where the leader's admin API is, from the lease.
    let leaders = standby
        .leadership()
        .leader_admin_address()
        .expect("the standby saw the leader's admin address");
    assert!(
        fake.string("sl_")
            .is_some_and(|value| value.ends_with(&format!(" {leaders}"))),
        "{leaders}"
    );
    // What serves the workers reads the same gate.
    assert!(WorkerScheduler::leadership(&*leader).is_some_and(|gate| gate.is_open()));
    assert!(WorkerScheduler::leadership(&*standby).is_some_and(|gate| !gate.is_open()));
    Ok(())
}

/// Another process takes the lease. The leader's next write is refused, and
/// it steps down: its worker's stream ends without being told to
/// disconnect, which would have the worker stop what it runs, and it turns
/// workers away from then on. Its journal stops with it: no snapshot is
/// tried, however long it stands by.
#[nativelink_test]
async fn a_leader_refused_by_the_store_steps_down_and_ends_its_worker_streams() -> Result<(), Error>
{
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let leader = leasing_scheduler(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    let (worker, mut rx) = a_worker(1_000);
    leader.add_worker(worker).await?;
    assert!(matches!(
        rx.recv().await.and_then(|message| message.update),
        Some(update_for_worker::Update::ConnectionResult(_))
    ));

    fake.set_string("sl_", "pod-b/1 9 10.0.0.6:9090");
    let refused = leader
        .add_action(OperationId::from("refused"), action())
        .await
        .err()
        .expect("a write under another's lease");
    assert!(is_not_leader(&refused), "{refused:?}");
    until_role(&leader, Role::Standby).await?;
    fake.reset_command_counts();
    assert_eq!(
        on_the_mock_clock(core::future::pending::<()>(), timing().renew * 5).await,
        None
    );
    assert_eq!(
        fake.command_counts().get("INFO"),
        None,
        "a snapshot looked for room after the step-down"
    );
    let mut after = Vec::new();
    while let Some(message) = on_the_mock_clock(rx.recv(), Duration::from_secs(1))
        .await
        .flatten()
    {
        after.extend(message.update);
    }
    assert!(rx.is_closed(), "the worker's stream was left open");
    assert!(
        !after.contains(&update_for_worker::Update::Disconnect(())),
        "{after:?}"
    );
    let (worker, _rx) = a_worker(1_001);
    assert!(is_not_leader(&leader.add_worker(worker).await.unwrap_err()));
    Ok(())
}

/// A step-down stops a matching pass between dispatches, never inside one.
/// The pass has given the worker an action and waits for the store, which
/// holds every command, to have that when the step-down begins; once the
/// store takes the assignment, late, the worker is told to start it, so no
/// assignment the store took is left without its notify.
#[nativelink_test]
async fn a_dispatch_in_flight_at_a_step_down_runs_through_to_its_notify() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    let (leader, _) = pair_on_store(store, &format!("http://replica-{port}:9091")).await?;
    until_role(&leader, Role::Leader).await?;
    leader
        .add_action(OperationId::from("in-flight"), action())
        .await?;

    fake.hold_listener(port);
    let (worker, mut rx) = a_worker(1_000);
    let adding = {
        let leader = leader.clone();
        background_spawn!("add_worker", async move { leader.add_worker(worker).await })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while leader
            .worker_snapshot()
            .await
            .iter()
            .all(|worker| worker.running_actions == 0)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "nothing was matched"))?;
    // What a step-down does first; the lease task, its renewals held too,
    // would get there on its own timing.
    leader.leadership().set_role(Role::Starting);
    fake.release_held();

    let mut after = Vec::new();
    while let Ok(Some(message)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
        after.extend(message.update);
    }
    assert!(
        after
            .iter()
            .any(|update| matches!(update, update_for_worker::Update::StartAction(_))),
        "{after:?}"
    );
    drop(adding);
    Ok(())
}

/// The step-down itself waits for the journal batch in flight. The store
/// has taken the batch with the assignment but holds its answer as the
/// leader steps down in order; the answer comes, and the worker is told to
/// start the action before its stream ends.
#[nativelink_test]
async fn an_assignment_whose_batch_lands_during_a_step_down_is_started() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let leader = leasing_scheduler(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    leader
        .add_action(OperationId::from("in-flight"), action())
        .await?;

    fake.fail_commands(
        "EVALSHA",
        Some("sj_"),
        Fault::Held(Duration::from_secs(1)),
        None,
    );
    let (worker, mut rx) = a_worker(1_000);
    let worker_id = worker.id.0.clone();
    let adding = {
        let leader = leader.clone();
        background_spawn!("add_worker", async move { leader.add_worker(worker).await })
    };
    // The batch that names the worker; the worker's census record may go
    // in a batch of its own before it.
    let assignment_sent = || {
        let head: u64 = fake
            .string("sj_head")
            .and_then(|head| head.parse().ok())
            .unwrap_or(0);
        (0..=head).any(|seq| {
            fake.string(&format!("sj_{seq}"))
                .is_some_and(|batch| batch.contains(&worker_id))
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while !assignment_sent() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the assignment was not sent"))?;
    let leadership = leader.leadership();
    leadership.set_role(Role::Starting);
    leadership.close();
    LeaderDuties::step_down(&*leader, "a test").await;

    let mut after = Vec::new();
    while let Ok(Some(message)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
        after.extend(message.update);
    }
    assert!(
        after
            .iter()
            .any(|update| matches!(update, update_for_worker::Update::StartAction(_))),
        "{after:?}"
    );
    drop(adding);
    Ok(())
}

/// A step-down ends an executing sweep in flight. Two actions are overdue
/// on a worker gone silent; the sweep decides both in memory and waits once
/// for their batch, which the store holds when the leader steps down. The
/// step-down cuts that wait short, and the sweep times out nothing more.
#[nativelink_test]
async fn a_sweep_in_flight_at_a_step_down_times_out_nothing_more() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    let (leader, _) = pair_on_store(store, &format!("http://replica-{port}:9091")).await?;
    until_role(&leader, Role::Leader).await?;
    let (worker, mut rx) = a_worker(1_000);
    let worker_id = worker.id.clone();
    leader.add_worker(worker).await?;
    for n in 1..=2 {
        leader
            .add_action(
                OperationId::from(format!("overdue-{n}").as_str()),
                make_base_action_info(UNIX_EPOCH, DigestInfo::new([n; 32], 1)),
            )
            .await?;
    }
    leader.do_try_match_for_test().await?;
    let mut started = 0;
    while let Ok(message) = rx.try_recv() {
        if let Some(update_for_worker::Update::StartAction(_)) = message.update {
            started += 1;
        }
    }
    assert_eq!(started, 2);
    let registry = leader.worker_registry_for_test();
    registry.remove_worker(&worker_id).await;
    registry.hold_after_takeover(Duration::ZERO);
    MockClock::advance(WORKER_TIMEOUT + Duration::from_secs(1));

    fake.hold_listener(port);
    let sweeping = {
        let leader = leader.clone();
        background_spawn!("executing_sweep", async move {
            leader.sweep_executing_actions_for_test().await;
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while !logs_contain("Timing out operation") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "nothing was timed out"))?;
    // What a step-down does first.
    leader.leadership().set_role(Role::Starting);
    leader.leadership().close();
    fake.release_held();
    tokio::time::timeout(Duration::from_secs(10), sweeping)
        .await
        .map_err(|_| make_err!(Code::DeadlineExceeded, "the sweep went on"))?
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    logs_assert(|lines: &[&str]| {
        let timed_out = lines
            .iter()
            .filter(|line| line.contains("Timing out operation"))
            .count();
        if timed_out == 2 {
            Ok(())
        } else {
            Err(format!("{timed_out} timed out, not 2"))
        }
    });
    Ok(())
}

/// How many of `listeners` see their action finished.
async fn finished(listeners: &[Box<dyn ActionStateResult>]) -> Result<usize, Error> {
    let mut finished = 0;
    for listener in listeners {
        if listener.as_state().await?.0.stage.is_finished() {
            finished += 1;
        }
    }
    Ok(finished)
}

/// A step-down ends an abandoned-queue sweep in flight. Two queued actions
/// have had no client keepalive for longer than the client timeout; the
/// store holds the sweep's first retirement when the leader steps down, and
/// the sweep retires nothing more.
#[nativelink_test]
async fn an_abandoned_sweep_in_flight_at_a_step_down_retires_nothing_more() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    let (leader, _) = pair_on_store(store, &format!("http://replica-{port}:9091")).await?;
    until_role(&leader, Role::Leader).await?;
    // Held, so the actions stay, but never polled, so no keepalive is sent.
    let mut listeners = Vec::new();
    for n in 1..=2 {
        listeners.push(
            leader
                .add_action(
                    OperationId::from(format!("abandoned-{n}").as_str()),
                    make_base_action_info(UNIX_EPOCH, DigestInfo::new([n; 32], 1)),
                )
                .await?,
        );
    }
    // Past the client timeout in one step, well short of what the state
    // manager takes for the clock stepping. The lease, renewed on the real
    // clock, is kept from expiring on the fake's.
    let lease = fake.string("sl_").expect("the leader's lease");
    MockClock::advance(Duration::from_secs(61));
    fake.set_string("sl_", &lease);

    fake.hold_listener(port);
    let sweeping = {
        let leader = leader.clone();
        background_spawn!("abandoned_sweep", async move {
            leader.sweep_abandoned_queued_actions_for_test().await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while finished(&listeners).await? == 0 {
            tokio::task::yield_now().await;
        }
        Ok::<_, Error>(())
    })
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "nothing was retired"))??;
    // What a step-down does first.
    leader.leadership().set_role(Role::Starting);
    leader.leadership().close();
    fake.release_held();
    drop(
        tokio::time::timeout(Duration::from_secs(10), sweeping)
            .await
            .map_err(|_| make_err!(Code::DeadlineExceeded, "the sweep went on"))?
            .map_err(|err| make_err!(Code::Internal, "{err}"))?,
    );
    assert_eq!(
        finished(&listeners).await?,
        1,
        "retired after the step-down"
    );
    Ok(())
}

/// Having taken the lease, a scheduler holds the workers the last leader
/// had: one that is neither connected nor held here counts as alive for
/// `2 T_w + W` from the takeover, so the executing sweep requeues nothing
/// it may still run, and is no longer alive by that rule after.
#[nativelink_test]
async fn a_new_leader_holds_the_last_leaders_workers_for_the_hold() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let leader = leasing_scheduler(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    let registry = leader.worker_registry_for_test();
    let unknown = WorkerId("the-last-leaders".to_string());
    let now = UNIX_EPOCH + Duration::from_secs(1_000);
    assert_eq!(
        registry.fleet_liveness(&unknown, WORKER_TIMEOUT, now).await,
        WorkerLiveness::Alive
    );

    // The hold counts on the monotonic clock from the takeover.
    registry.hold_after_takeover(Duration::ZERO);
    assert_ne!(
        registry.fleet_liveness(&unknown, WORKER_TIMEOUT, now).await,
        WorkerLiveness::Alive
    );
    Ok(())
}

/// The hold runs out on tokio's clock, whatever the wall clock says.
#[nativelink_test(start_paused = true)]
async fn the_takeover_hold_ends_after_h() -> Result<(), Error> {
    let registry = WorkerRegistry::new();
    let unknown = WorkerId("the-last-leaders".to_string());
    let hold = timing().hold;
    assert_eq!(hold, WORKER_TIMEOUT * 2 + Duration::from_mins(1));
    registry.hold_after_takeover(hold);
    let now = UNIX_EPOCH + Duration::from_secs(1_000);
    tokio::time::advance(hold.saturating_sub(Duration::from_millis(1))).await;
    assert_eq!(
        registry.fleet_liveness(&unknown, WORKER_TIMEOUT, now).await,
        WorkerLiveness::Alive
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(
        registry.fleet_liveness(&unknown, WORKER_TIMEOUT, now).await,
        WorkerLiveness::Stale
    );
    Ok(())
}

/// A scheduler on a single-node Redis, which has no replica to confirm its
/// lease, leads.
#[nativelink_test]
async fn a_scheduler_on_a_single_node_redis_leads() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    fake.set_replicas(0);
    fake.set_replication(0, 0);
    let leader = leasing_scheduler(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    Ok(())
}

/// A sentinel primary that has lost every replica: its scheduler takes the
/// lease all the same and schedules, as nothing on this side says another
/// primary has taken over.
#[nativelink_test]
async fn a_sentinel_primary_with_every_replica_gone_keeps_its_leader_and_schedules()
-> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    fake.set_replicas(0);
    fake.set_replication(0, 0);
    let port = fake.clone().run().await;
    let sentinel_port =
        make_fake_redis_with_responses(fake_redis_sentinel_stream("master", port)).await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis+sentinel://127.0.0.1:{sentinel_port}/")],
        mode: RedisMode::Sentinel,
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    let (scheduler, _) = pair_on_store(store, "http://sentinel-primary:9091").await?;
    until_role(&scheduler, Role::Leader).await?;

    let (worker, mut rx) = a_worker(1_000);
    let worker_id = worker.id.clone();
    scheduler.add_worker(worker).await?;
    scheduler
        .add_action(OperationId::from("scheduled"), action())
        .await?;
    on_the_mock_clock(
        async {
            loop {
                scheduler.do_try_match_for_test().await?;
                if let Ok(UpdateForWorker {
                    update: Some(update_for_worker::Update::StartAction(_)),
                }) = rx.try_recv()
                {
                    return Ok::<_, Error>(());
                }
                tokio::task::yield_now().await;
            }
        },
        Duration::from_secs(5),
    )
    .await
    .err_tip(|| format!("{worker_id} was given nothing to run"))??;
    assert!(scheduler.leadership().is_leading());
    Ok(())
}

/// The leader's primary says, by `ROLE`, that it is now a replica: the
/// leader steps down.
#[nativelink_test]
async fn a_leader_whose_primary_reports_a_replica_role_steps_down() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let leader = leasing_scheduler(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    let mut roles = leader.leadership().watch_role();
    fake.set_replica_role(true);
    // On the real clock, so the lease does not expire on the fake's.
    tokio::time::timeout(
        timing().renew * 2,
        roles.wait_for(|role| *role == Role::Standby),
    )
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the leader led on"))?
    .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    assert!(logs_contain(
        "no longer the master: ROLE reports it a slave"
    ));
    Ok(())
}

/// A sentinel's answer to `SENTINEL MASTER master`.
fn master_named(address: (&str, u16)) -> Vec<redis::Value> {
    let field = |name: &str, value: String| {
        (
            redis::Value::BulkString(name.as_bytes().to_vec()),
            redis::Value::BulkString(value.into_bytes()),
        )
    };
    vec![redis::Value::Map(vec![
        field("name", "master".to_string()),
        field("ip", address.0.to_string()),
        field("port", address.1.to_string()),
        field("runid", "b".repeat(40)),
    ])]
}

/// A leader on a sentinel-mode store whose first sentinel names `first`
/// the master and knows of further sentinels naming `others`, and whether
/// it steps down within two renewals.
async fn steps_down_when_sentinels_name(
    first: Option<(&str, u16)>,
    others: &[Option<(&str, u16)>],
) -> Result<bool, Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let port = fake.clone().run().await;
    let ours = ("127.0.0.1", port);
    let mut peers = Vec::new();
    for named in others {
        let mut sentinel = fake_redis_sentinel_stream("master", port);
        add_to_response(
            &mut sentinel,
            redis::cmd("SENTINEL").arg("MASTER").arg("master"),
            master_named(named.unwrap_or(ours)),
        );
        let peer_port = make_fake_redis_with_responses(sentinel).await;
        peers.push(redis::Value::Map(vec![
            (
                redis::Value::BulkString(b"ip".to_vec()),
                redis::Value::BulkString(b"127.0.0.1".to_vec()),
            ),
            (
                redis::Value::BulkString(b"port".to_vec()),
                redis::Value::BulkString(peer_port.to_string().into_bytes()),
            ),
        ]));
    }
    let mut sentinel = fake_redis_sentinel_stream("master", port);
    // Its answer of no peers, which matches whatever master is asked about,
    // gives way to the peers named here.
    sentinel.remove("*3\r\n$8\r\nSENTINEL\r\n$9\r\nSENTINELS\r\n");
    add_to_response(
        &mut sentinel,
        redis::cmd("SENTINEL").arg("MASTER").arg("master"),
        master_named(first.unwrap_or(ours)),
    );
    add_to_response(
        &mut sentinel,
        redis::cmd("SENTINEL").arg("SENTINELS").arg("master"),
        vec![redis::Value::Array(peers)],
    );
    let sentinel_port = make_fake_redis_with_responses(sentinel).await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis+sentinel://127.0.0.1:{sentinel_port}/")],
        mode: RedisMode::Sentinel,
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    let (leader, _) = pair_on_store(store, "http://sentinel-primary:9091").await?;
    until_role(&leader, Role::Leader).await?;
    let mut roles = leader.leadership().watch_role();
    // On the real clock, so the lease does not expire on the fake's.
    Ok(tokio::time::timeout(
        timing().renew * 2,
        roles.wait_for(|role| *role == Role::Standby),
    )
    .await
    .is_ok())
}

/// A master restarted in place keeps its address, and a sentinel names it
/// at that address with an old run id until its next look: no evidence.
#[nativelink_test]
async fn a_master_restarted_in_place_keeps_its_leader() -> Result<(), Error> {
    assert!(!steps_down_when_sentinels_name(None, &[]).await?);
    Ok(())
}

/// One sentinel that names another master, asked first, against two that
/// name the leader's: no majority, no evidence.
#[nativelink_test]
async fn one_sentinel_naming_another_master_changes_nothing() -> Result<(), Error> {
    let elsewhere = Some(("10.0.0.9", 6379));
    assert!(!steps_down_when_sentinels_name(elsewhere, &[None, None]).await?);
    Ok(())
}

/// The sentinels reached agree on another master, as after a failover:
/// the leader steps down.
#[nativelink_test]
async fn sentinels_agreeing_on_another_master_step_the_leader_down() -> Result<(), Error> {
    let elsewhere = Some(("10.0.0.9", 6379));
    assert!(steps_down_when_sentinels_name(elsewhere, &[elsewhere, None]).await?);
    assert!(logs_contain(
        "2 of the 3 sentinels reached name 10.0.0.9:6379 the master"
    ));
    Ok(())
}

/// What a running server calls is the worker scheduler the scheduler hands
/// out. Through it, a standby turns a worker away, and a leader's shutdown
/// steps down and releases the lease, so a standby takes over within a
/// renewal rather than once the lease expires.
#[nativelink_test]
async fn the_handed_out_worker_scheduler_refuses_on_a_standby_and_steps_down_on_shutdown()
-> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let (leader, leader_workers) = leasing_pair(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    let (standby, standby_workers) = leasing_pair(&fake).await?;
    until_role(&standby, Role::Standby).await?;

    let (worker, _rx) = a_worker(1_000);
    let refused = standby_workers.add_worker(worker).await.unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");

    let (worker, mut rx) = a_worker(1_000);
    leader_workers.add_worker(worker).await?;
    leader_workers.shutdown(ShutdownGuard::default()).await;
    assert_eq!(leader.leadership().role(), Role::Standby);
    assert_eq!(fake.string("sl_"), None, "the lease was left to expire");
    while rx.recv().await.is_some() {}
    // The standby's next poll, a second away, finds the lease free.
    let mut roles = standby.leadership().watch_role();
    tokio::time::timeout(
        timing().renew * 2,
        roles.wait_for(|role| *role == Role::Leader),
    )
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the standby never took over"))?
    .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    Ok(())
}

/// A client's subscription on a leader that steps down ends, as not the
/// leader, so the client subscribes again where the lease is now; left
/// open it would hear nothing more, and its action would be retired as
/// abandoned.
#[nativelink_test]
async fn a_client_subscription_ends_when_its_scheduler_steps_down() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let leader = leasing_scheduler(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    let mut subscription = leader
        .add_action(OperationId::from("watched"), action())
        .await?;

    fake.set_string("sl_", "pod-b/1 9 10.0.0.6:9090");
    drop(
        leader
            .add_action(OperationId::from("refused"), action())
            .await,
    );
    until_role(&leader, Role::Standby).await?;
    let ended = tokio::time::timeout(timing().renew, async {
        loop {
            if let Err(err) = subscription.changed().await {
                return err;
            }
        }
    })
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the subscription stayed open"))?;
    assert!(is_not_leader(&ended), "{ended:?}");
    Ok(())
}

/// Two scheduler configurations on one store: the second cannot fence it,
/// so building it fails with a clear error rather than giving a scheduler
/// that never leads.
#[nativelink_test]
async fn a_second_scheduler_on_one_store_fails_to_build() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    let _first = journaled_on(store.clone(), Leadership::shared(), true).await?;
    let second = journaled_on(store, Leadership::shared(), true).await;
    assert!(second.is_err(), "a second scheduler fenced the same store");
    Ok(())
}

/// Built as the server builds them, from config: a scheduler on Redis
/// leads only under the lease, and a second one on the same store is
/// refused, so two schedulers never act on one store at once.
#[nativelink_test]
async fn the_factory_leases_a_redis_scheduler_and_refuses_a_second() -> Result<(), Error> {
    let fake = FakeRedisBackend::new();
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    let stores = StoreManager::new();
    stores.add_store("scheduler", Store::new(store))?;
    let spec = SchedulerSpec::Simple(SimpleSpec {
        experimental_backend: Some(ExperimentalSimpleSchedulerBackend::Redis(
            ExperimentalRedisSchedulerBackend {
                redis_store: "scheduler".to_string(),
            },
        )),
        ..Default::default()
    });
    let (_, worker_scheduler, _) = scheduler_factory(&spec, &stores, None).await?;
    assert!(
        worker_scheduler
            .expect("a simple scheduler serves workers")
            .leadership()
            .is_some(),
        "the factory built a scheduler that leads without the lease"
    );
    assert!(
        scheduler_factory(&spec, &stores, None).await.is_err(),
        "a second scheduler was built on the same store"
    );
    Ok(())
}

/// A db that counts the queue listings made of it: a matching pass makes
/// one, and nothing else in these tests does.
#[derive(MetricsComponent)]
struct CountingDb<A: AwaitedActionDb> {
    inner: A,
    listings: Arc<AtomicUsize>,
}

impl<A: AwaitedActionDb> AwaitedActionDb for CountingDb<A> {
    type Subscriber = A::Subscriber;

    async fn get_awaited_action_by_id(
        &self,
        client_operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner
            .get_awaited_action_by_id(client_operation_id)
            .await
    }

    async fn get_all_awaited_actions(
        &self,
    ) -> Result<impl futures::Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.inner.get_all_awaited_actions().await
    }

    async fn get_by_operation_id(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner.get_by_operation_id(operation_id).await
    }

    async fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
    ) -> Result<impl futures::Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        if matches!(state, SortedAwaitedActionState::Queued) {
            self.listings.fetch_add(1, Ordering::AcqRel);
        }
        self.inner
            .get_range_of_actions(state, start, end, desc)
            .await
    }

    async fn update_awaited_action(&self, new_awaited_action: AwaitedAction) -> Result<(), Error> {
        self.inner.update_awaited_action(new_awaited_action).await
    }

    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
        no_event_action_timeout: Duration,
    ) -> Result<Self::Subscriber, Error> {
        self.inner
            .add_action(client_operation_id, action_info, no_event_action_timeout)
            .await
    }

    fn leader_lease(&self) -> Option<(Arc<Leadership>, Arc<dyn LeaderLease>)> {
        self.inner.leader_lease()
    }

    fn state_replay(&self) -> Option<Arc<dyn StateReplay>> {
        self.inner.state_replay()
    }
}

/// A leasing scheduler on its own store on `fake`, and the count of the
/// queue listings it makes.
async fn counting_scheduler(
    fake: &FakeRedisBackend<RedisSubscriptionManager>,
) -> Result<(Arc<SimpleScheduler>, Arc<AtomicUsize>), Error> {
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    let listings = Arc::new(AtomicUsize::new(0));
    let db = CountingDb {
        inner: journaled_on(store, Leadership::shared(), true).await?,
        listings: listings.clone(),
    };
    let spec = SimpleSpec {
        worker_timeout_s: WORKER_TIMEOUT.as_secs(),
        admin_address: format!("http://replica-{port}:9091"),
        ..Default::default()
    };
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &spec,
        db,
        || async move {},
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        None,
    );
    Ok((scheduler, listings))
}

/// A standby runs no matching pass: it lists no queue, so it judges
/// nothing unsatisfiable and holds no worker for anything. The leader's
/// pass, counted the same way, lists its queue.
#[nativelink_test]
async fn a_standby_runs_no_matching_pass() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let (leader, leader_listings) = counting_scheduler(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    drop(
        leader
            .add_action(OperationId::from("queued"), action())
            .await?,
    );
    let (standby, standby_listings) = counting_scheduler(&fake).await?;
    until_role(&standby, Role::Standby).await?;
    standby.do_try_match_for_test().await?;
    assert_eq!(
        standby_listings.load(Ordering::Acquire),
        0,
        "the standby listed a queue"
    );
    let before = leader_listings.load(Ordering::Acquire);
    leader.do_try_match_for_test().await?;
    assert!(
        leader_listings.load(Ordering::Acquire) > before,
        "the leader's pass listed no queue"
    );
    Ok(())
}

/// A leader shuts down with an action running on a worker that stops what
/// it runs when its stream ends: the action is requeued as the leader
/// leaves, not held by the next leader for a hold, and the next leader
/// finds it queued.
#[nativelink_test]
async fn a_shutdown_requeues_what_workers_that_keep_nothing_run() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let (leader, leader_workers) = leasing_pair(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    let (standby, _standby_workers) = leasing_pair(&fake).await?;
    until_role(&standby, Role::Standby).await?;

    let (worker, mut rx) = a_worker(1_000);
    leader_workers.add_worker(worker).await?;
    let _client = leader
        .add_action(OperationId::from("running"), action())
        .await?;
    leader.do_try_match_for_test().await?;
    let dispatched = on_the_mock_clock(
        async {
            while let Some(message) = rx.recv().await {
                if matches!(
                    message.update,
                    Some(update_for_worker::Update::StartAction(_))
                ) {
                    return true;
                }
            }
            false
        },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(dispatched, Some(true), "the action was never dispatched");

    leader_workers.shutdown(ShutdownGuard::default()).await;
    let mut roles = standby.leadership().watch_role();
    tokio::time::timeout(
        timing().renew * 2,
        roles.wait_for(|role| *role == Role::Leader),
    )
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the standby never took over"))?
    .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let found = standby
        .filter_operations(OperationFilter {
            client_operation_id: Some(OperationId::from("running")),
            ..Default::default()
        })
        .await?
        .next()
        .await
        .expect("the next leader knows the operation");
    assert_eq!(
        found.as_state().await?.0.stage,
        ActionStage::Queued,
        "the action waited for the next leader's hold"
    );
    Ok(())
}

/// A leasing scheduler with a ceiling on executing actions, on `fake`.
async fn ceilinged_pair(
    fake: &FakeRedisBackend<RedisSubscriptionManager>,
    ceiling_s: u64,
) -> Result<(Arc<SimpleScheduler>, Arc<dyn WorkerScheduler>), Error> {
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.set_subscription_manager(store.subscription_manager().await?);
    let db = journaled_on(store, Leadership::shared(), true).await?;
    let spec = SimpleSpec {
        worker_timeout_s: WORKER_TIMEOUT.as_secs(),
        max_action_executing_timeout_s: ceiling_s,
        ..Default::default()
    };
    Ok(SimpleScheduler::new_with_callback(
        &spec,
        db,
        || async move {},
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        None,
    ))
}

/// A new leader's timer wheel starts empty: before it judges anything, the
/// ceilings of the executing operations it replayed are armed again.
#[nativelink_test]
async fn a_new_leader_arms_the_ceilings_of_what_it_replayed() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let (leader, leader_workers) = ceilinged_pair(&fake, 600).await?;
    until_role(&leader, Role::Leader).await?;
    let (worker, mut rx) = a_worker(1_000);
    leader_workers.add_worker(worker).await?;
    let _client = leader
        .add_action(OperationId::from("running"), action())
        .await?;
    leader.do_try_match_for_test().await?;
    let started = on_the_mock_clock(
        async {
            while let Some(message) = rx.recv().await {
                if let Some(update_for_worker::Update::StartAction(start)) = message.update {
                    return Some(start.operation_id);
                }
            }
            None
        },
        Duration::from_secs(5),
    )
    .await
    .flatten()
    .expect("the action was dispatched");
    let ceiling = Due::Ceiling(OperationId::from(started.as_str()));
    assert!(leader.liveness_for_test().deadline(&ceiling).is_some());

    let (standby, _standby_workers) = ceilinged_pair(&fake, 600).await?;
    until_role(&standby, Role::Standby).await?;
    assert_eq!(standby.liveness_for_test().deadline(&ceiling), None);
    leader.leadership().stop();
    until_role(&standby, Role::Leader).await?;
    // Judged when the takeover hold ends, sooner than its ceiling from its
    // assignment: its worker may never come back.
    let deadline = standby
        .liveness_for_test()
        .deadline(&ceiling)
        .expect("the replayed operation is armed");
    let hold = LeaseTiming::for_worker_timeout(WORKER_TIMEOUT).hold;
    assert!(
        deadline < UNIX_EPOCH + Duration::from_secs(1_600),
        "{deadline:?}"
    );
    assert!(
        deadline <= UNIX_EPOCH + MockClock::time() + hold,
        "{deadline:?}"
    );
    Ok(())
}

/// A batch of due keys refused for the lease is not lost with the wheel the
/// step-down clears: when the same process takes the lease again, its
/// replay arms every operation's client lease and every executing one's
/// ceiling, as any new leader's does. Workers bring their own keys back when
/// they reconnect.
#[nativelink_test]
async fn a_leader_that_takes_the_lease_again_rearms_what_it_replayed() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let (leader, leader_workers) = ceilinged_pair(&fake, 600).await?;
    until_role(&leader, Role::Leader).await?;
    let (worker, mut rx) = a_worker(1_000);
    leader_workers.add_worker(worker).await?;
    let _running = leader
        .add_action(OperationId::from("running"), action())
        .await?;
    leader.do_try_match_for_test().await?;
    let started = on_the_mock_clock(
        async {
            while let Some(message) = rx.recv().await {
                if let Some(update_for_worker::Update::StartAction(start)) = message.update {
                    return Some(OperationId::from(start.operation_id.as_str()));
                }
            }
            None
        },
        Duration::from_secs(5),
    )
    .await
    .flatten()
    .expect("the action was dispatched");
    let _queued = leader
        .add_action(
            OperationId::from("queued"),
            make_base_action_info(UNIX_EPOCH, DigestInfo::new([2; 32], 1)),
        )
        .await?;
    let wheel = leader.liveness_for_test().clone();
    let replayed = [Due::Client(started.clone()), Due::Ceiling(started.clone())];
    assert!(replayed.iter().all(|key| wheel.deadline(key).is_some()));

    // Every key comes due while another holds the lease: the batch's
    // changes are refused and the leader steps down.
    fake.set_string("sl_", "pod-b/1 9 10.0.0.6:9090");
    MockClock::advance(Duration::from_mins(2));
    leader.fire_liveness_for_test().await;
    until_role(&leader, Role::Standby).await?;
    assert!(wheel.is_empty(), "a standby kept its wheel");

    fake.set_ttl("sl_", 0);
    until_role(&leader, Role::Leader).await?;
    for key in &replayed {
        assert!(wheel.deadline(key).is_some(), "{key:?} not armed again");
    }
    // Both client leases and the one ceiling.
    assert_eq!(wheel.len(), 3);
    Ok(())
}

/// The census is the last leader's after a failover: a shape whose workers
/// all left is waited for by the next leader, and one an operator removed
/// stays removed.
#[nativelink_test]
async fn the_census_survives_a_failover() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    let (leader, leader_workers) = leasing_pair(&fake).await?;
    until_role(&leader, Role::Leader).await?;
    let pool = |name: &str| {
        PlatformProperties::new(HashMap::from([(
            "pool".to_string(),
            PlatformPropertyValue::Exact(name.to_string()),
        )]))
    };
    for name in ["gpu", "arm"] {
        let (tx, _rx) = mpsc::channel(16);
        let worker_id = WorkerId(format!("{name}-0"));
        leader_workers
            .add_worker(Worker::new(worker_id.clone(), pool(name), tx, 1_000, 1))
            .await?;
        leader_workers.remove_worker(&worker_id).await?;
    }
    let census = leader_workers
        .census()
        .expect("a simple scheduler keeps a census");
    assert!(census.remove(&pool("arm")));
    // Answered once durable, so the census records before it are too.
    drop(
        leader
            .add_action(OperationId::from("after-the-census"), action())
            .await?,
    );

    let (standby, standby_workers) = leasing_pair(&fake).await?;
    until_role(&standby, Role::Standby).await?;
    leader.leadership().stop();
    until_role(&standby, Role::Leader).await?;
    assert_eq!(
        standby_workers
            .census()
            .expect("a simple scheduler keeps a census")
            .shapes(),
        vec![pool("gpu")]
    );
    Ok(())
}

/// A scheduler on Redis built as the server builds it, from config, on a
/// store of its own on `fake`, the worker timeout short so the lease
/// moves within a second.
async fn configured_scheduler(
    fake: &FakeRedisBackend<RedisSubscriptionManager>,
) -> Result<(Arc<dyn ClientStateManager>, Arc<Leadership>), Error> {
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("sub_channel".to_string()),
        ..Default::default()
    })
    .await?;
    let stores = StoreManager::new();
    stores.add_store("scheduler", Store::new(store))?;
    let spec = SchedulerSpec::Simple(SimpleSpec {
        worker_timeout_s: 2,
        experimental_backend: Some(ExperimentalSimpleSchedulerBackend::Redis(
            ExperimentalRedisSchedulerBackend {
                redis_store: "scheduler".to_string(),
            },
        )),
        ..Default::default()
    });
    let (client, worker_scheduler, _) = scheduler_factory(&spec, &stores, None).await?;
    let leadership = worker_scheduler
        .expect("a simple scheduler serves workers")
        .leadership()
        .expect("a scheduler on Redis leases");
    Ok((
        client.expect("a simple scheduler serves clients"),
        leadership,
    ))
}

/// Waits for `leadership` to lead: within a few renewals of the lease
/// coming free, on the real clock.
async fn until_leading(leadership: &Leadership) -> Result<(), Error> {
    tokio::time::timeout(
        Duration::from_secs(30),
        leadership
            .watch_role()
            .wait_for(|role| *role == Role::Leader),
    )
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "never led"))?
    .map(drop)
    .map_err(|err| make_err!(Code::Internal, "{err}"))
}

/// What one configured leader was asked to run, the next one, taking over
/// as the first steps down, finds under the client's id: the state is
/// journaled to the store and replayed before the new leader opens.
#[nativelink_test]
async fn a_configured_leader_hands_its_state_to_the_next() -> Result<(), Error> {
    let fake = FakeRedisBackend::new();
    let (first, first_leadership) = configured_scheduler(&fake).await?;
    until_leading(&first_leadership).await?;
    let (second, second_leadership) = configured_scheduler(&fake).await?;
    drop(
        first
            .add_action(OperationId::from("client-a"), action())
            .await?,
    );
    first_leadership.stop();
    until_leading(&second_leadership).await?;
    let found = second
        .filter_operations(OperationFilter {
            client_operation_id: Some(OperationId::from("client-a")),
            ..Default::default()
        })
        .await?
        .count()
        .await;
    assert_eq!(found, 1, "the next leader does not know the operation");
    Ok(())
}

/// A store that may evict keys, as the released chart's bundled Redis
/// does, is warned of and alerted; the scheduler leads on it all the same.
#[nativelink_test]
async fn an_evicting_store_is_warned_of_and_runs() -> Result<(), Error> {
    let fake = FakeRedisBackend::new();
    fake.set_eviction_policy("allkeys-lru");
    let (client, leadership) = configured_scheduler(&fake).await?;
    until_leading(&leadership).await?;
    drop(
        client
            .add_action(OperationId::from("client-a"), action())
            .await?,
    );
    assert!(logs_contain("may evict keys"));
    Ok(())
}
