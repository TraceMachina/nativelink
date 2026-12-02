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

//! The scheduler's state as a log of records, so the next leader can
//! rebuild what the last one held in memory.
//!
//! A record is one line: `put <operation> <AwaitedAction JSON>` (the whole
//! state after a transition), `client <client operation> <operation>` (a
//! client id now names the operation) or `gone <client operation>
//! <operation>` (that entry left). Replay keeps the highest version of each
//! operation and the client entries that remain, so a record applied twice
//! changes nothing; an operation no entry names is gone.

use core::fmt::Debug;
use core::future::Future;
use core::pin::Pin;
use core::time::Duration;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use nativelink_error::{Code, Error, ResultExt};
use nativelink_store::redis_store::{RedisManager, RedisStore};
use nativelink_util::action_messages::OperationId;
use nativelink_util::leadership::{Leadership, is_not_leader, not_leader};
use nativelink_util::metrics::{
    record_import_skipped, record_missing_journal_batch, record_skipped_journal_record,
    record_undecodable_journal_record, record_unjournaled_acks, set_journal_degraded,
    set_journal_store_evicts,
};
use nativelink_util::spawn;
use nativelink_util::store_trait::is_not_the_master;
use nativelink_util::task::JoinHandleDropGuard;
use parking_lot::Mutex;
use redis::aio::ConnectionLike;
use tokio::sync::{Notify, watch};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::awaited_action_db::AwaitedAction;
use crate::fleet_census::CENSUS_FACT;
use crate::leader_lease::LeaseTiming;
use crate::worker::ADOPTION_WINDOW;

/// Where the awaited-action db sends its records.
#[async_trait]
pub trait JournalSink: Send + Sync + Debug {
    /// Queues `lines` in order and answers a ticket for the last of them.
    /// Called under the db's lock, so the order is the order of the
    /// changes.
    fn push(&self, lines: Vec<String>) -> u64;

    /// Returns once the record with `ticket` is durable, or once the
    /// journal stops waiting for it.
    /// Fails `not_leader` when the store refused it: the lease is
    /// another's.
    async fn durable(&self, ticket: u64) -> Result<(), Error>;

    /// What the journal holds, for a new leader to replay.
    async fn read(&self) -> Result<Replayed, Error>;

    /// Whether records are answered without landing for now.
    fn is_degraded(&self) -> bool {
        false
    }

    /// Waits at most `within` for the record with `ticket` to land: false
    /// when it has not, or when the journal is degraded and may have
    /// dropped it. Fails `not_leader` as `durable` does.
    async fn landed(&self, ticket: u64, _within: Duration) -> Result<bool, Error> {
        self.durable(ticket).await.map(|()| true)
    }

    /// Starts appending after what `read` found, and snapshotting what
    /// `source` gives. What was queued before is dropped: the state it
    /// changed was just replaced.
    fn begin(&self, source: Arc<dyn SnapshotSource>);

    /// Ends the term `begin` started, as this process steps down: nothing
    /// more is appended or snapshotted, and every change waiting on an
    /// append, or made after, fails `not_leader` until the next term. A
    /// batch already sent is answered if it lands within the reply bound.
    async fn end_term(&self) {}
}

/// The state to snapshot, handed over a slice at a time so that no slice
/// holds the db for long. The slices need not be one point in time:
/// replay applies the log after the snapshot by version.
#[async_trait]
pub trait SnapshotSource: Send + Sync {
    /// The records of the slice after `cursor`, which it moves on; `None`
    /// once every record has been given.
    async fn slice(&self, cursor: &mut SnapshotCursor) -> Option<Vec<String>>;

    /// How many operations the state holds.
    async fn operations(&self) -> usize;
}

/// Where a snapshot's walk of the state has got to.
#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per part of the state a snapshot walks, in order"
)]
pub struct SnapshotCursor {
    pub(crate) after_operation: Option<OperationId>,
    pub(crate) operations_done: bool,
    pub(crate) after_client: Option<OperationId>,
    pub(crate) clients_done: bool,
    pub(crate) pods_done: bool,
    pub(crate) census_done: bool,
}

pub(crate) fn put_line(action: &AwaitedAction) -> Result<String, Error> {
    let json = serde_json::to_string(action)
        .map_err(|err| Error::from_std_err(Code::Internal, &err))
        .err_tip(|| "Encoding a journal record")?;
    Ok(format!("put {} {json}", action.operation_id()))
}

pub(crate) fn client_line(client: &OperationId, operation: &OperationId) -> String {
    format!("client {client} {operation}")
}

pub(crate) fn gone_line(client: &OperationId, operation: &OperationId) -> String {
    format!("gone {client} {operation}")
}

/// The fact kinds this build keeps; a fact of another kind is skipped.
pub(crate) const FACT_KINDS: [&str; 3] = ["busy", CENSUS_FACT, "drain"];

/// A fact record: `fact <kind> <key> <json>`. The latest per kind and key
/// wins on replay, and a body of `null` (`&()`) deletes the entry.
pub(crate) fn fact_line(kind: &str, key: &str, body: &impl serde::Serialize) -> String {
    let body = serde_json::to_string(body).unwrap_or_else(|_| "null".to_string());
    format!("fact {kind} {key} {body}")
}

/// The state a sequence of records adds up to.
#[derive(Debug, Default)]
pub struct Replayed {
    operations: BTreeMap<OperationId, AwaitedAction>,
    clients: HashMap<OperationId, OperationId>,
    forgotten: HashSet<OperationId>,
    undecodable: u64,
    skipped: u64,
    /// Fact records by kind and key: the latest body of each.
    facts: HashMap<String, HashMap<String, String>>,
    /// Whether the records may leave out state: a batch or chunk missing,
    /// a record that forgot its operation, an import cut short.
    partial: bool,
}

impl Replayed {
    /// Applies every line of `batch`.
    pub fn apply_batch(&mut self, batch: &str) {
        for line in batch.lines().filter(|line| !line.is_empty()) {
            self.apply(line);
        }
    }

