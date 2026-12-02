// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

// The utils is used by multiple tests and some the code is dead on.
#![allow(dead_code)]

use core::future::Future;
use core::ops::Bound;
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_config::stores::{EvictionPolicy, RedisSpec};
use nativelink_error::{Code, Error};
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::events::OriginEvent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_redis_tester::FakeRedisBackend;
use nativelink_scheduler::awaited_action_db::{
    AwaitedAction, AwaitedActionDb, AwaitedActionSubscriber, SortedAwaitedAction,
    SortedAwaitedActionState,
};
use nativelink_scheduler::default_scheduler_factory::{
    memory_awaited_action_db_factory, retain_completed_for_s, worker_timeout_s,
};
use nativelink_scheduler::fleet_census::FleetCensus;
use nativelink_scheduler::journal::{Journal, JournalSink, JournalSleep};
use nativelink_scheduler::leader_lease::{LeaseTiming, StateReplay};
use nativelink_scheduler::liveness::LivenessWheel;
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager, StandardRedisManager};
use nativelink_util::action_messages::{
    ActionInfo, ActionState, ActionUniqueKey, ActionUniqueQualifier, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::instant_wrapper::{InstantWrapper, MockInstantWrapped};
use nativelink_util::leadership::Leadership;
use nativelink_util::operation_state_manager::ActionStateResult;
use nativelink_util::origin_event::OriginMetadata;
use nativelink_util::store_trait::SchedulerStore;
use redis::aio::ConnectionManager;
use tokio::sync::{Notify, Semaphore, mpsc, watch};

pub(crate) const INSTANCE_NAME: &str = "foobar_instance_name";

pub(crate) fn make_base_action_info(
    insert_timestamp: SystemTime,
    action_digest: DigestInfo,
) -> Arc<ActionInfo> {
    Arc::new(ActionInfo {
        command_digest: DigestInfo::new([0u8; 32], 0),
        input_root_digest: DigestInfo::new([0u8; 32], 0),
        timeout: Duration::MAX,
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: UNIX_EPOCH,
        insert_timestamp,
        unique_qualifier: ActionUniqueQualifier::Cacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    })
}

/// Exercise the same overlapping-build contract against both scheduler databases.
pub(crate) async fn verify_overlapping_invocations(
    scheduler: &SimpleScheduler,
) -> Result<(), Error> {
    use nativelink_scheduler::worker::Worker;
    use nativelink_util::action_messages::ActionStage;
    use nativelink_util::operation_state_manager::ClientStateManager;
    use nativelink_util::platform_properties::PlatformProperties;

    let digest = DigestInfo::new([51; 32], 123);
    let mut listeners = Vec::new();
    let mut receivers = Vec::new();
    let mut assignments = Vec::new();
    for (invocation, scope) in [
        ("build-one", Some("1".repeat(64))),
        ("build-two", Some("2".repeat(64))),
        ("unscoped", None),
    ] {
        let worker_id = WorkerId(format!("fresh-worker-{invocation}"));
        let (tx, mut rx) = mpsc::channel(64);
        // One in-flight action per worker, matching the single-use deployment.
        scheduler
            .add_worker(Worker::new(
                worker_id.clone(),
                PlatformProperties::default(),
                tx,
                10_000,
                1,
            ))
            .await?;
        assert!(matches!(
            rx.recv().await.unwrap().update,
            Some(update_for_worker::Update::ConnectionResult(_))
        ));
        let mut info = make_base_action_info(UNIX_EPOCH, digest);
        let ActionUniqueQualifier::Cacheable(key) = &mut Arc::make_mut(&mut info).unique_qualifier
        else {
            panic!("Expected cacheable action");
        };
        key.execution_scope = scope;
        let listener = scheduler
            .add_action(OperationId::from(invocation), info.clone())
            .await?;
        scheduler.do_try_match_for_test().await?;
        let update = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect(
                "Second invocation must receive a fresh worker while the first is still executing",
            )
            .expect("Worker must remain connected");
        let Some(update_for_worker::Update::StartAction(assignment)) = update.update else {
            panic!("Expected action assignment");
        };
        assert_eq!(assignment.worker_id, worker_id.to_string());
        assert_eq!(
            assignment.execute_request.as_ref().unwrap().action_digest,
            Some(digest.into())
        );
        assert_eq!(listener.as_state().await?.0.stage, ActionStage::Executing);
        // A reconnect within this invocation still follows the same execution.
        let reconnect = scheduler
            .add_action(OperationId::from(format!("{invocation}-reconnect")), info)
            .await?;
        assert_eq!(reconnect.as_state().await?.0.stage, ActionStage::Executing);
        assignments.push(assignment);
        listeners.push((listener, reconnect));
        receivers.push(rx);
    }
    assert_ne!(assignments[0].operation_id, assignments[1].operation_id);
    assert_ne!(assignments[0].worker_id, assignments[1].worker_id);
    assert_ne!(assignments[0].operation_id, assignments[2].operation_id);
    assert_ne!(assignments[1].operation_id, assignments[2].operation_id);
    for (listener, reconnect) in &listeners {
        assert_eq!(listener.as_state().await?.0.stage, ActionStage::Executing);
        assert_eq!(reconnect.as_state().await?.0.stage, ActionStage::Executing);
    }
    scheduler.do_try_match_for_test().await?;
    for rx in &mut receivers {
        assert_eq!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }
    Ok(())
}

pub(crate) struct TokioWatchActionStateResult {
    client_operation_id: OperationId,
    action_info: Arc<ActionInfo>,
    rx: watch::Receiver<Arc<ActionState>>,
}

impl TokioWatchActionStateResult {
    #[allow(dead_code, reason = "https://github.com/rust-lang/rust/issues/46379")]
    pub(crate) const fn new(
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
        rx: watch::Receiver<Arc<ActionState>>,
    ) -> Self {
        Self {
            client_operation_id,
            action_info,
            rx,
        }
    }
}

#[async_trait]
impl ActionStateResult for TokioWatchActionStateResult {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        let mut action_state = self.rx.borrow().clone();
        Arc::make_mut(&mut action_state).client_operation_id = self.client_operation_id.clone();
        Ok((action_state, None))
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        self.rx.changed().await.map_err(|err| {
            Error::from_std_err(Code::Internal, &err)
                .append("Channel closed in TokioWatchActionStateResult::changed")
        })?;
        let mut action_state = self.rx.borrow().clone();
        Arc::make_mut(&mut action_state).client_operation_id = self.client_operation_id.clone();
        Ok((action_state, None))
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        Ok((self.action_info.clone(), None))
    }
}

