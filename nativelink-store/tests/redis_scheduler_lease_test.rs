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

//! The scheduler lease and the fence on the Redis store, against the fake
//! Redis: one script takes or refreshes the lease, every scheduler write
//! checks it in the same step, and a refusal closes the writer's gate.

use core::time::Duration;
use std::borrow::Cow;
use std::sync::Arc;

use bytes::Bytes;
use mock_instant::thread_local::MockClock;
use nativelink_config::stores::{RedisMode, RedisSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_redis_tester::{
    FakeRedisBackend, Fault, fake_redis_sentinel_stream, has_stand_in,
    make_fake_redis_with_responses,
};
use nativelink_store::redis_store::{
    LUA_FENCED_SET_SCRIPT, LUA_FENCED_VERSION_SET_SCRIPT, LUA_LEASE_ACQUIRE_SCRIPT,
    LUA_LEASE_RELEASE_SCRIPT, LUA_LEASE_RENEW_SCRIPT, LUA_VERSION_SET_SCRIPT, RedisStore,
    RedisSubscriptionManager,
};
use nativelink_util::leadership::{Leadership, is_not_leader};
use nativelink_util::store_trait::{
    FalseValue, SchedulerCurrentVersionProvider, SchedulerStore, SchedulerStoreDataProvider,
    SchedulerStoreKeyProvider, StoreKey, TrueValue, is_not_the_master,
};
use pretty_assertions::assert_eq;
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(14);
/// Short: a `WAIT` with too few replicas blocks for all of it.
const CONFIRM: Duration = Duration::from_millis(100);
const GATE: Duration = Duration::from_secs(12);
const ADMIN: &str = "10.0.0.5:9090";

type Fake = FakeRedisBackend<RedisSubscriptionManager>;

async fn store_on_fake() -> Result<(Arc<impl SchedulerStore>, Fake), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = Fake::new();
    fake.set_clock(MockClock::time);
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        ..Default::default()
    })
    .await?;
    Ok((store, fake))
}

/// A versioned record, as an awaited action is.
struct Versioned {
    version: i64,
    data: &'static str,
}

impl SchedulerStoreKeyProvider for Versioned {
    type Versioned = TrueValue;
    fn get_key(&self) -> StoreKey<'static> {
        StoreKey::Str(Cow::Borrowed("aa_record"))
    }
}

impl SchedulerCurrentVersionProvider for Versioned {
    fn current_version(&self) -> i64 {
        self.version
    }
}

impl SchedulerStoreDataProvider for Versioned {
    fn try_into_bytes(self) -> Result<Bytes, Error> {
        Ok(Bytes::from_static(self.data.as_bytes()))
    }
}

/// A plain record, as a client keepalive is.
struct Plain(&'static str);

impl SchedulerStoreKeyProvider for Plain {
    type Versioned = FalseValue;
    fn get_key(&self) -> StoreKey<'static> {
        StoreKey::Str(Cow::Borrowed("ck_record"))
    }
}

impl SchedulerStoreDataProvider for Plain {
    fn try_into_bytes(self) -> Result<Bytes, Error> {
        Ok(Bytes::from_static(self.0.as_bytes()))
    }
}

fn data_of(fake: &Fake, key: &str) -> Option<Vec<u8>> {
    match fake.table.lock().unwrap().get(key)?.get("data")? {
        redis::Value::BulkString(bytes) => Some(bytes.clone()),
        _ => None,
    }
}

/// The first acquire makes the lease, generation 1, with the TTL it asked
/// for; once released, the next makes generation 2.
#[nativelink_test]
async fn acquire_creates_the_lease_and_counts_generations() -> Result<(), Error> {
    let (store, fake) = store_on_fake().await?;
    let first = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(first.ours);
    assert_eq!(first.value, format!("pod-a/1 1 {ADMIN}"));
    assert_eq!(first.replicas, 1);
    assert_eq!(fake.time_to_live("sl_"), Some(TTL));

    store.release_lease(&first.value).await?;
    assert_eq!(fake.string("sl_"), None);
    let second = store.acquire_lease("pod-b/2", TTL, ADMIN, CONFIRM).await?;
    assert!(second.ours);
    assert_eq!(second.value, format!("pod-b/2 2 {ADMIN}"));
    Ok(())
}

/// Two standbys try at once: one takes the lease, and the other is told
/// whose it is.
#[nativelink_test]
async fn two_acquires_at_once_one_wins() -> Result<(), Error> {
    let (store, _fake) = store_on_fake().await?;
    let (a, b) = futures::join!(
        store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM),
        store.acquire_lease("pod-b/1", TTL, ADMIN, CONFIRM)
    );
    let (a, b) = (a?, b?);
    assert!(a.ours != b.ours, "{a:?} {b:?}");
    assert_eq!(a.value, b.value);
    Ok(())
}

