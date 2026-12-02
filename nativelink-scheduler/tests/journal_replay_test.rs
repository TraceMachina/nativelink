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

//! The records the memory backend writes, replayed into another: the same
//! operations at the same versions, reachable under the same client ids,
//! however often a record is applied.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::stores::EvictionPolicy;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_scheduler::awaited_action_db::{
    AwaitedAction, AwaitedActionDb, AwaitedActionSubscriber,
};
use nativelink_scheduler::fleet_census::{FleetCensus, MAX_CENSUS_SHAPES};
use nativelink_scheduler::journal::{JournalSink, Replayed, SnapshotCursor, SnapshotSource};
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_scheduler::platform_property_manager::PlatformPropertyManager;
use nativelink_scheduler::pod_facts::{Drain, DrainSource, ReplayedPod, replayed_pods};
use nativelink_util::action_messages::{ActionStage, ActionState, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::{InstantWrapper, MockInstantWrapped};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use pretty_assertions::assert_eq;
use tokio::sync::Notify;
use utils::scheduler_utils::make_base_action_info;

mod utils {
    pub(crate) mod scheduler_utils;
}

/// Keeps every record pushed, each at once durable.
#[derive(Debug, Default)]
struct Lines(Mutex<Vec<String>>);

#[async_trait]
impl JournalSink for Lines {
    fn push(&self, lines: Vec<String>) -> u64 {
        let mut kept = self.0.lock().unwrap();
        kept.extend(lines);
        kept.len() as u64
    }

    async fn durable(&self, _ticket: u64) -> Result<(), Error> {
        Ok(())
    }

    async fn read(&self) -> Result<Replayed, Error> {
        Ok(replay(&self.0.lock().unwrap()))
    }

    fn begin(&self, _source: Arc<dyn SnapshotSource>) {}
}

type Db = MemoryAwaitedActionDb<MockInstantWrapped, fn() -> MockInstantWrapped>;

const RETAIN: u32 = 60;

fn db(journal: Option<Arc<dyn JournalSink>>) -> Db {
    MemoryAwaitedActionDb::new_with_journal(
        &EvictionPolicy {
            max_seconds: RETAIN,
            ..Default::default()
        },
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationIdFn::default(),
        journal,
    )
}

const fn digest(n: u8) -> DigestInfo {
    DigestInfo::new([n; 32], 1)
}

async fn add(db: &Db, client: &str, action: u8) -> Result<AwaitedAction, Error> {
    let subscriber = db
        .add_action(
            OperationId::from(client),
            make_base_action_info(
                UNIX_EPOCH + Duration::from_secs(u64::from(action)),
                digest(action),
            ),
            Duration::from_mins(1),
        )
        .await?;
    subscriber.borrow().await
}

/// What a client sees of its operation: the operation, its version and
/// its stage, or `None` when the client id names nothing.
async fn seen(db: &Db, client: &str) -> Result<Option<(OperationId, i64, String)>, Error> {
    let Some(subscriber) = db
        .get_awaited_action_by_id(&OperationId::from(client))
        .await?
    else {
        return Ok(None);
    };
    let action = subscriber.borrow().await?;
    let json = serde_json::to_value(&action).unwrap();
    Ok(Some((
        action.operation_id().clone(),
        json["version"].as_i64().unwrap(),
        format!("{:?}", action.state().stage),
    )))
}

async fn executing(db: &Db, mut action: AwaitedAction) -> Result<(), Error> {
    let state = Arc::new(ActionState {
        stage: ActionStage::Executing,
        last_transition_timestamp: SystemTime::now(),
        client_operation_id: action.operation_id().clone(),
        action_digest: action.action_info().digest(),
    });
    action.worker_set_state(state, MockInstantWrapped::default().now());
    db.update_awaited_action(action).await
}

fn replay(lines: &[String]) -> Replayed {
    let mut replayed = Replayed::default();
    for line in lines {
        replayed.apply(line);
    }
    replayed
}

/// Lets the db's event task run what was sent to it.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// A run's records rebuild its state in another db: each client id names
/// the same operation at the same version and stage, a client that joined
/// an operation included, and a new client of the same action joins it
/// rather than queueing a second.
#[nativelink_test]
async fn replaying_the_records_of_a_run_rebuilds_its_state() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let lines = Arc::new(Lines::default());
    let live = db(Some(lines.clone()));
    let first = add(&live, "client-a", 1).await?;
    add(&live, "client-b", 1).await?;
    add(&live, "client-c", 2).await?;
    executing(&live, first).await?;

    let replayed = db(None);
    let records = replay(&lines.0.lock().unwrap());
    replayed.load(records).await;
    for client in ["client-a", "client-b", "client-c"] {
        let expected = seen(&live, client).await?;
        assert!(expected.is_some(), "{client}");
        assert_eq!(seen(&replayed, client).await?, expected, "{client}");
    }
    let joined = add(&replayed, "client-d", 1).await?;
    assert_eq!(
        Some(joined.operation_id().clone()),
        seen(&live, "client-a")
            .await?
            .map(|(operation, _, _)| operation)
    );
    assert_eq!(replayed.get_all_awaited_actions().await?.count().await, 2);
    Ok(())
}

