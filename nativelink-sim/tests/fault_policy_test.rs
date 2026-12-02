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

//! Each fault of the fake Redis is what a `RedisStore` client sees.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use nativelink_config::stores::RedisSpec;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_redis_tester::{FakeRedisBackend, Fault};
use nativelink_scheduler::awaited_action_db::{AwaitedActionDb, AwaitedActionSubscriber};
use nativelink_scheduler::store_awaited_action_db::StoreAwaitedActionDb;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager};
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionUniqueKey, ActionUniqueQualifier, OperationId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::store_trait::SchedulerStore;
use tokio::sync::Notify;

fn action(seed: u8) -> Arc<ActionInfo> {
    Arc::new(ActionInfo {
        command_digest: DigestInfo::new([seed; 32], 1),
        input_root_digest: DigestInfo::new([seed; 32], 2),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Cacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: "fault_policy".to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: DigestInfo::new([seed; 32], 3),
        }),
    })
}

/// A client of `fake` through a listener of its own, and that listener's
/// port.
async fn connect(
    fake: FakeRedisBackend<RedisSubscriptionManager>,
) -> Result<(u16, impl AwaitedActionDb), Error> {
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("fault_policy_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.add_subscriber(port, store.subscription_manager().await?);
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
    Ok((port, db))
}

async fn setup() -> Result<
    (
        FakeRedisBackend<RedisSubscriptionManager>,
        impl AwaitedActionDb,
    ),
    Error,
> {
    let fake: FakeRedisBackend<RedisSubscriptionManager> = FakeRedisBackend::new();
    let (_, db) = connect(fake.clone()).await?;
    Ok((fake, db))
}

async fn add<Db: AwaitedActionDb>(db: &Db, seed: u8) -> Result<(), Error> {
    db.add_action(
        OperationId::from(format!("client-{seed}")),
        action(seed),
        Duration::from_mins(1),
    )
    .await
    .map(drop)
}

#[nativelink_test]
async fn commands_are_counted() -> Result<(), Error> {
    let (fake, db) = setup().await?;
    fake.reset_command_counts();
    add(&db, 1).await?;
    let counts = fake.command_counts();
    assert!(
        counts.get("EVALSHA").copied().unwrap_or(0) >= 1,
        "{counts:?}"
    );
    fake.reset_command_counts();
    assert!(fake.command_counts().is_empty());
    Ok(())
}

#[nativelink_test]
async fn a_failing_write_fails_the_client_until_cleared() -> Result<(), Error> {
    let (fake, db) = setup().await?;
    fake.fail_commands("EVALSHA", None, Fault::Error("injected".into()), None);
    let err = add(&db, 1).await.expect_err("EVALSHA fails");
    assert!(format!("{err:?}").contains("injected"), "{err:?}");
    fake.clear_faults();
    add(&db, 2).await?;
    Ok(())
}

#[nativelink_test]
async fn a_counted_fault_runs_out() -> Result<(), Error> {
    let (fake, db) = setup().await?;
    fake.fail_commands("EVALSHA", None, Fault::Oom, Some(1));
    // The first write meets the fault; whatever the client makes of it, the
    // next write goes through.
    drop(add(&db, 1).await);
    add(&db, 2).await?;
    Ok(())
}

#[nativelink_test]
async fn readonly_after_failover_is_what_the_client_reads() -> Result<(), Error> {
    let (fake, db) = setup().await?;
    fake.fail_commands("EVALSHA", None, Fault::ReadOnly, None);
    let err = add(&db, 1).await.expect_err("EVALSHA answers READONLY");
    assert!(format!("{err:?}").contains("ReadOnly"), "{err:?}");
    Ok(())
}

#[nativelink_test]
async fn a_partition_fails_the_client_and_healing_restores_it() -> Result<(), Error> {
    let (fake, db) = setup().await?;
    add(&db, 1).await?;
    fake.partition(true);
    let during = tokio::time::timeout(Duration::from_mins(1), add(&db, 2)).await;
    assert!(
        !matches!(during, Ok(Ok(()))),
        "a write through a partition must not succeed"
    );
    fake.partition(false);
    assert!(
        recovers(&db, 3).await,
        "the client did not recover after the partition"
    );
    Ok(())
}

/// Whether a write through `db` succeeds within a minute of trying.
async fn recovers<Db: AwaitedActionDb>(db: &Db, seed: u8) -> bool {
    tokio::time::timeout(Duration::from_mins(1), async {
        loop {
            if add(db, seed).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .is_ok()
}

// Several clients of one fake, each through a listener of its own, as
// scheduler replicas on one Redis are.

#[nativelink_test]
async fn each_listener_counts_its_own_commands() -> Result<(), Error> {
    let fake = FakeRedisBackend::new();
    let (first_port, first) = connect(fake.clone()).await?;
    let (second_port, _second) = connect(fake.clone()).await?;
    let first_before = fake.commands_from(first_port);
    let second_before = fake.commands_from(second_port);
    add(&first, 1).await?;
    assert!(fake.commands_from(first_port) > first_before);
    assert_eq!(fake.commands_from(second_port), second_before);
    Ok(())
}

#[nativelink_test]
async fn a_retired_listener_cuts_off_its_client_alone_until_restored() -> Result<(), Error> {
    let fake = FakeRedisBackend::new();
    let (first_port, first) = connect(fake.clone()).await?;
    let (_, second) = connect(fake.clone()).await?;
    add(&first, 1).await?;
    fake.retire_listener(first_port);
    let during = tokio::time::timeout(Duration::from_mins(1), add(&first, 2)).await;
    assert!(
        !matches!(during, Ok(Ok(()))),
        "a write through a retired listener must not succeed"
    );
    add(&second, 3).await?;
    fake.restore_listener(first_port);
    assert!(
        recovers(&first, 4).await,
        "the client did not recover after its listener was restored"
    );
    Ok(())
}

/// Where a retired listener fails its client at once, a silent one leaves
/// it waiting, and runs nothing it sends.
#[nativelink_test]
async fn a_silent_listener_leaves_its_client_waiting_until_restored() -> Result<(), Error> {
    let fake = FakeRedisBackend::new();
    let (first_port, first) = connect(fake.clone()).await?;
    let (_, second) = connect(fake.clone()).await?;
    add(&first, 1).await?;
    fake.silence_listener(first_port);
    let commands = fake.commands_from(first_port);
    let during = tokio::time::timeout(Duration::from_millis(500), add(&first, 2)).await;
    assert!(
        during.is_err(),
        "a write through a silent listener ended: {during:?}"
    );
    assert_eq!(fake.commands_from(first_port), commands);
    add(&second, 3).await?;
    fake.restore_listener(first_port);
    assert!(
        recovers(&first, 4).await,
        "the client did not recover after its listener was restored"
    );
    Ok(())
}

/// A conflict is a versioned write from a copy of the record another
/// writer has since replaced.
#[nativelink_test]
async fn a_write_that_lost_a_race_is_counted() -> Result<(), Error> {
    let fake = FakeRedisBackend::new();
    let (_, first) = connect(fake.clone()).await?;
    let (_, second) = connect(fake.clone()).await?;
    let written = first
        .add_action(
            OperationId::from("client-1"),
            action(1),
            Duration::from_mins(1),
        )
        .await?;
    let read = second
        .get_awaited_action_by_id(&OperationId::from("client-1"))
        .await?
        .expect("the other client's action is in the store");
    assert_eq!(fake.version_conflicts(), 0);
    let complete = |mut awaited: nativelink_scheduler::awaited_action_db::AwaitedAction| {
        let mut state = awaited.state().as_ref().clone();
        state.stage = ActionStage::Completed(ActionResult::default());
        awaited.worker_set_state(Arc::new(state), SystemTime::now());
        awaited
    };
    let stale = read.borrow().await?;
    first
        .update_awaited_action(complete(written.borrow().await?))
        .await?;
    drop(second.update_awaited_action(complete(stale)).await);
    assert_eq!(fake.version_conflicts(), 1);
    Ok(())
}

#[nativelink_test]
async fn eviction_removes_matching_keys() -> Result<(), Error> {
    let (fake, db) = setup().await?;
    add(&db, 1).await?;
    let before = fake.table.lock().unwrap().len();
    assert!(before > 0);
    let evicted = fake.evict_prefix("");
    assert_eq!(evicted, before);
    assert!(fake.table.lock().unwrap().is_empty());
    Ok(())
}
