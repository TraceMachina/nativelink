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

use core::sync::atomic::{AtomicU16, Ordering};
use core::time::Duration;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use mock_instant::thread_local::MockClock;
use nativelink_config::stores::{RedisMode, RedisSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_redis_tester::{
    FakeRedisBackend, Fault, add_to_response, fake_redis_sentinel_stream, has_stand_in,
    make_fake_redis_with_responses, make_fake_redis_with_shared_responses,
};
use nativelink_store::redis_store::{
    LUA_FENCED_SET_SCRIPT, LUA_FENCED_STRING_SET_SCRIPT, LUA_FENCED_UNLINK_SCRIPT,
    LUA_FENCED_VERSION_SET_SCRIPT, LUA_JOURNAL_APPEND_SCRIPT, LUA_LEASE_ACQUIRE_ALLOW_OOM_SCRIPT,
    LUA_LEASE_ACQUIRE_SCRIPT, LUA_LEASE_RELEASE_SCRIPT, LUA_LEASE_RENEW_SCRIPT,
    LUA_VERSION_SET_SCRIPT, RedisStore, RedisSubscriptionManager, StandardRedisManager,
};
use nativelink_util::background_spawn;
use nativelink_util::leadership::{Leadership, is_not_leader};
use nativelink_util::store_trait::{
    FalseValue, SchedulerCurrentVersionProvider, SchedulerStore, SchedulerStoreDataProvider,
    SchedulerStoreKeyProvider, StoreKey, TrueValue, is_not_the_master,
};
use pretty_assertions::assert_eq;
use redis::Value;
use redis::aio::ConnectionManager;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(14);
/// Short: a `WAIT` with too few replicas blocks for all of it.
const CONFIRM: Duration = Duration::from_millis(100);
const GATE: Duration = Duration::from_secs(12);
const ADMIN: &str = "10.0.0.5:9090";

type Fake = FakeRedisBackend<RedisSubscriptionManager>;

type Store = RedisStore<ConnectionManager, StandardRedisManager<ConnectionManager>>;

async fn store_on_fake() -> Result<(Arc<Store>, Fake), Error> {
    store_on(Fake::new()).await
}

/// A store on `fake`, as set up so far.
async fn store_on(fake: Fake) -> Result<(Arc<Store>, Fake), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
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
        Value::BulkString(bytes) => Some(bytes.clone()),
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
async fn leading() -> Result<(Arc<Store>, Fake, Arc<Leadership>), Error> {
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
        .update_data(Plain("alive"), Some(Duration::from_mins(1)))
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

/// A lease write the primary answers `READONLY` or `NOREPLICAS`, on the
/// connection it had and again on one dialed now, is evidence that it is
/// not the master, or will take no write: a leader steps down on it. Once
/// only, it is not: the connection may have been an old one.
#[nativelink_test]
async fn a_renewal_refused_as_demoted_says_the_primary_is_not_the_master() -> Result<(), Error> {
    for fault in [Fault::ReadOnly, Fault::NoReplicas] {
        let (store, fake) = store_on_fake().await?;
        let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
        fake.fail_commands("EVALSHA", Some("sl_"), fault.clone(), Some(1));
        assert!(
            store
                .renew_lease(&lease.value, TTL, CONFIRM)
                .await?
                .is_some()
        );
        fake.fail_commands("EVALSHA", Some("sl_"), fault, Some(2));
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
        &LUA_LEASE_ACQUIRE_ALLOW_OOM_SCRIPT,
        LUA_JOURNAL_APPEND_SCRIPT,
        LUA_FENCED_STRING_SET_SCRIPT,
        LUA_FENCED_UNLINK_SCRIPT,
    ] {
        let sha = redis::Script::new(script).get_hash().to_string();
        assert!(
            has_stand_in(&sha),
            "no stand-in for {sha}: {}",
            script.lines().next().unwrap_or_default()
        );
    }
}

/// A batch lands once however often it is sent: sent again it rewrites
/// the same key, and a late retry of an earlier batch leaves the head.
#[nativelink_test]
async fn a_journal_append_lands_once_and_the_head_only_moves_forward() -> Result<(), Error> {
    let (store, fake, _leadership) = leading().await?;
    assert_eq!(store.journal_append("sj_1", "sj_head", 1, b"one").await?, 0);
    assert_eq!(store.journal_append("sj_1", "sj_head", 1, b"one").await?, 1);
    assert_eq!(store.journal_append("sj_2", "sj_head", 2, b"two").await?, 1);
    assert_eq!(store.journal_append("sj_1", "sj_head", 1, b"one").await?, 2);
    assert_eq!(fake.string("sj_head").as_deref(), Some("2"));
    assert_eq!(
        store
            .get_strings(&["sj_1".into(), "sj_3".into(), "sj_2".into()])
            .await?,
        vec![Some(Bytes::from("one")), None, Some(Bytes::from("two"))]
    );
    let mut keys = store.keys_with_prefix("sj_").await?;
    keys.sort();
    assert_eq!(keys, ["sj_1", "sj_2", "sj_head"]);
    Ok(())
}

/// Every journal write carries the lease: under another's lease nothing
/// lands and the gate closes, as for any fenced write.
#[nativelink_test]
async fn journal_writes_under_another_lease_are_refused() -> Result<(), Error> {
    let (store, fake, leadership) = leading().await?;
    let ours = leadership.token().expect("leading");
    store.fenced_string_set("ss_current", b"a 0 0 0 0").await?;
    fake.set_string("sl_", "pod-b/1 2 10.0.0.6:9090");
    let refused = store
        .journal_append("sj_1", "sj_head", 1, b"one")
        .await
        .unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(leadership.token(), None, "the gate is still open");
    assert_eq!(fake.string("sj_1"), None);
    for attempt in 0..2 {
        assert!(leadership.extend(&ours, leadership.gate(), Instant::now() + GATE));
        let refused = if attempt == 0 {
            store.fenced_string_set("ss_current", b"b 0 0 0 0").await
        } else {
            store.fenced_unlink(&["ss_current".into()]).await
        };
        assert!(is_not_leader(&refused.unwrap_err()));
    }
    assert_eq!(fake.string("ss_current").as_deref(), Some("a 0 0 0 0"));
    Ok(())
}

/// Out of memory an append is refused as `ResourceExhausted`, which the
/// journal tells apart, while a delete still frees space; a demoted primary
/// is evidence to step down on.
#[nativelink_test]
async fn out_of_memory_refuses_an_append_but_not_a_delete() -> Result<(), Error> {
    let (store, fake, _leadership) = leading().await?;
    store.journal_append("sj_1", "sj_head", 1, b"one").await?;
    fake.set_out_of_memory(true);
    let full = store
        .journal_append("sj_2", "sj_head", 2, b"two")
        .await
        .unwrap_err();
    assert_eq!(full.code, Code::ResourceExhausted, "{full:?}");
    store.fenced_unlink(&["sj_1".into()]).await?;
    assert_eq!(fake.string("sj_1"), None);
    fake.set_out_of_memory(false);
    // On the connection it had, and again on one the store re-resolved.
    fake.fail_commands("EVALSHA", Some("sj_"), Fault::ReadOnly, Some(2));
    let demoted = store
        .journal_append("sj_2", "sj_head", 2, b"two")
        .await
        .unwrap_err();
    assert!(is_not_the_master(&demoted), "{demoted:?}");
    Ok(())
}

/// What the journal asks of the server about itself.
#[nativelink_test]
async fn the_store_reads_its_memory_and_eviction_policy() -> Result<(), Error> {
    let (store, fake) = store_on_fake().await?;
    fake.set_memory(700, 1_000);
    fake.set_eviction_policy("allkeys-lru");
    let memory = store.info("memory").await?;
    assert!(memory.contains("used_memory:700"), "{memory}");
    assert!(memory.contains("maxmemory:1000"), "{memory}");
    assert_eq!(
        store.config_get("maxmemory-policy").await?.as_deref(),
        Some("allkeys-lru")
    );
    assert_eq!(store.config_get("no-such-setting").await?, None);
    Ok(())
}

/// Redis 6 cannot compile a script that declares flags, and Redis 7 out of
/// memory refuses the plain acquire's `SET`: the lease is taken on each,
/// renewed and released.
#[nativelink_test]
async fn the_lease_is_taken_on_redis_6_and_on_redis_7_out_of_memory() -> Result<(), Error> {
    for (version, out_of_memory) in [("6.2.24", false), ("7.4.1", true)] {
        let fake = Fake::new();
        fake.set_redis_version(version);
        let (store, fake) = store_on(fake).await?;
        fake.set_out_of_memory(out_of_memory);
        let taken = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
        assert!(taken.ours, "{version}");
        assert_eq!(
            store.renew_lease(&taken.value, TTL, CONFIRM).await?,
            Some(1),
            "{version}"
        );
        store.release_lease(&taken.value).await?;
        assert_eq!(fake.string("sl_"), None, "{version}");
    }
    Ok(())
}

/// The store learns the server's version as it connects, so the lease's
/// first try waits on nothing but the lease.
#[nativelink_test]
async fn the_version_is_read_as_the_store_connects() -> Result<(), Error> {
    let (store, fake) = store_on_fake().await?;
    fake.reset_command_counts();
    assert!(
        store
            .acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM)
            .await?
            .ours
    );
    assert_eq!(fake.command_counts().get("INFO"), None);
    Ok(())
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

/// A sentinel's answers when it names the master on `port`.
fn sentinel_naming(port: u16) -> HashMap<String, String> {
    let mut sentinel = fake_redis_sentinel_stream("master", port);
    let field = |name: &str, value: String| {
        (
            Value::BulkString(name.as_bytes().to_vec()),
            Value::BulkString(value.into_bytes()),
        )
    };
    add_to_response(
        &mut sentinel,
        redis::cmd("SENTINEL").arg("MASTER").arg("master"),
        vec![Value::Map(vec![
            field("ip", "127.0.0.1".to_string()),
            field("port", port.to_string()),
        ])],
    );
    sentinel
}

/// After a failover the lease connection, dialed again, reaches the new
/// master while the data connection still lags on the old one. Sentinels
/// naming the new master say nothing against the master the lease is on.
#[nativelink_test]
async fn sentinels_naming_the_lease_connections_master_are_no_evidence() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let (old, new) = (Fake::new(), Fake::new());
    old.set_clock(MockClock::time);
    new.set_clock(MockClock::time);
    let old_port = old.clone().run().await;
    let new_port = new.clone().run().await;
    let sentinel = Arc::new(std::sync::Mutex::new(sentinel_naming(old_port)));
    let sentinel_port = make_fake_redis_with_shared_responses(sentinel.clone()).await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis+sentinel://127.0.0.1:{sentinel_port}/")],
        mode: RedisMode::Sentinel,
        ..Default::default()
    })
    .await?;

    *sentinel.lock().unwrap() = sentinel_naming(new_port);
    let before = new.commands_total();
    store.check_lease_master(Duration::from_secs(1)).await?;
    assert!(
        new.commands_total() > before,
        "the lease connection is not on the new master"
    );
    store.update_data(Plain("alive"), None).await?;
    assert_eq!(data_of(&old, "ck_record").as_deref(), Some(&b"alive"[..]));
    Ok(())
}

