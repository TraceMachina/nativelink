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

//! The journal on the fake Redis: what a leader journals, its successor
//! replays; an append sent again lands once; a full or slow store stops
//! the journal, never the scheduler; a change is answered within the reply
//! bound whatever the store does.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_config::stores::{EvictionPolicy, RedisSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    UpdateForWorker, update_for_worker,
};
use nativelink_redis_tester::{FakeRedisBackend, Fault};
use nativelink_scheduler::awaited_action_db::{
    AwaitedAction, AwaitedActionDb, AwaitedActionSubscriber,
};
use nativelink_scheduler::journal::{
    Journal, JournalSink, JournalSleep, SnapshotCursor, SnapshotSource,
};
use nativelink_scheduler::leader_lease::LeaseTiming;
use nativelink_scheduler::memory_awaited_action_db::{MemoryAwaitedActionDb, OperationIdFn};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::simple_scheduler_state_manager::SimpleSchedulerStateManager;
use nativelink_scheduler::worker::{ADOPTION_WINDOW, Worker};
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager};
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionState, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::{InstantWrapper, MockInstantWrapped};
use nativelink_util::leadership::{Leadership, is_not_leader};
use nativelink_util::operation_state_manager::{
    ClientStateManager, MatchingEngineStateManager, OperationFilter, OperationStageFlags,
    UpdateOperationType,
};
use nativelink_util::platform_properties::PlatformProperties;
use nativelink_util::store_trait::SchedulerStore;
use pretty_assertions::assert_eq;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use utils::scheduler_utils::{make_base_action_info, on_the_mock_clock};

mod utils {
    pub(crate) mod scheduler_utils;
}

type Fake = FakeRedisBackend<RedisSubscriptionManager>;
type Db = MemoryAwaitedActionDb<MockInstantWrapped, fn() -> MockInstantWrapped>;

const LEASE: &str = "pod-a/1 1 10.0.0.5:9090";
/// The renewal period, and so the reply bound, is a fifth of it: 1 s.
const WORKER_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_BOUND: Duration = Duration::from_secs(1);

fn sleep() -> JournalSleep {
    Arc::new(|duration| Box::pin(MockInstantWrapped::default().sleep(duration)))
}

/// A leader's journal on `fake`, with `queue_cap` bytes of queue, and the
/// db that records into it, its state replayed from what `fake` holds.
async fn leader_on(
    fake: &Fake,
    queue_cap: usize,
) -> Result<(Db, Arc<Journal>, Arc<Leadership>), Error> {
    let (db, journal, leadership, _port) = leader_with(fake, queue_cap, "").await?;
    Ok((db, journal, leadership))
}

/// `leader_on` for a store with `key_prefix`, also answering the port of
/// the listener the store talks to.
async fn leader_with(
    fake: &Fake,
    queue_cap: usize,
    key_prefix: &str,
) -> Result<(Db, Arc<Journal>, Arc<Leadership>, u16), Error> {
    let port = fake.clone().run().await;
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![format!("redis://127.0.0.1:{port}")],
        key_prefix: key_prefix.to_string(),
        ..Default::default()
    })
    .await?;
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    fake.set_string(&format!("{key_prefix}sl_"), LEASE);
    assert!(leadership.extend(
        &Arc::from(LEASE),
        leadership.gate(),
        Instant::now() + Duration::from_hours(1)
    ));
    let journal = Journal::with_queue_cap(
        store,
        Some(leadership.clone()),
        LeaseTiming::for_worker_timeout(WORKER_TIMEOUT),
        sleep(),
        queue_cap,
    );
    let db: Db = MemoryAwaitedActionDb::new_with_journal(
        &EvictionPolicy {
            max_seconds: 600,
            ..Default::default()
        },
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationIdFn::default(),
        Some(journal.clone()),
    );
    db.take_over().await?;
    Ok((db, journal, leadership, port))
}

fn fake() -> Fake {
    MockClock::set_time(Duration::from_secs(1_000));
    let fake = Fake::new();
    fake.set_clock(MockClock::time);
    fake
}

async fn add(db: &Db, client: &str, action: u8) -> Result<AwaitedAction, Error> {
    db.add_action(
        OperationId::from(client),
        make_base_action_info(
            UNIX_EPOCH + Duration::from_secs(u64::from(action)),
            DigestInfo::new([action; 32], 1),
        ),
        Duration::from_mins(1),
    )
    .await?
    .borrow()
    .await
}

async fn executing(db: &Db, action: AwaitedAction) -> Result<(), Error> {
    moved_to(db, action, ActionStage::Executing).await
}

async fn completed(db: &Db, action: AwaitedAction) -> Result<(), Error> {
    moved_to(db, action, ActionStage::Completed(ActionResult::default())).await
}

async fn moved_to(db: &Db, mut action: AwaitedAction, to: ActionStage) -> Result<(), Error> {
    let state = Arc::new(ActionState {
        stage: to,
        last_transition_timestamp: SystemTime::now(),
        client_operation_id: action.operation_id().clone(),
        action_digest: action.action_info().digest(),
    });
    action.worker_set_state(state, MockInstantWrapped::default().now());
    db.update_awaited_action(action).await
}

async fn operation_of(db: &Db, client: &str) -> Result<Option<OperationId>, Error> {
    Ok(
        match db
            .get_awaited_action_by_id(&OperationId::from(client))
            .await?
        {
            Some(subscriber) => Some(subscriber.borrow().await?.operation_id().clone()),
            None => None,
        },
    )
}

/// What one leader journaled, the next replays: every client finds its
/// operation, a joined one included.
#[nativelink_test]
async fn a_successor_replays_what_the_leader_journaled() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    let first = add(&leader, "client-a", 1).await?;
    add(&leader, "client-b", 1).await?;
    let second = add(&leader, "client-c", 2).await?;

    let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    for (client, operation) in [
        ("client-a", &first),
        ("client-b", &first),
        ("client-c", &second),
    ] {
        assert_eq!(
            operation_of(&successor, client).await?.as_ref(),
            Some(operation.operation_id()),
            "{client}"
        );
    }
    Ok(())
}

/// An append whose reply is lost is sent again under the same sequence
/// number: it lands once, and the change is answered once it has.
#[nativelink_test]
async fn an_append_whose_reply_is_lost_lands_once() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    fake.fail_commands("EVALSHA", Some("sj_"), Fault::AppliedThenDropped, Some(1));
    let action = add(&leader, "client-a", 1).await?;
    assert_eq!(fake.string("sj_head").as_deref(), Some("1"));
    assert_eq!(fake.string("sj_2"), None);

    let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    assert_eq!(
        operation_of(&successor, "client-a").await?.as_ref(),
        Some(action.operation_id())
    );
    Ok(())
}

