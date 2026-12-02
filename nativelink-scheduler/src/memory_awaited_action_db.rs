// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

use core::ops::{Bound, RangeBounds};
use core::time::Duration;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, OnceLock, Weak};

use async_lock::Mutex;
use async_trait::async_trait;
use futures::{FutureExt, Stream, stream};
use nativelink_config::stores::EvictionPolicy;
use nativelink_error::{Code, Error, ResultExt, error_if, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_util::action_messages::{
    ActionInfo, ActionStage, ActionUniqueKey, ActionUniqueQualifier, OperationId,
};
use nativelink_util::evicting_map::{EvictingMap, LenEntry};
use nativelink_util::instant_wrapper::InstantWrapper;
use nativelink_util::leadership::Leadership;
use nativelink_util::metrics::{
    EXECUTION_METRICS, ExecutionResult, ExecutionStage, make_execution_attributes,
};
use nativelink_util::spawn;
use nativelink_util::task::JoinHandleDropGuard;
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, error, warn};

use crate::awaited_action_db::{
    AwaitedAction, AwaitedActionDb, AwaitedActionSubscriber, CLIENT_KEEPALIVE_DURATION,
    SortedAwaitedAction, SortedAwaitedActionState,
};
use crate::fleet_census::{CENSUS_FACT, FleetCensus};
use crate::journal::{
    JournalSink, Replayed, SnapshotCursor, SnapshotSource, client_line, defer, gone_line, put_line,
};
use crate::leader_lease::{LeaderLease, StateReplay};
use crate::liveness::{Due, LivenessWheel};
use crate::pod_facts::{PodFacts, replayed_pods};

/// Number of events to process per cycle.
const MAX_ACTION_EVENTS_RX_PER_CYCLE: usize = 1024;

/// Operations, or client entries, a snapshot reads per hold of the lock.
const SNAPSHOT_SLICE: usize = 1_000;

/// Represents a client that is currently listening to an action.
/// When the client is dropped, it will send the `AwaitedAction` to the
/// `event_tx` if there are other cleanups needed.
#[derive(Debug)]
pub(crate) struct ClientAwaitedAction {
    /// The client's own operation id.
    client_operation_id: OperationId,

    /// The `OperationId` that the client is listening to.
    operation_id: OperationId,

    /// The state the entry belongs to: replay replaces the state, and an
    /// entry of the one before it changes nothing once dropped.
    generation: u64,

    /// The sender to notify of this struct being dropped.
    event_tx: mpsc::UnboundedSender<ActionEvent>,
}

impl ClientAwaitedAction {
    pub(crate) const fn new(
        client_operation_id: OperationId,
        operation_id: OperationId,
        generation: u64,
        event_tx: mpsc::UnboundedSender<ActionEvent>,
    ) -> Self {
        Self {
            client_operation_id,
            operation_id,
            generation,
            event_tx,
        }
    }

    pub(crate) const fn operation_id(&self) -> &OperationId {
        &self.operation_id
    }
}

impl Drop for ClientAwaitedAction {
    fn drop(&mut self) {
        // If we failed to send it means noone is listening.
        drop(self.event_tx.send(ActionEvent::ClientDroppedOperation {
            client_operation_id: self.client_operation_id.clone(),
            operation_id: self.operation_id.clone(),
            generation: self.generation,
        }));
    }
}

/// Trait to be able to use the `EvictingMap` with `ClientAwaitedAction`.
/// Note: We only use `EvictingMap` for a time based eviction, which is
/// why the implementation has fixed default values in it.
impl LenEntry for ClientAwaitedAction {
    #[inline]
    fn len(&self) -> u64 {
        0
    }

    #[inline]
    fn is_empty(&self) -> bool {
        true
    }
}

/// Actions the `AwaitedActionsDb` needs to process.
#[derive(Debug)]
pub(crate) enum ActionEvent {
    /// A client has sent a keep alive message. It carries the client's entry,
    /// which the subscriber holds, so an entry the map evicted while its
    /// client was still listening is put back rather than lost.
    ClientKeepAlive(OperationId, Arc<ClientAwaitedAction>),
    /// A client's entry, naming `operation_id`, has gone.
    ClientDroppedOperation {
        client_operation_id: OperationId,
        operation_id: OperationId,
        generation: u64,
    },
}

/// Information required to track an individual client
/// keep alive config and state.
#[derive(Debug)]
struct ClientInfo<I: InstantWrapper, NowFn: Fn() -> I> {
    /// The client operation id.
    client_operation_id: OperationId,
    /// The client's entry in `client_operation_to_awaited_action`. Held
    /// here so the map's time-based eviction cannot drop it, and with it
    /// the operation, while this client is listening.
    client_awaited_action: Arc<ClientAwaitedAction>,
    /// The last time a keep alive was sent.
    last_keep_alive: I,
    /// The function to get the current time.
    now_fn: NowFn,
    /// The sender to notify of this struct had an event.
    event_tx: mpsc::UnboundedSender<ActionEvent>,
}

/// Subscriber that clients can be used to monitor when `AwaitedActions` change.
#[derive(Debug)]
pub struct MemoryAwaitedActionSubscriber<I: InstantWrapper, NowFn: Fn() -> I> {
    /// The receiver to listen for changes.
    awaited_action_rx: watch::Receiver<AwaitedAction>,
    /// If a client id is known this is the info needed to keep the client
    /// action alive.
    client_info: Option<ClientInfo<I, NowFn>>,
}

impl<I: InstantWrapper, NowFn: Fn() -> I> MemoryAwaitedActionSubscriber<I, NowFn> {
    fn new(mut awaited_action_rx: watch::Receiver<AwaitedAction>) -> Self {
        awaited_action_rx.mark_changed();
        Self {
            awaited_action_rx,
            client_info: None,
        }
    }

    fn new_with_client(
        mut awaited_action_rx: watch::Receiver<AwaitedAction>,
        client_operation_id: OperationId,
        client_awaited_action: Arc<ClientAwaitedAction>,
        event_tx: mpsc::UnboundedSender<ActionEvent>,
        now_fn: NowFn,
    ) -> Self
    where
        NowFn: Fn() -> I,
    {
        awaited_action_rx.mark_changed();
        Self {
            awaited_action_rx,
            client_info: Some(ClientInfo {
                client_operation_id,
                client_awaited_action,
                last_keep_alive: I::from_secs(0),
                now_fn,
                event_tx,
            }),
        }
    }
}