/// A TCP relay to the fake whose port `target` holds as each connection
/// opens: a connection made earlier stays on the server it reached, as a
/// handle that reconnected on its own to an old master's address does,
/// while a new one reaches the server named now.
async fn relay(target: Arc<AtomicU16>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port for the relay");
    let port = listener.local_addr().expect("the relay's port").port();
    background_spawn!("relay", async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            let to = target.load(Ordering::Acquire);
            background_spawn!("relay_connection", async move {
                if let Ok(mut outbound) = TcpStream::connect(("127.0.0.1", to)).await {
                    drop(copy_bidirectional(&mut inbound, &mut outbound).await);
                }
            });
        }
    });
    port
}

/// The lease value this process leads under on the other side of a
/// failover.
const OURS: &str = "pod-a/1 7 10.0.0.5:9090";

/// A store whose connections so far, the lease connection included, reach
/// an empty server at the address it was given, while a new connection
/// reaches the master, as after a failover in which the old master came
/// back empty at its address. The master holds `on_master` as the lease;
/// the store's writes carry `OURS`.
async fn store_across_a_failover(
    on_master: &str,
) -> Result<(Arc<Store>, Fake, Fake, Arc<Leadership>), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let (stale, master) = (Fake::new(), Fake::new());
    stale.set_clock(MockClock::time);
    master.set_clock(MockClock::time);
    let stale_port = stale.clone().run().await;
    let master_port = master.clone().run().await;
    let target = Arc::new(AtomicU16::new(stale_port));
    let port = relay(target.clone()).await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        ..Default::default()
    })
    .await?;
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    store.check_lease_master(Duration::from_secs(1)).await?;
    target.store(master_port, Ordering::Release);
    master.set_string("sl_", on_master);
    assert!(leadership.extend(&Arc::from(OURS), leadership.gate(), Instant::now() + GATE));
    Ok((store, stale, master, leadership))
}

