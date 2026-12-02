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

//! The scheduler lease and fence scripts as written, run by a real Redis.
//! The fake runs stand-ins for them, so only this sees the Lua itself.
//! Skipped unless `NATIVELINK_TEST_REDIS_URL` names a Redis primary, for
//! example `redis://localhost:6379`; the sentinel case also needs
//! `NATIVELINK_TEST_REDIS_SENTINEL_URL`, a sentinel watching that primary
//! as `master`, for example `redis+sentinel://localhost:26379/`, and runs
//! `NATIVELINK_TEST_REDIS_RESTART_COMMAND`, when set, to restart that
//! primary in place; run one test at a time then, as the restart cuts off
//! the others.

use core::time::Duration;
use std::borrow::Cow;
use std::sync::Arc;

use bytes::Bytes;
use nativelink_config::stores::{RedisMode, RedisSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_store::redis_store::{RedisStore, StandardRedisManager};
use nativelink_util::leadership::{Leadership, is_not_leader};
use nativelink_util::store_trait::{
    FalseValue, SchedulerCurrentVersionProvider, SchedulerStore, SchedulerStoreDataProvider,
    SchedulerStoreKeyProvider, StoreKey, TrueValue,
};
use pretty_assertions::assert_eq;
use redis::aio::ConnectionManager;
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(30);
const CONFIRM: Duration = Duration::from_millis(500);
const ADMIN: &str = "http://10.0.0.5:9091";

/// Raw access to the real Redis, under the store's key prefix.
struct Real {
    redis: redis::aio::MultiplexedConnection,
    prefix: String,
}

/// A store on the real Redis under a prefix of its own, or `None` to skip.
type Store = RedisStore<ConnectionManager, StandardRedisManager<ConnectionManager>>;

async fn real() -> Result<Option<(Arc<Store>, Real)>, Error> {
    let Ok(url) = std::env::var("NATIVELINK_TEST_REDIS_URL") else {
        eprintln!("NATIVELINK_TEST_REDIS_URL is not set; skipping");
        return Ok(None);
    };
    let prefix = format!("lease-test-{}-", uuid::Uuid::new_v4().simple());
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![url.clone()],
        key_prefix: prefix.clone(),
        ..Default::default()
    })
    .await?;
    let redis = redis::Client::open(url)
        .map_err(|err| make_err!(Code::Internal, "{err}"))?
        .get_multiplexed_async_connection()
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    Ok(Some((store, Real { redis, prefix })))
}

impl Real {
    async fn set(&mut self, key: &str, value: &str) -> Result<(), Error> {
        redis::cmd("SET")
            .arg(format!("{}{key}", self.prefix))
            .arg(value)
            .query_async::<()>(&mut self.redis)
            .await
            .map_err(|err| make_err!(Code::Internal, "{err}"))
    }

    async fn get(&mut self, key: &str) -> Result<Option<String>, Error> {
        redis::cmd("GET")
            .arg(format!("{}{key}", self.prefix))
            .query_async(&mut self.redis)
            .await
            .map_err(|err| make_err!(Code::Internal, "{err}"))
    }

    async fn pttl(&mut self, key: &str) -> Result<i64, Error> {
        redis::cmd("PTTL")
            .arg(format!("{}{key}", self.prefix))
            .query_async(&mut self.redis)
            .await
            .map_err(|err| make_err!(Code::Internal, "{err}"))
    }

    async fn config(&mut self, name: &str, value: Option<&str>) -> Result<String, Error> {
        let mut command = redis::cmd("CONFIG");
        if let Some(value) = value {
            command.arg("SET").arg(name).arg(value);
            command
                .query_async::<()>(&mut self.redis)
                .await
                .map_err(|err| make_err!(Code::Internal, "{err}"))?;
            return Ok(value.to_string());
        }
        let pair: Vec<String> = command
            .arg("GET")
            .arg(name)
            .query_async(&mut self.redis)
            .await
            .map_err(|err| make_err!(Code::Internal, "{err}"))?;
        Ok(pair[1].clone())
    }