/// Out of memory, the journal stops appending and the scheduler goes on:
/// the change is answered, and later ones are answered at once with
/// nothing sent.
#[nativelink_test]
async fn out_of_memory_degrades_the_journal_and_changes_are_still_answered() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    fake.set_out_of_memory(true);
    let answered = on_the_mock_clock(add(&leader, "client-a", 1), REPLY_BOUND * 3).await;
    assert!(answered.is_some(), "the change waited past the reply bound");
    assert!(journal.is_degraded());
    let sent = fake.command_counts().get("EVALSHA").copied();
    add(&leader, "client-b", 2).await?;
    assert_eq!(fake.command_counts().get("EVALSHA").copied(), sent);
    assert_eq!(fake.string("sj_head"), None);
    Ok(())
}

/// A primary that answers an append `READONLY`, and again once the store
/// has re-resolved the master, was demoted: the gate closes, as for any
/// evidence the lease is lost, and the batch waits.
#[nativelink_test]
async fn readonly_on_an_append_closes_the_gate() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, leadership) = leader_on(&fake, usize::MAX).await?;
    fake.fail_commands("EVALSHA", Some("sj_"), Fault::ReadOnly, Some(2));
    let answered = on_the_mock_clock(add(&leader, "client-a", 1), Duration::from_secs(5)).await;
    assert!(answered.is_some(), "the change waited past the reply bound");
    assert_eq!(leadership.token(), None, "the gate is still open");
    assert_eq!(fake.string("sj_head"), None);
    Ok(())
}

/// `READONLY` once, from a connection that may have reached an old
/// master, is no evidence: the append lands on the master the store
/// resolves now and the gate stays open.
#[nativelink_test]
async fn readonly_once_on_an_append_is_asked_again_of_the_master() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, leadership) = leader_on(&fake, usize::MAX).await?;
    fake.fail_commands("EVALSHA", Some("sj_"), Fault::ReadOnly, Some(1));
    let answered = on_the_mock_clock(add(&leader, "client-a", 1), Duration::from_secs(5)).await;
    assert!(matches!(answered, Some(Ok(_))), "{answered:?}");
    assert!(leadership.is_open(), "the gate closed");
    assert!(fake.string("sj_head").is_some());
    Ok(())
}

/// A store that does not answer holds a change up for the reply bound and
/// no longer.
#[nativelink_test]
async fn a_change_is_answered_within_the_reply_bound() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    fake.set_latency(Some(Duration::from_hours(1)));
    let answered = on_the_mock_clock(add(&leader, "client-a", 1), REPLY_BOUND * 3).await;
    assert!(answered.is_some(), "the change waited past the reply bound");
    Ok(())
}

/// A store too slow to keep up fills the queue; past its cap the journal
/// degrades rather than grow, as it does out of memory.
#[nativelink_test]
async fn a_queue_past_its_cap_degrades_the_journal() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, _leadership) = leader_on(&fake, 2 << 10).await?;
    fake.set_latency(Some(Duration::from_hours(1)));
    for action in 1..=6 {
        assert!(
            on_the_mock_clock(
                add(&leader, &format!("client-{action}"), action),
                REPLY_BOUND * 3
            )
            .await
            .is_some()
        );
        if action == 1 {
            assert!(!journal.is_degraded(), "one change filled the queue");
        }
    }
    assert!(journal.is_degraded());
    Ok(())
}

/// A leader that steps down ends its journal's term: a change after it
/// fails as not the leader, and nothing more is appended or snapshotted,
/// however long the journal is left.
#[nativelink_test]
async fn a_step_down_ends_the_journals_term() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, _leadership) = opened_leader_on(&fake).await?;
    let term = journal.term();
    journal.end_term().await;
    assert_eq!(journal.term(), term + 1);
    let sent = fake.commands_total();
    let refused = on_the_mock_clock(add(&leader, "client-a", 1), REPLY_BOUND * 3)
        .await
        .expect("the change waited past the reply bound")
        .expect_err("a change after the step-down was taken");
    assert!(is_not_leader(&refused), "{refused:?}");
    assert_eq!(
        on_the_mock_clock(core::future::pending::<()>(), REPLY_BOUND * 10).await,
        None
    );
    assert_eq!(
        fake.commands_total(),
        sent,
        "the journal went on after its term"
    );
    Ok(())
}

/// A step-down waits for the batch in flight, and answers only what it
/// sees land. A change waiting since before the step-down reaches its
/// reply bound, and changes made meanwhile pass the queue's cap: each fails
/// as not the leader rather than being answered unjournaled.
#[nativelink_test]
async fn a_step_down_answers_only_what_it_sees_land() -> Result<(), Error> {
    let fake = fake();
    let (_leader, journal, _leadership) = leader_on(&fake, 2 << 10).await?;
    opened(&fake, "").await;
    // One lands first, so the script is loaded and the held answer is the
    // batch's own.
    let landed = journal.push(vec!["landed".to_string()]);
    journal.durable(landed).await?;
    fake.fail_commands(
        "EVALSHA",
        Some("sj_"),
        Fault::Held(Duration::from_hours(1)),
        Some(1),
    );
    let head = fake.string("sj_head");
    let in_flight = journal.push(vec!["in flight".to_string()]);
    tokio::time::timeout(
        Duration::from_secs(10),
        until(|| fake.string("sj_head") != head),
    )
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the batch was not sent"))?;
    let waiting = journal.durable(in_flight);
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    MockClock::advance(REPLY_BOUND / 2);
    let ending = journal.end_term();
    tokio::pin!(ending);
    assert!(futures::poll!(&mut ending).is_pending());
    let made: Vec<u64> = (0..3)
        .map(|_| journal.push(vec!["x".repeat(1 << 10)]))
        .collect();

    let answered = on_the_mock_clock(waiting, REPLY_BOUND * 3)
        .await
        .expect("the change waited past the reply bound");
    assert!(answered.as_ref().is_err_and(is_not_leader), "{answered:?}");
    assert!(
        on_the_mock_clock(ending, REPLY_BOUND * 3).await.is_some(),
        "the step-down waited past the reply bound"
    );
    for ticket in made {
        let answered = journal.durable(ticket).await;
        assert!(answered.as_ref().is_err_and(is_not_leader), "{answered:?}");
    }
    Ok(())
}

/// Yields until `done` holds, for `on_the_mock_clock` to bound.
async fn until(done: impl Fn() -> bool) {
    while !done() {
        tokio::task::yield_now().await;
    }
}

/// The snapshot the store's pointer names, as `<id> <covers> <chunks>
/// <records> <imported>`.
fn pointer(fake: &Fake) -> Vec<String> {
    fake.string("ss_current")
        .unwrap_or_default()
        .split(' ')
        .map(str::to_string)
        .collect()
}

/// A leader whose first snapshot, taken as it opens, is written.
async fn opened_leader_on(fake: &Fake) -> Result<(Db, Arc<Journal>, Arc<Leadership>), Error> {
    let leader = leader_on(fake, usize::MAX).await?;
    opened(fake, "").await;
    Ok(leader)
}

