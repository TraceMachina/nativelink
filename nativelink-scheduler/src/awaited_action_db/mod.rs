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

use core::cmp;
use core::ops::Bound;
use core::time::Duration;
use std::sync::Arc;
use std::time::SystemTime;

pub use awaited_action::{AwaitedAction, AwaitedActionSortKey, PersistedSortKey};
use futures::{Future, Stream};
use nativelink_error::{Error, ResultExt, make_input_err};
use nativelink_metric::MetricsComponent;
use nativelink_util::action_messages::{ActionInfo, ActionStage, OperationId};
use nativelink_util::platform_properties::PlatformProperties;
use nativelink_util::store_trait::ListingCompleteness;
use serde::{Deserialize, Serialize};

use crate::worker_registry::SharedWorkerRegistry;

mod awaited_action;

/// Duration to wait before sending client keep alive messages.
pub const CLIENT_KEEPALIVE_DURATION: Duration = Duration::from_secs(10);

/// A simple enum to represent the state of an `AwaitedAction`.
#[derive(Debug, Clone, Copy)]
pub enum SortedAwaitedActionState {
    CacheCheck,
    Queued,
    Executing,
    Completed,
}

impl TryFrom<&ActionStage> for SortedAwaitedActionState {
    type Error = Error;
    fn try_from(value: &ActionStage) -> Result<Self, Error> {
        match value {
            ActionStage::CacheCheck => Ok(Self::CacheCheck),
            ActionStage::Executing => Ok(Self::Executing),
            ActionStage::Completed(_) => Ok(Self::Completed),
            ActionStage::Queued => Ok(Self::Queued),
            _ => Err(make_input_err!("Invalid State")),
        }
    }
}

impl TryFrom<ActionStage> for SortedAwaitedActionState {
    type Error = Error;
    fn try_from(value: ActionStage) -> Result<Self, Error> {
        Self::try_from(&value)
    }
}

/// A struct pointing to an `AwaitedAction` that can be sorted.
#[derive(Debug, Clone, Serialize, Deserialize, MetricsComponent)]
pub struct SortedAwaitedAction {
    #[metric(help = "The sort key of the AwaitedAction")]
    pub sort_key: AwaitedActionSortKey,
    #[metric(help = "The operation id")]
    pub operation_id: OperationId,
}

impl PartialEq for SortedAwaitedAction {
    fn eq(&self, other: &Self) -> bool {
        self.sort_key == other.sort_key && self.operation_id == other.operation_id
    }
}

impl Eq for SortedAwaitedAction {}

impl PartialOrd for SortedAwaitedAction {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SortedAwaitedAction {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.sort_key
            .cmp(&other.sort_key)
            .then_with(|| self.operation_id.cmp(&other.operation_id))
    }
}

impl core::fmt::Display for SortedAwaitedAction {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::write(
            f,
            format_args!("{}-{}", self.sort_key.as_u128(), self.operation_id),
        )
    }
}

impl From<&AwaitedAction> for SortedAwaitedAction {
    fn from(value: &AwaitedAction) -> Self {
        Self {
            operation_id: value.operation_id().clone(),
            sort_key: value.sort_key(),
        }
    }
}

impl From<AwaitedAction> for SortedAwaitedAction {
    fn from(value: AwaitedAction) -> Self {
        Self::from(&value)
    }
}

impl TryInto<Vec<u8>> for SortedAwaitedAction {
    type Error = Error;
    fn try_into(self) -> Result<Vec<u8>, Self::Error> {
        serde_json::to_vec(&self)
            .map_err(|e| make_input_err!("{}", e.to_string()))
            .err_tip(|| "In SortedAwaitedAction::TryInto::<Vec<u8>>")
    }
}

impl TryFrom<&[u8]> for SortedAwaitedAction {
    type Error = Error;
    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        serde_json::from_slice(value)
            .map_err(|e| make_input_err!("{}", e.to_string()))
            .err_tip(|| "In AwaitedAction::TryFrom::&[u8]")
    }
}

/// Subscriber that can be used to monitor when `AwaitedActions` change.
pub trait AwaitedActionSubscriber: Send + Sync + Sized + 'static {
    /// Wait for `AwaitedAction` to change.
    fn changed(&mut self) -> impl Future<Output = Result<AwaitedAction, Error>> + Send;

    /// Get the current awaited action.
    fn borrow(&self) -> impl Future<Output = Result<AwaitedAction, Error>> + Send;

    /// Get the current awaited action without fetching any separate client
    /// keepalive key. Callers that only need the action's stage, worker, or
    /// version can avoid the extra keepalive round trip.
    fn borrow_without_keepalive(
        &self,
    ) -> impl Future<Output = Result<AwaitedAction, Error>> + Send {
        self.borrow()
    }

    /// Re-read the awaited action directly from the backing store, bypassing
    /// any cached listing snapshot (and refreshing any separate client
    /// keepalive key). Implementations without a listing cache default to
    /// `borrow`.
    fn refresh(&self) -> impl Future<Output = Result<AwaitedAction, Error>> + Send {
        self.borrow()
    }

    /// When the listing that returned this subscriber read its record, for
    /// implementations that serve `borrow` from that read. How long a client
    /// has been silent is measured to this time, since the record says
    /// nothing about what the client did after it.
    fn listed_at(&self) -> Option<SystemTime> {
        None
    }
}

