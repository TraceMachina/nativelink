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

//! Whether this process leads the scheduler on a shared store, and the lease
//! value every scheduler write carries, so the store can refuse the writes
//! of a leader that has been replaced.

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use nativelink_error::{Code, Error, make_err};
pub use nativelink_error::{NOT_LEADER, NOT_LEADER_KEY};
use parking_lot::RwLock;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tracing::{debug, error};

/// The error a standby, or a leader past its gate, answers with.
#[must_use]
pub fn not_leader() -> Error {
    make_err!(Code::Unavailable, "{NOT_LEADER}")
}

/// Whether `err` says the scheduler that answered does not lead.
#[must_use]
pub fn is_not_leader(err: &Error) -> bool {
    err.code == Code::Unavailable
        && err
            .messages
            .iter()
            .any(|message| message.contains(NOT_LEADER))
}

/// The status a request that failed with `err` answers, logged at error
/// unless the scheduler does not lead: a standby turns away every worker
/// and client that reaches it, so that is a debug line, and the RPC metrics
/// count those answers by status.
#[must_use]
pub fn logged_status(err: Error) -> tonic::Status {
    let turned_away = is_not_leader(&err);
    let status = tonic::Status::from(err);
    if turned_away {
        debug!(error = %status, "Turned away: this scheduler does not lead");
    } else {
        error!(error = %status);
    }
    status
}

/// The scheduler probe's answer, from the leadership of the schedulers in
/// this process and nothing else, so a store that is failing over cannot
/// stall it: 503 while any that leases is starting or stepping down, and
/// otherwise 200, `leader` when every one of them leads and `standby` when
/// not. A standby is ready too; it turns work away.
#[must_use]
pub fn probe_answer(leaderships: &[Arc<Leadership>]) -> (u16, &'static str) {
    let roles = leaderships
        .iter()
        .filter(|leadership| !leadership.is_alone())
        .map(|leadership| leadership.role());
    let mut answer = (200, "leader");
    for role in roles {
        match role {
            Role::Starting => return (503, "starting"),
            Role::Standby => answer = (200, "standby"),
            Role::Leader => {}
        }
    }
    answer
}

/// Where a standby sends an admin request: the admin address in the
/// leader's lease value, while no scheduler here that leases leads. `None`
/// while one does, or before the leader's address is known.
#[must_use]
pub fn admin_redirect(leaderships: &[Arc<Leadership>]) -> Option<String> {
    let mut leasing = leaderships
        .iter()
        .filter(|leadership| !leadership.is_alone())
        .peekable();
    leasing.peek()?;
    let mut leader = None;
    for leadership in leasing {
        if leadership.role() != Role::Standby {
            return None;
        }
        leader = leader.or_else(|| leadership.leader_admin_address());
    }
    leader
}

/// What this process is, as the scheduler probe reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Starting up, or stepping down: neither leads nor stands by.
    Starting,
    Leader,
    Standby,
}

/// The lease as this process holds it. The gate is a deadline on tokio's
/// monotonic clock: once it has passed, `token` answers nothing, so no
/// scheduler write is sent, whatever the lease task is doing.
#[derive(Debug)]
pub struct Leadership {
    origin: Instant,
    /// Milliseconds after `origin` at which the gate falls; zero is closed.
    gate_ms: AtomicU64,
    /// The lease value: this process's while it leads, otherwise the
    /// leader's as last seen.
    value: RwLock<Option<Arc<str>>>,
    role: watch::Sender<Role>,
    /// Woken when the store refuses a write.
    refused: Notify,
    /// With no peers there is no lease, and the gate never closes.
    alone: bool,
    /// Set when the process shuts down, for the lease task to step down
    /// and release the lease.
    stop: watch::Sender<bool>,
    /// Set once the lease task has ended.
    lease_ended: watch::Sender<bool>,
}