impl<I, NowFn> AwaitedActionSubscriber for MemoryAwaitedActionSubscriber<I, NowFn>
where
    I: InstantWrapper,
    NowFn: Fn() -> I + Send + Sync + 'static,
{
    async fn changed(&mut self) -> Result<AwaitedAction, Error> {
        let client_operation_id = {
            let changed_fut = self.awaited_action_rx.changed().map(|r| {
                r.map_err(|e| {
                    Error::from_std_err(Code::Internal, &e)
                        .append("Failed to wait for awaited action to change")
                })
            });
            let Some(client_info) = self.client_info.as_mut() else {
                changed_fut.await?;
                return Ok(self.awaited_action_rx.borrow().clone());
            };
            tokio::pin!(changed_fut);
            loop {
                if client_info.last_keep_alive.elapsed() > CLIENT_KEEPALIVE_DURATION {
                    client_info.last_keep_alive = (client_info.now_fn)();
                    // Failing to send just means our receiver dropped.
                    drop(client_info.event_tx.send(ActionEvent::ClientKeepAlive(
                        client_info.client_operation_id.clone(),
                        client_info.client_awaited_action.clone(),
                    )));
                }
                let sleep_fut = (client_info.now_fn)().sleep(CLIENT_KEEPALIVE_DURATION);
                tokio::select! {
                    result = &mut changed_fut => {
                        result?;
                        break;
                    }
                    () = sleep_fut => {
                        // If we haven't received any updates for a while, we should
                        // let the database know that we are still listening to prevent
                        // the action from being dropped.
                    }
                }
            }
            client_info.client_operation_id.clone()
        };
        // At this stage we know that this event is a client request, so we need
        // to populate the client_operation_id.
        let mut awaited_action = self.awaited_action_rx.borrow().clone();
        awaited_action.set_client_operation_id(client_operation_id);
        Ok(awaited_action)
    }

    fn borrow(&self) -> impl Future<Output = Result<AwaitedAction, Error>> + Send {
        let mut awaited_action = self.awaited_action_rx.borrow().clone();
        if let Some(client_info) = self.client_info.as_ref() {
            awaited_action.set_client_operation_id(client_info.client_operation_id.clone());
        }
        std::future::ready(Ok(awaited_action))
    }
}

/// A struct that is used to keep the developer from trying to
/// return early from a function.
struct NoEarlyReturn;

#[derive(Debug, Default, MetricsComponent)]
struct SortedAwaitedActions {
    #[metric(group = "unknown")]
    unknown: BTreeSet<SortedAwaitedAction>,
    #[metric(group = "cache_check")]
    cache_check: BTreeSet<SortedAwaitedAction>,
    #[metric(group = "queued")]
    queued: BTreeSet<SortedAwaitedAction>,
    #[metric(group = "executing")]
    executing: BTreeSet<SortedAwaitedAction>,
    #[metric(group = "completed")]
    completed: BTreeSet<SortedAwaitedAction>,
}

impl SortedAwaitedActions {
    const fn btree_for_state(&mut self, state: &ActionStage) -> &mut BTreeSet<SortedAwaitedAction> {
        match state {
            ActionStage::Unknown => &mut self.unknown,
            ActionStage::CacheCheck => &mut self.cache_check,
            ActionStage::Queued => &mut self.queued,
            ActionStage::Executing => &mut self.executing,
            ActionStage::Completed(_) | ActionStage::CompletedFromCache(_) => &mut self.completed,
        }
    }

    fn insert_sort_map_for_stage(
        &mut self,
        stage: &ActionStage,
        sorted_awaited_action: &SortedAwaitedAction,
    ) -> Result<(), Error> {
        let newly_inserted = match stage {
            ActionStage::Unknown => self.unknown.insert(sorted_awaited_action.clone()),
            ActionStage::CacheCheck => self.cache_check.insert(sorted_awaited_action.clone()),
            ActionStage::Queued => self.queued.insert(sorted_awaited_action.clone()),
            ActionStage::Executing => self.executing.insert(sorted_awaited_action.clone()),
            ActionStage::Completed(_) => self.completed.insert(sorted_awaited_action.clone()),
            ActionStage::CompletedFromCache(_) => {
                self.completed.insert(sorted_awaited_action.clone())
            }
        };
        if !newly_inserted {
            return Err(make_err!(
                Code::Internal,
                "Tried to insert an action that was already in the sorted map. This should never happen. {:?} - {:?}",
                stage,
                sorted_awaited_action
            ));
        }
        Ok(())
    }

    fn process_state_changes(
        &mut self,
        old_awaited_action: &AwaitedAction,
        new_awaited_action: &AwaitedAction,
    ) -> Result<(), Error> {
        let btree = self.btree_for_state(&old_awaited_action.state().stage);
        let maybe_sorted_awaited_action = btree.take(&SortedAwaitedAction {
            sort_key: old_awaited_action.sort_key(),
            operation_id: new_awaited_action.operation_id().clone(),
        });

        let Some(sorted_awaited_action) = maybe_sorted_awaited_action else {
            return Err(make_err!(
                Code::Internal,
                "sorted_action_info_hash_keys and action_info_hash_key_to_awaited_action are out of sync - {} - {:?}",
                new_awaited_action.operation_id(),
                new_awaited_action,
            ));
        };

        self.insert_sort_map_for_stage(&new_awaited_action.state().stage, &sorted_awaited_action)
            .err_tip(|| "In AwaitedActionDb::update_awaited_action")?;
        Ok(())
    }
}

/// The database for storing the state of all actions.
#[derive(Debug, MetricsComponent)]
pub struct AwaitedActionDbImpl<I: InstantWrapper, NowFn: Fn() -> I> {
    /// A lookup table to lookup the state of an action by its client operation id.
    #[metric(group = "client_operation_ids")]
    client_operation_to_awaited_action:
        EvictingMap<OperationId, OperationId, Arc<ClientAwaitedAction>, I>,

    /// A lookup table to lookup the state of an action by its worker operation id.
    #[metric(group = "operation_ids")]
    operation_id_to_awaited_action: BTreeMap<OperationId, watch::Sender<AwaitedAction>>,

    /// A lookup table to lookup the state of an action by its unique qualifier.
    #[metric(group = "action_info_hash_key_to_awaited_action")]
    action_info_hash_key_to_awaited_action: HashMap<ActionUniqueKey, OperationId>,

    /// A sorted set of [`AwaitedAction`]s. A wrapper is used to perform sorting
    /// based on the [`AwaitedActionSortKey`] of the [`AwaitedAction`].
    ///
    /// See [`AwaitedActionSortKey`] for more information on the ordering.
    #[metric(group = "sorted_action_infos")]
    sorted_action_info_hash_keys: SortedAwaitedActions,

    /// The number of connected clients for each operation id.
    #[metric(group = "connected_clients_for_operation_id")]
    connected_clients_for_operation_id: HashMap<OperationId, usize>,

    /// Where to send notifications about important events related to actions.
    action_event_tx: mpsc::UnboundedSender<ActionEvent>,

    /// The function to get the current time.
    now_fn: NowFn,

    /// Mints the id of each new operation.
    operation_id_fn: OperationIdFn,

    /// The client map's eviction, to build it again on replay.
    eviction_config: EvictionPolicy,

    /// Bumped each time replay replaces the state.
    generation: u64,

    /// Where each change is recorded, when the state is journaled.
    journal: Option<Arc<dyn JournalSink>>,

    /// The ticket of the last record pushed, for the caller to await.
    ticket: Option<u64>,

    /// Where each operation's client lease is armed, once the scheduler
    /// says.
    client_leases: Arc<OnceLock<ClientLeases>>,