    /// Puts the server past `maxmemory` with `noeviction`, answering what
    /// to restore: every other test on this server sees it meanwhile.
    async fn run_out_of_memory(&mut self) -> Result<(String, String), Error> {
        let saved = (
            self.config("maxmemory", None).await?,
            self.config("maxmemory-policy", None).await?,
        );
        self.config("maxmemory-policy", Some("noeviction")).await?;
        self.config("maxmemory", Some("1")).await?;
        Ok(saved)
    }

    async fn restore_memory(&mut self, (maxmemory, policy): (String, String)) -> Result<(), Error> {
        self.config("maxmemory", Some(&maxmemory)).await?;
        self.config("maxmemory-policy", Some(&policy))
            .await
            .map(drop)
    }

    async fn hget(&mut self, key: &str, field: &str) -> Result<Option<Vec<u8>>, Error> {
        redis::cmd("HGET")
            .arg(format!("{}{key}", self.prefix))
            .arg(field)
            .query_async(&mut self.redis)
            .await
            .map_err(|err| make_err!(Code::Internal, "{err}"))
    }
}

/// The lease as the scripts keep it: the first acquire makes generation 1
/// with the TTL asked for, a second token is told the holder's value, the
/// holder's token sent again is recognised and its TTL counted again (a
/// lost reply recovered), a renewal of a value no longer the lease's changes
/// nothing, and only the holder's release deletes it.
#[nativelink_test]
async fn the_lease_scripts_keep_one_holder() -> Result<(), Error> {
    let Some((store, mut real)) = real().await? else {
        return Ok(());
    };
    let first = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(first.ours);
    assert_eq!(first.value, format!("pod-a/1 1 {ADMIN}"));
    let other = store.acquire_lease("pod-b/1", TTL, ADMIN, CONFIRM).await?;
    assert!(!other.ours);
    assert_eq!(other.value, first.value);

    redis::cmd("PEXPIRE")
        .arg(format!("{}sl_", real.prefix))
        .arg(1_000)
        .query_async::<()>(&mut real.redis)
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let again = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(again.ours);
    assert_eq!(again.value, first.value);
    assert!(
        real.pttl("sl_").await? > 1_000,
        "the recovered acquire kept the old TTL"
    );

    assert!(
        store
            .renew_lease(&first.value, TTL, CONFIRM)
            .await?
            .is_some()
    );
    assert_eq!(
        store
            .renew_lease("pod-z/9 7 elsewhere", TTL, CONFIRM)
            .await?,
        None
    );
    store.release_lease("pod-z/9 7 elsewhere").await?;
    assert_eq!(real.get("sl_").await?, Some(first.value.clone()));
    store.release_lease(&first.value).await?;
    assert_eq!(real.get("sl_").await?, None);
    Ok(())
}

/// What `WAIT` counts is a measurement: the lease is taken and renewed on
/// the primary whatever it says, as on a standalone Redis, which has no
/// replica at all.
#[nativelink_test]
async fn the_lease_is_the_primarys_whatever_its_replicas() -> Result<(), Error> {
    let Some((store, mut real)) = real().await? else {
        return Ok(());
    };
    let replication: String = redis::cmd("INFO")
        .arg("replication")
        .query_async(&mut real.redis)
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let alone = replication
        .lines()
        .any(|line| line.trim() == "connected_slaves:0");
    let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(lease.ours);
    let renewed = store.renew_lease(&lease.value, TTL, CONFIRM).await?;
    if alone {
        assert_eq!(lease.replicas, 0);
        assert_eq!(renewed, Some(0));
    } else {
        assert!(renewed.is_some());
    }
    store.release_lease(&lease.value).await?;
    Ok(())
}