/// Waits for the first snapshot of a leader whose store has `key_prefix`.
async fn opened(fake: &Fake, key_prefix: &str) {
    let current = format!("{key_prefix}ss_current");
    assert!(
        on_the_mock_clock(until(|| fake.string(&current).is_some()), REPLY_BOUND * 3)
            .await
            .is_some(),
        "the first snapshot was not written"
    );
}

/// A snapshot covers the log up to it, which goes, with the snapshot
/// before it; replay of the snapshot and the log after it is the state.
#[nativelink_test]
async fn a_snapshot_and_its_tail_replay_to_the_same_state() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, _leadership) = opened_leader_on(&fake).await?;
    let first_snapshot = pointer(&fake)[0].clone();
    let first = add(&leader, "client-a", 1).await?;
    add(&leader, "client-b", 1).await?;
    let second = add(&leader, "client-c", 2).await?;
    assert!(
        journal
            .snapshot(journal.term(), &*leader.snapshot_source())
            .await?
    );
    let current = pointer(&fake);
    assert_eq!(current[1], "3", "{current:?}");
    assert_eq!(
        fake.string_keys("sj_"),
        ["sj_head"],
        "the covered log is still there"
    );
    assert_eq!(
        fake.string_keys(&format!("ss_{first_snapshot}")),
        Vec::<String>::new(),
        "the superseded snapshot is still there"
    );
    let third = add(&leader, "client-d", 3).await?;

    let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    for (client, operation) in [
        ("client-a", &first),
        ("client-b", &first),
        ("client-c", &second),
        ("client-d", &third),
    ] {
        assert_eq!(
            operation_of(&successor, client).await?.as_ref(),
            Some(operation.operation_id()),
            "{client}"
        );
    }
    Ok(())
}

/// A snapshot and a tail whose last batch was cut short: the cut record's
/// operation is forgotten and every other replays.
#[nativelink_test]
async fn replay_from_a_snapshot_plus_a_partial_record() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, _leadership) = opened_leader_on(&fake).await?;
    let first = add(&leader, "client-a", 1).await?;
    assert!(
        journal
            .snapshot(journal.term(), &*leader.snapshot_source())
            .await?
    );
    add(&leader, "client-b", 2).await?;
    let head = fake.string("sj_head").unwrap();
    let batch = fake.string(&format!("sj_{head}")).unwrap();
    fake.set_string(
        &format!("sj_{head}"),
        &batch[..batch.find('\n').unwrap() / 2],
    );

    let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    assert_eq!(
        operation_of(&successor, "client-a").await?.as_ref(),
        Some(first.operation_id())
    );
    assert_eq!(operation_of(&successor, "client-b").await?, None);
    Ok(())
}

/// The log outgrowing its snapshot twice over is snapshotted at the next
/// look, a minute on.
#[nativelink_test]
async fn a_log_outgrowing_its_snapshot_is_snapshotted() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, _leadership) = opened_leader_on(&fake).await?;
    add(&leader, "client-a", 1).await?;
    assert!(
        on_the_mock_clock(until(|| pointer(&fake)[1] == "1"), Duration::from_mins(2))
            .await
            .is_some(),
        "no snapshot covers the log: {:?}",
        pointer(&fake)
    );
    Ok(())
}

/// Degraded, the journal first frees what it can, and snapshots only once
/// the store reports room for it; the snapshot covers what it did not
/// append, and it appends again with no gap in the log.
#[nativelink_test]
async fn a_degraded_journal_frees_space_and_recovers() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, _leadership) = opened_leader_on(&fake).await?;
    fake.set_out_of_memory(true);
    fake.set_memory(1 << 20, 1 << 20);
    assert!(
        on_the_mock_clock(add(&leader, "client-a", 1), REPLY_BOUND * 3)
            .await
            .is_some()
    );
    assert!(journal.is_degraded());
    let action = add(&leader, "client-b", 2).await?;
    // Writes would land now, but the store still reports itself full.
    fake.set_out_of_memory(false);
    let asked = fake.command_counts().get("INFO").copied().unwrap_or(0);
    fake.set_string("ss_dead_0", "left by a leader that died writing a snapshot");
    assert!(
        on_the_mock_clock(
            until(|| {
                fake.string("ss_dead_0").is_none()
                    // Two tries: the first has finished by the second.
                    && fake.command_counts().get("INFO").copied().unwrap_or(0) > asked + 1
            }),
            REPLY_BOUND * 5
        )
        .await
        .is_some(),
        "the orphan chunk was not deleted, or the store's memory not read twice"
    );
    assert!(journal.is_degraded(), "snapshotted with no room");

    fake.set_memory(1 << 20, 1 << 30);
    assert!(
        on_the_mock_clock(until(|| !journal.is_degraded()), REPLY_BOUND * 3)
            .await
            .is_some(),
        "the journal did not recover"
    );
    let after = add(&leader, "client-c", 3).await?;
    let covers: u64 = pointer(&fake)[1].parse().unwrap();
    let head: u64 = fake.string("sj_head").unwrap().parse().unwrap();
    assert!(head > covers);
    for seq in covers + 1..=head {
        assert!(
            fake.string(&format!("sj_{seq}")).is_some(),
            "the log after the snapshot has a gap at {seq}"
        );
    }

    let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    for (client, operation) in [("client-b", &action), ("client-c", &after)] {
        assert_eq!(
            operation_of(&successor, client).await?.as_ref(),
            Some(operation.operation_id()),
            "{client}"
        );
    }
    Ok(())
}

/// Degraded, the journal frees space once a window: it scans the store
/// once, not every reply bound while it waits for room.
#[nativelink_test]
async fn a_degraded_journal_scans_for_space_once_a_window() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, _leadership) = opened_leader_on(&fake).await?;
    fake.set_out_of_memory(true);
    fake.set_memory(1 << 20, 1 << 20);
    assert!(
        on_the_mock_clock(add(&leader, "client-a", 1), REPLY_BOUND * 3)
            .await
            .is_some()
    );
    assert!(journal.is_degraded());
    let scans = || fake.command_counts().get("SCAN").copied().unwrap_or(0);
    let infos = || fake.command_counts().get("INFO").copied().unwrap_or(0);
    let (scanned, asked) = (scans(), infos());
    assert!(
        on_the_mock_clock(until(|| infos() >= asked + 4), REPLY_BOUND * 8)
            .await
            .is_some(),
        "the journal did not try for room four times"
    );
    assert!(journal.is_degraded());
    assert!(
        scans() - scanned <= 2,
        "{} scans for space in one window",
        scans() - scanned
    );
    Ok(())
}