    /// Applies one record: a `put` replaces the operation unless its
    /// version is lower; `client` and `gone` set and clear the entry of
    /// that client id. A record that does not read forgets its operation.
    /// A `fact <kind> <key> <json>` of a kind in `FACT_KINDS` keeps its
    /// key's latest body, and a `null` body removes the key. One of a kind
    /// this build does not know is skipped quietly: a newer image wrote it,
    /// and nothing here needs it.
    pub fn apply(&mut self, line: &str) {
        let mut parts = line.splitn(3, ' ');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("put"), Some(operation), Some(json)) => {
                match serde_json::from_str::<AwaitedAction>(json) {
                    Ok(action) if action.operation_id().to_string() == operation => {
                        self.put(action);
                    }
                    _ => self.forget(operation),
                }
            }
            // A `put` cut short names its operation, whose state is lost.
            (Some("put"), Some(operation), None) => self.forget(operation),
            (Some("client"), Some(client), Some(operation)) => {
                self.client(OperationId::from(client), OperationId::from(operation));
            }
            (Some("gone"), Some(client), Some(operation)) => {
                let client = OperationId::from(client);
                if self.clients.get(&client) == Some(&OperationId::from(operation)) {
                    self.clients.remove(&client);
                }
            }
            (Some("fact"), Some(kind), Some(key_and_body)) if FACT_KINDS.contains(&kind) => {
                match key_and_body.split_once(' ') {
                    Some((key, body))
                        if serde_json::from_str::<serde::de::IgnoredAny>(body).is_ok() =>
                    {
                        self.fact(kind, key, body);
                    }
                    _ => self.not_read(line),
                }
            }
            (Some("fact"), Some(_kind), Some(_key_and_body)) => {
                self.skipped += 1;
                record_skipped_journal_record();
            }
            _ => self.not_read(line),
        }
    }

    fn not_read(&mut self, line: &str) {
        self.undecodable += 1;
        record_undecodable_journal_record();
        error!(
            record = line.chars().take(80).collect::<String>(),
            "A journal record does not read; skipped"
        );
    }

    /// A fact's latest body; `null` deletes it.
    fn fact(&mut self, kind: &str, key: &str, body: &str) {
        let facts = self.facts.entry(kind.to_string()).or_default();
        if body.trim() == "null" {
            facts.remove(key);
        } else {
            facts.insert(key.to_string(), body.to_string());
        }
    }

    /// The live facts of `kind` by key, taken out for what keeps them.
    pub fn take_facts(&mut self, kind: &str) -> HashMap<String, String> {
        self.facts.remove(kind).unwrap_or_default()
    }

    /// Whether the replay may have lost state.
    #[must_use]
    pub const fn is_partial(&self) -> bool {
        self.partial
    }

    /// An operation's state, kept unless a higher version is known.
    pub(crate) fn put(&mut self, action: AwaitedAction) {
        let id = action.operation_id().clone();
        match self.operations.get(&id) {
            Some(known) if known.version() > action.version() => {}
            _ => drop(self.operations.insert(id, action)),
        }
    }

    pub(crate) fn client(&mut self, client: OperationId, operation: OperationId) {
        self.clients.insert(client, operation);
    }

    fn forget(&mut self, operation: &str) {
        self.partial = true;
        self.undecodable += 1;
        record_undecodable_journal_record();
        error!(
            %operation,
            "A journal record of this operation does not read; it is forgotten, and its clients are told it is not found"
        );
        self.forgotten.insert(OperationId::from(operation));
    }

    /// Records that did not read.
    #[must_use]
    pub const fn undecodable(&self) -> u64 {
        self.undecodable
    }

    /// Fact records of a kind this build does not know.
    #[must_use]
    pub const fn skipped(&self) -> u64 {
        self.skipped
    }

    /// The version the records leave `operation` at, if they know it.
    #[must_use]
    pub fn version_of(&self, operation: &OperationId) -> Option<i64> {
        self.operations.get(operation).map(AwaitedAction::version)
    }

    /// How many operations the records leave.
    #[must_use]
    pub fn operations(&self) -> usize {
        self.operations.len()
    }

    /// The operations that remain, each with the client ids naming it, and
    /// only those: one no client names is gone, as is one forgotten.
    pub(crate) fn into_state(
        mut self,
    ) -> (
        BTreeMap<OperationId, AwaitedAction>,
        Vec<(OperationId, OperationId)>,
    ) {
        for operation in &self.forgotten {
            self.operations.remove(operation);
        }
        let clients: Vec<(OperationId, OperationId)> = self
            .clients
            .into_iter()
            .filter(|(_, operation)| self.operations.contains_key(operation))
            .collect();
        let named: HashSet<&OperationId> = clients.iter().map(|(_, operation)| operation).collect();
        let operations = self
            .operations
            .into_iter()
            .filter(|(operation, _)| named.contains(operation))
            .collect();
        (operations, clients)
    }
}

tokio::task_local! {
    /// Set over a matching pass or a worker's update: its changes do not
    /// each wait for their batch; it waits once, for the last, after it
    /// lets go of its locks.
    static DEFERRED: core::cell::RefCell<Option<(Arc<dyn JournalSink>, u64)>>;
}

/// What a pass that deferred its waits must wait for before it answers.
#[derive(Default)]
pub(crate) struct Deferred(Option<(Arc<dyn JournalSink>, u64)>);

impl Deferred {
    /// Waits for the last record the pass pushed, as `durable` does.
    pub(crate) async fn durable(self) -> Result<(), Error> {
        match self.0 {
            Some((journal, ticket)) => journal.durable(ticket).await,
            None => Ok(()),
        }
    }
}

/// Whether this task is inside a deferral, whose opener waits for the
/// journal.
pub(crate) fn deferring() -> bool {
    DEFERRED.try_with(|_| ()).is_ok()
}

/// Runs `pass` with the journal waits of its changes deferred to one.
/// Inside another deferral, the outer one waits for them.
pub(crate) async fn deferring_durability<F: Future>(pass: F) -> (F::Output, Deferred) {
    if deferring() {
        return (pass.await, Deferred::default());
    }
    DEFERRED
        .scope(core::cell::RefCell::new(None), async {
            let output = pass.await;
            (output, Deferred(DEFERRED.with(core::cell::RefCell::take)))
        })
        .await
}

/// Takes over the wait for `ticket` when a pass is deferring its waits.
pub(crate) fn defer(journal: &Arc<dyn JournalSink>, ticket: u64) -> bool {
    DEFERRED
        .try_with(|deferred| {
            let mut deferred = deferred.borrow_mut();
            let last = deferred
                .as_ref()
                .map_or(ticket, |(_, last)| (*last).max(ticket));
            *deferred = Some((journal.clone(), last));
        })
        .is_ok()
}

/// The journal's keys, under the store's key prefix.
const HEAD_KEY: &str = "sj_head";
const CURRENT_KEY: &str = "ss_current";