/// Controls how a database range listing reads rows.
#[derive(Clone, Copy, Debug)]
pub struct ActionListingOptions {
    /// Whether to fetch separate client keepalive keys for rows nearing
    /// `client_keepalive_ttl`. Callers that never judge client timeout
    /// (such as the executing sweep) set this to `false`.
    pub include_client_keepalives: bool,
}

impl Default for ActionListingOptions {
    fn default() -> Self {
        Self {
            include_client_keepalives: true,
        }
    }
}

/// A trait that defines the interface for an `AwaitedActionDb`.
pub trait AwaitedActionDb: Send + Sync + MetricsComponent + Unpin + 'static {
    type Subscriber: AwaitedActionSubscriber;

    /// Get the `AwaitedAction` by the client operation id.
    fn get_awaited_action_by_id(
        &self,
        client_operation_id: &OperationId,
    ) -> impl Future<Output = Result<Option<Self::Subscriber>, Error>> + Send;

    /// Get all `AwaitedActions`. This call should be avoided as much as possible.
    fn get_all_awaited_actions(
        &self,
    ) -> impl Future<
        Output = Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error>,
    > + Send;

    /// Get the `AwaitedAction` by the operation id.
    fn get_by_operation_id(
        &self,
        operation_id: &OperationId,
    ) -> impl Future<Output = Result<Option<Self::Subscriber>, Error>> + Send;

    /// Get a range of `AwaitedActions` of a specific state in sorted order.
    fn get_range_of_actions(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
    ) -> impl Future<
        Output = Result<impl Stream<Item = Result<Self::Subscriber, Error>> + Send, Error>,
    > + Send;

    /// Get a range of `AwaitedActions` of a specific state in sorted order,
    /// returning a per-listing [`ListingCompleteness`] handle and respecting
    /// `options`.
    fn get_range_of_actions_tracked(
        &self,
        state: SortedAwaitedActionState,
        start: Bound<SortedAwaitedAction>,
        end: Bound<SortedAwaitedAction>,
        desc: bool,
        _options: ActionListingOptions,
    ) -> impl Future<
        Output = Result<
            (
                impl Stream<Item = Result<Self::Subscriber, Error>> + Send,
                ListingCompleteness,
            ),
            Error,
        >,
    > + Send {
        async move {
            let stream = self.get_range_of_actions(state, start, end, desc).await?;
            Ok((stream, ListingCompleteness::new()))
        }
    }

    /// Get all `AwaitedActions` together with a per-listing
    /// [`ListingCompleteness`] handle.
    fn get_all_awaited_actions_tracked(
        &self,
    ) -> impl Future<
        Output = Result<
            (
                impl Stream<Item = Result<Self::Subscriber, Error>> + Send,
                ListingCompleteness,
            ),
            Error,
        >,
    > + Send {
        async move {
            let stream = self.get_all_awaited_actions().await?;
            Ok((stream, ListingCompleteness::new()))
        }
    }

    /// Process a change changed `AwaitedAction` and notify any listeners.
    fn update_awaited_action(
        &self,
        new_awaited_action: AwaitedAction,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Add (or join) an action to the `AwaitedActionDb` and subscribe
    /// to changes.
    fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
        no_event_action_timeout: Duration,
    ) -> impl Future<Output = Result<Self::Subscriber, Error>> + Send;

    /// Lets an implementation judge worker liveness before deciding an
    /// executing action was abandoned. Only shared-state implementations
    /// need it, so the default ignores the registry.
    fn set_worker_registry(&mut self, _worker_registry: SharedWorkerRegistry) {}

    /// Tells other schedulers on the same state what the workers connected
    /// here can run, and returns, per peer scheduler, what the workers
    /// connected to it can run. `local` holds the properties each distinct
    /// kind of worker registered with, and stays visible to peers for
    /// `ttl`. Only shared-state implementations need it; the default shares
    /// nothing and sees nothing.
    fn exchange_fleet_capabilities(
        &self,
        _scheduler_id: &str,
        _local: Vec<PlatformProperties>,
        _ttl: Duration,
    ) -> impl Future<Output = Result<Vec<PeerScheduler>, Error>> + Send {
        async { Ok(Vec::new()) }
    }

    /// Whether other schedulers may share this state, and so have workers
    /// of their own that `exchange_fleet_capabilities` reports.
    fn shares_state(&self) -> bool {
        false
    }
}

/// What one peer scheduler's workers can run, as it published them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerScheduler {
    /// The id the peer publishes under, unique to its process.
    pub scheduler_id: String,
    /// The properties each distinct kind of worker connected to the peer
    /// registered with.
    pub workers: Vec<PlatformProperties>,
    /// The peer renews its workers' leases; an older one does not.
    pub renews_worker_leases: bool,
}
