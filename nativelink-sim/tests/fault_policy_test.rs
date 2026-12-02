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
use std::sync::Arc;

use nativelink_config::stores::RedisSpec;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_redis_tester::{FakeRedisBackend, Fault};
use nativelink_scheduler::journal::JournalStore;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager};
use nativelink_util::leadership::Leadership;
use nativelink_util::store_trait::SchedulerStore;

/// The store as the journal reaches it.
type Store = dyn JournalStore;

const LEASE: &str = "fault-policy/1 1 10.0.0.5:9090";

/// A client of `fake` through a listener of its own, and that listener's
/// port. Its fenced writes carry the lease the fake holds, so they land.
async fn connect(
    fake: FakeRedisBackend<RedisSubscriptionManager>,
) -> Result<(u16, Arc<Store>), Error> {
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        experimental_pub_sub_channel: Some("fault_policy_channel".to_string()),
        ..Default::default()
    })
    .await?;
    fake.add_subscriber(port, store.subscription_manager().await?);
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    fake.set_string("sl_", LEASE);
    leadership.extend(
        &Arc::from(LEASE),
        leadership.gate(),
        tokio::time::Instant::now() + Duration::from_hours(1),
    );
    let store: Arc<Store> = store;
    Ok((port, store))
}

async fn setup() -> Result<(FakeRedisBackend<RedisSubscriptionManager>, Arc<Store>), Error> {
    let fake: FakeRedisBackend<RedisSubscriptionManager> = FakeRedisBackend::new();
    let (_, store) = connect(fake.clone()).await?;
    Ok((fake, store))
}

/// One fenced write, as the journal sends.
async fn add(store: &Arc<Store>, seed: u8) -> Result<(), Error> {
    store.set(&format!("record-{seed}"), b"written").await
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

/// Whether a write through `store` succeeds within a minute of trying.
async fn recovers(store: &Arc<Store>, seed: u8) -> bool {
    tokio::time::timeout(Duration::from_mins(1), async {
        loop {
            if add(store, seed).await.is_ok() {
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

#[nativelink_test]
async fn eviction_removes_matching_keys() -> Result<(), Error> {
    let (fake, db) = setup().await?;
    add(&db, 1).await?;
    let before = fake.string_keys("record-").len();
    assert!(before > 0);
    let evicted = fake.evict_prefix("record-");
    assert_eq!(evicted, before);
    assert!(fake.string_keys("record-").is_empty());
    Ok(())
}