/// A snapshot that fails while the journal recovers leaves it degraded:
/// what it dropped is still nowhere on the store.
#[nativelink_test]
async fn a_failed_recovery_snapshot_stays_degraded() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, _leadership) = opened_leader_on(&fake).await?;
    fake.set_out_of_memory(true);
    assert!(
        on_the_mock_clock(add(&leader, "client-a", 1), REPLY_BOUND * 3)
            .await
            .is_some()
    );
    assert!(journal.is_degraded());
    assert!(
        journal
            .snapshot(journal.term(), &*leader.snapshot_source())
            .await
            .is_err()
    );
    assert!(journal.is_degraded());
    Ok(())
}

/// A snapshot that cannot be made current deletes its own chunks, and the
/// current one stays.
#[nativelink_test]
async fn a_failed_snapshot_deletes_its_chunks() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, _leadership) = opened_leader_on(&fake).await?;
    add(&leader, "client-a", 1).await?;
    let before = fake.string("ss_current");
    let chunks = fake.string_keys("ss_");
    fake.fail_commands(
        "EVALSHA",
        Some("ss_current"),
        Fault::Error("refused".to_string()),
        Some(1),
    );
    assert!(
        journal
            .snapshot(journal.term(), &*leader.snapshot_source())
            .await
            .is_err()
    );
    assert_eq!(fake.string("ss_current"), before);
    assert_eq!(fake.string_keys("ss_"), chunks);
    Ok(())
}

/// Writes an operation and its client as the previous backend kept them:
/// the record in `aa_<operation>` at `version`, the client's operation in
/// `cid_<client>`, its keepalive in `ck_<operation>`.
fn previous_backend_holds(fake: &Fake, client: &str, action: u8, version: i64) -> OperationId {
    previous_backend_holds_under(fake, "", client, action, version)
}

/// `previous_backend_holds` for a store with `key_prefix`.
fn previous_backend_holds_under(
    fake: &Fake,
    key_prefix: &str,
    client: &str,
    action: u8,
    version: i64,
) -> OperationId {
    let operation = OperationId::default();
    let record = AwaitedAction::new(
        operation.clone(),
        make_base_action_info(
            UNIX_EPOCH + Duration::from_secs(u64::from(action)),
            DigestInfo::new([action; 32], 1),
        ),
        UNIX_EPOCH,
    );
    let bulk = |bytes: Vec<u8>| redis::Value::BulkString(bytes);
    let mut table = fake.table.lock().unwrap();
    table.insert(
        format!("{key_prefix}aa_{operation}"),
        HashMap::from([
            (
                "data".to_string(),
                bulk(serde_json::to_vec(&record).unwrap()),
            ),
            (
                "version".to_string(),
                bulk(version.to_string().into_bytes()),
            ),
        ]),
    );
    table.insert(
        format!("{key_prefix}cid_{client}"),
        HashMap::from([(
            "data".to_string(),
            bulk(serde_json::to_vec(&operation).unwrap()),
        )]),
    );
    table.insert(
        format!("{key_prefix}ck_{operation}"),
        HashMap::from([("data".to_string(), bulk(b"1".to_vec()))]),
    );
    operation
}

/// The previous backend's index, as it named it.
const OLD_INDEX: &str = "aa__state_sort_key_3e762c15";

fn previous_backend_keys(fake: &Fake) -> Vec<String> {
    previous_backend_keys_under(fake, "")
}

fn previous_backend_keys_under(fake: &Fake, key_prefix: &str) -> Vec<String> {
    let mut keys: Vec<String> = fake
        .table
        .lock()
        .unwrap()
        .keys()
        .filter(|key| {
            ["aa_", "cid_", "ck_"]
                .iter()
                .any(|prefix| key.starts_with(&format!("{key_prefix}{prefix}")))
        })
        .cloned()
        .collect();
    keys.sort();
    keys
}

/// The first leader on a store the previous backend used imports its
/// operations and clients; its first snapshot says so as it becomes
/// current, and then the previous backend's keys and index go.
#[nativelink_test]
async fn an_upgrade_imports_the_previous_backends_state() -> Result<(), Error> {
    let fake = fake();
    let first = previous_backend_holds(&fake, "client-a", 1, 3);
    let second = previous_backend_holds(&fake, "client-b", 2, 1);
    fake.set_search_indexes(&["aa__state_sort_key_3e762c15", "unrelated"]);
    let (leader, _journal, _leadership) = opened_leader_on(&fake).await?;
    assert_eq!(operation_of(&leader, "client-a").await?, Some(first));
    assert_eq!(operation_of(&leader, "client-b").await?, Some(second));
    assert_eq!(pointer(&fake)[4], "1", "{:?}", pointer(&fake));
    assert!(
        on_the_mock_clock(
            until(|| previous_backend_keys(&fake).is_empty()
                && fake.search_indexes() == ["unrelated"]),
            REPLY_BOUND * 3
        )
        .await
        .is_some(),
        "{:?}",
        previous_backend_keys(&fake)
    );
    Ok(())
}

/// An import whose clean-up was cut short, here before even the index
/// could be dropped, leaves the previous backend's index and keys behind a
/// snapshot that says they were imported: the next leader replays the
/// journal, newer than they are, and finishes the clean-up, the index
/// first. Then the snapshot stops saying it was imported.
#[nativelink_test]
async fn an_import_cut_short_is_not_imported_again() -> Result<(), Error> {
    let fake = fake();
    previous_backend_holds(&fake, "client-a", 1, 1);
    fake.set_search_indexes(&[OLD_INDEX]);
    fake.fail_commands("FT.DROPINDEX", None, Fault::Error("cut".to_string()), None);
    let (leader, journal, _leadership) = opened_leader_on(&fake).await?;
    assert_eq!(pointer(&fake)[4], "1");
    assert!(
        on_the_mock_clock(
            until(|| previous_backend_keys(&fake).len() < 3),
            REPLY_BOUND * 3
        )
        .await
        .is_none(),
        "keys went while the index stayed"
    );
    assert_eq!(fake.search_indexes(), [OLD_INDEX]);
    let imported = leader
        .get_awaited_action_by_id(&OperationId::from("client-a"))
        .await?
        .expect("imported")
        .borrow()
        .await?;
    executing(&leader, imported).await?;
    // The change now lives in a snapshot alone, its batch compacted away.
    assert!(
        journal
            .snapshot(journal.term(), &*leader.snapshot_source())
            .await?
    );
    fake.clear_faults();

    let (successor, _journal, _leadership) = opened_leader_on(&fake).await?;
    let replayed = successor
        .get_awaited_action_by_id(&OperationId::from("client-a"))
        .await?
        .expect("replayed")
        .borrow()
        .await?;
    assert_eq!(replayed.state().stage, ActionStage::Executing);
    assert!(
        on_the_mock_clock(
            until(|| {
                previous_backend_keys(&fake).is_empty()
                    && fake.search_indexes().is_empty()
                    && pointer(&fake)[4] == "0"
            }),
            REPLY_BOUND * 3
        )
        .await
        .is_some(),
        "the leftovers were kept: {:?} {:?} {:?}",
        previous_backend_keys(&fake),
        fake.search_indexes(),
        pointer(&fake)
    );
    Ok(())
}