pub(crate) fn update_eq(
    expected: UpdateForWorker,
    actual: UpdateForWorker,
    ignore_id: bool,
) -> bool {
    let Some(expected_update) = expected.update else {
        return actual.update.is_none();
    };
    let Some(actual_update) = actual.update else {
        return false;
    };
    match actual_update {
        update_for_worker::Update::Disconnect(()) => {
            matches!(expected_update, update_for_worker::Update::Disconnect(()))
        }
        update_for_worker::Update::KeepAlive(()) => {
            matches!(expected_update, update_for_worker::Update::KeepAlive(()))
        }
        update_for_worker::Update::StartAction(actual_update) => match expected_update {
            update_for_worker::Update::StartAction(mut expected_update) => {
                if ignore_id {
                    expected_update
                        .operation_id
                        .clone_from(&actual_update.operation_id);
                }
                expected_update == actual_update
            }
            _ => false,
        },
        update_for_worker::Update::KillOperationRequest(actual_update) => match expected_update {
            update_for_worker::Update::KillOperationRequest(expected_update) => {
                expected_update == actual_update
            }
            _ => false,
        },
        update_for_worker::Update::ExecuteResultAccepted(actual_update) => match expected_update {
            update_for_worker::Update::ExecuteResultAccepted(expected_update) => {
                expected_update == actual_update
            }
            _ => false,
        },
        update_for_worker::Update::ConnectionResult(actual_update) => match expected_update {
            update_for_worker::Update::ConnectionResult(expected_update) => {
                expected_update == actual_update
            }
            _ => false,
        },
    }
}

/// The two ways a scheduler keeps its state. A scheduler case runs on both,
/// so the two cannot disagree without a test failing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    /// `MemoryAwaitedActionDb`.
    Memory,
    /// `MemoryAwaitedActionDb` journaled to the fake Redis, as on a
    /// scheduler configured with Redis; after every write, the journal
    /// replayed must hold it.
    Journaled,
}

