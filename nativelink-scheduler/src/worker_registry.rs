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

use core::time::Duration;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::SystemTime;

use async_lock::RwLock;
use jiff::Timestamp;
use nativelink_util::action_messages::WorkerId;
use parking_lot::Mutex;
use tracing::{debug, trace};

/// What this scheduler knows about a worker's liveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerLiveness {
    /// Heard from within the timeout, held for a reconnect, or one the last
    /// leader may have given work to while the takeover hold runs.
    Alive,
    /// Not heard from within the timeout, or not known here at all.
    Stale,
}

/// In-memory worker registry that tracks worker liveness.
///
/// Per-process: fed by the `connect_worker` streams this instance owns, not a
/// view of every worker in the deployment.
#[derive(Debug)]
pub struct WorkerRegistry {
    workers: Arc<RwLock<HashMap<WorkerId, SystemTime>>>,
    /// Workers whose connection was lost and that may reconnect, and until
    /// when each counts as alive here without being heard from.
    detached: Mutex<HashMap<WorkerId, SystemTime>>,
    /// Workers connected here that keep their actions when their connection
    /// is lost; see `is_held`.
    keepers: Arc<Mutex<HashSet<WorkerId>>>,
    /// Set when the scheduler's state is shared with other replicas.
    /// Until when, after this process took the scheduler lease, a worker
    /// connected nowhere here counts as alive; see `hold_after_takeover`.
    takeover_hold: Mutex<Option<tokio::time::Instant>>,
}

impl Default for WorkerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerRegistry {
    /// Creates a new worker registry.
    pub fn new() -> Self {
        Self {
            workers: Arc::new(RwLock::new(HashMap::new())),
            detached: Mutex::new(HashMap::new()),
            keepers: Arc::new(Mutex::new(HashSet::new())),
            takeover_hold: Mutex::new(None),
        }
    }

    /// This process has just taken the scheduler lease. The leader before
    /// it assigned work to workers that have not reached this one yet: each
    /// counts as alive for `hold`, which covers a worker that keeps what it
    /// runs noticing the old leader is gone and giving that up, so nothing
    /// it may still run is requeued.
    pub fn hold_after_takeover(&self, hold: Duration) {
        *self.takeover_hold.lock() = Some(tokio::time::Instant::now() + hold);
    }

    /// Whether the hold after this process took the scheduler lease runs.
    pub fn within_takeover_hold(&self) -> bool {
        self.takeover_hold
            .lock()
            .is_some_and(|until| tokio::time::Instant::now() < until)
    }

    /// Updates the heartbeat timestamp for a worker. A heartbeat never moves
    /// back: a message that waited to be processed carries the time it
    /// started waiting, and the worker has been heard from since.
    pub async fn update_worker_heartbeat(&self, worker_id: &WorkerId, now: SystemTime) {
        let mut workers = self.workers.write().await;
        let last_seen = workers.entry(worker_id.clone()).or_insert(now);
        if *last_seen < now {
            *last_seen = now;
        }
        trace!(?worker_id, now = %Timestamp::try_from(now).unwrap(), "FLOW: Worker heartbeat updated in registry");
    }

    /// Moves a registered worker's heartbeat forward to `now`, as its
    /// messages arrive. A message can arrive after the worker was removed,
    /// and before an earlier one has been processed, so this neither
    /// registers a worker nor moves a heartbeat back.
    pub async fn worker_heard_from(&self, worker_id: &WorkerId, now: SystemTime) {
        let mut workers = self.workers.write().await;
        if let Some(last_seen) = workers.get_mut(worker_id)
            && *last_seen < now
        {
            *last_seen = now;
        }
    }

    pub async fn register_worker(&self, worker_id: &WorkerId, now: SystemTime) {
        let mut workers = self.workers.write().await;
        workers.insert(worker_id.clone(), now);
        self.detached.lock().remove(worker_id);
        debug!(?worker_id, "FLOW: Worker registered in registry");
    }

    /// The worker connected here keeps its actions when its connection is
    /// lost: once silent it is held, not timed out (`is_held`).
    pub fn keeps_actions(&self, worker_id: &WorkerId) {
        self.keepers.lock().insert(worker_id.clone());
    }

    pub async fn remove_worker(&self, worker_id: &WorkerId) {
        let mut workers = self.workers.write().await;
        workers.remove(worker_id);
        self.detached.lock().remove(worker_id);
        self.keepers.lock().remove(worker_id);
        debug!(?worker_id, "FLOW: Worker removed from registry");
    }

    /// The worker's connection was lost and it may reconnect: it counts as
    /// alive here until `until`, so what it runs is not timed out.
    pub async fn detach_worker(&self, worker_id: &WorkerId, until: SystemTime) {
        let mut workers = self.workers.write().await;
        workers.remove(worker_id);
        self.keepers.lock().remove(worker_id);
        self.detached.lock().insert(worker_id.clone(), until);
        debug!(?worker_id, "FLOW: Worker detached in registry");
    }

    /// When the hold of a worker held here ends, if it is still to come.
    #[must_use]
    pub fn hold_end(&self, worker_id: &WorkerId, now: SystemTime) -> Option<SystemTime> {
        self.detached
            .lock()
            .get(worker_id)
            .copied()
            .filter(|until| *until > now)
    }