/// A client recorded in a snapshot and again in the tail is one client:
/// once its entry goes, its operation goes too.
#[nativelink_test]
async fn a_client_in_the_snapshot_and_the_tail_counts_once() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let lines = Arc::new(Lines::default());
    let live = db(Some(lines.clone()));
    let action = add(&live, "client-a", 1).await?;
    let records = lines.0.lock().unwrap().clone();
    let twice: Vec<String> = records.iter().chain(&records).cloned().collect();

    let replayed = db(None);
    replayed.load(replay(&twice)).await;
    assert!(seen(&replayed, "client-a").await?.is_some());
    MockClock::advance(Duration::from_secs(u64::from(RETAIN) + 1));
    // A read evicts the expired entry, and the event task retires what it
    // named.
    assert_eq!(seen(&replayed, "client-a").await?, None);
    settle().await;
    assert!(
        replayed
            .get_by_operation_id(action.operation_id())
            .await?
            .is_none(),
        "the operation outlived its only client"
    );
    Ok(())
}

/// `client` and `gone` act by client id: a `gone` naming another
/// operation leaves the entry, and the last record of an id wins.
#[nativelink_test]
async fn a_gone_record_for_another_operation_leaves_the_entry() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let lines = Arc::new(Lines::default());
    let live = db(Some(lines.clone()));
    let first = add(&live, "client-a", 1).await?;
    let second = add(&live, "client-b", 2).await?;
    let mut records = lines.0.lock().unwrap().clone();
    records.push(format!("gone client-a {}", second.operation_id()));
    records.push(format!("gone client-b {}", second.operation_id()));

    let replayed = db(None);
    replayed.load(replay(&records)).await;
    assert_eq!(
        seen(&replayed, "client-a")
            .await?
            .map(|(operation, _, _)| operation),
        Some(first.operation_id().clone())
    );
    assert_eq!(seen(&replayed, "client-b").await?, None);
    assert!(
        replayed
            .get_by_operation_id(second.operation_id())
            .await?
            .is_none(),
        "an operation no client names was kept"
    );
    Ok(())
}

/// A record that does not read forgets its operation alone: its client
/// finds nothing, as a client of a lost operation does, and executes
/// again; every other operation replays.
#[nativelink_test]
async fn an_undecodable_record_forgets_only_its_operation() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let lines = Arc::new(Lines::default());
    let live = db(Some(lines.clone()));
    add(&live, "client-a", 1).await?;
    let broken = add(&live, "client-b", 2).await?;
    let mut records = lines.0.lock().unwrap().clone();
    records.push(format!("put {} {{\"version\":", broken.operation_id()));
    records.push("nonsense".to_string());

    let mut replayed_records = replay(&records);
    assert_eq!(replayed_records.undecodable(), 2);
    let replayed = db(None);
    replayed.load(core::mem::take(&mut replayed_records)).await;
    assert!(seen(&replayed, "client-a").await?.is_some());
    assert_eq!(seen(&replayed, "client-b").await?, None);
    Ok(())
}

