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

//! A result the store refused is held for the executing sweep to write. It
//! is the outcome of one attempt, on the worker that sent it: asked about
//! another worker, or once the operation has been dispatched again, the
//! worker scheduler does not offer it.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use nativelink_config::schedulers::WorkerAllocationStrategy;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::UpdateForWorker;
use nativelink_scheduler::api_worker_scheduler::ApiWorkerScheduler;
use nativelink_scheduler::match_outcome::MatchOutcome;
use nativelink_scheduler::platform_property_manager::PlatformPropertyManager;
use nativelink_scheduler::simple_scheduler_state_manager::OnWorker;
use nativelink_scheduler::worker::{ActionInfoWithProps, Worker};
use nativelink_scheduler::worker_registry::WorkerRegistry;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{UpdateOperationType, WorkerStateManager};
use nativelink_util::origin_event::OriginMetadata;
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::{Notify, Semaphore, mpsc};
use utils::scheduler_utils::make_base_action_info;

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW: u64 = 10_000;

#[derive(MetricsComponent)]
struct GatedStateManager {
    started: Semaphore,
    release: Semaphore,
}

#[async_trait]
impl WorkerStateManager for GatedStateManager {
    async fn update_operation(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
        _update: UpdateOperationType,
    ) -> Result<(), Error> {
        self.started.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        Ok(())
    }

    async fn is_executing_on_worker(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        Ok(true)
    }
}

fn gated_state_manager() -> Arc<GatedStateManager> {
    Arc::new(GatedStateManager {
        started: Semaphore::new(0),
        release: Semaphore::new(0),
    })
}

fn completed() -> UpdateOperationType {
    UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(ActionResult::default()))
}

#[nativelink_test]
async fn completion_writes_overlap_and_leave_the_worker_pool_unlocked() -> Result<(), Error> {
    let manager = gated_state_manager();
    let mut f = fixture_with_state_manager(manager.clone()).await?;
    f.dispatch_to(&f.first).await?;
    let first_operation = f.operation_id.clone();
    f.operation_id = OperationId::default();
    f.dispatch_to(&f.second).await?;
    let first = f
        .scheduler
        .update_action(&f.first, &first_operation, completed());
    let second = f
        .scheduler
        .update_action(&f.second, &f.operation_id, completed());
    let inspect = async {
        // Both writes must reach the store before either can finish.
        manager.started.acquire_many(2).await.unwrap().forget();
        assert!(matches!(
            f.on_worker(&f.second).await,
            Some(OnWorker::ResultHeld(_))
        ));
        assert!(matches!(
            f.scheduler
                .find_worker_for_action(
                    &PlatformProperties::default(),
                    false,
                    SystemTime::UNIX_EPOCH,
                    None,
                )
                .await,
            MatchOutcome::Matched(_)
        ));
        // Removing the worker while its result is being written must not
        // requeue the completed action or wait for another store operation.
        f.scheduler.remove_worker(&f.first).await?;
        manager.release.add_permits(2);
        Ok::<(), Error>(())
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        futures::try_join!(first, second, inspect)
    })
    .await??;
    assert!(matches!(
        f.on_worker(&f.second).await,
        Some(OnWorker::NotRunning)
    ));
    Ok(())
}

#[nativelink_test]
async fn cancelling_a_completion_write_keeps_its_result_for_the_sweep() -> Result<(), Error> {
    let manager = gated_state_manager();
    let f = fixture_with_state_manager(manager.clone()).await?;
    f.dispatch_to(&f.first).await?;
    let mut completion = Box::pin(f.scheduler.update_action(
        &f.first,
        &f.operation_id,
        completed(),
    ));
    assert!(futures::poll!(&mut completion).is_pending());
    manager.started.try_acquire().unwrap().forget();
    drop(completion);
    assert!(matches!(
        f.on_worker(&f.first).await,
        Some(OnWorker::ResultHeld(_))
    ));
    f.scheduler
        .settle_held_result(&f.first, &f.operation_id, true)
        .await;
    assert!(matches!(
        f.on_worker(&f.first).await,
        Some(OnWorker::NotRunning)
    ));
    Ok(())
}

/// Refuses every result while `refusing` is set, as a store at its memory
/// ceiling does.
#[derive(Default, MetricsComponent)]
struct RefusingStateManager {
    refusing: AtomicBool,
}

#[async_trait]
impl WorkerStateManager for RefusingStateManager {
    async fn update_operation(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
        update: UpdateOperationType,
    ) -> Result<(), Error> {
        let is_result = matches!(
            update,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(_))
        );
        if is_result && self.refusing.load(Ordering::Acquire) {
            return Err(make_err!(Code::Unavailable, "The store refused the write"));
        }
        Ok(())
    }

    async fn is_executing_on_worker(
        &self,
        _operation_id: &OperationId,
        _worker_id: &WorkerId,
    ) -> Result<bool, Error> {
        Ok(true)
    }
}