    /// The scheduler's fleet census, snapshotted and replayed with the
    /// state.
    census: Arc<OnceLock<Arc<FleetCensus>>>,
}

/// The wheel client leases are armed on, and how long a lease lasts.
#[derive(Debug)]
struct ClientLeases {
    liveness: Arc<LivenessWheel>,
    timeout: Duration,
    /// Under the lease, whether this process leads; none means it always does.
    leadership: Option<Arc<Leadership>>,
}

/// Mints operation ids; a random UUID unless a test needs them repeatable.
#[derive(Clone)]
pub struct OperationIdFn(Arc<dyn Fn() -> OperationId + Send + Sync>);

impl OperationIdFn {
    pub fn new(f: impl Fn() -> OperationId + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

impl Default for OperationIdFn {
    fn default() -> Self {
        Self::new(OperationId::default)
    }
}

impl core::fmt::Debug for OperationIdFn {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OperationIdFn").finish_non_exhaustive()
    }
}

impl<I: InstantWrapper, NowFn: Fn() -> I + Clone + Send + Sync> AwaitedActionDbImpl<I, NowFn> {
    /// Sends `lines` to the journal, if there is one.
    fn record(&mut self, lines: impl FnOnce() -> Vec<String>) {
        if let Some(journal) = &self.journal {
            self.ticket = Some(journal.push(lines()));
        }
    }

    fn put_record(action: &AwaitedAction) -> Vec<String> {
        put_line(action).map_or_else(
            |err| {
                error!(?err, operation_id = %action.operation_id(), "Could not journal a transition");
                Vec::new()
            },
            |line| vec![line],
        )
    }

    /// The next slice of a snapshot of the state: every operation's `put`,
    /// then every client entry's `client`, a slice at a time, then the
    /// census in one.
    fn snapshot_slice(&self, cursor: &mut SnapshotCursor) -> Option<Vec<String>> {
        if !cursor.operations_done {
            let from = cursor
                .after_operation
                .as_ref()
                .map_or(Bound::Unbounded, Bound::Excluded);
            let mut lines = Vec::new();
            let mut taken = 0;
            for (operation_id, tx) in self
                .operation_id_to_awaited_action
                .range::<OperationId, _>((from, Bound::Unbounded))
                .take(SNAPSHOT_SLICE)
            {
                lines.extend(Self::put_record(&tx.borrow()));
                cursor.after_operation = Some(operation_id.clone());
                taken += 1;
            }
            cursor.operations_done = taken < SNAPSHOT_SLICE;
            return Some(lines);
        }
        if cursor.clients_done {
            if cursor.census_done {
                return None;
            }
            cursor.census_done = true;
            return Some(
                self.census
                    .get()
                    .map_or_else(Vec::new, |census| census.lines()),
            );
        }
        let from = cursor
            .after_client
            .clone()
            .map_or(Bound::Unbounded, Bound::Excluded);
        let mut lines = Vec::new();
        let mut last = None;
        self.client_operation_to_awaited_action.range(
            (from, Bound::Unbounded),
            |client_operation_id, entry| {
                lines.push(client_line(client_operation_id, entry.operation_id()));
                last = Some(client_operation_id.clone());
                lines.len() < SNAPSHOT_SLICE
            },
        );
        cursor.clients_done = lines.len() < SNAPSHOT_SLICE;
        if last.is_some() {
            cursor.after_client = last;
        }
        Some(lines)
    }

    /// Replaces the state with `replayed`. Every operation is reachable
    /// again under each client id naming it, and each client's lease starts
    /// now, so it has a whole timeout to come back.
    /// Arms the client lease of `operation_id` a full timeout from now:
    /// a client added or joined it, or one of its clients is still there.
    fn arm_client_lease(&self, operation_id: &OperationId) {
        if let Some(leases) = self.client_leases.get()
            && let Some(at) = (self.now_fn)().now().checked_add(leases.timeout)
        {
            leases.liveness.arm(Due::Client(operation_id.clone()), at);
        }
    }

    async fn load(&mut self, mut replayed: Replayed, grace: Duration) {
        for tx in self.operation_id_to_awaited_action.values() {
            EXECUTION_METRICS.execution_active_count.add(
                -1,
                &[opentelemetry::KeyValue::new(
                    nativelink_util::metrics::EXECUTION_STAGE,
                    ExecutionStage::from(&tx.borrow().state().stage),
                )],
            );
        }
        self.generation += 1;
        let anchor = (self.now_fn)();
        let now = anchor.now();
        self.client_operation_to_awaited_action = EvictingMap::new(&self.eviction_config, anchor);
        self.operation_id_to_awaited_action.clear();
        self.action_info_hash_key_to_awaited_action.clear();
        self.sorted_action_info_hash_keys = SortedAwaitedActions::default();
        self.connected_clients_for_operation_id.clear();
        if let Some(census) = self.census.get() {
            census.seed(&replayed.take_facts(CENSUS_FACT).into_iter().collect());
        }
        let (operations, clients) = replayed.into_state();
        let adopted_until = now.checked_add(grace).filter(|_| !grace.is_zero());
        for (operation_id, mut action) in operations {
            action.update_client_keep_alive(now);
            if let Some(until) = adopted_until {
                action.adopt_until(until);
            }
            let stage = action.state().stage.clone();
            if let ActionUniqueQualifier::Cacheable(unique_key) =
                &action.action_info().unique_qualifier
                && !stage.is_finished()
            {
                self.action_info_hash_key_to_awaited_action
                    .insert(unique_key.clone(), operation_id.clone());
            }
            if let Err(err) = self.sorted_action_info_hash_keys.insert_sort_map_for_stage(
                &stage,
                &SortedAwaitedAction {
                    sort_key: action.sort_key(),
                    operation_id: operation_id.clone(),
                },
            ) {
                error!(?err, %operation_id, "Replay found an operation twice");
            }
            EXECUTION_METRICS.execution_active_count.add(
                1,
                &[opentelemetry::KeyValue::new(
                    nativelink_util::metrics::EXECUTION_STAGE,
                    ExecutionStage::from(&stage),
                )],
            );
            self.arm_client_lease(&operation_id);
            self.operation_id_to_awaited_action
                .insert(operation_id, watch::channel(action).0);
        }
        // Each client's entry outlasts the grace too, dated ahead so it ages
        // out at its end, not at the retention's.
        let entry_ahead = i32::try_from(
            grace
                .as_secs()
                .saturating_sub(u64::from(self.eviction_config.max_seconds)),
        )
        .unwrap_or(i32::MAX);
        for (client_operation_id, operation_id) in clients {
            *self
                .connected_clients_for_operation_id
                .entry(operation_id.clone())
                .or_default() += 1;
            let entry = Arc::new(ClientAwaitedAction::new(
                client_operation_id.clone(),
                operation_id,
                self.generation,
                self.action_event_tx.clone(),
            ));
            self.client_operation_to_awaited_action
                .insert_with_time(client_operation_id, entry, entry_ahead)
                .await;
        }
    }
    async fn get_awaited_action_by_id(
        &self,
        client_operation_id: &OperationId,
    ) -> Result<Option<MemoryAwaitedActionSubscriber<I, NowFn>>, Error> {
        let maybe_client_awaited_action = self
            .client_operation_to_awaited_action
            .get(client_operation_id)
            .await;
        let Some(client_awaited_action) = maybe_client_awaited_action else {
            return Ok(None);
        };

        self.operation_id_to_awaited_action
            .get(client_awaited_action.operation_id())
            .map(|tx| {
                Some(MemoryAwaitedActionSubscriber::new_with_client(
                    tx.subscribe(),
                    client_operation_id.clone(),
                    client_awaited_action.clone(),
                    self.action_event_tx.clone(),
                    self.now_fn.clone(),
                ))
            })
            .ok_or_else(|| {
                make_err!(
                    Code::Internal,
                    "Failed to get client operation id {client_operation_id:?}"
                )
            })
    }

