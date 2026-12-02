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

//! Executing timeouts take one lock in turn for their re-check and their
//! change in memory, and wait for the journal after letting go of it: with
//! the store not answering, timeouts at once cost one wait, not one each,
//! and so do the timeouts of one executing sweep.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::{FutureExt, StreamExt, future};
use mock_instant::thread_local::MockClock;
use nativelink_config::stores::{EvictionPolicy, RedisSpec};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_redis_tester::{FakeRedisBackend, Fault};
use nativelink_scheduler::journal::{Journal, JournalSleep};
use nativelink_scheduler::leader_lease::LeaseTiming;
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_scheduler::simple_scheduler_state_manager::SimpleSchedulerStateManager;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager};
use nativelink_util::action_messages::{ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::{InstantWrapper, MockInstantWrapped};
use nativelink_util::leadership::Leadership;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, MatchingEngineStateManager, OperationFilter,
    OperationStageFlags,
};
use nativelink_util::store_trait::SchedulerStore;
use tokio::sync::Notify;
use tokio::time::Instant;
use utils::scheduler_utils::{make_base_action_info, on_the_mock_clock};

mod utils {
    pub(crate) mod scheduler_utils;
}

type Fake = FakeRedisBackend<RedisSubscriptionManager>;
type Db = MemoryAwaitedActionDb<MockInstantWrapped, fn() -> MockInstantWrapped>;
type Manager = SimpleSchedulerStateManager<Db, MockInstantWrapped, fn() -> MockInstantWrapped>;

const LEASE: &str = "pod-a/1 1 10.0.0.5:9090";
const WORKER_TIMEOUT: Duration = Duration::from_secs(5);
/// The journal's reply bound at that worker timeout.
const REPLY_BOUND: Duration = Duration::from_secs(1);
/// How long an executing action goes without word before it is timed out.
const NO_EVENT: Duration = Duration::from_secs(5);
const ACTIONS: u8 = 5;

fn eviction() -> EvictionPolicy {
    EvictionPolicy {
        max_seconds: 100_000,
        ..Default::default()
    }
}

/// A memory db journaled to `fake`, leading under a lease that does not end.
async fn journaled(fake: &Fake) -> Result<Db, Error> {
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        ..Default::default()
    })
    .await?;
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    fake.set_string("sl_", LEASE);
    assert!(leadership.extend(
        &Arc::from(LEASE),
        leadership.gate(),
        Instant::now() + Duration::from_hours(1)
    ));
    let sleep: JournalSleep =
        Arc::new(|duration| Box::pin(MockInstantWrapped::default().sleep(duration)));
    let journal = Journal::new(
        store,
        Some(leadership),
        LeaseTiming::for_worker_timeout(WORKER_TIMEOUT),
        sleep,
    );
    let db: Db = MemoryAwaitedActionDb::new_with_journal(
        &eviction(),
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationIdFn::default(),
        Some(journal),
    );
    db.take_over().await?;
    Ok(db)
}

async fn operations(
    manager: &Manager,
    stages: OperationStageFlags,
) -> Result<Vec<Box<dyn ActionStateResult>>, Error> {
    Ok(MatchingEngineStateManager::filter_operations(
        manager,
        OperationFilter {
            stages,
            ..Default::default()
        },
    )
    .await?
    .collect()
    .await)
}