/// Fact records of kinds this build does not know, as an image newer than
/// it writes, are skipped and counted apart: they raise no integrity
/// alarm, and everything else replays.
#[nativelink_test]
async fn a_fact_of_an_unknown_kind_is_skipped_quietly() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let lines = Arc::new(Lines::default());
    let live = db(Some(lines.clone()));
    let action = add(&live, "client-a", 1).await?;
    let mut records = lines.0.lock().unwrap().clone();
    records.insert(0, r#"fact quota pool-a {"workers":3}"#.to_string());
    records.push(r#"fact placement workers-7 {"zone":"a"}"#.to_string());

    let mut replayed_records = replay(&records);
    assert_eq!(replayed_records.undecodable(), 0);
    assert_eq!(replayed_records.skipped(), 2);
    let replayed = db(None);
    replayed.load(core::mem::take(&mut replayed_records)).await;
    assert_eq!(
        seen(&replayed, "client-a")
            .await?
            .map(|(operation, _, _)| operation),
        Some(action.operation_id().clone())
    );
    Ok(())
}

/// Replay keeps each operation's highest version whatever order its
/// records come in, as a fuzzy snapshot and its tail give them.
#[nativelink_test]
async fn the_highest_version_wins_in_any_order() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let lines = Arc::new(Lines::default());
    let live = db(Some(lines.clone()));
    let action = add(&live, "client-a", 1).await?;
    executing(&live, action).await?;
    let mut records = lines.0.lock().unwrap().clone();
    records.reverse();

    let replayed = db(None);
    replayed.load(replay(&records)).await;
    assert_eq!(
        seen(&replayed, "client-a").await?,
        seen(&live, "client-a").await?
    );
    Ok(())
}

/// Every operation replayed has its client's lease from the replay, so a
/// client that is still there has a whole timeout to come back.
#[nativelink_test]
async fn replay_arms_each_clients_lease_from_now() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let lines = Arc::new(Lines::default());
    let live = db(Some(lines.clone()));
    add(&live, "client-a", 1).await?;
    MockClock::advance(Duration::from_secs(30));

    let replayed = db(None);
    let records = replay(&lines.0.lock().unwrap());
    replayed.load(records).await;
    let action = replayed
        .get_awaited_action_by_id(&OperationId::from("client-a"))
        .await?
        .expect("replayed")
        .borrow()
        .await?;
    assert_eq!(
        serde_json::to_value(&action).unwrap()["last_client_keepalive_timestamp"],
        serde_json::to_value(MockInstantWrapped::default().now()).unwrap()
    );
    Ok(())
}

/// Pod facts replay by pod, the latest of each kind winning, so a drain a
/// later `null` deleted is gone. A body that does not read counts and
/// forgets no operation.
#[nativelink_test]
async fn pod_facts_replay_by_pod() -> Result<(), Error> {
    let mut replayed = replay(&[
        r#"fact busy pod-a {"last_busy_ms":7}"#.to_string(),
        r#"fact busy pod-a {"last_busy_ms":10}"#.to_string(),
        r#"fact drain pod-a {"since_ms":5,"source":"admin"}"#.to_string(),
        r#"fact drain pod-b {"since_ms":6,"source":"admin"}"#.to_string(),
        "fact drain pod-b null".to_string(),
        r#"fact drain pod-c {"since_ms":"soon","source":"admin"}"#.to_string(),
        "fact drain pod-d {not json".to_string(),
    ]);
    assert_eq!(replayed.undecodable(), 1);
    assert!(
        !replayed.is_partial(),
        "a pod fact that does not read loses no operation"
    );
    let pods = replayed_pods(replayed.take_facts("drain"), replayed.take_facts("busy"));
    assert_eq!(
        pods.get("pod-a"),
        Some(&ReplayedPod {
            drain: Some(Drain {
                since_ms: 5,
                source: DrainSource::Admin
            }),
            last_busy_ms: Some(10),
        })
    );
    assert!(!pods.contains_key("pod-b"));
    assert!(!pods.contains_key("pod-c"));
    assert!(!pods.contains_key("pod-d"));
    Ok(())
}