impl Backend {
    pub(crate) const ALL: [Self; 2] = [Self::Memory, Self::Journaled];
}

type MockNow = fn() -> MockInstantWrapped;
type JournaledDb = MemoryAwaitedActionDb<MockInstantWrapped, MockNow>;

/// The lease value the journal's writes carry; set in the fake as the
/// lease's, so every write lands.
const JOURNAL_LEASE: &str = "test/1 1 10.0.0.5:9090";

/// A journaled memory db whose every write is checked against a replay of
/// the journal: what a successor would rebuild holds the write.
#[derive(MetricsComponent)]
pub(crate) struct ReplayChecked {
    inner: JournaledDb,
    /// Reads the journal as a successor would; it appends nothing.
    reader: Arc<Journal>,
}

impl ReplayChecked {
    /// Waits for the journal to replay `operation` at `version` or later.
    /// Within the reply bound the write is durable; one whose reply was lost
    /// lands when the journal sends it again after its retry delay, so this
    /// waits by time: a count of reads ends first on a fast machine.
    async fn check(&self, operation: &OperationId, version: i64) {
        // Real time, and a yield rather than a sleep: other tasks keep the
        // interleaving they have with an immediate write.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let replayed = self.reader.read().await.expect("the journal reads");
            let seen = replayed.version_of(operation);
            if seen.is_some_and(|seen| seen >= version) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the journal replays {operation} at {seen:?}, not version {version} as written"
            );
            tokio::task::yield_now().await;
        }
    }
}

fn version_of(action: &AwaitedAction) -> i64 {
    serde_json::to_value(action).expect("an action encodes")["version"]
        .as_i64()
        .expect("an action has a version")
}

impl AwaitedActionDb for ReplayChecked {
    fn set_client_leases(&self, liveness: Arc<LivenessWheel>, client_timeout: Duration) {
        self.inner.set_client_leases(liveness, client_timeout);
    }

    fn set_census(&self, census: Arc<FleetCensus>) {
        self.inner.set_census(census);
    }

    fn state_replay(&self) -> Option<Arc<dyn StateReplay>> {
        self.inner.state_replay()
    }

    type Subscriber = <JournaledDb as AwaitedActionDb>::Subscriber;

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
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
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
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.inner
            .get_range_of_actions(state, start, end, desc)
            .await
    }

    async fn update_awaited_action(&self, new_awaited_action: AwaitedAction) -> Result<(), Error> {
        let operation = new_awaited_action.operation_id().clone();
        let version = version_of(&new_awaited_action) + 1;
        self.inner.update_awaited_action(new_awaited_action).await?;
        self.check(&operation, version).await;
        Ok(())
    }

    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
        no_event_action_timeout: Duration,
    ) -> Result<Self::Subscriber, Error> {
        let subscriber = self
            .inner
            .add_action(client_operation_id, action_info, no_event_action_timeout)
            .await?;
        let action = subscriber.borrow().await?;
        self.check(action.operation_id(), version_of(&action)).await;
        Ok(subscriber)
    }
}

/// A memory db for `spec` journaled to a fake Redis of its own, its state
/// replayed from the (empty) journal as a new leader's is.
pub(crate) async fn journaled_db(
    spec: &SimpleSpec,
    task_change_notify: &Arc<Notify>,
    operation_ids: OperationIdFn,
) -> Result<(ReplayChecked, FakeRedisBackend<RedisSubscriptionManager>), Error> {
    let (store, fake_redis) = fake_redis_store().await?;
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    fake_redis.set_string("sl_", JOURNAL_LEASE);
    assert!(leadership.extend(
        &Arc::from(JOURNAL_LEASE),
        leadership.gate(),
        tokio::time::Instant::now() + Duration::from_hours(10 * 365 * 24)
    ));
    let timing = LeaseTiming::for_worker_timeout(Duration::from_secs(worker_timeout_s(
        spec.worker_timeout_s,
    )));
    let sleep: JournalSleep =
        Arc::new(|duration| Box::pin(MockInstantWrapped::default().sleep(duration)));
    let journal = Journal::new(store.clone(), Some(leadership), timing, sleep.clone());
    let now: MockNow = MockInstantWrapped::default;
    let inner = MemoryAwaitedActionDb::new_with_journal(
        &EvictionPolicy {
            max_seconds: retain_completed_for_s(spec.retain_completed_for_s),
            ..Default::default()
        },
        task_change_notify.clone(),
        now,
        operation_ids,
        Some(journal),
    );
    inner.take_over().await?;
    Ok((
        ReplayChecked {
            inner,
            reader: Journal::new(store, None, timing, sleep),
        },
        fake_redis,
    ))
}