    /// Liveness of a worker connected or held here; `None` for one this
    /// process does not know.
    pub async fn check_liveness(
        &self,
        worker_id: &WorkerId,
        timeout: Duration,
        now: SystemTime,
    ) -> Option<WorkerLiveness> {
        if self
            .detached
            .lock()
            .get(worker_id)
            .is_some_and(|until| *until > now)
        {
            return Some(WorkerLiveness::Alive);
        }
        let workers = self.workers.read().await;

        let Some(last_seen) = workers.get(worker_id) else {
            trace!(?worker_id, "FLOW: Worker not registered on this instance");
            return None;
        };

        // An overflowing deadline can only be clock skew; treat as alive.
        let liveness = match last_seen.checked_add(timeout) {
            Some(deadline) if deadline > now => WorkerLiveness::Alive,
            Some(_) => WorkerLiveness::Stale,
            None => WorkerLiveness::Alive,
        };
        trace!(
            ?worker_id,
            last_seen = %Timestamp::try_from(*last_seen).unwrap_or_default(),
            ?timeout,
            ?liveness,
            "FLOW: Worker liveness check"
        );
        Some(liveness)
    }

    /// Liveness of any worker. One connected or held here is judged on its
    /// heartbeat or its hold. Any other, which the leader before this one
    /// may have given work to, is `Alive` while the hold after this process
    /// took the lease runs, and `Stale` after: nothing else can be running
    /// what the store has on it by then.
    pub async fn fleet_liveness(
        &self,
        worker_id: &WorkerId,
        timeout: Duration,
        now: SystemTime,
    ) -> WorkerLiveness {
        match self.check_liveness(worker_id, timeout, now).await {
            Some(liveness) => liveness,
            None if self.within_takeover_hold() => WorkerLiveness::Alive,
            None => WorkerLiveness::Stale,
        }
    }

    /// Whether what the worker runs is its hold's to settle: it is held
    /// until a time still to come, or it keeps its actions and has been
    /// silent here for `timeout`, at which its hold begins.
    pub async fn is_held(&self, worker_id: &WorkerId, timeout: Duration, now: SystemTime) -> bool {
        if self
            .detached
            .lock()
            .get(worker_id)
            .is_some_and(|until| *until > now)
        {
            return true;
        }
        if !self.keepers.lock().contains(worker_id) {
            return false;
        }
        self.workers
            .read()
            .await
            .get(worker_id)
            .and_then(|last_seen| last_seen.checked_add(timeout))
            .is_some_and(|deadline| deadline <= now)
    }

    pub async fn is_worker_alive(
        &self,
        worker_id: &WorkerId,
        timeout: Duration,
        now: SystemTime,
    ) -> bool {
        self.check_liveness(worker_id, timeout, now).await == Some(WorkerLiveness::Alive)
    }

    pub async fn get_worker_last_seen(&self, worker_id: &WorkerId) -> Option<SystemTime> {
        let workers = self.workers.read().await;
        workers.get(worker_id).copied()
    }
}

pub type SharedWorkerRegistry = Arc<WorkerRegistry>;

#[cfg(test)]
mod tests {
    use nativelink_macro::nativelink_test;

    use super::*;

    #[nativelink_test]
    async fn test_worker_heartbeat() {
        let registry = WorkerRegistry::new();
        let worker_id = WorkerId::from(String::from("test"));
        let now = SystemTime::now();

        // Worker not registered yet
        assert!(
            !registry
                .is_worker_alive(&worker_id, Duration::from_secs(5), now)
                .await
        );

        // Register worker
        registry.register_worker(&worker_id, now).await;
        assert!(
            registry
                .is_worker_alive(&worker_id, Duration::from_secs(5), now)
                .await
        );

        // Check with expired timeout
        let future = now.checked_add(Duration::from_secs(10)).unwrap();
        assert!(
            !registry
                .is_worker_alive(&worker_id, Duration::from_secs(5), future)
                .await
        );

        // Update heartbeat
        registry.update_worker_heartbeat(&worker_id, future).await;
        assert!(
            registry
                .is_worker_alive(&worker_id, Duration::from_secs(5), future)
                .await
        );
    }

    #[nativelink_test]
    async fn test_a_worker_not_known_here_is_stale_outside_the_takeover_hold() {
        let registry = WorkerRegistry::new();
        let mine = WorkerId::from(String::from("mine"));
        let theirs = WorkerId::from(String::from("the-last-leaders"));
        let now = SystemTime::now();
        let timeout = Duration::from_secs(5);

        assert_eq!(registry.check_liveness(&theirs, timeout, now).await, None);
        assert_eq!(
            registry.fleet_liveness(&theirs, timeout, now).await,
            WorkerLiveness::Stale
        );
        registry.hold_after_takeover(Duration::from_hours(1));
        assert_eq!(
            registry.fleet_liveness(&theirs, timeout, now).await,
            WorkerLiveness::Alive
        );

        registry.register_worker(&mine, now).await;
        assert_eq!(
            registry.check_liveness(&mine, timeout, now).await,
            Some(WorkerLiveness::Alive)
        );
        // Known here and gone quiet: the hold does not cover it.
        let later = now.checked_add(Duration::from_secs(10)).unwrap();
        assert_eq!(
            registry.fleet_liveness(&mine, timeout, later).await,
            WorkerLiveness::Stale
        );
        registry.remove_worker(&mine).await;
        assert_eq!(registry.check_liveness(&mine, timeout, later).await, None);
    }

    #[nativelink_test]
    async fn test_remove_worker() {
        let registry = WorkerRegistry::new();
        let worker_id = WorkerId::from(String::from("test-worker"));
        let now = SystemTime::now();

        registry.register_worker(&worker_id, now).await;
        assert!(
            registry
                .is_worker_alive(&worker_id, Duration::from_secs(5), now)
                .await
        );

        registry.remove_worker(&worker_id).await;
        assert!(
            !registry
                .is_worker_alive(&worker_id, Duration::from_secs(5), now)
                .await
        );
    }
}