/// A write the empty server refuses is asked again of the master, where
/// the lease is this process's: it lands there and the gate stays open.
/// So for a plain write, a versioned one and a journal's.
#[nativelink_test]
async fn a_write_refused_by_a_server_the_store_no_longer_resolves_lands_on_the_master()
-> Result<(), Error> {
    let (store, stale, master, leadership) = store_across_a_failover(OURS).await?;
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
    assert_eq!(
        data_of(&master, "aa_record").as_deref(),
        Some(&b"first"[..])
    );
    assert_eq!(stale.fence_refusals(), 1);
    assert!(leadership.is_open());

    let (store, stale, master, leadership) = store_across_a_failover(OURS).await?;
    store.fenced_string_set("js_pointer", b"7").await?;
    assert_eq!(master.string("js_pointer").as_deref(), Some("7"));
    assert_eq!(stale.fence_refusals(), 1);
    assert!(leadership.is_open());
    Ok(())
}

/// The master refusing it too is the refusal: the gate closes.
#[nativelink_test]
async fn a_refusal_the_master_repeats_closes_the_gate() -> Result<(), Error> {
    let (store, _stale, master, leadership) =
        store_across_a_failover("pod-b/1 8 10.0.0.6:9090").await?;
    let refused = store.update_data(Plain("alive"), None).await.unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(master.fence_refusals(), 1);
    assert_eq!(leadership.token(), None, "the gate is still open");
    Ok(())
}