/// A scheduler on one backend, with what keeps that backend alive.
pub(crate) struct BackendScheduler {
    pub(crate) backend: Backend,
    pub(crate) scheduler: Arc<SimpleScheduler>,
    pub(crate) worker_scheduler: Arc<dyn WorkerScheduler>,
    pub(crate) task_change_notify: Arc<Notify>,
    /// The fake Redis server for `Backend::Journaled`, kept so the test can
    /// reach it (fault policies, inspection) and so it outlives the store.
    pub(crate) fake_redis: Option<FakeRedisBackend<RedisSubscriptionManager>>,
}

/// Builds a `SimpleScheduler` from `spec` on `backend`, with the mock clock
/// (`MockInstantWrapped`) as its time source on both, so one test body drives
/// either backend the same way. `retain_completed_for_s` and
/// `client_action_timeout_s` come from the spec, as the factory takes them.
pub(crate) async fn scheduler_on(
    backend: Backend,
    spec: &SimpleSpec,
) -> Result<BackendScheduler, Error> {
    scheduler_with_events_on(backend, spec, None).await
}

/// `scheduler_on`, publishing the scheduler's origin events to
/// `origin_event_tx`.
pub(crate) async fn scheduler_with_events_on(
    backend: Backend,
    spec: &SimpleSpec,
    origin_event_tx: Option<mpsc::Sender<OriginEvent>>,
) -> Result<BackendScheduler, Error> {
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, worker_scheduler, fake_redis) = match backend {
        Backend::Memory => {
            let db = memory_awaited_action_db_factory(
                spec.retain_completed_for_s,
                &task_change_notify,
                MockInstantWrapped::default,
            );
            let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
                spec,
                db,
                || async move {},
                task_change_notify.clone(),
                MockInstantWrapped::default,
                origin_event_tx,
            );
            (scheduler, worker_scheduler, None)
        }
        Backend::Journaled => {
            let (db, fake_redis) =
                journaled_db(spec, &task_change_notify, OperationIdFn::default()).await?;
            let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
                spec,
                db,
                || async move {},
                task_change_notify.clone(),
                MockInstantWrapped::default,
                origin_event_tx,
            );
            (scheduler, worker_scheduler, Some(fake_redis))
        }
    };
    Ok(BackendScheduler {
        backend,
        scheduler,
        worker_scheduler,
        task_change_notify,
        fake_redis,
    })
}

/// A Redis store on a fake Redis of its own, whose keys expire on the test's
/// clock, as records do on the memory backend.
pub(crate) async fn fake_redis_store() -> Result<
    (
        Arc<RedisStore<ConnectionManager, StandardRedisManager<ConnectionManager>>>,
        FakeRedisBackend<RedisSubscriptionManager>,
    ),
    Error,