fn batch_key(seq: u64) -> String {
    format!("sj_{seq}")
}

/// At most this many records, or this many bytes, go in one append.
const MAX_BATCH_RECORDS: usize = 256;
const MAX_BATCH_BYTES: usize = 1 << 20;

/// Bytes queued past which the journal stops appending rather than grow:
/// a store that is slow but not full.
pub const DEFAULT_QUEUE_CAP_BYTES: usize = 64 << 20;

/// Keys read per `MGET`.
const READ_BATCH: usize = 100;

/// Keys deleted per `UNLINK`.
const UNLINK_BATCH: usize = 1_000;

/// About this many bytes of records go in one snapshot chunk.
const CHUNK_BYTES: usize = 1 << 20;

/// How often the snapshot task looks at the log, and the longest it lets
/// the log grow without a snapshot.
const SNAPSHOT_CHECK_EVERY: Duration = Duration::from_mins(1);
const SNAPSHOT_AT_LEAST_EVERY: Duration = Duration::from_mins(30);

/// What an operation is taken to weigh in a snapshot before the first one
/// says.
const ESTIMATED_RECORD_BYTES: u64 = 2 << 10;

/// The previous backend's keys: an operation's record, a client id's
/// operation, a client's keepalive. Its search indexes are named after
/// the first.
const OLD_OPERATION_PREFIX: &str = "aa_";
const OLD_CLIENT_PREFIX: &str = "cid_";
const OLD_KEEPALIVE_PREFIX: &str = "ck_";

/// Keys the import reads per round trip.
const IMPORT_BATCH: usize = 1_000;

fn chunk_key(id: &str, n: u64) -> String {
    format!("ss_{id}_{n}")
}

/// The wait before an append that had no answer is sent again.
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// How often an answer sent before its record was durable is warned of.
const WARN_EVERY: Duration = Duration::from_mins(1);

/// What the journal needs of its store; every write is fenced by the
/// scheduler lease.
#[async_trait]
pub trait JournalStore: Send + Sync + 'static {
    /// Appends batch `seq`; lands once however often it is sent.
    async fn append(&self, seq: u64, batch: &[u8]) -> Result<(), Error>;
    async fn set(&self, key: &str, value: &[u8]) -> Result<(), Error>;
    async fn unlink(&self, keys: &[String]) -> Result<(), Error>;
    async fn get(&self, keys: &[String]) -> Result<Vec<Option<Bytes>>, Error>;
    async fn keys(&self, prefix: &str) -> Result<Vec<String>, Error>;
    async fn info(&self, section: &str) -> Result<String, Error>;
    async fn config(&self, name: &str) -> Result<Option<String>, Error>;
    /// The fields of each hash, for the import of the previous backend.
    async fn hashes(
        &self,
        keys: &[String],
        fields: &[&str],
    ) -> Result<Vec<Vec<Option<Bytes>>>, Error>;
    async fn search_indexes(&self) -> Result<Vec<String>, Error>;
    async fn drop_search_index(&self, name: &str) -> Result<(), Error>;
    /// What the store puts before every key.
    fn key_prefix(&self) -> &str;
}

#[async_trait]
impl<C, M> JournalStore for RedisStore<C, M>
where
    C: Clone + ConnectionLike + Sync + Send + 'static,
    M: RedisManager<C> + Sync + Send + 'static,
{
    async fn append(&self, seq: u64, batch: &[u8]) -> Result<(), Error> {
        self.journal_append(&batch_key(seq), HEAD_KEY, seq, batch)
            .await
            .map(drop)
    }

    async fn set(&self, key: &str, value: &[u8]) -> Result<(), Error> {
        self.fenced_string_set(key, value).await
    }

    async fn unlink(&self, keys: &[String]) -> Result<(), Error> {
        self.fenced_unlink(keys).await
    }

    async fn get(&self, keys: &[String]) -> Result<Vec<Option<Bytes>>, Error> {
        self.get_strings(keys).await
    }

    async fn keys(&self, prefix: &str) -> Result<Vec<String>, Error> {
        self.keys_with_prefix(prefix).await
    }

    async fn info(&self, section: &str) -> Result<String, Error> {
        Self::info(self, section).await
    }

    async fn config(&self, name: &str) -> Result<Option<String>, Error> {
        self.config_get(name).await
    }

    async fn hashes(
        &self,
        keys: &[String],
        fields: &[&str],
    ) -> Result<Vec<Vec<Option<Bytes>>>, Error> {
        self.hash_fields(keys, fields).await
    }

    async fn search_indexes(&self) -> Result<Vec<String>, Error> {
        Self::search_indexes(self).await
    }

    async fn drop_search_index(&self, name: &str) -> Result<(), Error> {
        Self::drop_search_index(self, name).await
    }

    fn key_prefix(&self) -> &str {
        Self::key_prefix(self)
    }
}

/// `ss_current`: the snapshot replay starts from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SnapshotPointer {
    pub(crate) id: String,
    /// The last sequence number the snapshot covers.
    pub(crate) covers: u64,
    pub(crate) chunks: u64,
    pub(crate) records: u64,
    /// Whether the previous backend's keys were imported into it.
    pub(crate) imported: bool,
}

impl SnapshotPointer {
    fn encode(&self) -> String {
        format!(
            "{} {} {} {} {}",
            self.id,
            self.covers,
            self.chunks,
            self.records,
            u8::from(self.imported)
        )
    }

    fn parse(value: &[u8]) -> Option<Self> {
        let value = core::str::from_utf8(value).ok()?;
        let mut parts = value.split(' ');
        Some(Self {
            id: parts.next()?.to_string(),
            covers: parts.next()?.parse().ok()?,
            chunks: parts.next()?.parse().ok()?,
            records: parts.next()?.parse().ok()?,
            imported: parts.next()? == "1",
        })
    }
}

/// What the appender does next.
enum Next {
    /// Its term is over.
    Ended,
    /// Nothing to send.
    Idle,
    Batch {
        seq: u64,
        batch: String,
        last_ticket: u64,
    },
}