    /// Processes action events that need to be handled by the database.
    async fn handle_action_events(
        &mut self,
        action_events: impl IntoIterator<Item = ActionEvent>,
    ) -> NoEarlyReturn {
        for action in action_events {
            debug!(?action, "Handling action");
            match action {
                ActionEvent::ClientDroppedOperation {
                    client_operation_id,
                    operation_id,
                    generation,
                } => {
                    if generation != self.generation {
                        continue;
                    }
                    self.record(|| vec![gone_line(&client_operation_id, &operation_id)]);
                    // Cleanup operation_id_to_awaited_action.
                    let Some(tx) = self.operation_id_to_awaited_action.remove(&operation_id) else {
                        error!(
                            %operation_id,
                            "operation_id_to_awaited_action does not have operation_id"
                        );
                        continue;
                    };

                    let connected_clients = match self
                        .connected_clients_for_operation_id
                        .entry(operation_id.clone())
                    {
                        Entry::Occupied(entry) => {
                            let value = *entry.get();
                            entry.remove();
                            value - 1
                        }
                        Entry::Vacant(_) => {
                            error!(
                                %operation_id,
                                "connected_clients_for_operation_id does not have operation_id"
                            );
                            0
                        }
                    };

                    // Note: It is rare to have more than one client listening
                    // to the same action, so we assume that we are the last
                    // client and insert it back into the map if we detect that
                    // there are still clients listening (ie: the happy path
                    // is operation.connected_clients == 0).
                    if connected_clients != 0 {
                        self.operation_id_to_awaited_action
                            .insert(operation_id.clone(), tx);
                        self.connected_clients_for_operation_id
                            .insert(operation_id, connected_clients);
                        continue;
                    }
                    debug!(%operation_id, "Clearing operation from state manager");
                    let awaited_action = tx.borrow().clone();
                    // A removed operation has no later stage transition to
                    // decrement its active count. This also covers clients
                    // that disappear while an action is still executing.
                    let stage_attrs = vec![opentelemetry::KeyValue::new(
                        nativelink_util::metrics::EXECUTION_STAGE,
                        ExecutionStage::from(&awaited_action.state().stage),
                    )];
                    EXECUTION_METRICS
                        .execution_active_count
                        .add(-1, &stage_attrs);
                    // Cleanup action_info_hash_key_to_awaited_action if it was marked cached.
                    match &awaited_action.action_info().unique_qualifier {
                        ActionUniqueQualifier::Cacheable(action_key) => {
                            // Once this operation finished, a newer operation for the
                            // same action key may have claimed the entry; removing it
                            // unconditionally here would orphan that operation's
                            // deduplication entry.
                            let owned_by_this_operation = self
                                .action_info_hash_key_to_awaited_action
                                .get(action_key)
                                .is_some_and(|id| id == &operation_id);
                            if owned_by_this_operation {
                                self.action_info_hash_key_to_awaited_action
                                    .remove(action_key);
                            } else if !awaited_action.state().stage.is_finished() {
                                error!(
                                    %operation_id,
                                    ?awaited_action,
                                    ?action_key,
                                    "action_info_hash_key_to_awaited_action and operation_id_to_awaited_action are out of sync",
                                );
                            }
                        }
                        ActionUniqueQualifier::Uncacheable(_action_key) => {
                            // This Operation should not be in the hash_key map.
                        }
                    }

                    // Cleanup sorted_awaited_action.
                    let sort_key = awaited_action.sort_key();
                    let sort_btree_for_state = self
                        .sorted_action_info_hash_keys
                        .btree_for_state(&awaited_action.state().stage);

                    let maybe_sorted_awaited_action =
                        sort_btree_for_state.take(&SortedAwaitedAction {
                            sort_key,
                            operation_id: operation_id.clone(),
                        });
                    if maybe_sorted_awaited_action.is_none() {
                        error!(
                            %operation_id,
                            ?sort_key,
                            "Expected maybe_sorted_awaited_action to have {sort_key:?}",
                        );
                    }
                }
                ActionEvent::ClientKeepAlive(client_id, client_awaited_action)
                    if client_awaited_action.generation == self.generation =>
                {
                    // The map evicts by age, so an entry can be gone while its
                    // client still listens (after a clock step, or past the
                    // retain window). The subscriber holds the entry, which
                    // kept the operation alive; put it back.
                    if self
                        .client_operation_to_awaited_action
                        .get(&client_id)
                        .await
                        .is_none()
                    {
                        warn!(
                            ?client_id,
                            "A listening client's entry had been evicted; restoring it"
                        );
                        self.client_operation_to_awaited_action
                            .insert(client_id.clone(), client_awaited_action.clone())
                            .await;
                    }
                    // A standby's wheel stays empty; its takeover arms
                    // every lease from the replay.
                    if self.client_leases.get().is_some_and(|leases| {
                        leases
                            .leadership
                            .as_ref()
                            .is_none_or(|leadership| leadership.is_leading())
                    }) {
                        self.arm_client_lease(&client_awaited_action.operation_id);
                    }
                    if let Some(awaited_action_sender) = self
                        .operation_id_to_awaited_action
                        .get(&client_awaited_action.operation_id)
                    {
                        awaited_action_sender.send_if_modified(|awaited_action| {
                            awaited_action.update_client_keep_alive((self.now_fn)().now());
                            false
                        });
                    }
                }
                ActionEvent::ClientKeepAlive(..) => {}
            }
        }
        NoEarlyReturn
    }

    fn get_awaited_actions_range(
        &self,
        start: Bound<&OperationId>,
        end: Bound<&OperationId>,
    ) -> impl Iterator<Item = (&'_ OperationId, MemoryAwaitedActionSubscriber<I, NowFn>)>
    + use<'_, I, NowFn> {
        self.operation_id_to_awaited_action
            .range((start, end))
            .map(|(operation_id, tx)| {
                (
                    operation_id,
                    MemoryAwaitedActionSubscriber::<I, NowFn>::new(tx.subscribe()),
                )
            })
    }

    fn get_by_operation_id(
        &self,
        operation_id: &OperationId,
    ) -> Option<MemoryAwaitedActionSubscriber<I, NowFn>> {
        self.operation_id_to_awaited_action
            .get(operation_id)
            .map(|tx| MemoryAwaitedActionSubscriber::<I, NowFn>::new(tx.subscribe()))
    }

    fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        range: impl RangeBounds<SortedAwaitedAction>,
    ) -> impl DoubleEndedIterator<
        Item = Result<
            (
                &SortedAwaitedAction,
                MemoryAwaitedActionSubscriber<I, NowFn>,
            ),
            Error,
        >,
    > {
        let btree = match state {
            SortedAwaitedActionState::CacheCheck => &self.sorted_action_info_hash_keys.cache_check,
            SortedAwaitedActionState::Queued => &self.sorted_action_info_hash_keys.queued,
            SortedAwaitedActionState::Executing => &self.sorted_action_info_hash_keys.executing,
            SortedAwaitedActionState::Completed => &self.sorted_action_info_hash_keys.completed,
        };
        btree.range(range).map(|sorted_awaited_action| {
            let operation_id = &sorted_awaited_action.operation_id;
            self.get_by_operation_id(operation_id)
                .ok_or_else(|| {
                    make_err!(
                        Code::Internal,
                        "Failed to get operation id {}",
                        operation_id
                    )
                })
                .map(|subscriber| (sorted_awaited_action, subscriber))
        })
    }

    fn process_state_changes_for_hash_key_map(
        action_info_hash_key_to_awaited_action: &mut HashMap<ActionUniqueKey, OperationId>,
        new_awaited_action: &AwaitedAction,
    ) {
        // Only process changes if the stage is not finished.
        if !new_awaited_action.state().stage.is_finished() {
            return;
        }
        match &new_awaited_action.action_info().unique_qualifier {
            ActionUniqueQualifier::Cacheable(action_key) => {
                match action_info_hash_key_to_awaited_action.get(action_key) {
                    Some(owning_operation_id)
                        if owning_operation_id == new_awaited_action.operation_id() => {}
                    Some(owning_operation_id) => {
                        // The entry belongs to a newer operation for the same
                        // action key; leave it in place.
                        error!(
                            ?owning_operation_id,
                            ?new_awaited_action,
                            ?action_key,
                            "action_info_hash_key_to_awaited_action and operation_id_to_awaited_action are out of sync",
                        );
                        return;
                    }
                    None => {
                        error!(
                            ?new_awaited_action,
                            ?action_key,
                            "action_info_hash_key_to_awaited_action out of sync, it should have had the unique_key",
                        );
                        return;
                    }
                }
                action_info_hash_key_to_awaited_action.remove(action_key);
            }
            ActionUniqueQualifier::Uncacheable(_action_key) => {
                // If we are not cacheable, the action should not be in the
                // hash_key map, so we don't need to process anything in
                // action_info_hash_key_to_awaited_action.
            }
        }
    }

    fn update_awaited_action(
        &mut self,
        mut new_awaited_action: AwaitedAction,
    ) -> Result<(), Error> {
        // A caller may hand back the record as one of its clients reads it,
        // with that client's operation id in the state. The stored record
        // names its own operation, which is the name it is dispatched under.
        if new_awaited_action.state().client_operation_id != *new_awaited_action.operation_id() {
            let operation_id = new_awaited_action.operation_id().clone();
            new_awaited_action.set_client_operation_id(operation_id);
        }
        let tx = self
            .operation_id_to_awaited_action
            .get(new_awaited_action.operation_id())
            .ok_or_else(|| {
                make_err!(
                    Code::Internal,
                    "OperationId does not exist in map in AwaitedActionDb::update_awaited_action"
                )
            })?;
        {
            // Note: It's important to drop old_awaited_action before we call
            // send_replace or we will have a deadlock.
            let old_awaited_action = tx.borrow();

            // Do not process changes if the action version is not in sync with
            // what the sender based the update on.
            if old_awaited_action.version() != new_awaited_action.version() {
                return Err(make_err!(
                    // From: https://grpc.github.io/grpc/core/md_doc_statuscodes.html
                    // Use ABORTED if the client should retry at a higher level
                    // (e.g., when a client-specified test-and-set fails,
                    // indicating the client should restart a read-modify-write
                    // sequence)
                    Code::Aborted,
                    "{} Expected {} but got {} for operation_id {:?} - {:?}",
                    "Tried to update an awaited action with an incorrect version.",
                    old_awaited_action.version(),
                    new_awaited_action.version(),
                    old_awaited_action,
                    new_awaited_action,
                ));
            }
            new_awaited_action.increment_version();

            error_if!(
                old_awaited_action.action_info().unique_qualifier
                    != new_awaited_action.action_info().unique_qualifier,
                "Unique key changed for operation_id {:?} - {:?} - {:?}",
                new_awaited_action.operation_id(),
                old_awaited_action.action_info(),
                new_awaited_action.action_info(),
            );
            let is_same_stage = old_awaited_action
                .state()
                .stage
                .is_same_stage(&new_awaited_action.state().stage);

            if !is_same_stage {
                // Record metrics for stage transitions
                let metrics = &*EXECUTION_METRICS;
                let old_stage = &old_awaited_action.state().stage;
                let new_stage = &new_awaited_action.state().stage;

                // Track stage transitions
                let base_attrs = make_execution_attributes(
                    "unknown",
                    None,
                    Some(old_awaited_action.action_info().priority),
                );
                metrics.execution_stage_transitions.add(1, &base_attrs);

                // Update active count for old stage
                let old_stage_attrs = vec![opentelemetry::KeyValue::new(
                    nativelink_util::metrics::EXECUTION_STAGE,
                    ExecutionStage::from(old_stage),
                )];
                metrics.execution_active_count.add(-1, &old_stage_attrs);

                // Update active count for new stage
                let new_stage_attrs = vec![opentelemetry::KeyValue::new(
                    nativelink_util::metrics::EXECUTION_STAGE,
                    ExecutionStage::from(new_stage),
                )];
                metrics.execution_active_count.add(1, &new_stage_attrs);

                // Record completion metrics. Attributes here must stay bounded:
                // a per-action value such as the digest takes one of the
                // OpenTelemetry SDK's attribute-set slots per distinct action
                // and pushes every later set, including the bounded per-worker
                // ones, into the single overflow series. Per-action detail
                // belongs in logs and traces.
                if let ActionStage::Completed(action_result) = new_stage {
                    let result_attrs = vec![opentelemetry::KeyValue::new(
                        nativelink_util::metrics::EXECUTION_RESULT,
                        if action_result.exit_code == 0 {
                            ExecutionResult::Success
                        } else {
                            ExecutionResult::Failure
                        },
                    )];
                    metrics.execution_completed_count.add(1, &result_attrs);
                } else if let ActionStage::CompletedFromCache(_) = new_stage {
                    let result_attrs = vec![opentelemetry::KeyValue::new(
                        nativelink_util::metrics::EXECUTION_RESULT,
                        ExecutionResult::CacheHit,
                    )];
                    metrics.execution_completed_count.add(1, &result_attrs);
                }

                self.sorted_action_info_hash_keys
                    .process_state_changes(&old_awaited_action, &new_awaited_action)?;
                Self::process_state_changes_for_hash_key_map(
                    &mut self.action_info_hash_key_to_awaited_action,
                    &new_awaited_action,
                );
            }
        }

        let ticket = self
            .journal
            .as_ref()
            .map(|journal| journal.push(Self::put_record(&new_awaited_action)));
        // Notify all listeners of the new state and ignore if no one is listening.
        // Note: Do not use `.send()` as it will not update the state if all listeners
        // are dropped.
        drop(tx.send_replace(new_awaited_action));
        if ticket.is_some() {
            self.ticket = ticket;
        }

        Ok(())
    }