/// A renewal the empty server finds no lease for is asked again of the
/// master, where it lands.
#[nativelink_test]
async fn a_renewal_with_no_lease_on_a_server_the_store_no_longer_resolves_lands_on_the_master()
-> Result<(), Error> {
    let (store, _stale, master, _leadership) = store_across_a_failover(OURS).await?;
    MockClock::advance(Duration::from_secs(5));
    assert!(store.renew_lease(OURS, TTL, CONFIRM).await?.is_some());
    assert_eq!(master.time_to_live("sl_"), Some(TTL));
    Ok(())
}

/// A standby whose lease connection reaches the empty server takes nothing
/// there: the take is asked again of the master, where the lease is held.
#[nativelink_test]
async fn a_take_on_a_server_the_store_no_longer_resolves_is_not_a_take() -> Result<(), Error> {
    let (store, _stale, _master, _leadership) = store_across_a_failover(OURS).await?;
    let lease = store.acquire_lease("pod-b/2", TTL, ADMIN, CONFIRM).await?;
    assert!(!lease.ours, "{lease:?}");
    assert_eq!(lease.value, OURS);
    Ok(())
}

/// A re-resolved master takes the lease connection with it: once a write
/// has moved the store to the master, the next renewal sends nothing to
/// the old server.
#[nativelink_test]
async fn a_re_resolved_master_takes_the_lease_connection_with_it() -> Result<(), Error> {
    let (store, stale, _master, _leadership) = store_across_a_failover(OURS).await?;
    store
        .update_data(
            Versioned {
                version: 0,
                data: "first",
            },
            None,
        )
        .await?;
    let sent = stale.commands_total();
    assert!(store.renew_lease(OURS, TTL, CONFIRM).await?.is_some());
    assert_eq!(
        stale.commands_total(),
        sent,
        "the renewal tried the old server"
    );
    Ok(())
}

/// A lease command its caller gave up on, as the lease task does at its
/// deadline, leaves no error for the store to see: the next one dials
/// again rather than wait on a connection that answers nothing.
#[nativelink_test]
async fn a_lease_command_given_up_on_dials_again() -> Result<(), Error> {
    let (store, stale, _master, _leadership) = store_across_a_failover(OURS).await?;
    stale.set_latency(Some(Duration::from_hours(1)));
    assert!(
        tokio::time::timeout(
            Duration::from_millis(200),
            store.renew_lease(OURS, TTL, CONFIRM)
        )
        .await
        .is_err()
    );
    let renewed = tokio::time::timeout(
        Duration::from_secs(5),
        store.renew_lease(OURS, TTL, CONFIRM),
    )
    .await;
    assert!(matches!(renewed, Ok(Ok(Some(_)))), "{renewed:?}");
    Ok(())
}