/// The lease is taken on the Redis given, whichever its version: on 7 and
/// later also while it is out of memory, where a plain write is refused.
/// `NATIVELINK_TEST_REDIS_MAJOR`, when set, is the major version it must
/// report, so a run is known to have covered the version it meant to.
/// The out-of-memory case lowers `maxmemory` for a moment: run the tests
/// one at a time against a Redis of their own.
#[nativelink_test]
async fn the_lease_is_taken_on_this_redis_and_out_of_memory_on_7() -> Result<(), Error> {
    let Some((store, mut real)) = real().await? else {
        return Ok(());
    };
    let server: String = redis::cmd("INFO")
        .arg("server")
        .query_async(&mut real.redis)
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    let major: u32 = server
        .lines()
        .find_map(|line| line.strip_prefix("redis_version:"))
        .and_then(|version| version.split('.').next()?.trim().parse().ok())
        .expect("INFO server names the version");
    if let Ok(expected) = std::env::var("NATIVELINK_TEST_REDIS_MAJOR") {
        assert_eq!(major.to_string(), expected.trim());
    }
    let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(lease.ours, "on Redis {major}");
    store.release_lease(&lease.value).await?;
    if major < 7 {
        return Ok(());
    }
    let saved = real.run_out_of_memory().await?;
    let refused = real.set("plain", "x").await;
    let taken = store.acquire_lease("pod-a/2", TTL, ADMIN, CONFIRM).await;
    real.restore_memory(saved).await?;
    assert!(
        refused.is_err_and(|err| err.message_string().contains("OOM")),
        "the server was not out of memory"
    );
    let taken = taken?;
    assert!(taken.ours);
    store.release_lease(&taken.value).await?;
    Ok(())
}

/// The journal's scripts as written: a batch lands once however often it
/// is sent and a late retry leaves the head where it is; the string set
/// and the delete land under the lease and not under another's; out of
/// memory the append is refused and the delete is not.
#[nativelink_test]
async fn the_journal_scripts_append_once_and_refuse_a_replaced_leader() -> Result<(), Error> {
    let Some((store, mut real)) = real().await? else {
        return Ok(());
    };
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    let ours: Arc<str> = Arc::from(lease.value.as_str());
    assert!(leadership.extend(&ours, leadership.gate(), Instant::now() + TTL));
    assert_eq!(store.journal_append("sj_1", "sj_head", 1, b"one").await?, 0);
    assert_eq!(store.journal_append("sj_2", "sj_head", 2, b"two").await?, 1);
    assert_eq!(store.journal_append("sj_1", "sj_head", 1, b"one").await?, 2);
    assert_eq!(real.get("sj_head").await?.as_deref(), Some("2"));
    store.fenced_string_set("ss_current", b"a 0 0 0 0").await?;
    store.fenced_unlink(&["sj_1".into()]).await?;
    assert_eq!(
        store
            .get_strings(&["sj_1".into(), "sj_2".into(), "ss_current".into()])
            .await?,
        vec![
            None,
            Some(Bytes::from("two")),
            Some(Bytes::from("a 0 0 0 0"))
        ]
    );
    let mut keys = store.keys_with_prefix("sj_").await?;
    keys.sort();
    assert_eq!(keys, ["sj_2", "sj_head"]);

    real.set("sl_", "pod-b/1 2 http://10.0.0.6:9091").await?;
    let refused = store.journal_append("sj_3", "sj_head", 3, b"three").await;
    assert!(is_not_leader(&refused.unwrap_err()));
    assert!(leadership.extend(&ours, leadership.gate(), Instant::now() + TTL));
    assert!(is_not_leader(
        &store
            .fenced_string_set("ss_current", b"b 0 0 0 0")
            .await
            .unwrap_err()
    ));
    assert!(leadership.extend(&ours, leadership.gate(), Instant::now() + TTL));
    assert!(is_not_leader(
        &store.fenced_unlink(&["sj_2".into()]).await.unwrap_err()
    ));
    assert_eq!(real.get("sj_3").await?, None);
    assert_eq!(real.get("sj_2").await?.as_deref(), Some("two"));
    assert_eq!(real.get("ss_current").await?.as_deref(), Some("a 0 0 0 0"));

    real.set("sl_", &ours).await?;
    assert!(leadership.extend(&ours, leadership.gate(), Instant::now() + TTL));
    let saved = real.run_out_of_memory().await?;
    let full = store.journal_append("sj_3", "sj_head", 3, b"three").await;
    let freed = store.fenced_unlink(&["sj_2".into()]).await;
    real.restore_memory(saved).await?;
    let full = full.unwrap_err();
    assert_eq!(full.code, Code::ResourceExhausted, "{full:?}");
    freed?;
    assert_eq!(real.get("sj_2").await?, None);
    Ok(())
}