struct Fixture {
    scheduler: Arc<ApiWorkerScheduler>,
    first: WorkerId,
    second: WorkerId,
    operation_id: OperationId,
    /// The workers' ends of their command streams; dropping one disconnects
    /// its worker.
    _streams: Vec<mpsc::Receiver<UpdateForWorker>>,
}

impl Fixture {
    async fn dispatch_to(&self, worker_id: &WorkerId) -> Result<(), Error> {
        self.scheduler
            .worker_notify_run_action(
                worker_id.clone(),
                self.operation_id.clone(),
                ActionInfoWithProps {
                    inner: make_base_action_info(
                        SystemTime::UNIX_EPOCH,
                        DigestInfo::new([1u8; 32], 1),
                    ),
                    platform_properties: PlatformProperties::default(),
                    origin_metadata: OriginMetadata::default(),
                    scheduler_start_execute_event_id: None,
                },
                NOW,
            )
            .await
    }

    async fn on_worker(&self, worker_id: &WorkerId) -> Option<OnWorker> {
        self.scheduler
            .running_on_worker(worker_id, &self.operation_id)
            .await
    }
}

/// Two connected workers; the first ran the operation and the store refused
/// its result.
async fn fixture_with_state_manager(
    state_manager: Arc<dyn WorkerStateManager>,
) -> Result<Fixture, Error> {
    let scheduler = ApiWorkerScheduler::new(
        state_manager,
        Arc::new(PlatformPropertyManager::new(HashMap::new())),
        WorkerAllocationStrategy::default(),
        None,
        None,
        None,
        None, // worker_outcome_tripwire
        Arc::new(Notify::new()),
        10,
        60,
        0,
        Arc::new(WorkerRegistry::new()),
        None,
        None,
        false,
        Duration::from_secs(15),
        "scheduler".to_string(),
    );
    let first = WorkerId::from(String::from("first"));
    let second = WorkerId::from(String::from("second"));
    let mut streams = Vec::new();
    for worker_id in [&first, &second] {
        let (tx, rx) = mpsc::channel(8);
        scheduler
            .add_worker(Worker::new(
                worker_id.clone(),
                PlatformProperties::default(),
                tx,
                NOW,
                0,
            ))
            .await?;
        streams.push(rx);
    }
    let fixture = Fixture {
        scheduler,
        first,
        second,
        operation_id: OperationId::default(),
        _streams: streams,
    };
    Ok(fixture)
}

async fn first_workers_result_refused() -> Result<Fixture, Error> {
    let state_manager = Arc::new(RefusingStateManager::default());
    let fixture = fixture_with_state_manager(state_manager.clone()).await?;
    fixture.dispatch_to(&fixture.first).await?;
    state_manager.refusing.store(true, Ordering::Release);
    let refused = fixture
        .scheduler
        .update_action(
            &fixture.first,
            &fixture.operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                ActionResult::default(),
            )),
        )
        .await;
    assert!(refused.is_err(), "the store should refuse the result");
    Ok(fixture)
}

#[nativelink_test]
async fn refused_result_is_held_for_the_worker_that_sent_it() -> Result<(), Error> {
    let f = first_workers_result_refused().await?;

    let on_first = f.on_worker(&f.first).await;
    assert!(
        matches!(on_first, Some(OnWorker::ResultHeld(_))),
        "the sweep should be handed the first worker's result, got {on_first:?}"
    );
    Ok(())
}

/// The record was requeued and is now another worker's: that attempt is not
/// completed with the first worker's result.
#[nativelink_test]
async fn held_result_is_not_offered_for_another_workers_attempt() -> Result<(), Error> {
    let f = first_workers_result_refused().await?;

    // A worker of this scheduler that is not running it.
    let on_second = f.on_worker(&f.second).await;
    assert!(
        matches!(on_second, Some(OnWorker::NotRunning)),
        "the first worker's result is not the second's, got {on_second:?}"
    );
    // A worker of another scheduler.
    let elsewhere = WorkerId::from(String::from("elsewhere"));
    let on_elsewhere = f.on_worker(&elsewhere).await;
    assert!(
        on_elsewhere.is_none(),
        "a worker not connected here is not known, got {on_elsewhere:?}"
    );

    // Settling it for the wrong worker leaves it for the right one.
    f.scheduler
        .settle_held_result(&f.second, &f.operation_id, false)
        .await;
    let on_first = f.on_worker(&f.first).await;
    assert!(
        matches!(on_first, Some(OnWorker::ResultHeld(_))),
        "the result is still the first worker's, got {on_first:?}"
    );
    Ok(())
}