/// Demotion evidence from a server the store no longer resolves is asked
/// again of the master: a renewal and a journal's write answered
/// `READONLY` there land on the master, and `ROLE` answered as a replica
/// there is answered as the master on a connection dialed now.
#[nativelink_test]
async fn a_demotion_seen_on_a_server_the_store_no_longer_resolves_is_not_evidence()
-> Result<(), Error> {
    let (store, stale, master, _leadership) = store_across_a_failover(OURS).await?;
    stale.fail_commands("EVALSHA", None, Fault::ReadOnly, None);
    assert!(store.renew_lease(OURS, TTL, CONFIRM).await?.is_some());
    assert_eq!(master.time_to_live("sl_"), Some(TTL));

    let (store, stale, master, leadership) = store_across_a_failover(OURS).await?;
    stale.fail_commands("EVALSHA", None, Fault::ReadOnly, None);
    store.fenced_string_set("js_pointer", b"7").await?;
    assert_eq!(master.string("js_pointer").as_deref(), Some("7"));
    assert!(leadership.is_open());

    let (store, stale, _master, _leadership) = store_across_a_failover(OURS).await?;
    stale.set_replica_role(true);
    store.check_lease_master(Duration::from_secs(1)).await?;
    Ok(())
}

/// A write sent under one lease value and refused after this process took
/// the lease again, under a new value, closes no gate: the refusal is the
/// earlier term's, and the new term leads on.
#[nativelink_test]
async fn a_refusal_of_an_earlier_terms_write_leaves_the_new_terms_gate_open() -> Result<(), Error> {
    let (store, fake, leadership) = leading().await?;
    fake.set_latency(Some(Duration::from_millis(500)));
    let writing = {
        let store = store.clone();
        background_spawn!("write", async move {
            store.update_data(Plain("late"), None).await
        })
    };
    tokio::task::yield_now().await;
    let next: Arc<str> = Arc::from("pod-a/2 9 10.0.0.5:9090");
    fake.set_string("sl_", &next);
    assert!(leadership.extend(&next, leadership.gate(), Instant::now() + GATE));
    let refused = writing
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?
        .unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(leadership.token(), Some(next), "the new term's gate closed");
    Ok(())
}

/// A primary cut off with its leader from the other sentinels, as by a
/// partition: the one sentinel in reach still names it, which is no
/// evidence either way, so the check finds nothing and says the others are
/// out of reach. Once they answer, naming the master they promoted, the
/// primary is not the master.
#[nativelink_test]
async fn sentinels_out_of_reach_are_no_evidence_until_they_answer() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let (old, new) = (Fake::new(), Fake::new());
    old.set_clock(MockClock::time);
    let old_port = old.clone().run().await;
    let new_port = new.clone().run().await;
    let closed = TcpListener::bind("127.0.0.1:0")
        .await
        .and_then(|listener| listener.local_addr())
        .expect("a port to close")
        .port();
    let cut = [
        Arc::new(AtomicU16::new(closed)),
        Arc::new(AtomicU16::new(closed)),
    ];
    let mut peers = Vec::new();
    for target in &cut {
        let port = relay(target.clone()).await;
        peers.push(Value::Map(vec![
            (
                Value::BulkString(b"ip".to_vec()),
                Value::BulkString(b"127.0.0.1".to_vec()),
            ),
            (
                Value::BulkString(b"port".to_vec()),
                Value::BulkString(port.to_string().into_bytes()),
            ),
        ]));
    }
    let mut sentinel = sentinel_naming(old_port);
    sentinel.remove("*3\r\n$8\r\nSENTINEL\r\n$9\r\nSENTINELS\r\n");
    add_to_response(
        &mut sentinel,
        redis::cmd("SENTINEL").arg("SENTINELS").arg("master"),
        vec![Value::Array(peers)],
    );
    let sentinel_port = make_fake_redis_with_responses(sentinel).await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis+sentinel://127.0.0.1:{sentinel_port}/")],
        mode: RedisMode::Sentinel,
        ..Default::default()
    })
    .await?;

    store.check_lease_master(Duration::from_secs(1)).await?;
    assert!(logs_contain(
        "Leading on with no majority of the sentinels in reach"
    ));

    for target in &cut {
        let port = make_fake_redis_with_responses(sentinel_naming(new_port)).await;
        target.store(port, Ordering::Release);
    }
    let err = store
        .check_lease_master(Duration::from_secs(1))
        .await
        .expect_err("the sentinels name another master");
    assert!(is_not_the_master(&err), "{err:?}");
    Ok(())
}
