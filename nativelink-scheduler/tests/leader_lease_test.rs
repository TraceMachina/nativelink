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

use core::time::Duration;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{
    ExperimentalRedisSchedulerBackend, ExperimentalSimpleSchedulerBackend, SchedulerSpec,
    SimpleSpec,
};
use nativelink_config::stores::{RedisMode, RedisSpec};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_redis_tester::{
    FakeRedisBackend, add_to_response, fake_redis_sentinel_stream, make_fake_redis_with_responses,
};
use nativelink_scheduler::awaited_action_db::AwaitedActionDb;
use nativelink_scheduler::default_scheduler_factory::scheduler_factory;
use nativelink_scheduler::leader_lease::{LeaderDuties, LeaderLease, LeaseTiming, run_lease};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::store_awaited_action_db::StoreAwaitedActionDb;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_registry::{WorkerLiveness, WorkerRegistry};
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager, StandardRedisManager};
use nativelink_store::store_manager::StoreManager;
use nativelink_util::action_messages::{ActionInfo, ActionStage, OperationId, WorkerId};
use nativelink_util::background_spawn;
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::leadership::{Leadership, Role, is_not_leader};
use nativelink_util::operation_state_manager::{ClientStateManager, OperationFilter};
use nativelink_util::platform_properties::PlatformProperties;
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
}

#[async_trait]
impl LeaderDuties for Duties {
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
    let leadership = Leadership::shared();
    let duties: Arc<dyn LeaderDuties> = Arc::new(Duties {
        leadership: leadership.clone(),
        log: log.clone(),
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

// The lease as a store-backed awaited action db hands it out.

async fn db_on_fake_redis(
    leads: bool,
) -> Result<
    (
        impl AwaitedActionDb,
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
    let db = StoreAwaitedActionDb::new(
        store,
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationId::default,
        60,
        60,
        false,
    )
    .await?;
    Ok((if leads { db.with_leader_lease()? } else { db }, fake))
}

fn action() -> Arc<ActionInfo> {
    make_base_action_info(UNIX_EPOCH, DigestInfo::new([1; 32], 1))
}

/// A db built to lead under the lease fences its writes with the
/// scheduler's leadership: none is sent before the lease is taken, they
/// land while it is held, and once another holds it the next is refused
/// and closes the gate.
#[nativelink_test]
async fn a_leasing_db_writes_only_under_the_lease_it_hands_out() -> Result<(), Error> {
    let (db, fake) = db_on_fake_redis(true).await?;
    let (leadership, lease) = db.leader_lease().expect("a leasing db hands out its lease");
    let refused = db
        .add_action(
            OperationId::from("before"),
            action(),
            Duration::from_secs(60),
        )
        .await
        .err()
        .expect("a write before the lease is taken");
    assert!(is_not_leader(&refused), "{refused:?}");

    let timing = timing();
    let answer = lease
        .acquire("pod-a/1", timing.ttl, "10.0.0.5:9090", timing.renew)
        .await?;
    assert!(answer.ours);
    assert!(leadership.extend(
        &Arc::from(answer.value.as_str()),
        leadership.gate(),
        Instant::now() + timing.gate
    ));
    db.add_action(OperationId::from("held"), action(), Duration::from_secs(60))
        .await?;

    fake.set_string("sl_", "pod-b/1 9 10.0.0.6:9090");
    let refused = db
        .add_action(
            OperationId::from("after"),
            action(),
            Duration::from_secs(60),
        )
        .await
        .err()
        .expect("a write under another's lease");
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(leadership.token(), None, "the refusal left the gate open");
    Ok(())
}

/// Built without the lease, the db hands out none and fences nothing.
#[nativelink_test]
async fn a_db_built_without_the_lease_hands_out_none() -> Result<(), Error> {
    let (db, _fake) = db_on_fake_redis(false).await?;
    assert!(db.leader_lease().is_none());
    db.add_action(
        OperationId::from("plain"),
        action(),
        Duration::from_secs(60),
    )
    .await?;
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
    let db = StoreAwaitedActionDb::new(
        store,
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationId::default,
        60,
        60,
        false,
    )
    .await?
    .with_leader_lease()?;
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
/// workers away from then on.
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
    // The standby's next poll, a renewal away on tokio's clock, finds the
    // lease free.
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
    let db = |store| {
        StoreAwaitedActionDb::new(
            store,
            Arc::new(Notify::new()),
            MockInstantWrapped::default,
            OperationId::default,
            60,
            60,
            false,
        )
    };
    let _first = db(store.clone()).await?.with_leader_lease()?;
    let second = db(store).await?.with_leader_lease();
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

/// A standby runs no matching pass: it reads nothing of the queue the
/// leader filled, so it judges nothing unsatisfiable and holds no worker
/// for it. With one leader, that leader's own passes see the whole fleet.
#[nativelink_test]
async fn a_standby_runs_no_matching_pass() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = FakeRedisBackend::new();
    fake.set_clock(MockClock::time);
    {
        let leader = leasing_scheduler(&fake).await?;
        until_role(&leader, Role::Leader).await?;
        drop(
            leader
                .add_action(OperationId::from("queued"), action())
                .await?,
        );
    }
    // The lease the dropped leader held lasts until it expires.
    let standby = leasing_scheduler(&fake).await?;
    until_role(&standby, Role::Standby).await?;
    fake.reset_command_counts();
    standby.do_try_match_for_test().await?;
    let queue_reads: u64 = fake
        .command_counts()
        .iter()
        .filter(|(command, _)| command.starts_with("FT."))
        .map(|(_, count)| count)
        .sum();
    assert_eq!(queue_reads, 0, "{:?}", fake.command_counts());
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