    /// Creates a new [`ClientAwaitedAction`] and a [`watch::Receiver`] to
    /// listen for changes. We don't do this in-line because it is important
    /// to ALWAYS construct a [`ClientAwaitedAction`] before inserting it into
    /// the map. Failing to do so may result in memory leaks. This is because
    /// [`ClientAwaitedAction`] implements a drop function that will trigger
    /// cleanup of the other maps on drop.
    fn make_client_awaited_action(
        &mut self,
        client_operation_id: &OperationId,
        operation_id: &OperationId,
        awaited_action: AwaitedAction,
    ) -> (Arc<ClientAwaitedAction>, watch::Receiver<AwaitedAction>) {
        self.record(|| {
            let mut lines = Self::put_record(&awaited_action);
            lines.push(client_line(client_operation_id, operation_id));
            lines
        });
        let (tx, rx) = watch::channel(awaited_action);
        let client_awaited_action = Arc::new(ClientAwaitedAction::new(
            client_operation_id.clone(),
            operation_id.clone(),
            self.generation,
            self.action_event_tx.clone(),
        ));
        self.operation_id_to_awaited_action
            .insert(operation_id.clone(), tx);
        self.connected_clients_for_operation_id
            .insert(operation_id.clone(), 1);
        (client_awaited_action, rx)
    }

    async fn add_action(
        &mut self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
    ) -> Result<MemoryAwaitedActionSubscriber<I, NowFn>, Error> {
        // Check to see if the action is already known and subscribe if it is.
        let subscription_result = self
            .try_subscribe(
                &client_operation_id,
                &action_info.unique_qualifier,
                action_info.priority,
            )
            .await
            .err_tip(|| "In AwaitedActionDb::subscribe_or_add_action");
        match subscription_result {
            Err(err) => return Err(err),
            Ok(Some(subscription)) => return Ok(subscription),
            Ok(None) => { /* Add item to queue. */ }
        }

        let maybe_unique_key = match &action_info.unique_qualifier {
            ActionUniqueQualifier::Cacheable(unique_key) => Some(unique_key.clone()),
            ActionUniqueQualifier::Uncacheable(_unique_key) => None,
        };
        let operation_id = (self.operation_id_fn.0)();
        let awaited_action = AwaitedAction::new(
            operation_id.clone(),
            action_info.clone(),
            (self.now_fn)().now(),
        );
        debug_assert!(
            ActionStage::Queued == awaited_action.state().stage,
            "Expected action to be queued"
        );
        let sort_key = awaited_action.sort_key();

        let (client_awaited_action, rx) =
            self.make_client_awaited_action(&client_operation_id, &operation_id, awaited_action);

        debug!(
            %client_operation_id,
            %operation_id,
            ?client_awaited_action,
            "Adding action"
        );

        self.client_operation_to_awaited_action
            .insert(client_operation_id.clone(), client_awaited_action.clone())
            .await;

        // Note: We only put items in the map that are cacheable.
        if let Some(unique_key) = maybe_unique_key {
            let old_value = self
                .action_info_hash_key_to_awaited_action
                .insert(unique_key, operation_id.clone());
            if let Some(old_value) = old_value {
                error!(
                    %operation_id,
                    ?old_value,
                    "action_info_hash_key_to_awaited_action already has unique_key"
                );
            }
        }

        // Record metric for new action entering the queue
        let metrics = &*EXECUTION_METRICS;
        let _base_attrs = make_execution_attributes("unknown", None, Some(action_info.priority));
        let queued_attrs = vec![opentelemetry::KeyValue::new(
            nativelink_util::metrics::EXECUTION_STAGE,
            ExecutionStage::Queued,
        )];
        metrics.execution_active_count.add(1, &queued_attrs);

        self.arm_client_lease(&operation_id);
        self.sorted_action_info_hash_keys
            .insert_sort_map_for_stage(
                &ActionStage::Queued,
                &SortedAwaitedAction {
                    sort_key,
                    operation_id,
                },
            )
            .err_tip(|| "In AwaitedActionDb::subscribe_or_add_action")?;

        Ok(MemoryAwaitedActionSubscriber::new_with_client(
            rx,
            client_operation_id,
            client_awaited_action,
            self.action_event_tx.clone(),
            self.now_fn.clone(),
        ))
    }

    async fn try_subscribe(
        &mut self,
        client_operation_id: &OperationId,
        unique_qualifier: &ActionUniqueQualifier,
        // TODO(palfrey) To simplify the scheduler 2024 refactor, we
        // removed the ability to upgrade priorities of actions.
        // we should add priority upgrades back in.
        _priority: i32,
    ) -> Result<Option<MemoryAwaitedActionSubscriber<I, NowFn>>, Error> {
        let unique_key = match unique_qualifier {
            ActionUniqueQualifier::Cacheable(unique_key) => unique_key,
            ActionUniqueQualifier::Uncacheable(_unique_key) => return Ok(None),
        };

        let Some(operation_id) = self.action_info_hash_key_to_awaited_action.get(unique_key) else {
            return Ok(None); // Not currently running.
        };

        let Some(tx) = self.operation_id_to_awaited_action.get(operation_id) else {
            return Err(make_err!(
                Code::Internal,
                "operation_id_to_awaited_action and action_info_hash_key_to_awaited_action are out of sync for {unique_key:?} - {operation_id}"
            ));
        };

        error_if!(
            tx.borrow().state().stage.is_finished(),
            "Tried to subscribe to a completed action but it already finished. This should never happen. {:?}",
            tx.borrow()
        );

        let maybe_connected_clients = self
            .connected_clients_for_operation_id
            .get_mut(operation_id);
        let Some(connected_clients) = maybe_connected_clients else {
            return Err(make_err!(
                Code::Internal,
                "connected_clients_for_operation_id and operation_id_to_awaited_action are out of sync for {unique_key:?} - {operation_id}"
            ));
        };
        *connected_clients += 1;
        let operation_id = operation_id.clone();
        self.arm_client_lease(&operation_id);

        // Immediately mark the keep alive, we don't need to wake anyone
        // so we always fake that it was not actually changed.
        // Failing update the client could lead to the client connecting
        // then not updating the keep alive in time, resulting in the
        // operation timing out due to async behavior.
        tx.send_if_modified(|awaited_action| {
            awaited_action.update_client_keep_alive((self.now_fn)().now());
            false
        });
        let subscription = tx.subscribe();
        let client_awaited_action = Arc::new(ClientAwaitedAction::new(
            client_operation_id.clone(),
            operation_id.clone(),
            self.generation,
            self.action_event_tx.clone(),
        ));
        self.record(|| vec![client_line(client_operation_id, &operation_id)]);

        self.client_operation_to_awaited_action
            .insert(client_operation_id.clone(), client_awaited_action.clone())
            .await;

        Ok(Some(MemoryAwaitedActionSubscriber::new_with_client(
            subscription,
            client_operation_id.clone(),
            client_awaited_action,
            self.action_event_tx.clone(),
            self.now_fn.clone(),
        )))
    }
}