impl Leadership {
    /// A process on a shared store, closed until the lease task opens it.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::with(false, Role::Starting))
    }

    /// A process that shares its state with nobody: it always leads.
    #[must_use]
    pub fn alone() -> Arc<Self> {
        Arc::new(Self::with(true, Role::Leader))
    }

    fn with(alone: bool, role: Role) -> Self {
        Self {
            origin: Instant::now(),
            gate_ms: AtomicU64::new(0),
            value: RwLock::new(None),
            role: watch::channel(role).0,
            refused: Notify::new(),
            alone,
            stop: watch::channel(false).0,
            lease_ended: watch::channel(false).0,
        }
    }

    /// The process is shutting down: a leader steps down and releases the
    /// lease, so a standby takes over within a renewal.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    #[must_use]
    pub fn watch_stop(&self) -> watch::Receiver<bool> {
        self.stop.subscribe()
    }

    /// Said by the lease task as it ends, whichever way.
    pub fn end_lease(&self) {
        self.lease_ended.send_replace(true);
    }

    /// Waits for the lease task to end.
    pub async fn wait_lease_ended(&self) {
        drop(self.lease_ended.subscribe().wait_for(|ended| *ended).await);
    }

    #[must_use]
    pub const fn is_alone(&self) -> bool {
        self.alone
    }

    fn ms_at(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.origin).as_millis()).unwrap_or(u64::MAX)
    }

    /// The gate as last set, to pass back to `extend`.
    #[must_use]
    pub fn gate(&self) -> u64 {
        self.gate_ms.load(Ordering::Acquire)
    }

    /// Whether a write may be sent now.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.alone || self.ms_at(Instant::now()) < self.gate()
    }

    /// The lease value a write carries, while the gate is open.
    #[must_use]
    pub fn token(&self) -> Option<Arc<str>> {
        if self.alone || !self.is_open() {
            return None;
        }
        self.value.read().clone()
    }

    /// Opens the gate until `until` for `value`, unless it moved since it
    /// read `seen`: a refusal in between wins.
    pub fn extend(&self, value: &Arc<str>, seen: u64, until: Instant) -> bool {
        *self.value.write() = Some(value.clone());
        self.gate_ms
            .compare_exchange(seen, self.ms_at(until), Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The store refused a write: the lease is someone else's. The gate
    /// closes before the error reaches the caller.
    pub fn refuse(&self) {
        self.gate_ms.store(0, Ordering::Release);
        self.refused.notify_one();
    }

    /// Closes the gate, as stepping down does.
    pub fn close(&self) {
        self.gate_ms.store(0, Ordering::Release);
    }

    /// Waits for the store to refuse a write.
    pub async fn wait_refused(&self) {
        self.refused.notified().await;
    }

    /// Records the leader's lease value, as a standby sees it.
    pub fn observe(&self, value: Option<Arc<str>>) {
        *self.value.write() = value;
    }

    /// The admin address in the lease value as last seen: the third of
    /// `<token> <generation> <admin address>`, when there is one.
    #[must_use]
    pub fn leader_admin_address(&self) -> Option<String> {
        let value = self.value.read().clone()?;
        let address = value.splitn(3, ' ').nth(2)?;
        (!address.is_empty()).then(|| address.to_string())
    }

    /// The lease value as last seen, this process's or the leader's.
    #[must_use]
    pub fn value(&self) -> Option<Arc<str>> {
        self.value.read().clone()
    }

    #[must_use]
    pub fn role(&self) -> Role {
        *self.role.borrow()
    }

    #[must_use]
    pub fn is_leading(&self) -> bool {
        self.role() == Role::Leader
    }

    pub fn set_role(&self, role: Role) {
        self.role.send_replace(role);
    }

    #[must_use]
    pub fn watch_role(&self) -> watch::Receiver<Role> {
        self.role.subscribe()
    }

    /// Runs `work` while this process leads: not at all unless it leads,
    /// and dropped at its next await once it no longer does, so a pass in
    /// flight at a step-down does nothing more. `None` when cut short.
    pub async fn while_leading<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let mut roles = self.watch_role();
        tokio::select! {
            biased;
            _ = roles.wait_for(|role| *role != Role::Leader) => None,
            done = work => Some(done),
        }
    }
}
