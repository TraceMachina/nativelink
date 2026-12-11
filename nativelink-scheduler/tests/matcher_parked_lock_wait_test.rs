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

//! The matching loop must not carry a wait for the worker-pool mutex into
//! the pass it is about to run.
//!
//! While every worker is full, the loop's task-change arm asks the worker
//! pool whether anything has room before it lets a pass start, which takes
//! the pool's mutex. When the mutex is busy and the worker-change arm (or
//! the fallback timer) wins the race instead, that arm is left where it
//! stood: queued for the mutex, alive, and never polled again. The mutex
//! wakes one waiter per release and counts a waiter it has already woken as
//! served, so the first release goes to the abandoned wait and every later
//! one goes nowhere. The pass that starts next waits for the same mutex
//! behind it and never runs again; workers still register and clients still
//! queue actions, and nothing is dispatched until the process restarts.

use core::ops::Bound;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;

use futures::{FutureExt, Stream};
use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_scheduler::awaited_action_db::{
    AwaitedAction, AwaitedActionDb, SortedAwaitedAction, SortedAwaitedActionState,
};
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionInfo, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::operation_state_manager::ClientStateManager;
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use nativelink_util::spawn;
use tokio::sync::{Notify, Semaphore, mpsc};
use utils::scheduler_utils::make_base_action_info;

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW: u64 = 10_000;

/// Stops one record write, once armed, until the test lets it through. A
/// write the worker pool makes under its mutex keeps that mutex held for as
/// long as the test wants.
#[derive(MetricsComponent)]
struct HeldWriteDb<A: AwaitedActionDb> {
    inner: A,
    armed: Arc<AtomicBool>,
    reached: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

impl<A: AwaitedActionDb> AwaitedActionDb for HeldWriteDb<A> {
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
        self.inner
            .get_range_of_actions(state, start, end, desc)
            .await
    }

    async fn update_awaited_action(&self, new_awaited_action: AwaitedAction) -> Result<(), Error> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.reached.add_permits(1);
            self.release.acquire().await.expect("gate closed").forget();
        }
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

fn one_cpu() -> PlatformProperties {
    PlatformProperties::new(HashMap::from([(
        "cpu_count".to_string(),
        PlatformPropertyValue::Minimum(1),
    )]))
}

fn action(seed: u8) -> Arc<ActionInfo> {
    let mut action = make_base_action_info(
        std::time::UNIX_EPOCH + Duration::from_secs(NOW),
        DigestInfo::new([seed; 32], 1),
    );
    Arc::make_mut(&mut action)
        .platform_properties
        .insert("cpu_count".to_string(), "1".to_string());
    action
}

/// The next `StartAction` the worker is sent, or `None` when none comes in
/// time.
async fn next_start_action(
    rx: &mut mpsc::Receiver<UpdateForWorker>,
    within: Duration,
) -> Option<String> {
    tokio::time::timeout(within, async {
        loop {
            if let Some(update_for_worker::Update::StartAction(start)) = rx.recv().await?.update {
                return Some(start.operation_id);
            }
        }
    })
    .await
    .ok()
    .flatten()
}