/// The leadership and the lease of a scheduler on shared state.
struct SharedLease(Arc<Leadership>, Arc<dyn LeaderLease>);

impl core::fmt::Debug for SharedLease {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("SharedLease")
            .field(&self.0)
            .finish_non_exhaustive()
    }
}

/// What replaces the db's state with the journal's on taking over.
struct TakeOver<I: InstantWrapper, NowFn: Fn() -> I> {
    inner: Weak<Mutex<AwaitedActionDbImpl<I, NowFn>>>,
    tasks_change_notify: Arc<Notify>,
    grace: Duration,
}

#[async_trait]
impl<I: InstantWrapper, NowFn: Fn() -> I + Clone + Send + Sync + 'static> StateReplay
    for TakeOver<I, NowFn>
{
    async fn replay(&self, pods: &Arc<PodFacts>) -> Result<(), Error> {
        let Some(inner) = self.inner.upgrade() else {
            return Ok(());
        };
        let journal = inner.lock().await.journal.clone();
        let Some(journal) = journal else {
            return Ok(());
        };
        let mut replayed = journal.read().await?;
        let pod_records = replayed_pods(replayed.take_facts("drain"), replayed.take_facts("busy"));
        let partial = replayed.is_partial();
        let mut state = inner.lock().await;
        let now = (state.now_fn)().now();
        state.load(replayed, self.grace).await;
        pods.load(pod_records, partial, journal.clone(), now);
        // Under the lock, so no change lands between the two.
        journal.begin(Arc::new(StateSource {
            inner: Arc::downgrade(&inner),
            pods: pods.clone(),
        }));
        drop(state);
        self.tasks_change_notify.notify_one();
        Ok(())
    }

    async fn end(&self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let journal = inner.lock().await.journal.clone();
        if let Some(journal) = journal {
            journal.end_term().await;
        }
    }
}

/// The db's state as a snapshot reads it.
struct StateSource<I: InstantWrapper, NowFn: Fn() -> I> {
    inner: Weak<Mutex<AwaitedActionDbImpl<I, NowFn>>>,
    pods: Arc<PodFacts>,
}

#[async_trait]
impl<I: InstantWrapper, NowFn: Fn() -> I + Clone + Send + Sync + 'static> SnapshotSource
    for StateSource<I, NowFn>
{
    async fn slice(&self, cursor: &mut SnapshotCursor) -> Option<Vec<String>> {
        let inner = self.inner.upgrade()?;
        let (lines, now) = {
            let state = inner.lock().await;
            (state.snapshot_slice(cursor), (state.now_fn)().now())
        };
        if lines.is_some() || cursor.pods_done {
            return lines;
        }
        // Last, and from memory: what a snapshot drops is gone.
        cursor.pods_done = true;
        Some(self.pods.snapshot_lines(now))
    }

    async fn operations(&self) -> usize {
        match self.inner.upgrade() {
            Some(inner) => inner.lock().await.operation_id_to_awaited_action.len(),
            None => 0,
        }
    }
}

#[derive(Debug, MetricsComponent)]
pub struct MemoryAwaitedActionDb<I: InstantWrapper, NowFn: Fn() -> I> {
    #[metric]
    inner: Arc<Mutex<AwaitedActionDbImpl<I, NowFn>>>,
    tasks_change_notify: Arc<Notify>,
    /// Whether a journal records the state, for a new leader to replay.
    journaled: bool,
    /// Shared with the state, which arms the leases.
    client_leases: Arc<OnceLock<ClientLeases>>,
    /// Shared with the state, which snapshots and seeds it.
    census: Arc<OnceLock<Arc<FleetCensus>>>,
    /// Where the census is journaled too.
    journal: Option<Arc<dyn JournalSink>>,
    /// The leadership and lease of the scheduler that leads on this
    /// state, when the state is shared.
    leader_lease: Option<SharedLease>,
    /// How long an operation replayed on taking the lease keeps its
    /// clients; see `with_leader_lease`.
    takeover_grace: Duration,
    _handle_awaited_action_events: JoinHandleDropGuard<()>,
}

impl<I: InstantWrapper, NowFn: Fn() -> I + Clone + Send + Sync + 'static>
    MemoryAwaitedActionDb<I, NowFn>
{
    pub fn new(
        eviction_config: &EvictionPolicy,
        tasks_change_notify: Arc<Notify>,
        now_fn: NowFn,
    ) -> Self {
        Self::new_with_operation_id_fn(
            eviction_config,
            tasks_change_notify,
            now_fn,
            OperationIdFn::default(),
        )
    }

    /// Same as `new()`, with the source of new operation ids.
    pub fn new_with_operation_id_fn(
        eviction_config: &EvictionPolicy,
        tasks_change_notify: Arc<Notify>,
        now_fn: NowFn,
        operation_id_fn: OperationIdFn,
    ) -> Self {
        Self::new_with_journal(
            eviction_config,
            tasks_change_notify,
            now_fn,
            operation_id_fn,
            None,
        )
    }

    /// Same as `new_with_operation_id_fn()`, recording every change in
    /// `journal`. A change is answered once its record is durable there.
    pub fn new_with_journal(
        eviction_config: &EvictionPolicy,
        tasks_change_notify: Arc<Notify>,
        now_fn: NowFn,
        operation_id_fn: OperationIdFn,
        journal: Option<Arc<dyn JournalSink>>,
    ) -> Self {
        let (action_event_tx, mut action_event_rx) = mpsc::unbounded_channel();
        let journaled = journal.is_some();
        let client_leases = Arc::new(OnceLock::new());
        let census = Arc::new(OnceLock::new());
        let inner = Arc::new(Mutex::new(AwaitedActionDbImpl {
            client_operation_to_awaited_action: EvictingMap::new(eviction_config, (now_fn)()),
            operation_id_to_awaited_action: BTreeMap::new(),
            action_info_hash_key_to_awaited_action: HashMap::new(),
            sorted_action_info_hash_keys: SortedAwaitedActions::default(),
            connected_clients_for_operation_id: HashMap::new(),
            action_event_tx,
            now_fn,
            operation_id_fn,
            eviction_config: *eviction_config,
            generation: 0,
            journal: journal.clone(),
            ticket: None,
            client_leases: client_leases.clone(),
            census: census.clone(),
        }));
        let weak_inner = Arc::downgrade(&inner);
        Self {
            inner,
            tasks_change_notify,
            journaled,
            client_leases,
            census,
            journal,
            leader_lease: None,
            takeover_grace: Duration::ZERO,
            _handle_awaited_action_events: spawn!("handle_awaited_action_events", async move {
                let mut dropped_operation_ids = Vec::with_capacity(MAX_ACTION_EVENTS_RX_PER_CYCLE);
                loop {
                    dropped_operation_ids.clear();
                    action_event_rx
                        .recv_many(&mut dropped_operation_ids, MAX_ACTION_EVENTS_RX_PER_CYCLE)
                        .await;
                    let Some(inner) = weak_inner.upgrade() else {
                        return; // Nothing to cleanup, our struct is dropped.
                    };
                    let mut inner = inner.lock().await;
                    inner
                        .handle_action_events(dropped_operation_ids.drain(..))
                        .await;
                }
            }),
        }
    }
}