/// A clean-up that could not drop the previous backend's index is tried
/// again at the next look, a minute on, until the index and the keys are
/// gone.
#[nativelink_test]
async fn a_cleanup_cut_short_is_tried_again_until_it_is_done() -> Result<(), Error> {
    let fake = fake();
    previous_backend_holds(&fake, "client-a", 1, 1);
    fake.set_search_indexes(&[OLD_INDEX]);
    fake.fail_commands(
        "FT.DROPINDEX",
        None,
        Fault::Error("cut".to_string()),
        Some(1),
    );
    let (_leader, _journal, _leadership) = opened_leader_on(&fake).await?;
    assert!(
        on_the_mock_clock(
            until(|| {
                previous_backend_keys(&fake).is_empty()
                    && fake.search_indexes().is_empty()
                    && pointer(&fake)[4] == "0"
            }),
            Duration::from_mins(2)
        )
        .await
        .is_some(),
        "the clean-up was not tried again: {:?} {:?}",
        previous_backend_keys(&fake),
        fake.search_indexes()
    );
    Ok(())
}

/// The previous backend named its index after its own key prefix and
/// indexed keys without the store's: a deployment whose store has a key
/// prefix never had one, and leaves another deployment's alone.
#[nativelink_test]
async fn a_prefixed_deployment_leaves_other_deployments_indexes_alone() -> Result<(), Error> {
    let fake = fake();
    let operation = previous_backend_holds_under(&fake, "x-", "client-a", 1, 1);
    fake.set_search_indexes(&[OLD_INDEX]);
    let (leader, _journal, _leadership, _port) = leader_with(&fake, usize::MAX, "x-").await?;
    opened(&fake, "x-").await;
    assert_eq!(operation_of(&leader, "client-a").await?, Some(operation));
    assert!(
        on_the_mock_clock(
            until(|| previous_backend_keys_under(&fake, "x-").is_empty()),
            REPLY_BOUND * 3
        )
        .await
        .is_some(),
        "the deployment's own keys were kept"
    );
    assert_eq!(fake.search_indexes(), [OLD_INDEX]);
    Ok(())
}

/// The previous backend makes its index again as it starts: beside a
/// journal, that is a rollback after it, and its keys are the newer state.
/// The next leader imports them over the journal.
#[nativelink_test]
async fn a_rolled_back_backend_wins_over_the_journal() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, _leadership) = opened_leader_on(&fake).await?;
    add(&leader, "client-a", 1).await?;
    let rolled_back = previous_backend_holds(&fake, "client-b", 2, 4);
    fake.set_search_indexes(&["aa__state_sort_key_3e762c15"]);

    let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    assert_eq!(
        operation_of(&successor, "client-b").await?,
        Some(rolled_back)
    );
    assert_eq!(operation_of(&successor, "client-a").await?, None);
    assert!(
        on_the_mock_clock(until(|| fake.search_indexes().is_empty()), REPLY_BOUND * 3)
            .await
            .is_some(),
        "the previous backend's index was kept"
    );
    Ok(())
}

/// An import that runs past its bound, half the window a worker keeps its
/// actions for, is given up: the leader starts empty, so a store too slow
/// to import from never leaves the scheduler without a leader.
#[nativelink_test]
async fn an_import_past_its_bound_starts_empty() -> Result<(), Error> {
    let fake = fake();
    previous_backend_holds(&fake, "client-a", 1, 1);
    fake.fail_commands(
        "HMGET",
        Some("aa_"),
        Fault::Held(Duration::from_hours(1)),
        None,
    );
    let (leader, _journal, _leadership) =
        on_the_mock_clock(leader_on(&fake, usize::MAX), ADOPTION_WINDOW)
            .await
            .expect("the import was not given up")?;
    assert_eq!(operation_of(&leader, "client-a").await?, None);
    Ok(())
}

/// An import slower than the lease's TTL, as two scans of a shared
/// instance can be, still completes: replay runs beside the lease task, so
/// the lease does not bound it, and what it finds is not rerun.
#[nativelink_test]
async fn an_import_slower_than_the_lease_completes() -> Result<(), Error> {
    let fake = fake();
    let operation = previous_backend_holds(&fake, "client-a", 1, 1);
    // About twenty seconds of mock time, as `on_the_mock_clock` steps it:
    // past the lease's TTL, inside half the adoption window.
    fake.fail_commands(
        "HMGET",
        Some("aa_"),
        Fault::Held(Duration::from_secs(2)),
        Some(1),
    );
    let ttl = LeaseTiming::for_worker_timeout(WORKER_TIMEOUT).ttl;
    let started = MockClock::time();
    let (leader, _journal, _leadership) =
        on_the_mock_clock(leader_on(&fake, usize::MAX), ADOPTION_WINDOW)
            .await
            .expect("the import was not done")?;
    assert!(
        MockClock::time().saturating_sub(started) > ttl,
        "the import took less than the lease's TTL; the case does not show the bound"
    );
    assert_eq!(operation_of(&leader, "client-a").await?, Some(operation));
    Ok(())
}

/// A change whose append the store refuses for the lease fails as from a
/// scheduler that does not lead, and so does every change after it, until
/// the lease is this process's again and a snapshot covers what was
/// dropped; then appends go on.
#[nativelink_test]
async fn an_append_under_another_lease_fails_until_a_snapshot_lands() -> Result<(), Error> {
    let fake = fake();
    let (leader, journal, leadership) = opened_leader_on(&fake).await?;
    fake.set_string("sl_", "pod-b/1 2 10.0.0.6:9090");
    let refused = add(&leader, "client-a", 1).await.unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");
    let refused = add(&leader, "client-b", 2).await.unwrap_err();
    assert!(is_not_leader(&refused), "{refused:?}");

    // The lease is this process's again, as when a late renewal lands.
    fake.set_string("sl_", LEASE);
    assert!(leadership.extend(
        &Arc::from(LEASE),
        leadership.gate(),
        Instant::now() + Duration::from_hours(1)
    ));
    assert!(
        on_the_mock_clock(until(|| !journal.is_degraded()), REPLY_BOUND * 3)
            .await
            .is_some(),
        "no snapshot covered what was refused"
    );
    let after = add(&leader, "client-c", 3).await?;
    let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    for client in ["client-a", "client-b"] {
        assert!(
            operation_of(&successor, client).await?.is_some(),
            "{client}"
        );
    }
    assert_eq!(
        operation_of(&successor, "client-c").await?.as_ref(),
        Some(after.operation_id())
    );
    Ok(())
}