/// Dispatched again, the operation is on a new attempt, and the result of
/// the one before is not written into it, whichever worker now runs it.
#[nativelink_test]
async fn held_result_is_dropped_when_the_operation_is_dispatched_again() -> Result<(), Error> {
    let f = first_workers_result_refused().await?;
    f.dispatch_to(&f.first).await?;
    let on_first = f.on_worker(&f.first).await;
    assert!(
        matches!(on_first, Some(OnWorker::Running)),
        "the first worker is running a new attempt, got {on_first:?}"
    );

    let f = first_workers_result_refused().await?;
    f.dispatch_to(&f.second).await?;
    let on_second = f.on_worker(&f.second).await;
    assert!(
        matches!(on_second, Some(OnWorker::Running)),
        "the second worker is running a new attempt, got {on_second:?}"
    );
    let on_first = f.on_worker(&f.first).await;
    assert!(
        matches!(on_first, Some(OnWorker::NotRunning)),
        "the first worker's result went with its attempt, got {on_first:?}"
    );
    Ok(())
}

/// During a store stall, a burst of >4,096 in-flight completion writes must
/// not evict a result that is already held because its store write failed.
#[nativelink_test]
async fn in_flight_completions_do_not_evict_refused_results() -> Result<(), Error> {
    const IN_FLIGHT: usize = 4_100;

    #[derive(MetricsComponent)]
    struct RefuseFirstThenGate {
        refusing: AtomicBool,
        started: Semaphore,
        release: Semaphore,
    }

    #[async_trait]
    impl WorkerStateManager for RefuseFirstThenGate {
        async fn update_operation(
            &self,
            _operation_id: &OperationId,
            _worker_id: &WorkerId,
            _update: UpdateOperationType,
        ) -> Result<(), Error> {
            if self.refusing.load(Ordering::Acquire) {
                return Err(make_err!(Code::Unavailable, "The store refused the write"));
            }
            self.started.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            Ok(())
        }

        async fn is_executing_on_worker(
            &self,
            _operation_id: &OperationId,
            _worker_id: &WorkerId,
        ) -> Result<bool, Error> {
            Ok(true)
        }
    }

    let manager = Arc::new(RefuseFirstThenGate {
        refusing: AtomicBool::new(true),
        started: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let scheduler = ApiWorkerScheduler::new(
        manager.clone(),
        Arc::new(PlatformPropertyManager::new(HashMap::new())),
        WorkerAllocationStrategy::default(),
        None,
        None,
        None,
        None,
        Arc::new(Notify::new()),
        10,
        60,
        0,
        Arc::new(WorkerRegistry::new()),
        None,
        None,
        false,
        Duration::from_secs(15),
        "scheduler".to_string(),
    );
    let worker_id = WorkerId::from(String::from("worker-0"));
    let (tx, _rx) = mpsc::channel(4200);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::default(),
            tx,
            NOW,
            0,
        ))
        .await?;

    let make_info = || ActionInfoWithProps {
        inner: make_base_action_info(SystemTime::UNIX_EPOCH, DigestInfo::new([1u8; 32], 1)),
        platform_properties: PlatformProperties::default(),
        origin_metadata: OriginMetadata::default(),
        scheduler_start_execute_event_id: None,
    };

    // 1. Dispatch and refuse the first operation's result.
    let refused_op = OperationId::from("refused-op");
    scheduler
        .worker_notify_run_action(worker_id.clone(), refused_op.clone(), make_info(), NOW)
        .await?;
    assert!(
        scheduler
            .update_action(&worker_id, &refused_op, completed())
            .await
            .is_err()
    );
    assert!(matches!(
        scheduler.running_on_worker(&worker_id, &refused_op).await,
        Some(OnWorker::ResultHeld(_))
    ));

    // 2. Now stall the store with 4,100 concurrent in-flight completions
    //    (exceeding MAX_LOST_RESULTS = 4,096).
    manager.refusing.store(false, Ordering::Release);
    let mut in_flight_ops = Vec::with_capacity(IN_FLIGHT);
    for i in 0..IN_FLIGHT {
        let op = OperationId::from(format!("in-flight-{i}"));
        scheduler
            .worker_notify_run_action(worker_id.clone(), op.clone(), make_info(), NOW)
            .await?;
        in_flight_ops.push(op);
    }
    let mut tasks = Vec::with_capacity(IN_FLIGHT);
    for op in &in_flight_ops {
        let scheduler = scheduler.clone();
        let worker_id = worker_id.clone();
        let op = op.clone();
        tasks.push(tokio::spawn(async move {
            scheduler.update_action(&worker_id, &op, completed()).await
        }));
    }
    manager
        .started
        .acquire_many(u32::try_from(IN_FLIGHT).unwrap())
        .await
        .unwrap()
        .forget();

    // The earlier refused result must still be held despite >4,096 in-flight writes.
    assert!(
        matches!(
            scheduler.running_on_worker(&worker_id, &refused_op).await,
            Some(OnWorker::ResultHeld(_))
        ),
        "in-flight writes must never evict a genuinely refused result"
    );

    manager.release.add_permits(IN_FLIGHT);
    for task in tasks {
        task.await.unwrap()?;
    }
    assert!(
        matches!(
            scheduler.running_on_worker(&worker_id, &refused_op).await,
            Some(OnWorker::ResultHeld(_))
        ),
        "refused result remains held after in-flight writes succeed"
    );
    Ok(())
}