/// A drain whose source a newer image named is kept, as an operator's.
#[nativelink_test]
async fn a_drain_of_an_unknown_source_is_kept() -> Result<(), Error> {
    let mut replayed =
        replay(&[r#"fact drain pod-e {"since_ms":9,"source":"provisioner"}"#.to_string()]);
    let pods = replayed_pods(replayed.take_facts("drain"), replayed.take_facts("busy"));
    assert_eq!(
        pods.get("pod-e").and_then(|pod| pod.drain),
        Some(Drain {
            since_ms: 9,
            source: DrainSource::Admin
        })
    );
    Ok(())
}

/// A `put` cut short before its body forgets its operation, and the replay
/// says it may have lost state.
#[nativelink_test]
async fn a_put_cut_short_makes_the_replay_partial() -> Result<(), Error> {
    let replayed = replay(&["put operation-a".to_string()]);
    assert_eq!(replayed.undecodable(), 1);
    assert!(replayed.is_partial());
    Ok(())
}

/// Census records replay as the fact family has it: the latest body per key
/// wins, a `null` body removes the key, and none is skipped.
#[nativelink_test]
async fn census_records_keep_the_latest_body_per_key() -> Result<(), Error> {
    let mut replayed = replay(&[
        r#"fact census a {"last_seen_ms":1,"properties":{}}"#.to_string(),
        r#"fact census b {"last_seen_ms":2,"properties":{}}"#.to_string(),
        r#"fact census a {"last_seen_ms":3,"properties":{}}"#.to_string(),
        "fact census b null".to_string(),
    ]);
    assert_eq!(replayed.skipped(), 0);
    assert_eq!(replayed.undecodable(), 0);
    assert_eq!(
        replayed.take_facts("census"),
        HashMap::from([(
            "a".to_string(),
            r#"{"last_seen_ms":3,"properties":{}}"#.to_string()
        )])
    );
    Ok(())
}

fn census() -> Arc<FleetCensus> {
    Arc::new(FleetCensus::new(Arc::new(PlatformPropertyManager::new(
        HashMap::new(),
    ))))
}

fn pool(name: &str) -> PlatformProperties {
    PlatformProperties::new(HashMap::from([(
        "pool".to_string(),
        PlatformPropertyValue::Exact(name.to_string()),
    )]))
}

/// The census is journaled as its shapes enter, their last worker leaves
/// and an operator removes one, and a snapshot writes only the shapes it
/// holds. A db that replays either gives its census the same shapes: what
/// a new leader starts from.
#[nativelink_test]
async fn the_census_is_journaled_snapshotted_and_seeded() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let lines = Arc::new(Lines::default());
    let live = db(Some(lines.clone()));
    let live_census = census();
    live.set_census(live_census.clone());
    let gpu = WorkerId("gpu-0".to_string());
    let arm = WorkerId("arm-0".to_string());
    live_census.join(&gpu, &pool("gpu"), 1_000);
    live_census.join(&arm, &pool("arm"), 1_000);
    live_census.leave(&gpu, 2_000);
    live_census.leave(&arm, 2_000);
    assert!(live_census.remove(&pool("arm")));
    let log = lines.0.lock().unwrap().clone();
    assert_eq!(log.len(), 5, "{log:?}");

    let source = live.snapshot_source();
    let mut cursor = SnapshotCursor::default();
    let mut snapshot = Vec::new();
    while let Some(slice) = source.slice(&mut cursor).await {
        snapshot.extend(slice);
    }
    assert_eq!(
        snapshot
            .iter()
            .filter(|line| line.starts_with("fact census "))
            .count(),
        1,
        "{snapshot:?}"
    );

    for records in [log, snapshot] {
        let next = db(None);
        let next_census = census();
        next.set_census(next_census.clone());
        next.load(replay(&records)).await;
        assert_eq!(next_census.shapes(), vec![pool("gpu")], "{records:?}");
    }
    Ok(())
}

/// Past its bound the census forgets the shape least recently seen, one
/// with no worker before one with workers, and journals that it did.
#[nativelink_test]
async fn a_full_census_forgets_the_least_recently_seen_shape() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(1_000));
    let lines = Arc::new(Lines::default());
    let live = db(Some(lines.clone()));
    let live_census = census();
    live.set_census(live_census.clone());
    // The first shape keeps its worker; every other one's leaves, the
    // second's first.
    for (n, seen_ms) in (1_000u64..).take(MAX_CENSUS_SHAPES).enumerate() {
        let worker = WorkerId(format!("worker-{n}"));
        live_census.join(&worker, &pool(&n.to_string()), seen_ms);
        if n > 0 {
            live_census.leave(&worker, seen_ms);
        }
    }
    live_census.join(&WorkerId("worker-new".to_string()), &pool("new"), 10_000);
    let shapes = live_census.shapes();
    assert_eq!(shapes.len(), MAX_CENSUS_SHAPES);
    assert!(shapes.contains(&pool("0")));
    assert!(!shapes.contains(&pool("1")));
    assert!(shapes.contains(&pool("new")));

    let next = db(None);
    let next_census = census();
    next.set_census(next_census.clone());
    let log = lines.0.lock().unwrap().clone();
    next.load(replay(&log)).await;
    let replayed = next_census.shapes();
    assert_eq!(replayed.len(), MAX_CENSUS_SHAPES);
    assert!(!replayed.contains(&pool("1")));
    Ok(())
}
