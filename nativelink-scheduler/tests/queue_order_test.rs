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

//! The queue order the matcher sees: highest priority first, then oldest
//! first, from the memory backend's `BTreeSet` reversed, and the same from
//! a successor that replayed the journal.

use core::ops::Bound;
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use futures::StreamExt;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_config::stores::{EvictionPolicy, RedisSpec};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_scheduler::awaited_action_db::{
    AwaitedActionDb, AwaitedActionSubscriber, SortedAwaitedActionState,
};
use nativelink_scheduler::journal::{Journal, JournalSink};
use nativelink_scheduler::leader_lease::LeaseTiming;
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_store::redis_store::RedisStore;
use nativelink_util::action_messages::{
    ActionInfo, ActionUniqueKey, ActionUniqueQualifier, OperationId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::instant_wrapper::{InstantWrapper, MockInstantWrapped};
use pretty_assertions::assert_eq;
use tokio::sync::Notify;
use utils::scheduler_utils::journaled_db;

mod utils {
    pub(crate) mod scheduler_utils;
}

const INSTANCE_NAME: &str = "queue_order_instance";

/// A distinct action (its own digest, so nothing coalesces) with the given
/// priority and insert time in milliseconds.
fn action(seed: u8, priority: i32, insert_ms: u64) -> Arc<ActionInfo> {
    let insert = SystemTime::UNIX_EPOCH + Duration::from_millis(insert_ms);
    Arc::new(ActionInfo {
        command_digest: DigestInfo::new([seed; 32], 1),
        input_root_digest: DigestInfo::new([seed; 32], 2),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority,
        load_timestamp: insert,
        insert_timestamp: insert,
        unique_qualifier: ActionUniqueQualifier::Cacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: DigestInfo::new([seed; 32], 3),
        }),
    })
}

/// Queue four actions out of order and read them back the way the matcher
/// does. Returns `(priority, insert_ms)` per action in dispatch order.
async fn queued_order<Db: AwaitedActionDb>(db: &Db) -> Result<Vec<(i32, u64)>, Error> {
    // Inserted newest-first and low-priority-first on purpose: the order the
    // backend returns must not depend on insertion order. Two of them arrive
    // within the same second, half a second apart.
    db.add_action(
        OperationId::from("client-a"),
        action(1, 0, 100_000),
        Duration::from_mins(1),
    )
    .await?;
    db.add_action(
        OperationId::from("client-d"),
        action(4, 0, 50_500),
        Duration::from_mins(1),
    )
    .await?;
    db.add_action(
        OperationId::from("client-b"),
        action(2, 0, 50_000),
        Duration::from_mins(1),
    )
    .await?;
    db.add_action(
        OperationId::from("client-c"),
        action(3, 5, 150_000),
        Duration::from_mins(1),
    )
    .await?;
    read_order(db).await
}

/// The queue as the matcher reads it: `(priority, insert_ms)` per action.
async fn read_order<Db: AwaitedActionDb>(db: &Db) -> Result<Vec<(i32, u64)>, Error> {
    let stream = db
        .get_range_of_actions(
            SortedAwaitedActionState::Queued,
            Bound::Unbounded,
            Bound::Unbounded,
            true,
        )
        .await?;
    let mut stream = core::pin::pin!(stream);
    let mut order = Vec::new();
    while let Some(subscriber) = stream.next().await {
        let awaited = subscriber?.borrow().await?;
        let info = awaited.action_info();
        let ms = u64::try_from(
            info.insert_timestamp
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        order.push((info.priority, ms));
    }
    Ok(order)
}

/// Highest priority first, then oldest first, down to the sub-second arrival.
const EXPECTED: [(i32, u64); 4] = [(5, 150_000), (0, 50_000), (0, 50_500), (0, 100_000)];

#[nativelink_test]
async fn memory_backend_serves_highest_priority_then_oldest() -> Result<(), Error> {
    let db = MemoryAwaitedActionDb::new(
        &EvictionPolicy::default(),
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
    );
    assert_eq!(queued_order(&db).await?, EXPECTED);
    Ok(())
}

/// A successor's queue, rebuilt from the journal's records, is in the order
/// the leader's was: the sort keys come from the actions, not the log.
#[nativelink_test]
async fn a_replayed_queue_serves_in_the_same_order() -> Result<(), Error> {
    let (leader, fake) = journaled_db(
        &SimpleSpec::default(),
        &Arc::new(Notify::new()),
        OperationIdFn::default(),
    )
    .await?;
    assert_eq!(queued_order(&leader).await?, EXPECTED);
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        ..Default::default()
    })
    .await?;
    let journal = Journal::new(
        store,
        None,
        LeaseTiming::for_worker_timeout(Duration::from_secs(10)),
        Arc::new(|duration| Box::pin(MockInstantWrapped::default().sleep(duration))),
    );
    let successor = MemoryAwaitedActionDb::new(
        &EvictionPolicy::default(),
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
    );
    successor.load(journal.read().await?).await;
    assert_eq!(read_order(&successor).await?, EXPECTED);
    Ok(())
}

#[nativelink_test]
async fn memory_backend_mints_operation_ids_from_the_given_fn() -> Result<(), Error> {
    use core::sync::atomic::{AtomicU64, Ordering};

    let next = Arc::new(AtomicU64::new(1));
    let db = MemoryAwaitedActionDb::new_with_operation_id_fn(
        &EvictionPolicy::default(),
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationIdFn::new(move || {
            OperationId::from(format!("op-{}", next.fetch_add(1, Ordering::AcqRel)))
        }),
    );
    for (seed, expected) in [(1, "op-1"), (2, "op-2")] {
        let subscriber = db
            .add_action(
                OperationId::from(format!("client-{seed}")),
                action(seed, 0, 1_000),
                Duration::from_mins(1),
            )
            .await?;
        assert_eq!(
            subscriber.borrow().await?.operation_id(),
            &OperationId::from(expected)
        );
    }
    Ok(())
}