/// A batch missing from the log, as an eviction leaves it, is counted and
/// skipped: what it alone changed stays as it was, and every other change
/// replays.
#[nativelink_test]
async fn a_missing_batch_is_counted_and_replay_goes_on() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, _leadership) = opened_leader_on(&fake).await?;
    add(&leader, "client-a", 1).await?;
    let lost = fake.string("sj_head").unwrap();
    let second = add(&leader, "client-b", 2).await?;
    assert_eq!(fake.evict_prefix(&format!("sj_{lost}")), 1);

    let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    assert_eq!(operation_of(&successor, "client-a").await?, None);
    assert_eq!(
        operation_of(&successor, "client-b").await?.as_ref(),
        Some(second.operation_id())
    );
    assert!(logs_contain(
        "A batch of the scheduler's journal is missing"
    ));
    Ok(())
}

const ACTIONS: u8 = 5;

/// A scheduler on a journaled db with `ACTIONS` actions queued.
async fn queued(fake: &Fake) -> Result<Arc<SimpleScheduler>, Error> {
    let (db, _journal, _leadership) = opened_leader_on(fake).await?;
    let (scheduler, _workers) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        db,
        || async move {},
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        None,
    );
    for action in 1..=ACTIONS {
        drop(
            scheduler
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
    Ok(scheduler)
}

/// Connects a worker with room for every queued action, its channel's
/// first message read. A pass follows, as a new worker wakes one.
async fn connect_worker(
    scheduler: &SimpleScheduler,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    let (tx, mut rx) = mpsc::channel(32);
    scheduler
        .add_worker(Worker::new(
            WorkerId("worker".to_string()),
            PlatformProperties::default(),
            tx,
            1_000,
            u64::from(ACTIONS),
        ))
        .await?;
    assert!(matches!(
        rx.recv().await.and_then(|message| message.update),
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    Ok(rx)
}

/// A matching pass's assignments reach the journal in one batch, and its
/// worker is told once it lands: one round trip a pass, not one an
/// assignment.
#[nativelink_test]
async fn a_matching_pass_journals_its_assignments_in_one_batch() -> Result<(), Error> {
    let fake = fake();
    let scheduler = queued(&fake).await?;
    let head: u64 = fake.string("sj_head").unwrap().parse().unwrap();
    let rx = connect_worker(&scheduler).await?;
    scheduler.do_try_match_for_test().await?;
    assert!(
        on_the_mock_clock(until(|| rx.len() >= usize::from(ACTIONS)), REPLY_BOUND)
            .await
            .is_some(),
        "the worker was not told to run every action"
    );
    let after: u64 = fake.string("sj_head").unwrap().parse().unwrap();
    assert_eq!(
        after,
        head + 1,
        "the assignments took {} batches",
        after - head
    );
    Ok(())
}

/// Client leases that come due together are retired in one batch: the
/// timer wheel waits once for what a batch of its keys changed, not once a
/// key.
#[nativelink_test]
async fn leases_due_together_are_retired_in_one_batch() -> Result<(), Error> {
    let fake = fake();
    let scheduler = queued(&fake).await?;
    let head: u64 = fake.string("sj_head").unwrap().parse().unwrap();
    MockClock::advance(Duration::from_secs(61));
    assert!(
        on_the_mock_clock(scheduler.fire_liveness_for_test(), REPLY_BOUND * 2)
            .await
            .is_some(),
        "the wheel's batch did not finish"
    );
    let after: u64 = fake.string("sj_head").unwrap().parse().unwrap();
    assert_eq!(
        after,
        head + 1,
        "the retirements took {} batches",
        after - head
    );
    Ok(())
}

/// No worker is told before the pass's batch lands, and none waits longer
/// than the reply bound for a store that does not answer.
#[nativelink_test]
async fn a_matching_pass_tells_its_worker_once_its_batch_lands_or_within_the_bound()
-> Result<(), Error> {
    let fake = fake();
    let scheduler = queued(&fake).await?;
    fake.fail_commands(
        "EVALSHA",
        Some("sj_"),
        Fault::Held(Duration::from_hours(1)),
        Some(1),
    );
    let rx = connect_worker(&scheduler).await?;
    let pass = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.do_try_match_for_test().await }
    });
    assert!(
        on_the_mock_clock(until(|| !rx.is_empty()), REPLY_BOUND / 2)
            .await
            .is_none(),
        "the worker was told before the pass's batch landed"
    );
    assert!(
        on_the_mock_clock(until(|| rx.len() >= usize::from(ACTIONS)), REPLY_BOUND * 2)
            .await
            .is_some(),
        "the worker waited past the reply bound"
    );
    pass.await.expect("the pass's task")?;
    Ok(())
}

/// A change the store refuses for the lease is not applied again as if the
/// store were slow: a deposed leader's timeout fails once, and the
/// operation is never given up as tried too many times on a decision no
/// journal holds.
#[nativelink_test]
async fn a_refused_change_is_not_applied_again() -> Result<(), Error> {
    let fake = fake();
    let (db, _journal, _leadership) = opened_leader_on(&fake).await?;
    let manager = SimpleSchedulerStateManager::new(
        3,
        Duration::from_mins(1),
        Duration::from_secs(100_000),
        Duration::from_hours(1),
        db,
        MockInstantWrapped::default,
        None,
    );
    let listener = manager
        .add_action(
            OperationId::from("client-a"),
            make_base_action_info(UNIX_EPOCH, DigestInfo::new([7; 32], 1)),
        )
        .await?;
    // The matching engine's view names the operation, not the client.
    let operation_id = MatchingEngineStateManager::filter_operations(
        manager.as_ref(),
        OperationFilter {
            stages: OperationStageFlags::Queued,
            ..Default::default()
        },
    )
    .await?
    .next()
    .await
    .expect("the action is queued")
    .as_state()
    .await?
    .0
    .client_operation_id
    .clone();
    manager
        .assign_operation(&operation_id, Ok(&WorkerId("worker".to_string())))
        .await?;
    fake.set_string("sl_", "pod-b/1 2 10.0.0.6:9090");
    let err = manager
        .assign_operation(
            &operation_id,
            Err(make_err!(Code::DeadlineExceeded, "Operation timed out")),
        )
        .await
        .expect_err("a refused change succeeded");
    assert!(is_not_leader(&err), "{err:?}");
    let stage = listener.as_state().await?.0.stage.clone();
    assert!(
        !matches!(stage, ActionStage::Completed(_)),
        "the operation was given up: {stage:?}"
    );
    Ok(())
}