/// What the import of the previous scheduler backend reads, on a real
/// Redis: hashes in one round trip, and the search indexes, of which a
/// server without the search module has none rather than an error.
#[nativelink_test]
async fn the_import_reads_hashes_and_indexes_on_this_redis() -> Result<(), Error> {
    let Some((store, mut real)) = real().await? else {
        return Ok(());
    };
    redis::cmd("HSET")
        .arg(format!("{}aa_one", real.prefix))
        .arg("data")
        .arg("{}")
        .arg("version")
        .arg("3")
        .query_async::<()>(&mut real.redis)
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    assert_eq!(
        store
            .hash_fields(&["aa_one".into(), "aa_two".into()], &["data", "version"])
            .await?,
        vec![
            vec![Some(Bytes::from("{}")), Some(Bytes::from("3"))],
            vec![None, None]
        ]
    );
    store.search_indexes().await?;
    Ok(())
}

/// Under a real sentinel, a primary with no replica takes and renews the
/// lease, and the sentinel names it the master: no evidence against it.
/// Restarted in place, the primary keeps its address while the sentinel
/// reports its old run id for a while: still no evidence.
#[nativelink_test]
async fn a_real_sentinel_primary_with_no_replica_leads_and_is_named_the_master() -> Result<(), Error>
{
    let Ok(url) = std::env::var("NATIVELINK_TEST_REDIS_SENTINEL_URL") else {
        eprintln!("NATIVELINK_TEST_REDIS_SENTINEL_URL is not set; skipping");
        return Ok(());
    };
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![url],
        mode: RedisMode::Sentinel,
        key_prefix: format!("lease-test-{}-", uuid::Uuid::new_v4().simple()),
        ..Default::default()
    })
    .await?;
    let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(lease.ours);
    assert_eq!(lease.replicas, 0);
    assert_eq!(
        store.renew_lease(&lease.value, TTL, CONFIRM).await?,
        Some(0)
    );
    store.check_lease_master(Duration::from_secs(2)).await?;
    if let Ok(restart) = std::env::var("NATIVELINK_TEST_REDIS_RESTART_COMMAND") {
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(restart)
            .status()
            .map_err(|err| make_err!(Code::Internal, "{err}"))?;
        assert!(status.success(), "the restart failed: {status}");
        // The restart lost the lease with everything else.
        let again = loop {
            if let Ok(lease) = store.acquire_lease("pod-a/2", TTL, ADMIN, CONFIRM).await {
                break lease;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(again.ours);
        store.check_lease_master(Duration::from_secs(2)).await?;
        store.release_lease(&again.value).await?;
        return Ok(());
    }
    store.release_lease(&lease.value).await?;
    Ok(())
}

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

/// The fenced writes as the scripts make them: they land while the lease
/// is the writer's, a version that moved is a conflict, and once another
/// holds the lease both kinds of write are refused with nothing written.
#[nativelink_test]
async fn the_fenced_scripts_refuse_a_replaced_leader() -> Result<(), Error> {
    let Some((store, mut real)) = real().await? else {
        return Ok(());
    };
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    let lease = store.acquire_lease("pod-a/1", TTL, ADMIN, CONFIRM).await?;
    assert!(leadership.extend(
        &Arc::from(lease.value.as_str()),
        leadership.gate(),
        Instant::now() + TTL
    ));
    assert_eq!(
        store
            .update_data(
                Versioned {
                    version: 0,
                    data: "first",
                },
                None,
            )
            .await?,
        Some(1)
    );
    assert_eq!(
        store
            .update_data(
                Versioned {
                    version: 0,
                    data: "stale",
                },
                None,
            )
            .await?,
        None,
        "a version that moved is a conflict"
    );
    assert_eq!(store.update_data(Plain("alive"), None).await?, Some(0));

    real.set("sl_", "pod-b/1 2 http://10.0.0.6:9091").await?;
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
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(
        real.hget("aa_record", "data").await?.as_deref(),
        Some(&b"first"[..])
    );
    assert_eq!(leadership.token(), None);
    // The gate is closed now; reopened, the plain write meets the script's
    // own check.
    assert!(leadership.extend(
        &Arc::from(lease.value.as_str()),
        leadership.gate(),
        Instant::now() + TTL
    ));
    let refused = store.update_data(Plain("again"), None).await.unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(
        real.hget("ck_record", "data").await?.as_deref(),
        Some(&b"alive"[..])
    );
    Ok(())
}