/// Sleeps for a duration on the scheduler's clock.
pub type JournalSleep =
    Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent conditions of the journal, each read on its own"
)]
struct JournalState {
    /// Records not yet appended, each with its ticket.
    records: VecDeque<(u64, String)>,
    bytes: usize,
    next_ticket: u64,
    /// Bumped by `read`, as a new leader takes over; the tasks of an
    /// earlier term stop.
    term: u64,
    /// Whether a term has begun: before it, nothing is queued.
    appending: bool,
    /// Appending nothing, every record answered unjournaled.
    degraded: bool,
    /// The highest ticket answered without its record appended: dropped
    /// while degraded, before a term began, or as one ended.
    dropped_through: u64,
    /// The store refused an append for the lease: until a snapshot lands,
    /// every record fails `not_leader`.
    refused: bool,
    /// The term is ending: only a batch already sent may still be answered.
    ending: bool,
    /// The head `read` found.
    head: u64,
    /// The next batch's sequence number.
    next_seq: u64,
    /// The last batch that landed; batches land in order.
    landed: u64,
    snapshot: Option<SnapshotPointer>,
    /// The previous backend's search indexes, once its state is imported:
    /// the next snapshot says so as it becomes current, and then they and
    /// its keys go.
    import_pending: bool,
    /// Bytes of the current snapshot, and of the log appended since.
    snapshot_bytes: u64,
    log_bytes: u64,
}

/// The scheduler's state as a log on the store: records are queued in the
/// order of the changes, appended in batches by one task, and a change is
/// answered once its batch is durable, or after the reply bound at most.
pub struct Journal {
    store: Arc<dyn JournalStore>,
    /// Closed when the store shows its primary is no longer the master.
    leadership: Option<Arc<Leadership>>,
    reply_bound: Duration,
    /// How long importing the previous backend's state may take: half the
    /// window a worker keeps its actions for, so what the import finds is
    /// still running when the leader opens. Replay runs beside the lease
    /// task, so the lease does not bound it.
    import_bound: Duration,
    sleep: JournalSleep,
    queue_cap: usize,
    state: Mutex<JournalState>,
    wake: Notify,
    /// The highest ticket answered.
    answered: watch::Sender<u64>,
    /// The highest ticket failed because the store refused the lease.
    failed: watch::Sender<u64>,
    warned: Mutex<Option<Instant>>,
    appender: Mutex<Option<JoinHandleDropGuard<()>>>,
    snapshots: Mutex<Option<JoinHandleDropGuard<()>>>,
    /// Woken as the journal degrades, so recovery starts within a reply
    /// bound rather than at the next look.
    degraded_wake: Notify,
    /// Held through a snapshot: two at once could compact away the log
    /// the one made current last still needs.
    snapshotting: tokio::sync::Mutex<()>,
    weak: Weak<Self>,
}

impl Debug for Journal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Journal").finish_non_exhaustive()
    }
}

impl Journal {
    /// A journal on `store` for a scheduler leading under a lease with
    /// `timing`: a change waits for its record at most a renewal, and the
    /// import of the previous backend's state at most the lease's TTL.
    /// Waits are slept with `sleep`.
    pub fn new(
        store: Arc<dyn JournalStore>,
        leadership: Option<Arc<Leadership>>,
        timing: LeaseTiming,
        sleep: JournalSleep,
    ) -> Arc<Self> {
        Self::with_queue_cap(store, leadership, timing, sleep, DEFAULT_QUEUE_CAP_BYTES)
    }