/// A worker's results are decided under the worker lock and wait for their
/// batches outside it: with no batch landing, five results are answered
/// within one reply bound, not five in turn.
#[nativelink_test]
async fn worker_results_wait_for_their_batches_together() -> Result<(), Error> {
    let fake = fake();
    let scheduler = queued(&fake).await?;
    let mut rx = connect_worker(&scheduler).await?;
    scheduler.do_try_match_for_test().await?;
    let mut operations = Vec::new();
    while operations.len() < usize::from(ACTIONS) {
        if let Some(update_for_worker::Update::StartAction(start)) =
            rx.recv().await.and_then(|message| message.update)
        {
            operations.push(OperationId::from(start.operation_id.as_str()));
        }
    }
    fake.fail_commands(
        "EVALSHA",
        Some("sj_"),
        Fault::Held(Duration::from_hours(1)),
        None,
    );
    let worker = WorkerId("worker".to_string());
    let results = futures::future::try_join_all(operations.iter().map(|operation| {
        scheduler.update_action(
            &worker,
            operation,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                ActionResult::default(),
            )),
        )
    }));
    assert!(
        on_the_mock_clock(results, REPLY_BOUND * 2).await.is_some(),
        "the results waited for their batches one after another"
    );
    Ok(())
}

/// A leader's append waits in the network while the lease passes to
/// another, and reaches the store after: it is refused there, and nothing
/// it carried lands.
#[nativelink_test]
async fn a_deposed_leaders_late_append_never_lands() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, _leadership, port) = leader_with(&fake, usize::MAX, "").await?;
    opened(&fake, "").await;
    let head = fake.string("sj_head");
    fake.hold_listener(port);
    assert!(
        on_the_mock_clock(add(&leader, "client-a", 1), REPLY_BOUND * 3)
            .await
            .is_some(),
        "the change waited past the reply bound"
    );
    fake.set_string("sl_", "pod-b/1 2 10.0.0.6:9090");
    let refusals = fake.fence_refusals();
    fake.release_held();
    assert!(
        on_the_mock_clock(until(|| fake.fence_refusals() > refusals), REPLY_BOUND * 3)
            .await
            .is_some(),
        "the late append was not refused"
    );
    assert_eq!(fake.string("sj_head"), head, "the late append landed");
    Ok(())
}

/// Random changes to the db a leader journals, from `seed`.
struct Changes {
    rng: u64,
    clients: Vec<(String, u8)>,
}

impl Changes {
    const fn new(seed: u64) -> Self {
        Self {
            rng: seed,
            clients: Vec::new(),
        }
    }

    fn roll(&mut self, below: usize) -> usize {
        // xorshift64
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        usize::try_from(self.rng % below as u64).unwrap_or(0)
    }

    /// A new action, a client joining one, or an operation moving on.
    async fn next(&mut self, db: &Db) -> Result<(), Error> {
        let pick = self.roll(7);
        if self.clients.is_empty() || pick < 3 {
            let action = u8::try_from(self.clients.len() % 200).unwrap_or(0) + 1;
            let client = format!("client-{}", self.clients.len());
            add(db, &client, action).await?;
            self.clients.push((client, action));
        } else if pick == 3 {
            let joined = self.roll(self.clients.len());
            let (_, action) = self.clients[joined].clone();
            let client = format!("client-{}", self.clients.len());
            add(db, &client, action).await?;
            self.clients.push((client, action));
        } else {
            let moved = self.roll(self.clients.len());
            let (client, _) = &self.clients[moved];
            let action = db
                .get_awaited_action_by_id(&OperationId::from(client.as_str()))
                .await?
                .expect("every client here is live")
                .borrow()
                .await?;
            if action.state().stage.is_finished() {
                return Ok(());
            }
            if pick == 6 {
                completed(db, action).await?;
            } else {
                executing(db, action).await?;
            }
        }
        Ok(())
    }
}

/// The db's state handed to a snapshot with changes made between every
/// slice, so the walk is never one point in time.
struct Interleaving<'a> {
    inner: Arc<dyn SnapshotSource>,
    db: &'a Db,
    changes: tokio::sync::Mutex<&'a mut Changes>,
}

#[async_trait]
impl SnapshotSource for Interleaving<'_> {
    async fn slice(&self, cursor: &mut SnapshotCursor) -> Option<Vec<String>> {
        let mut changes = self.changes.lock().await;
        for _ in 0..3 {
            changes.next(self.db).await.expect("a change");
        }
        drop(changes);
        self.inner.slice(cursor).await
    }

    async fn operations(&self) -> usize {
        self.inner.operations().await
    }
}

/// What a client sees of its operation: the operation, its version and
/// its stage.
async fn seen(db: &Db, client: &str) -> Result<Option<(OperationId, i64, String)>, Error> {
    let Some(subscriber) = db
        .get_awaited_action_by_id(&OperationId::from(client))
        .await?
    else {
        return Ok(None);
    };
    let action = subscriber.borrow().await?;
    Ok(Some((
        action.operation_id().clone(),
        serde_json::to_value(&action).unwrap()["version"]
            .as_i64()
            .unwrap(),
        format!("{:?}", action.state().stage),
    )))
}

/// Snapshots taken while changes stream, replayed with the log after them,
/// give the live state: each client id names the same operation at the
/// same version and stage. Seeded, so a failure replays.
#[nativelink_test]
async fn snapshots_taken_while_changes_stream_replay_to_the_live_state() -> Result<(), Error> {
    for seed in 1..=8u64 {
        let fake = fake();
        let (leader, journal, _leadership) = opened_leader_on(&fake).await?;
        let mut changes = Changes::new(seed);
        for _ in 0..20 {
            changes.next(&leader).await?;
        }
        let interleaving = Interleaving {
            inner: leader.snapshot_source(),
            db: &leader,
            changes: tokio::sync::Mutex::new(&mut changes),
        };
        assert!(journal.snapshot(journal.term(), &interleaving).await?);
        drop(interleaving);
        for _ in 0..10 {
            changes.next(&leader).await?;
        }
        let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
        for (client, _) in &changes.clients {
            assert_eq!(
                seen(&successor, client).await?,
                seen(&leader, client).await?,
                "seed {seed}: {client}"
            );
        }
    }
    Ok(())
}

/// A record over a mebibyte goes in a batch of its own, and replays.
#[nativelink_test]
async fn a_record_over_a_mebibyte_goes_alone() -> Result<(), Error> {
    let fake = fake();
    let (leader, _journal, _leadership) = opened_leader_on(&fake).await?;
    let mut info = (*make_base_action_info(UNIX_EPOCH, DigestInfo::new([9; 32], 1))).clone();
    info.platform_properties
        .insert("large".to_string(), "x".repeat(1 << 20));
    let action = leader
        .add_action(
            OperationId::from("client-large"),
            Arc::new(info),
            Duration::from_mins(1),
        )
        .await?
        .borrow()
        .await?;
    let head: u64 = fake.string("sj_head").unwrap().parse().unwrap();
    let batches: Vec<String> = (1..=head)
        .filter_map(|seq| fake.string(&format!("sj_{seq}")))
        .collect();
    let large = batches
        .iter()
        .find(|batch| batch.len() > 1 << 20)
        .expect("the large record's batch");
    assert_eq!(
        large.lines().count(),
        1,
        "the large record shared its batch"
    );
    let (successor, _journal, _leadership) = leader_on(&fake, usize::MAX).await?;
    assert_eq!(
        operation_of(&successor, "client-large").await?.as_ref(),
        Some(action.operation_id())
    );
    Ok(())
}