#[nativelink_test(start_paused = true)]
async fn pass_is_not_stranded_behind_an_abandoned_wait_for_the_worker_pool() -> Result<(), Error> {
    let task_change_notify = Arc::new(Notify::new());
    let armed = Arc::new(AtomicBool::new(false));
    let reached = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));

    // Parks the matching loop between two passes, so the test can line up
    // what the loop finds when it next waits for a change.
    let hold_matcher = Arc::new(AtomicBool::new(false));
    let matcher_parked = Arc::new(Semaphore::new(0));
    let matcher_release = Arc::new(Semaphore::new(0));
    let on_pass = {
        let hold_matcher = hold_matcher.clone();
        let matcher_parked = matcher_parked.clone();
        let matcher_release = matcher_release.clone();
        move || {
            let hold_matcher = hold_matcher.clone();
            let matcher_parked = matcher_parked.clone();
            let matcher_release = matcher_release.clone();
            async move {
                if hold_matcher.swap(false, Ordering::SeqCst) {
                    matcher_parked.add_permits(1);
                    matcher_release
                        .acquire()
                        .await
                        .expect("gate closed")
                        .forget();
                }
            }
        }
    };

    let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from([(
                "cpu_count".to_string(),
                PropertyType::Minimum,
            )])),
            // The fallback pass is on, as in every deployed config: it is
            // one more wake-up for the same loop, and does not help.
            fallback_match_interval_s: 1,
            ..SimpleSpec::default()
        },
        HeldWriteDb {
            inner: memory_awaited_action_db_factory(
                0,
                &task_change_notify.clone(),
                MockInstantWrapped::default,
            ),
            armed: armed.clone(),
            reached: reached.clone(),
            release: release.clone(),
        },
        on_pass,
        task_change_notify.clone(),
        MockInstantWrapped::default,
        None,
    );

    // One worker with one slot, and an action in it: the fleet is full.
    let full_worker = WorkerId("full-worker".to_string());
    let (tx, mut full_rx) = mpsc::channel(8);
    scheduler
        .add_worker(Worker::new(full_worker.clone(), one_cpu(), tx, NOW, 1))
        .await?;
    let _running = scheduler
        .add_action(OperationId::from("client-running"), action(1))
        .await?;
    assert!(
        next_start_action(&mut full_rx, Duration::from_secs(5))
            .await
            .is_some(),
        "the first action is dispatched to the only worker"
    );

    // Let a pass end with the fleet full, and park the loop after it.
    hold_matcher.store(true, Ordering::SeqCst);
    task_change_notify.notify_one();
    tokio::time::timeout(Duration::from_secs(5), matcher_parked.acquire())
        .await
        .expect("a pass ends while the fleet is full")
        .expect("gate closed")
        .forget();

    // A second action arrives: the task-change arm has a notice waiting.
    let _queued = scheduler
        .add_action(OperationId::from("client-queued"), action(2))
        .await?;

    // The full worker goes away. Its eviction wakes the worker-change arm
    // and then requeues the action under the worker-pool mutex, where the
    // test holds it.
    armed.store(true, Ordering::SeqCst);
    let eviction = {
        let worker_scheduler = worker_scheduler.clone();
        let full_worker = full_worker.clone();
        spawn!("evict_full_worker", async move {
            worker_scheduler.remove_worker(&full_worker).await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), reached.acquire())
        .await
        .expect("the eviction requeues the running action")
        .expect("gate closed")
        .forget();
    assert!(
        worker_scheduler.worker_snapshot().now_or_never().is_none(),
        "the eviction holds the worker-pool mutex while it requeues"
    );

    // On the single-threaded test runtime, yielding lets the loop enter its
    // wait: the task-change arm takes its notice and queues for the mutex,
    // the worker-change arm is ready, and a pass starts and queues as well.
    matcher_release.add_permits(1);
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }

    // The eviction finishes and releases the mutex.
    release.add_permits(1);
    eviction
        .await
        .expect("the eviction task does not panic")
        .expect("the eviction succeeds");

    // A fresh worker with room for one of them registers.
    let fresh_worker = WorkerId("fresh-worker".to_string());
    let (tx, mut fresh_rx) = mpsc::channel(8);
    tokio::time::timeout(
        Duration::from_secs(5),
        scheduler.add_worker(Worker::new(fresh_worker, one_cpu(), tx, NOW, 0)),
    )
    .await
    .expect("a worker can still register")?;

    assert!(
        next_start_action(&mut fresh_rx, Duration::from_secs(5))
            .await
            .is_some(),
        "queued actions are dispatched to the idle worker that just registered; \
         the matching pass is waiting for the worker-pool mutex behind a wait the loop abandoned"
    );
    Ok(())
}