> {
    let fake_redis: FakeRedisBackend<RedisSubscriptionManager> = FakeRedisBackend::new();
    fake_redis.set_clock(MockClock::time);
    let port = fake_redis.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("scheduler_utils_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake_redis.set_subscription_manager(store.subscription_manager().await?);
    Ok((store, fake_redis))
}

/// Wraps a real `AwaitedActionDb` and makes the matching pass read the
/// queue one action per permit on `gate`, so a test can do things between
/// two actions of the same pass. Only queued-range reads are gated.
#[derive(MetricsComponent)]
pub(crate) struct GatedQueueDb<A: AwaitedActionDb> {
    pub(crate) inner: A,
    pub(crate) gate: Arc<Semaphore>,
    /// When set, a queued listing also waits for one permit here before it
    /// reads the queue at all, so a test can queue several actions and be
    /// sure one pass lists them all.
    pub(crate) listing_gate: Option<Arc<Semaphore>>,
}

impl<A: AwaitedActionDb> AwaitedActionDb for GatedQueueDb<A> {
    fn set_client_leases(&self, liveness: Arc<LivenessWheel>, client_timeout: Duration) {
        self.inner.set_client_leases(liveness, client_timeout);
    }

    fn set_census(&self, census: Arc<FleetCensus>) {
        self.inner.set_census(census);
    }

    fn state_replay(&self) -> Option<Arc<dyn StateReplay>> {
        self.inner.state_replay()
    }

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
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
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
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        if let (Some(listing_gate), SortedAwaitedActionState::Queued) = (&self.listing_gate, state)
        {
            listing_gate.acquire().await.expect("gate closed").forget();
        }
        let items = self
            .inner
            .get_range_of_actions(state, start, end, desc)
            .await?
            .collect::<Vec<_>>()
            .await;
        let gate = matches!(state, SortedAwaitedActionState::Queued).then(|| self.gate.clone());
        Ok(futures::stream::iter(items).then(move |item| {
            let gate = gate.clone();
            async move {
                if let Some(gate) = gate {
                    gate.acquire_owned().await.expect("gate closed").forget();
                }
                item
            }
        }))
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
}

/// `scheduler_on` with the backend behind a `GatedQueueDb`, and operation
/// ids from `operation_ids` so a test knows the order of equal sort keys.
pub(crate) async fn gated_scheduler_on(
    backend: Backend,
    spec: &SimpleSpec,
    gate: Arc<Semaphore>,
    listing_gate: Option<Arc<Semaphore>>,
    operation_ids: impl Fn() -> OperationId + Send + Sync + Unpin + 'static,
) -> Result<BackendScheduler, Error> {
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, worker_scheduler, fake_redis) = match backend {
        Backend::Memory => {
            let inner = MemoryAwaitedActionDb::new_with_operation_id_fn(
                &EvictionPolicy {
                    max_seconds: retain_completed_for_s(spec.retain_completed_for_s),
                    ..Default::default()
                },
                task_change_notify.clone(),
                MockInstantWrapped::default,
                OperationIdFn::new(operation_ids),
            );
            let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
                spec,
                GatedQueueDb {
                    inner,
                    gate,
                    listing_gate,
                },
                || async move {},
                task_change_notify.clone(),
                MockInstantWrapped::default,
                None,
            );
            (scheduler, worker_scheduler, None)
        }
        Backend::Journaled => {
            let (inner, fake_redis) =
                journaled_db(spec, &task_change_notify, OperationIdFn::new(operation_ids)).await?;
            let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
                spec,
                GatedQueueDb {
                    inner,
                    gate,
                    listing_gate,
                },
                || async move {},
                task_change_notify.clone(),
                MockInstantWrapped::default,
                None,
            );
            (scheduler, worker_scheduler, Some(fake_redis))
        }
    };
    Ok(BackendScheduler {
        backend,
        scheduler,
        worker_scheduler,
        task_change_notify,
        fake_redis,
    })
}

/// A write to an `AwaitedActionDb`, named by the stage it moves the record
/// to: an assignment makes it executing, a requeue queued, a result finished.
/// Any write of a queued record counts as a requeue, a client keepalive
/// written to the record included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Write {
    Queued,
    Executing,
    Finished,
}

impl Write {
    fn of(action: &AwaitedAction) -> Self {
        use nativelink_util::action_messages::ActionStage;
        match action.state().stage {
            ActionStage::Executing => Self::Executing,
            ActionStage::Completed(_) | ActionStage::CompletedFromCache(_) => Self::Finished,
            _ => Self::Queued,
        }
    }
}

/// What a test asks of a `ScriptedDb`, and what that db has been asked to
/// write. Faults are by count and code, so a case can stand either side of
/// a retry budget.
#[derive(Default)]
pub(crate) struct DbScript {
    write_faults: parking_lot::Mutex<Vec<(Write, Error)>>,
    landed_write_faults: parking_lot::Mutex<Vec<(Write, Error)>>,
    rival_writes: parking_lot::Mutex<Vec<(Write, WorkerId, Error)>>,
    reads_after: parking_lot::Mutex<Vec<(Write, Vec<Error>)>>,
    read_faults: parking_lot::Mutex<Vec<Error>>,
    queued_listing_faults: parking_lot::Mutex<Vec<Error>>,
    park: parking_lot::Mutex<Option<(Write, Arc<Semaphore>)>>,
    parked: Notify,
    writes: parking_lot::Mutex<Vec<AwaitedAction>>,
}