/// A leader on the real Redis at `url`, its keys under `prefix`, with its
/// state replayed from what is there.
async fn real_leader(url: &str, prefix: &str) -> Result<(Db, Arc<Journal>), Error> {
    let store = RedisStore::new_standard(RedisSpec {
        addresses: vec![url.to_string()],
        key_prefix: prefix.to_string(),
        ..Default::default()
    })
    .await?;
    let leadership = Leadership::shared();
    store.fence_with(leadership.clone())?;
    real_command(
        url,
        redis::cmd("SET").arg(format!("{prefix}sl_")).arg(LEASE),
    )
    .await?;
    assert!(leadership.extend(
        &Arc::from(LEASE),
        leadership.gate(),
        Instant::now() + Duration::from_hours(1)
    ));
    let journal = Journal::new(
        store,
        Some(leadership),
        LeaseTiming::for_worker_timeout(WORKER_TIMEOUT),
        sleep(),
    );
    let db: Db = MemoryAwaitedActionDb::new_with_journal(
        &EvictionPolicy {
            max_seconds: 600,
            ..Default::default()
        },
        Arc::new(Notify::new()),
        MockInstantWrapped::default,
        OperationIdFn::default(),
        Some(journal.clone()),
    );
    db.take_over().await?;
    Ok((db, journal))
}

async fn real_command(url: &str, command: &redis::Cmd) -> Result<redis::Value, Error> {
    let mut connection = redis::Client::open(url)
        .map_err(|err| make_err!(Code::Internal, "{err}"))?
        .get_multiplexed_async_connection()
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    command
        .query_async(&mut connection)
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))
}

/// An action as a fleet's client sends it, `n` making it unique.
fn fleet_action(n: u64) -> Arc<ActionInfo> {
    let mut hash = [0u8; 32];
    hash[..8].copy_from_slice(&n.to_le_bytes());
    let mut info = (*make_base_action_info(
        UNIX_EPOCH + Duration::from_secs(n),
        DigestInfo::new(hash, 142),
    ))
    .clone();
    for (name, value) in [
        ("OSFamily", "linux"),
        ("cpu_count", "4"),
        ("memory_kb", "8388608"),
        (
            "container-image",
            "docker://ghcr.io/example/build-image@sha256:4e1b3c7b7a4f0a3b2a0e8f6c1d9e2b7a5c3f1e0d9c8b7a6f5e4d3c2b1a0f9e8d",
        ),
    ] {
        info.platform_properties
            .insert(name.to_string(), value.to_string());
    }
    Arc::new(info)
}

/// What a new leader takes to replay the state of an 800-worker fleet
/// from a real Redis: 50,000 actions queued and 10,000 executing, from a
/// snapshot and 1,000 changes after it. The budget is five seconds.
/// Run with `NATIVELINK_TEST_REDIS_URL` set; prints what it measured.
#[nativelink_test]
#[ignore = "a timing on the real Redis at NATIVELINK_TEST_REDIS_URL"]
async fn a_fleet_replays_within_the_budget_on_real_redis() -> Result<(), Error> {
    const QUEUED: u64 = 50_000;
    const EXECUTING: u64 = 10_000;
    const TAIL: u64 = 1_000;
    let Ok(url) = std::env::var("NATIVELINK_TEST_REDIS_URL") else {
        eprintln!("NATIVELINK_TEST_REDIS_URL is not set; skipping");
        return Ok(());
    };
    let prefix = format!("replay-timing-{}-", std::process::id());
    let (leader, journal) = real_leader(&url, &prefix).await?;
    let started = std::time::Instant::now();
    let numbers: Vec<u64> = (0..QUEUED + EXECUTING).collect();
    for chunk in numbers.chunks(1_000) {
        let added = futures::future::try_join_all(chunk.iter().map(|&n| {
            let leader = &leader;
            async move {
                let subscriber = leader
                    .add_action(
                        OperationId::from(format!("client-{n}").as_str()),
                        fleet_action(n),
                        Duration::from_mins(1),
                    )
                    .await?;
                if n < EXECUTING {
                    executing(leader, subscriber.borrow().await?).await?;
                }
                Ok::<_, Error>(())
            }
        }))
        .await?;
        drop(added);
    }
    let wrote = started.elapsed();
    let started = std::time::Instant::now();
    assert!(
        journal
            .snapshot(journal.term(), &*leader.snapshot_source())
            .await?
    );
    let snapshotted = started.elapsed();
    for n in QUEUED + EXECUTING..QUEUED + EXECUTING + TAIL {
        leader
            .add_action(
                OperationId::from(format!("client-{n}").as_str()),
                fleet_action(n),
                Duration::from_mins(1),
            )
            .await?;
    }
    let memory = real_command(&url, redis::cmd("INFO").arg("memory")).await?;
    let used = match memory {
        redis::Value::BulkString(bytes) => String::from_utf8_lossy(&bytes)
            .lines()
            .find_map(|line| line.strip_prefix("used_memory_human:").map(str::to_string)),
        redis::Value::VerbatimString { text, .. } => text
            .lines()
            .find_map(|line| line.strip_prefix("used_memory_human:").map(str::to_string)),
        _ => None,
    };
    drop(leader);
    let current =
        || async { real_command(&url, redis::cmd("GET").arg(format!("{prefix}ss_current"))).await };
    let before = current().await?;

    let started = std::time::Instant::now();
    let (successor, _journal) = real_leader(&url, &prefix).await?;
    let replayed = started.elapsed();
    for n in [0, EXECUTING, QUEUED + EXECUTING + TAIL - 1] {
        assert!(
            successor
                .get_awaited_action_by_id(&OperationId::from(format!("client-{n}").as_str()))
                .await?
                .is_some(),
            "client-{n} was not replayed"
        );
    }
    eprintln!(
        "wrote {} operations in {:.2} s, snapshot {:.2} s, then {TAIL} more; replay {:.2} s; used_memory {}",
        QUEUED + EXECUTING,
        wrote.as_secs_f64(),
        snapshotted.as_secs_f64(),
        replayed.as_secs_f64(),
        used.unwrap_or_default()
    );
    // The successor snapshots what it replayed; that lands before the
    // clean-up, or it would be left behind.
    while current().await? == before {
        assert!(
            started.elapsed() < Duration::from_mins(1),
            "the successor's snapshot did not land"
        );
    }
    let keys = real_command(&url, redis::cmd("KEYS").arg(format!("{prefix}*"))).await?;
    if let redis::Value::Array(keys) = keys {
        for key in keys {
            if let redis::Value::BulkString(key) = key {
                real_command(&url, redis::cmd("UNLINK").arg(key)).await?;
            }
        }
    }
    assert!(
        replayed < Duration::from_secs(5),
        "{:.2} s",
        replayed.as_secs_f64()
    );
    Ok(())
}