/// The acquire lands but its reply is lost. The same token sent again is
/// recognised, its value returned and its TTL counted again from now.
#[nativelink_test]
async fn a_lost_acquire_reply_is_recovered_and_its_ttl_refreshed() -> Result<(), Error> {
    let (store, fake) = store_on_fake().await?;
    // Loads the script first, so the fault lands on the acquire itself.
    fake.set_string("sl_", "pod-z/9 9 10.0.0.9:9090");
    assert!(
        !store
            .acquire_lease("pod-a/0", TTL, ADMIN, CONFIRM)
            .await?
            .ours
    );
    store.release_lease("pod-z/9 9 10.0.0.9:9090").await?;
    fake.fail_commands(
        "EVALSHA",
        Some("sl_"),
        Fault::AppliedThenError("timed out".into()),
        Some(1),
    );
    assert!(
        store
            .acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM)
            .await
            .is_err()
    );
    MockClock::advance(Duration::from_secs(5));
    assert_eq!(
        fake.time_to_live("sl_"),
        Some(TTL.saturating_sub(Duration::from_secs(5)))
    );

    let again = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(again.ours);
    assert_eq!(again.value, format!("pod-a/1 1 {ADMIN}"));
    assert_eq!(fake.time_to_live("sl_"), Some(TTL));
    Ok(())
}

/// A renewal of a lease that is still ours reports the replicas that have
/// it; one of a lease that is another's changes nothing.
#[nativelink_test]
async fn a_renewal_reports_its_replicas_and_leaves_anothers_lease_be() -> Result<(), Error> {
    let (store, fake) = store_on_fake().await?;
    let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    MockClock::advance(Duration::from_secs(5));
    fake.set_replicas(0);
    assert_eq!(
        store.renew_lease(&lease.value, TTL, CONFIRM).await?,
        Some(0)
    );
    assert_eq!(fake.time_to_live("sl_"), Some(TTL));

    fake.set_string("sl_", "pod-b/1 2 10.0.0.6:9090");
    assert_eq!(store.renew_lease(&lease.value, TTL, CONFIRM).await?, None);
    store.release_lease(&lease.value).await?;
    assert_eq!(
        fake.string("sl_").as_deref(),
        Some("pod-b/1 2 10.0.0.6:9090")
    );
    Ok(())
}

/// A store whose writes are fenced, with this process leading under the
/// lease it just took.
async fn leading() -> Result<(Arc<impl SchedulerStore>, Fake, Arc<Leadership>), Error> {
    let (store, fake) = store_on_fake().await?;
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(leadership.extend(
        &Arc::from(lease.value.as_str()),
        leadership.gate(),
        Instant::now() + GATE
    ));
    Ok((store, fake, leadership))
}

/// While the lease is this process's, its writes land. Once another holds
/// it, the store refuses the next write: nothing is written, the write
/// fails `Unavailable` as from a scheduler that does not lead, and the gate
/// is closed before the error returns, so the write after it is not sent.
#[nativelink_test]
async fn a_refused_write_reads_as_refused_closes_the_gate_and_is_unavailable() -> Result<(), Error>
{
    let (store, fake, leadership) = leading().await?;
    assert_eq!(
        store
            .update_data(
                Versioned {
                    version: 0,
                    data: "first"
                },
                None
            )
            .await?,
        Some(1)
    );
    assert_eq!(store.update_data(Plain("alive"), None).await?, Some(0));

    fake.set_string("sl_", "pod-b/1 2 10.0.0.6:9090");
    let refused = store
        .update_data(
            Versioned {
                version: 1,
                data: "second",
            },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, Code::Unavailable, "{refused:?}");
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(data_of(&fake, "aa_record").as_deref(), Some(&b"first"[..]));
    assert_eq!(leadership.token(), None, "the gate is still open");

    let sent = fake.commands_total();
    let after = store.update_data(Plain("again"), None).await.unwrap_err();
    assert!(is_not_leader(&after), "{after:?}");
    assert_eq!(
        fake.commands_total(),
        sent,
        "a write was sent past the gate"
    );
    assert_eq!(data_of(&fake, "ck_record").as_deref(), Some(&b"alive"[..]));
    Ok(())
}

/// The plain write is refused the same way: its fields and its expiry are
/// one fenced step.
#[nativelink_test]
async fn a_refused_plain_write_writes_nothing() -> Result<(), Error> {
    let (store, fake, _leadership) = leading().await?;
    fake.set_string("sl_", "pod-b/1 2 10.0.0.6:9090");
    let refused = store
        .update_data(Plain("alive"), Some(Duration::from_secs(60)))
        .await
        .unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(data_of(&fake, "ck_record"), None);
    assert_eq!(fake.time_to_live("ck_record"), None);
    Ok(())
}