impl<I: InstantWrapper, NowFn: Fn() -> I + Clone + Send + Sync + 'static>
    MemoryAwaitedActionDb<I, NowFn>
{
    /// Replaces the state with what the journal's records add up to.
    pub async fn load(&self, replayed: Replayed) {
        self.inner
            .lock()
            .await
            .load(replayed, self.takeover_grace)
            .await;
        self.tasks_change_notify.notify_one();
    }

    /// One scheduler at a time leads on this state: the one holding
    /// `lease`, whose writes `leadership` fences. What it replays on taking
    /// the lease keeps its clients for `takeover_grace`, the takeover hold,
    /// unless one comes back sooner: they may still be on the last leader.
    #[must_use]
    pub fn with_leader_lease(
        mut self,
        leadership: Arc<Leadership>,
        lease: Arc<dyn LeaderLease>,
        takeover_grace: Duration,
    ) -> Self {
        self.leader_lease = Some(SharedLease(leadership, lease));
        self.takeover_grace = takeover_grace;
        self
    }

    /// Replaces the state with what the journal holds and starts appending
    /// after it: what a new leader does before it opens.
    pub async fn take_over(&self) -> Result<(), Error> {
        self.take_over_handle().replay(&Arc::default()).await
    }

    fn take_over_handle(&self) -> TakeOver<I, NowFn> {
        TakeOver {
            inner: Arc::downgrade(&self.inner),
            tasks_change_notify: self.tasks_change_notify.clone(),
            grace: self.takeover_grace,
        }
    }

    /// The state, for the journal to snapshot.
    #[must_use]
    pub fn snapshot_source(&self) -> Arc<dyn SnapshotSource> {
        Arc::new(StateSource {
            inner: Arc::downgrade(&self.inner),
            pods: Arc::default(),
        })
    }

    /// Waits for the record of the change just made, if one was pushed.
    async fn durable(
        &self,
        ticket: Option<u64>,
        journal: Option<Arc<dyn JournalSink>>,
    ) -> Result<(), Error> {
        match (ticket, journal) {
            (Some(ticket), Some(journal)) if !defer(&journal, ticket) => {
                journal.durable(ticket).await
            }
            _ => Ok(()),
        }
    }
}

impl<I: InstantWrapper, NowFn: Fn() -> I + Clone + Send + Sync + 'static> AwaitedActionDb
    for MemoryAwaitedActionDb<I, NowFn>
{
    type Subscriber = MemoryAwaitedActionSubscriber<I, NowFn>;

    async fn get_awaited_action_by_id(
        &self,
        client_operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        self.inner
            .lock()
            .await
            .get_awaited_action_by_id(client_operation_id)
            .await
    }

    /// The listing is read whole, under one hold of the lock taken here,
    /// before the stream exists, and the stream then only hands out what
    /// was read. The lock must not be taken inside the stream: a reader
    /// that prefetches rows (the filter pass reads 64 at a time) would be
    /// left with a lock wait parked inside the stream while it hands rows
    /// on, and if the reader then writes, on the same task, it waits for
    /// the same lock; the release goes to the parked wait, which nothing
    /// polls, and the scheduler stops for good.
    async fn get_all_awaited_actions(
        &self,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        let listed: Vec<Result<Self::Subscriber, Error>> = {
            let inner = self.inner.lock().await;
            inner
                .get_awaited_actions_range(Bound::Unbounded, Bound::Unbounded)
                .map(|(_, item)| Ok(item))
                .collect()
        };
        Ok(stream::iter(listed))
    }

    async fn get_by_operation_id(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<Self::Subscriber>, Error> {
        Ok(self.inner.lock().await.get_by_operation_id(operation_id))
    }

    /// Read whole under one hold of the lock, like `get_all_awaited_actions`,
    /// and for the same reason.
    async fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
    ) -> Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error> {
        let listed: Vec<Result<Self::Subscriber, Error>> = {
            let inner = self.inner.lock().await;
            let iterator = inner
                .get_range_of_actions(state, (start.as_ref(), end.as_ref()))
                .map(|res| {
                    res.map(|(_, item)| item)
                        .err_tip(|| "In AwaitedActionDb::get_range_of_actions")
                });
            // TODO(palfrey) This should probably use the `.left()/right()` pattern,
            // but that doesn't exist in the std or any libraries we use.
            if desc {
                iterator.rev().collect()
            } else {
                iterator.collect()
            }
        };
        Ok(stream::iter(listed))
    }

    async fn update_awaited_action(&self, new_awaited_action: AwaitedAction) -> Result<(), Error> {
        let (ticket, journal) = {
            let mut inner = self.inner.lock().await;
            inner.update_awaited_action(new_awaited_action)?;
            (inner.ticket.take(), inner.journal.clone())
        };
        self.tasks_change_notify.notify_one();
        self.durable(ticket, journal).await
    }

    fn set_client_leases(&self, liveness: Arc<LivenessWheel>, client_timeout: Duration) {
        drop(
            self.client_leases.set(ClientLeases {
                liveness,
                timeout: client_timeout,
                leadership: self
                    .leader_lease
                    .as_ref()
                    .map(|SharedLease(leadership, _)| leadership.clone()),
            }),
        );
    }

    fn set_census(&self, census: Arc<FleetCensus>) {
        if let Some(journal) = &self.journal {
            census.set_journal(journal.clone());
        }
        drop(self.census.set(census));
    }

    fn leader_lease(&self) -> Option<(Arc<Leadership>, Arc<dyn LeaderLease>)> {
        self.leader_lease
            .as_ref()
            .map(|SharedLease(leadership, lease)| (leadership.clone(), lease.clone()))
    }

    fn state_replay(&self) -> Option<Arc<dyn StateReplay>> {
        self.journaled.then(|| {
            let replay: Arc<dyn StateReplay> = Arc::new(self.take_over_handle());
            replay
        })
    }

    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
        _no_event_action_timeout: Duration,
    ) -> Result<Self::Subscriber, Error> {
        let (subscriber, ticket, journal) = {
            let mut inner = self.inner.lock().await;
            let subscriber = inner.add_action(client_operation_id, action_info).await?;
            (subscriber, inner.ticket.take(), inner.journal.clone())
        };
        self.tasks_change_notify.notify_one();
        self.durable(ticket, journal).await?;
        Ok(subscriber)
    }
}