/// `ACTIONS` actions executing on a worker nothing hears from again, with
/// their clients' listeners, journaled to `fake` or in memory alone.
async fn executing_on_a_gone_worker(
    fake: &Fake,
    journaled_backend: bool,
) -> Result<(Arc<Manager>, Vec<Box<dyn ActionStateResult>>), Error> {
    let db = if journaled_backend {
        journaled(fake).await?
    } else {
        Db::new_with_journal(
            &eviction(),
            Arc::new(Notify::new()),
            MockInstantWrapped::default,
            OperationIdFn::default(),
            None,
        )
    };
    let now: fn() -> MockInstantWrapped = MockInstantWrapped::default;
    let manager = SimpleSchedulerStateManager::new(
        3,
        NO_EVENT,
        Duration::from_secs(100_000),
        Duration::from_hours(1),
        db,
        now,
        None,
    );
    let mut listeners = Vec::new();
    for action in 1..=ACTIONS {
        listeners.push(
            manager
                .add_action(
                    OperationId::from(format!("client-{action}")),
                    make_base_action_info(
                        UNIX_EPOCH + Duration::from_secs(u64::from(action)),
                        DigestInfo::new([action; 32], 1),
                    ),
                )
                .await?,
        );
    }
    let worker = WorkerId("gone".to_string());
    for queued in operations(&manager, OperationStageFlags::Queued).await? {
        let operation_id = queued.as_state().await?.0.client_operation_id.clone();
        manager.assign_operation(&operation_id, Ok(&worker)).await?;
    }
    Ok((manager, listeners))
}

/// Holds every journal append from now on, as a store that does not
/// answer does.
fn hold_appends(fake: &Fake) {
    fake.fail_commands(
        "EVALSHA",
        Some("sj_"),
        Fault::Held(Duration::from_hours(1)),
        None,
    );
}

#[nativelink_test]
async fn timeouts_at_once_wait_for_the_journal_together() -> Result<(), Error> {
    for journaled_backend in [false, true] {
        MockClock::set_time(Duration::from_secs(1_000));
        let fake = Fake::new();
        fake.set_clock(MockClock::time);
        let (manager, listeners) = executing_on_a_gone_worker(&fake, journaled_backend).await?;
        let mut executing = operations(&manager, OperationStageFlags::Executing).await?;
        assert_eq!(executing.len(), usize::from(ACTIONS));
        MockClock::advance(Duration::from_secs(1));
        if journaled_backend {
            hold_appends(&fake);
        }
        // Each ends when its action is queued again; a change on the way,
        // such as its client's keepalive, is waited past.
        let timed_out = future::try_join_all(executing.iter_mut().map(|action| async {
            loop {
                if action.changed().await?.0.stage == ActionStage::Queued {
                    return Ok::<(), Error>(());
                }
            }
        }));
        on_the_mock_clock(timed_out, NO_EVENT + REPLY_BOUND * 2)
            .await
            .unwrap_or_else(|| {
                panic!("journaled {journaled_backend}: the timeouts waited for the journal in turn")
            })?;
        drop(listeners);
    }
    Ok(())
}

/// One sweep times out every overdue action it lists, one after another,
/// and waits for their journal batch once, before its report goes out.
#[nativelink_test]
async fn a_sweep_waits_for_the_journal_once_for_all_its_timeouts() -> Result<(), Error> {
    for journaled_backend in [false, true] {
        MockClock::set_time(Duration::from_secs(1_000));
        let fake = Fake::new();
        fake.set_clock(MockClock::time);
        let (manager, listeners) = executing_on_a_gone_worker(&fake, journaled_backend).await?;
        MockClock::advance(NO_EVENT + Duration::from_secs(1));
        if journaled_backend {
            hold_appends(&fake);
        }
        let not_held_here = |_: WorkerId, _: OperationId| future::ready(None).boxed();
        let mut lost_since = HashMap::new();
        let sweep = manager.sweep_executing_actions(
            &not_held_here,
            &mut lost_since,
            Duration::from_mins(1),
        );
        tokio::pin!(sweep);
        if journaled_backend {
            assert!(
                on_the_mock_clock(&mut sweep, REPLY_BOUND / 2)
                    .await
                    .is_none(),
                "the sweep reported before its batch landed"
            );
        }
        let report = on_the_mock_clock(sweep, REPLY_BOUND * 2)
            .await
            .unwrap_or_else(|| {
                panic!("journaled {journaled_backend}: the sweep waited for its timeouts in turn")
            })?;
        assert_eq!(report.retired, u64::from(ACTIONS));
        drop(listeners);
    }
    Ok(())
}