    /// `new` with the bytes queued past which the journal degrades.
    pub fn with_queue_cap(
        store: Arc<dyn JournalStore>,
        leadership: Option<Arc<Leadership>>,
        timing: LeaseTiming,
        sleep: JournalSleep,
        queue_cap: usize,
    ) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            store,
            leadership,
            reply_bound: timing.renew,
            import_bound: ADOPTION_WINDOW / 2,
            sleep,
            queue_cap,
            state: Mutex::new(JournalState::default()),
            wake: Notify::new(),
            answered: watch::channel(0).0,
            failed: watch::channel(0).0,
            warned: Mutex::new(None),
            appender: Mutex::new(None),
            snapshots: Mutex::new(None),
            snapshotting: tokio::sync::Mutex::new(()),
            degraded_wake: Notify::new(),
            weak: weak.clone(),
        })
    }

    /// Whether the journal appends nothing for now.
    #[must_use]
    pub fn is_degraded(&self) -> bool {
        self.state.lock().degraded
    }

    fn answer(&self, ticket: u64) {
        self.answered.send_if_modified(|answered| {
            let moved = ticket > *answered;
            *answered = (*answered).max(ticket);
            moved
        });
    }

    /// Stops appending: what is queued is answered unjournaled, and so is
    /// every record after it until the journal recovers.
    fn degrade(&self, state: &mut JournalState, why: &str) {
        if !state.degraded {
            warn!(
                why,
                queued = state.records.len(),
                "The scheduler's journal stops appending; scheduling goes on from memory, and a failover now runs again what it does meanwhile"
            );
            set_journal_degraded(true);
            self.degraded_wake.notify_one();
        }
        state.degraded = true;
        record_unjournaled_acks(state.records.len() as u64);
        state.records.clear();
        state.bytes = 0;
        state.dropped_through = state.next_ticket;
        self.answer(state.next_ticket);
    }

    /// The store refused an append for the lease: what is queued, and what
    /// comes until a snapshot lands, fails `not_leader`. Appends stop as
    /// when degraded, so the snapshot covers what was dropped if this
    /// process goes on leading.
    fn refuse(&self, state: &mut JournalState) {
        if !state.refused {
            warn!(
                "The store refused the scheduler's journal for the lease; changes fail until a snapshot lands"
            );
        }
        state.refused = true;
        state.degraded = true;
        state.records.clear();
        state.bytes = 0;
        let failed = state.next_ticket;
        self.failed.send_if_modified(|highest| {
            let moved = failed > *highest;
            *highest = (*highest).max(failed);
            moved
        });
        self.degraded_wake.notify_one();
    }

    /// Takes the next batch, if there is one to send.
    fn next_batch(&self, term: u64) -> Next {
        let mut state = self.state.lock();
        if state.term != term {
            return Next::Ended;
        }
        if state.degraded || state.records.is_empty() {
            return Next::Idle;
        }
        let mut batch = String::new();
        let mut last_ticket = 0;
        let mut taken = 0;
        while let Some((ticket, line)) = state.records.front() {
            if taken > 0
                && (taken == MAX_BATCH_RECORDS || batch.len() + line.len() + 1 > MAX_BATCH_BYTES)
            {
                break;
            }
            if taken > 0 {
                batch.push('\n');
            }
            batch.push_str(line);
            last_ticket = *ticket;
            taken += 1;
            state.records.pop_front();
        }
        state.bytes = state.bytes.saturating_sub(batch.len() + 1);
        let seq = state.next_seq;
        state.next_seq += 1;
        Next::Batch {
            seq,
            batch,
            last_ticket,
        }
    }

    async fn append_all(self: Arc<Self>, term: u64) {
        loop {
            let (seq, batch, last_ticket) = match self.next_batch(term) {
                Next::Ended => return,
                Next::Idle => {
                    self.wake.notified().await;
                    continue;
                }
                Next::Batch {
                    seq,
                    batch,
                    last_ticket,
                } => (seq, batch, last_ticket),
            };
            if self.send(term, seq, batch.as_bytes()).await {
                {
                    let mut state = self.state.lock();
                    state.landed = state.landed.max(seq);
                    state.log_bytes += batch.len() as u64;
                }
                self.answer(last_ticket);
            }
        }
    }

    /// Sends batch `seq` until it lands, the journal degrades, or the term
    /// ends. Sent again, it lands once.
    async fn send(&self, term: u64, seq: u64, batch: &[u8]) -> bool {
        loop {
            if self.state.lock().term != term {
                return false;
            }
            let err = match self.store.append(seq, batch).await {
                Ok(()) => return true,
                Err(err) => err,
            };
            if err.code == Code::ResourceExhausted {
                let mut state = self.state.lock();
                // Refused, so never landed: the number is used again once
                // the journal recovers, and the log has no gap.
                if state.next_seq == seq + 1 {
                    state.next_seq = seq;
                }
                self.degrade(&mut state, "the store is out of memory");
                return false;
            }
            if is_not_the_master(&err) {
                warn!(
                    ?err,
                    "The scheduler's journal found its store's primary demoted"
                );
                if let Some(leadership) = &self.leadership {
                    leadership.refuse();
                }
                tokio::time::sleep(self.reply_bound).await;
            } else if is_not_leader(&err) {
                let mut state = self.state.lock();
                if state.term == term {
                    if state.next_seq == seq + 1 {
                        state.next_seq = seq;
                    }
                    self.refuse(&mut state);
                }
                return false;
            } else {
                warn!(
                    ?err,
                    seq, "A journal append had no answer; sending it again"
                );
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
    }

    /// Snapshots and compacts while `term` lasts: at once, when the log
    /// since the last snapshot outweighs it twice, at least every
    /// `SNAPSHOT_AT_LEAST_EVERY` while anything was appended, and every
    /// reply bound while degraded, after freeing what it can.
    async fn keep_snapshots(self: Arc<Self>, term: u64, source: Arc<dyn SnapshotSource>) {
        let mut since = Duration::ZERO;
        let mut first = true;
        // Space is freed once a degraded window: what a scan finds does not
        // come back while nothing is appended.
        let mut freed = false;
        loop {
            let (due, degraded, imported) = {
                let state = self.state.lock();
                if state.term != term {
                    return;
                }
                let due = first
                    || state.degraded
                    || state.log_bytes > 2 * state.snapshot_bytes.max(1)
                    || (since >= SNAPSHOT_AT_LEAST_EVERY && state.log_bytes > 0);
                (
                    due,
                    state.degraded,
                    state
                        .snapshot
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.imported),
                )
            };
            // A clean-up of the previous backend cut short is tried again
            // at each look until it is done.
            if imported && !first && !degraded {
                self.free_space().await;
            }
            if !degraded {
                freed = false;
            }
            if due {
                if degraded && !freed {
                    self.free_space().await;
                    freed = true;
                }
                match self.snapshot(term, &*source).await {
                    Ok(true) => {
                        if first {
                            self.free_space().await;
                        }
                        first = false;
                        since = Duration::ZERO;
                    }
                    Ok(false) => {}
                    Err(err) => warn!(?err, "Could not snapshot the scheduler's state"),
                }
            }
            let wait = if self.is_degraded() {
                self.reply_bound
            } else {
                SNAPSHOT_CHECK_EVERY
            };
            tokio::select! {
                () = (self.sleep)(wait) => since += wait,
                () = self.degraded_wake.notified() => {}
            }
        }
    }

    /// Writes a snapshot of what `source` holds and makes it current, then
    /// deletes what it supersedes. `false` when there is no room for one
    /// or the term ended. A degraded journal appends again from here: the
    /// snapshot covers what it did not append.
    pub async fn snapshot(&self, term: u64, source: &dyn SnapshotSource) -> Result<bool, Error> {
        let _snapshotting = self.snapshotting.lock().await;
        let known = self.state.lock().snapshot_bytes;
        let needed = if known > 0 {
            known
        } else {
            source.operations().await as u64 * ESTIMATED_RECORD_BYTES
        };
        if !self.has_room(needed).await? {
            info!(
                needed,
                "No room on the store for a snapshot of the scheduler's state yet"
            );
            return Ok(false);
        }
        let (covers, imported, resumed) = {
            let mut state = self.state.lock();
            if state.term != term {
                return Ok(false);
            }
            let resumed = state.degraded;
            if resumed {
                info!("The scheduler's journal appends again");
                set_journal_degraded(false);
                state.degraded = false;
                state.refused = false;
            }
            (
                state.landed,
                state.import_pending
                    || state
                        .snapshot
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.imported),
                resumed,
            )
        };
        // Until this snapshot is current, what the journal dropped while
        // degraded is nowhere on the store: failing, it degrades again.
        let failed = |err: Error| {
            if resumed {
                let mut state = self.state.lock();
                if is_not_leader(&err) {
                    self.refuse(&mut state);
                } else {
                    self.degrade(&mut state, "a snapshot to recover with failed");
                }
            }
            err
        };
        let id = Uuid::new_v4().simple().to_string();
        let (chunks, records, bytes) = match self.write_chunks(&id, source).await {
            Ok(written) => written,
            Err((err, chunks)) => {
                self.delete_chunks(&id, chunks).await;
                return Err(failed(err));
            }
        };
        let pointer = SnapshotPointer {
            id: id.clone(),
            covers,
            chunks,
            records,
            imported,
        };
        if self.state.lock().term != term {
            self.delete_chunks(&id, chunks).await;
            return Ok(false);
        }
        if let Err(err) = self.make_current(&pointer).await {
            self.delete_chunks(&id, chunks).await;
            return Err(failed(err));
        }
        let previous = {
            let mut state = self.state.lock();
            state.snapshot_bytes = bytes;
            state.log_bytes = 0;
            state.import_pending = false;
            state.snapshot.replace(pointer)
        };
        let mut superseded = Vec::new();
        if let Some(previous) = &previous {
            superseded.extend((0..previous.chunks).map(|n| chunk_key(&previous.id, n)));
        }
        let from = previous.map_or(1, |previous| previous.covers + 1);
        superseded.extend((from..=covers).map(batch_key));
        self.unlink_all(superseded).await;
        info!(%id, covers, chunks, records, "Snapshotted the scheduler's state");
        Ok(true)
    }

    /// Sets `ss_current`. A set whose answer was lost may have landed: it
    /// is read back before the chunks are given up.
    async fn make_current(&self, pointer: &SnapshotPointer) -> Result<(), Error> {
        let value = pointer.encode();
        let Err(err) = self.store.set(CURRENT_KEY, value.as_bytes()).await else {
            return Ok(());
        };
        let current = self.store.get(&[CURRENT_KEY.to_string()]).await;
        if current
            .is_ok_and(|current| current.first().cloned().flatten() == Some(Bytes::from(value)))
        {
            return Ok(());
        }
        Err(err)
    }

    /// Writes `source`'s records as chunks of snapshot `id`, answering how
    /// many chunks, records and bytes; on failure, the error and how many
    /// chunks may have landed.
    async fn write_chunks(
        &self,
        id: &str,
        source: &dyn SnapshotSource,
    ) -> Result<(u64, u64, u64), (Error, u64)> {
        let mut cursor = SnapshotCursor::default();
        let mut chunk = String::new();
        let (mut chunks, mut records, mut bytes) = (0, 0, 0);
        loop {
            let lines = source.slice(&mut cursor).await;
            let done = lines.is_none();
            for line in lines.into_iter().flatten() {
                chunk.push_str(&line);
                chunk.push('\n');
                records += 1;
            }
            if chunk.len() >= CHUNK_BYTES || (done && !chunk.is_empty()) {
                self.store
                    .set(&chunk_key(id, chunks), chunk.as_bytes())
                    .await
                    .map_err(|err| (err, chunks + 1))?;
                bytes += chunk.len() as u64;
                chunks += 1;
                chunk.clear();
            }
            if done {
                return Ok((chunks, records, bytes));
            }
        }
    }

    async fn delete_chunks(&self, id: &str, chunks: u64) {
        self.unlink_all((0..chunks).map(|n| chunk_key(id, n)).collect())
            .await;
    }

    async fn unlink_all(&self, keys: Vec<String>) {
        for batch in keys.chunks(UNLINK_BATCH) {
            if let Err(err) = self.store.unlink(batch).await {
                warn!(?err, "Could not delete superseded journal keys");
                return;
            }
        }
    }

    /// Deletes what no reader needs: chunks of any snapshot but the current
    /// one (left by a leader that died writing one), and batches the
    /// current snapshot covers (left by one that died compacting).
    async fn free_space(&self) {
        let current = self.state.lock().snapshot.clone();
        let mut doomed = Vec::new();
        match self.store.keys("ss_").await {
            Ok(keys) => doomed.extend(keys.into_iter().filter(|key| {
                key != CURRENT_KEY
                    && current
                        .as_ref()
                        .is_none_or(|current| !key.starts_with(&format!("ss_{}_", current.id)))
            })),
            Err(err) => warn!(?err, "Could not list the scheduler's snapshot keys"),
        }
        if current.as_ref().is_some_and(|current| current.imported)
            && self.delete_previous_backend().await
        {
            self.clear_imported().await;
        }
        if let Some(current) = &current {
            match self.store.keys("sj_").await {
                Ok(keys) => doomed.extend(keys.into_iter().filter(|key| {
                    key.strip_prefix("sj_")
                        .and_then(|seq| seq.parse::<u64>().ok())
                        .is_some_and(|seq| seq <= current.covers)
                })),
                Err(err) => warn!(?err, "Could not list the scheduler's journal keys"),
            }
        }
        self.unlink_all(doomed).await;
    }

    /// Deletes what the previous backend left once its state is imported:
    /// its search index first, and its keys only once the index is gone,
    /// so a cleanup cut short never leaves an index over missing keys.
    /// `true` once nothing of it is left.
    async fn delete_previous_backend(&self) -> bool {
        for index in self.previous_indexes().await {
            if let Err(err) = self.store.drop_search_index(&index).await {
                warn!(?err, %index, "Could not drop the previous scheduler backend's index");
            }
        }
        if !self.previous_indexes().await.is_empty() {
            warn!(
                "The previous scheduler backend's index is still there; its keys are kept until it goes"
            );
            return false;
        }
        let mut gone = true;
        for prefix in [
            OLD_OPERATION_PREFIX,
            OLD_CLIENT_PREFIX,
            OLD_KEEPALIVE_PREFIX,
        ] {
            match self.store.keys(prefix).await {
                Ok(keys) if keys.is_empty() => {}
                Ok(keys) => {
                    self.unlink_all(keys).await;
                    gone &= self
                        .store
                        .keys(prefix)
                        .await
                        .is_ok_and(|keys| keys.is_empty());
                }
                Err(err) => {
                    warn!(
                        ?err,
                        prefix, "Could not list the previous scheduler backend's keys"
                    );
                    gone = false;
                }
            }
        }
        gone
    }

    /// The previous backend's search indexes that are this deployment's.
    /// It named them after its key prefix and indexed keys with it alone,
    /// without the store's key prefix, so only a store with none has any.
    async fn previous_indexes(&self) -> Vec<String> {
        if !self.store.key_prefix().is_empty() {
            return Vec::new();
        }
        match self.store.search_indexes().await {
            Ok(indexes) => indexes
                .into_iter()
                .filter(|index| index.starts_with(OLD_OPERATION_PREFIX))
                .collect(),
            Err(err) => {
                warn!(?err, "Could not list the store's search indexes");
                Vec::new()
            }
        }
    }

    /// The previous backend is gone: the current snapshot stops saying it
    /// was imported, so its index appearing again reads as a rollback.
    async fn clear_imported(&self) {
        let _snapshotting = self.snapshotting.lock().await;
        let Some(mut pointer) = self.state.lock().snapshot.clone() else {
            return;
        };
        pointer.imported = false;
        match self.make_current(&pointer).await {
            Ok(()) => {
                let mut state = self.state.lock();
                if state
                    .snapshot
                    .as_ref()
                    .is_some_and(|current| current.id == pointer.id)
                {
                    state.snapshot = Some(pointer);
                }
                info!("The previous scheduler backend's keys and index are gone");
            }
            Err(err) => warn!(
                ?err,
                "Could not record that the previous scheduler backend is gone"
            ),
        }
    }

    /// The previous backend's state: each operation's record at its
    /// version and each client id's operation. A record that does not read
    /// forgets its operation.
    async fn import(&self, found: &AtomicU64) -> Result<Replayed, Error> {
        let mut replayed = Replayed::default();
        let operations = self.store.keys(OLD_OPERATION_PREFIX).await?;
        found.store(operations.len() as u64, Ordering::Release);
        for keys in operations.chunks(IMPORT_BATCH) {
            let records = self.store.hashes(keys, &["data", "version"]).await?;
            for (key, fields) in keys.iter().zip(records) {
                let operation = &key[OLD_OPERATION_PREFIX.len()..];
                let field = |n: usize| fields.get(n).cloned().flatten();
                let action = field(0)
                    .and_then(|data| serde_json::from_slice::<AwaitedAction>(&data).ok())
                    .zip(field(1).and_then(|version| {
                        core::str::from_utf8(&version).ok()?.parse::<i64>().ok()
                    }));
                match action {
                    Some((mut action, version)) => {
                        action.set_version(version);
                        replayed.put(action);
                    }
                    None => replayed.forget(operation),
                }
            }
        }
        let clients = self.store.keys(OLD_CLIENT_PREFIX).await?;
        for keys in clients.chunks(IMPORT_BATCH) {
            let mappings = self.store.hashes(keys, &["data"]).await?;
            for (key, fields) in keys.iter().zip(mappings) {
                if let Some(operation) = fields
                    .first()
                    .cloned()
                    .flatten()
                    .and_then(|data| serde_json::from_slice::<OperationId>(&data).ok())
                {
                    replayed.client(
                        OperationId::from(&key[OLD_CLIENT_PREFIX.len()..]),
                        operation,
                    );
                }
            }
        }
        info!(
            operations = replayed.operations(),
            "Imported the previous scheduler backend's state"
        );
        Ok(replayed)
    }

    /// `import`, for at most the import bound: past it the leader starts
    /// empty, and what it left is counted and alerted.
    async fn bounded_import(&self) -> Result<Replayed, Error> {
        let found = AtomicU64::new(0);
        tokio::select! {
            imported = self.import(&found) => imported,
            () = (self.sleep)(self.import_bound) => {
                let left = found.load(Ordering::Acquire);
                record_import_skipped(left);
                error!(
                    left,
                    bound = ?self.import_bound,
                    "Importing the previous scheduler backend's state ran past its bound; starting empty, and its clients will execute again"
                );
                Ok(Replayed {
                    partial: true,
                    ..Replayed::default()
                })
            }
        }
    }

    /// Whether the store has `needed` bytes free under its `maxmemory`; a
    /// store with none set always has.
    async fn has_room(&self, needed: u64) -> Result<bool, Error> {
        let info = self.store.info("memory").await?;
        let field = |name: &str| {
            info.lines().find_map(|line| {
                line.strip_prefix(name)?
                    .strip_prefix(':')?
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
        };
        Ok(match (field("used_memory"), field("maxmemory")) {
            (Some(used), Some(max)) if max > 0 => max.saturating_sub(used) >= needed,
            _ => true,
        })
    }

    /// Warns, and alerts, when the store may evict keys: an evicted lease
    /// makes the leader step down and an evicted batch is a gap, so the
    /// scheduler runs on, but the store should not evict. A store that
    /// does not say (managed servers often refuse `CONFIG`) is let be.
    async fn check_eviction_policy(&self) {
        match self.store.config("maxmemory-policy").await {
            Ok(Some(policy)) if policy != "noeviction" => {
                set_journal_store_evicts(true);
                warn!(
                    %policy,
                    "The scheduler's state store may evict keys; give it maxmemory-policy noeviction"
                );
            }
            Ok(Some(_)) => set_journal_store_evicts(false),
            Ok(None) | Err(_) => info!(
                "Could not read the scheduler's state store's maxmemory-policy; it should be noeviction"
            ),
        }
    }

    /// The current term, for a test that snapshots by hand.
    #[must_use]
    pub fn term(&self) -> u64 {
        self.state.lock().term
    }

    async fn read_snapshot(
        &self,
        snapshot: &SnapshotPointer,
        replayed: &mut Replayed,
    ) -> Result<(), Error> {
        let keys = (0..snapshot.chunks)
            .map(|n| chunk_key(&snapshot.id, n))
            .collect();
        for (n, chunk) in self.read_strings(keys).await?.into_iter().enumerate() {
            if let Some(chunk) = chunk {
                replayed.apply_batch(&String::from_utf8_lossy(&chunk));
            } else {
                replayed.partial = true;
                record_missing_journal_batch();
                error!(snapshot = %snapshot.id, chunk = n, "A chunk of the scheduler's snapshot is missing; its operations are not known");
            }
        }
        Ok(())
    }

    async fn read_strings(&self, keys: Vec<String>) -> Result<Vec<Option<Bytes>>, Error> {
        let mut values = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(READ_BATCH) {
            values.extend(self.store.get(chunk).await?);
        }
        Ok(values)
    }
}

#[async_trait]
impl JournalSink for Journal {
    fn push(&self, lines: Vec<String>) -> u64 {
        let mut state = self.state.lock();
        let count = lines.len() as u64;
        state.next_ticket += count;
        let last = state.next_ticket;
        if !state.appending {
            state.dropped_through = last;
            self.answer(last);
            return last;
        }
        if state.refused {
            self.failed.send_if_modified(|highest| {
                let moved = last > *highest;
                *highest = (*highest).max(last);
                moved
            });
            return last;
        }
        // Failed with the rest once the term ends, not before: failing it
        // now would fail the batch in flight too.
        if state.ending {
            return last;
        }
        if state.degraded {
            record_unjournaled_acks(count);
            state.dropped_through = last;
            self.answer(last);
            return last;
        }
        for (ticket, line) in (last + 1 - count..=last).zip(lines) {
            state.bytes += line.len() + 1;
            state.records.push_back((ticket, line));
        }
        if state.bytes > self.queue_cap {
            self.degrade(
                &mut state,
                "its queue is past its cap: the store is too slow",
            );
        }
        drop(state);
        self.wake.notify_one();
        last
    }

    async fn durable(&self, ticket: u64) -> Result<(), Error> {
        let mut answered = self.answered.subscribe();
        let mut failed = self.failed.subscribe();
        tokio::select! {
            biased;
            _ = answered.wait_for(|answered| *answered >= ticket) => {}
            _ = failed.wait_for(|failed| *failed >= ticket) => return Err(not_leader()),
            () = (self.sleep)(self.reply_bound) => {
                if self.state.lock().ending {
                    return Err(not_leader());
                }
                record_unjournaled_acks(1);
                let mut warned = self.warned.lock();
                if warned.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
                    warn!(
                        bound = ?self.reply_bound,
                        "A scheduler change was answered before its journal record was durable; a failover now runs it again"
                    );
                    *warned = Some(Instant::now());
                }
            }
        }
        Ok(())
    }

    fn is_degraded(&self) -> bool {
        Self::is_degraded(self)
    }

    async fn landed(&self, ticket: u64, within: Duration) -> Result<bool, Error> {
        if self.is_degraded() {
            return Ok(false);
        }
        let mut answered = self.answered.subscribe();
        let mut failed = self.failed.subscribe();
        tokio::select! {
            biased;
            _ = answered.wait_for(|answered| *answered >= ticket) => {}
            _ = failed.wait_for(|failed| *failed >= ticket) => return Err(not_leader()),
            () = (self.sleep)(within) => return Ok(false),
        }
        // A degraded journal answers what it drops, and recovering does not
        // bring a dropped record back.
        let state = self.state.lock();
        Ok(!state.degraded && ticket > state.dropped_through)
    }

    async fn read(&self) -> Result<Replayed, Error> {
        self.check_eviction_policy().await;
        {
            // The tasks of the last term stop, and nothing is appended until
            // `begin`.
            let mut state = self.state.lock();
            state.term += 1;
            state.appending = false;
            state.refused = false;
            state.ending = false;
            state.records.clear();
            state.bytes = 0;
            state.dropped_through = state.next_ticket;
            self.answer(state.next_ticket);
        }
        let current = self
            .store
            .get(&[CURRENT_KEY.to_string()])
            .await
            .err_tip(|| "Reading the scheduler's snapshot pointer")?;
        let snapshot = current
            .into_iter()
            .next()
            .flatten()
            .and_then(|value| SnapshotPointer::parse(&value));
        let head = self
            .store
            .get(&[HEAD_KEY.to_string()])
            .await?
            .into_iter()
            .next()
            .flatten()
            .and_then(|head| core::str::from_utf8(&head).ok()?.parse::<u64>().ok())
            .unwrap_or(0);
        // The previous backend makes its index again as it starts: with a
        // journal beside it, it ran after the journal, so its keys are the
        // newer state.
        let indexes = self.previous_indexes().await;
        // A snapshot that says it was imported wins over what the previous
        // backend left: an index and keys still there are a cleanup cut
        // short, not a rollback.
        let rolled_back =
            snapshot.as_ref().is_some_and(|snapshot| !snapshot.imported) && !indexes.is_empty();
        let import = (snapshot.is_none() || rolled_back)
            && !self.store.keys(OLD_OPERATION_PREFIX).await?.is_empty();
        let (mut replayed, from) = if import {
            if rolled_back {
                warn!(
                    "The previous scheduler backend ran after this journal was written; importing its state instead of the journal's"
                );
            }
            let from = if rolled_back { head + 1 } else { 1 };
            (self.bounded_import().await?, from)
        } else {
            let mut replayed = Replayed::default();
            if let Some(snapshot) = &snapshot {
                self.read_snapshot(snapshot, &mut replayed).await?;
            }
            (
                replayed,
                snapshot.as_ref().map_or(1, |snapshot| snapshot.covers + 1),
            )
        };
        let seqs: Vec<u64> = (from..=head).collect();
        let batches = self
            .read_strings(seqs.iter().map(|seq| batch_key(*seq)).collect())
            .await
            .err_tip(|| "Reading the scheduler's journal")?;
        for (seq, batch) in seqs.into_iter().zip(batches) {
            if let Some(batch) = batch {
                replayed.apply_batch(&String::from_utf8_lossy(&batch));
            } else {
                replayed.partial = true;
                record_missing_journal_batch();
                error!(
                    seq,
                    "A batch of the scheduler's journal is missing; what it changed stays as it was before it"
                );
            }
        }
        info!(
            head,
            snapshot = snapshot.as_ref().map(|snapshot| snapshot.id.as_str()),
            operations = replayed.operations(),
            undecodable = replayed.undecodable(),
            skipped = replayed.skipped(),
            "Read the scheduler's journal"
        );
        let mut state = self.state.lock();
        state.head = head;
        state.landed = head;
        state.snapshot = snapshot;
        state.import_pending = import;
        state.snapshot_bytes = 0;
        state.log_bytes = 0;
        Ok(replayed)
    }

    fn begin(&self, source: Arc<dyn SnapshotSource>) {
        let Some(this) = self.weak.upgrade() else {
            return;
        };
        let term = {
            let mut state = self.state.lock();
            state.records.clear();
            state.bytes = 0;
            state.dropped_through = state.next_ticket;
            self.answer(state.next_ticket);
            state.appending = true;
            if state.degraded {
                set_journal_degraded(false);
            }
            state.degraded = false;
            state.next_seq = state.head + 1;
            state.term
        };
        *self.appender.lock() = Some(spawn!(
            "scheduler_journal_append",
            this.clone().append_all(term)
        ));
        *self.snapshots.lock() = Some(spawn!(
            "scheduler_journal_snapshot",
            this.keep_snapshots(term, source)
        ));
    }

    async fn end_term(&self) {
        {
            let mut state = self.state.lock();
            state.term += 1;
            state.ending = true;
        }
        drop(self.snapshots.lock().take());
        // The appender takes no new batch; one it sent may have landed, and
        // an assignment in it is then still followed by its notify.
        self.wake.notify_one();
        let appender = self.appender.lock().take();
        if let Some(appender) = appender {
            tokio::select! {
                _ = appender => {}
                () = (self.sleep)(self.reply_bound) => {}
            }
        }
        let mut state = self.state.lock();
        // Set first, so the refusal says nothing: a step-down is no news.
        state.refused = true;
        self.refuse(&mut state);
    }
}