impl DbScript {
    /// Refuses the next writes of this kind, one for each error, in order.
    pub(crate) fn fail_writes(&self, write: Write, errors: impl IntoIterator<Item = Error>) {
        self.write_faults
            .lock()
            .extend(errors.into_iter().map(|err| (write, err)));
    }

    /// Reports the next writes of this kind as failed once the backend has
    /// taken them, one for each error, in order: a reply lost after the
    /// write landed.
    pub(crate) fn fail_writes_after_landing(
        &self,
        write: Write,
        errors: impl IntoIterator<Item = Error>,
    ) {
        self.landed_write_faults
            .lock()
            .extend(errors.into_iter().map(|err| (write, err)));
    }

    /// The next write of this kind does not land. Another writer's does
    /// instead, as another scheduler's assignment would: stamped a second
    /// later and naming `worker`. The caller gets `err`.
    pub(crate) fn lose_next_write_to(&self, write: Write, worker: WorkerId, err: Error) {
        self.rival_writes.lock().push((write, worker, err));
    }

    /// Once the next write of this kind is asked for, landed or not,
    /// refuses the reads of a record that follow it, one for each error.
    pub(crate) fn fail_reads_after(&self, write: Write, errors: impl IntoIterator<Item = Error>) {
        self.reads_after
            .lock()
            .push((write, errors.into_iter().collect()));
    }

    /// Refuses the next reads of a record by operation id, one for each
    /// error, in order.
    pub(crate) fn fail_record_reads(&self, errors: impl IntoIterator<Item = Error>) {
        self.read_faults.lock().extend(errors);
    }

    /// Refuses the next reads of the queue, one for each error, in order.
    pub(crate) fn fail_queued_listings(&self, errors: impl IntoIterator<Item = Error>) {
        self.queued_listing_faults.lock().extend(errors);
    }

    /// Holds the next write of this kind, once the backend has taken it,
    /// until the returned gate is given a permit. `parked` resolves when it
    /// is held.
    pub(crate) fn park_next(&self, write: Write) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.park.lock() = Some((write, gate.clone()));
        gate
    }

    pub(crate) async fn parked(&self) {
        self.parked.notified().await;
    }

    /// Every write asked of the db so far, refused ones included.
    pub(crate) fn writes(&self, write: Write) -> Vec<AwaitedAction> {
        self.writes
            .lock()
            .iter()
            .filter(|action| Write::of(action) == write)
            .cloned()
            .collect()
    }
}

/// A real `AwaitedActionDb` that fails, holds and records calls as its
/// `DbScript` says. A refused write never reaches the backend; a write
/// failed after landing reaches it and is then reported as failed.
#[derive(MetricsComponent)]
pub(crate) struct ScriptedDb<A: AwaitedActionDb> {
    inner: A,
    script: Arc<DbScript>,
}

impl<A: AwaitedActionDb> AwaitedActionDb for ScriptedDb<A> {
    fn set_client_leases(&self, liveness: Arc<LivenessWheel>, client_timeout: Duration) {
        self.inner.set_client_leases(liveness, client_timeout);
    }

    fn set_census(&self, census: Arc<FleetCensus>) {
        self.inner.set_census(census);
    }