/// A write with the gate closed is not sent at all.
#[nativelink_test]
async fn a_write_with_the_gate_closed_is_not_sent() -> Result<(), Error> {
    let (store, fake) = store_on_fake().await?;
    store.fence_with(Leadership::shared())?;
    let sent = fake.commands_total();
    let refused = store.update_data(Plain("alive"), None).await.unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(fake.commands_total(), sent);
    Ok(())
}

/// A primary that has lost its replicas answers `NOREPLICAS`: the master
/// may have moved, so the client reconnects and the write goes through.
#[nativelink_test]
async fn noreplicas_re_resolves_the_master() -> Result<(), Error> {
    let (store, fake, _leadership) = leading().await?;
    fake.fail_commands("EVALSHA", Some("aa_"), Fault::NoReplicas, Some(1));
    assert_eq!(
        store
            .update_data(
                Versioned {
                    version: 0,
                    data: "first"
                },
                None
            )
            .await?,
        Some(1)
    );
    assert_eq!(data_of(&fake, "aa_record").as_deref(), Some(&b"first"[..]));
    Ok(())
}

/// A lease write the primary answers `READONLY` or `NOREPLICAS` is
/// evidence that it is not the master, or will take no write: a leader
/// steps down on it.
#[nativelink_test]
async fn a_renewal_refused_as_demoted_says_the_primary_is_not_the_master() -> Result<(), Error> {
    for fault in [Fault::ReadOnly, Fault::NoReplicas] {
        let (store, fake) = store_on_fake().await?;
        let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
        fake.fail_commands("EVALSHA", Some("sl_"), fault, Some(1));
        let err = store
            .renew_lease(&lease.value, TTL, CONFIRM)
            .await
            .expect_err("the refused renewal was taken");
        assert!(is_not_the_master(&err), "{err:?}");
    }
    Ok(())
}

/// `ROLE` reporting a replica is evidence; reporting the master is none.
#[nativelink_test]
async fn role_reporting_a_replica_says_the_primary_is_not_the_master() -> Result<(), Error> {
    let (store, fake) = store_on_fake().await?;
    store.check_lease_master(Duration::from_secs(1)).await?;
    fake.set_replica_role(true);
    let err = store
        .check_lease_master(Duration::from_secs(1))
        .await
        .expect_err("a replica was taken for the master");
    assert!(is_not_the_master(&err), "{err:?}");
    Ok(())
}

/// The fake runs a stand-in for each script, picked by the script's hash:
/// every script the store sends, exactly as written, has one, so an edited
/// script cannot keep running its old stand-in.
#[test]
fn the_fake_has_a_stand_in_for_every_script_as_written() {
    for script in [
        LUA_VERSION_SET_SCRIPT,
        LUA_FENCED_VERSION_SET_SCRIPT,
        LUA_FENCED_SET_SCRIPT,
        LUA_LEASE_ACQUIRE_SCRIPT,
        LUA_LEASE_RENEW_SCRIPT,
        LUA_LEASE_RELEASE_SCRIPT,
    ] {
        let sha = redis::Script::new(script).get_hash().to_string();
        assert!(
            has_stand_in(&sha),
            "no stand-in for {sha}: {}",
            script.lines().next().unwrap_or_default()
        );
    }
}

/// A script that differs from every one the fake knows, even only past its
/// first line, is refused rather than run as the one it is named after.
#[nativelink_test]
async fn the_fake_refuses_an_edited_script() -> Result<(), Error> {
    let (_store, fake) = store_on_fake().await?;
    let port = fake.clone().run().await;
    let client = redis::Client::open(format!("redis://127.0.0.1:{port}"))
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let mut connection = client
        .get_multiplexed_async_connection()
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let edited = format!("{LUA_LEASE_RENEW_SCRIPT}-- edited\n");
    let loaded: Result<String, redis::RedisError> = redis::cmd("SCRIPT")
        .arg("LOAD")
        .arg(edited)
        .query_async(&mut connection)
        .await;
    assert!(loaded.is_err(), "{loaded:?}");
    Ok(())
}

/// Under sentinel a primary with no replica in sight takes and renews the
/// lease, and says none has it: the count is a measurement, and the lease
/// is the primary's whatever it says.
#[nativelink_test]
async fn a_sentinel_primary_with_no_replica_takes_and_renews_the_lease() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = Fake::new();
    fake.set_clock(MockClock::time);
    let port = fake.clone().run().await;
    let sentinel_port =
        make_fake_redis_with_responses(fake_redis_sentinel_stream("master", port)).await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis+sentinel://127.0.0.1:{sentinel_port}/")],
        mode: RedisMode::Sentinel,
        ..Default::default()
    })
    .await?;
    fake.set_replicas(0);
    fake.set_replication(0, 0);
    let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(lease.ours);
    assert_eq!(lease.replicas, 0);
    assert_eq!(
        store.renew_lease(&lease.value, TTL, CONFIRM).await?,
        Some(0)
    );
    Ok(())
}