    fn state_replay(&self) -> Option<Arc<dyn StateReplay>> {
        self.inner.state_replay()
    }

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
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        self.inner.get_all_awaited_actions().await
    }

    async fn get_by_operation_id(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        {
            let mut faults = self.script.read_faults.lock();
            if !faults.is_empty() {
                return Err(faults.remove(0));
            }
        }
        self.inner.get_by_operation_id(operation_id).await
    }

    async fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        if matches!(state, SortedAwaitedActionState::Queued) {
            let mut faults = self.script.queued_listing_faults.lock();
            if !faults.is_empty() {
                return Err(faults.remove(0));
            }
        }
        self.inner
            .get_range_of_actions(state, start, end, desc)
            .await
    }

    async fn update_awaited_action(&self, new_awaited_action: AwaitedAction) -> Result<(), Error> {
        let write = Write::of(&new_awaited_action);
        self.script.writes.lock().push(new_awaited_action.clone());
        let reads = {
            let mut armed = self.script.reads_after.lock();
            armed
                .iter()
                .position(|(after, _)| *after == write)
                .map(|at| armed.remove(at).1)
        };
        if let Some(reads) = reads {
            self.script.read_faults.lock().extend(reads);
        }
        let fault = {
            let mut faults = self.script.write_faults.lock();
            faults
                .iter()
                .position(|(faulted, _)| *faulted == write)
                .map(|at| faults.remove(at).1)
        };
        if let Some(err) = fault {
            return Err(err);
        }
        let rival = {
            let mut rivals = self.script.rival_writes.lock();
            rivals
                .iter()
                .position(|(rivalled, _, _)| *rivalled == write)
                .map(|at| rivals.remove(at))
        };
        if let Some((_, worker, err)) = rival {
            let stamp =
                new_awaited_action.state().last_transition_timestamp + Duration::from_secs(1);
            let mut theirs = new_awaited_action;
            theirs.set_worker_id(Some(worker), stamp);
            theirs.worker_set_state(
                Arc::new(ActionState {
                    last_transition_timestamp: stamp,
                    ..theirs.state().as_ref().clone()
                }),
                stamp,
            );
            self.inner.update_awaited_action(theirs).await?;
            return Err(err);
        }
        self.inner.update_awaited_action(new_awaited_action).await?;
        // Taken once the backend has the write, so a write the backend
        // refuses leaves the hold for the next one.
        let gate = {
            let mut park = self.script.park.lock();
            if matches!(&*park, Some((parked, _)) if *parked == write) {
                park.take().map(|(_, gate)| gate)
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            self.script.parked.notify_one();
            gate.acquire().await.expect("gate closed").forget();
        }
        let landed_fault = {
            let mut faults = self.script.landed_write_faults.lock();
            faults
                .iter()
                .position(|(faulted, _)| *faulted == write)
                .map(|at| faults.remove(at).1)
        };
        landed_fault.map_or(Ok(()), Err)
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
}

/// `scheduler_on` with the backend behind a `ScriptedDb` that follows
/// `script`.
pub(crate) async fn scripted_scheduler_on(
    backend: Backend,
    spec: &SimpleSpec,
    script: Arc<DbScript>,
) -> Result<BackendScheduler, Error> {
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, worker_scheduler, fake_redis) = match backend {
        Backend::Memory => {
            let inner = memory_awaited_action_db_factory(
                spec.retain_completed_for_s,
                &task_change_notify,
                MockInstantWrapped::default,
            );
            let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
                spec,
                ScriptedDb { inner, script },
                || async move {},
                task_change_notify.clone(),
                MockInstantWrapped::default,
                None,
            );
            (scheduler, worker_scheduler, None)
        }
        Backend::Journaled => {
            let (inner, fake_redis) =
                journaled_db(spec, &task_change_notify, OperationIdFn::default()).await?;
            let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
                spec,
                ScriptedDb { inner, script },
                || async move {},
                task_change_notify.clone(),
                MockInstantWrapped::default,
                None,
            );
            (scheduler, worker_scheduler, Some(fake_redis))
        }
    };
    Ok(BackendScheduler {
        backend,
        scheduler,
        worker_scheduler,
        task_change_notify,
        fake_redis,
    })
}

/// Drives `future` while the mock clock moves forward in 100 ms steps, for
/// at most `mock_limit` of mock time; `None` if it has not finished by then.
/// Each step also gives it up to 10 ms of real time, for the work the mock
/// clock does not move, such as a round trip to the fake Redis: one yield a
/// step would run a minute of mock time in about a millisecond, and a slow
/// machine could run out of steps before the reply came.
pub(crate) async fn on_the_mock_clock<F: Future>(
    future: F,
    mock_limit: Duration,
) -> Option<F::Output> {
    const STEP: Duration = Duration::from_millis(100);
    const REAL_TIME_A_STEP: Duration = Duration::from_millis(10);
    tokio::pin!(future);
    let mut waited = Duration::ZERO;
    loop {
        if let Ok(output) = tokio::time::timeout(REAL_TIME_A_STEP, &mut future).await {
            return Some(output);
        }
        if waited >= mock_limit {
            return None;
        }
        MockClock::advance(STEP);
        waited += STEP;
    }
}
