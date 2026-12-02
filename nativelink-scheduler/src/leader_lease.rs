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

//! One scheduler on a shared store leads, under a lease in that store: it
//! renews the lease every `renew` and moves its gate once the store's
//! primary has applied the renewal. How many replicas have it is measured,
//! and a renewal none has is counted, but it confirms all the same: losing
//! a replica never stops scheduling. A standby tries to take the lease
//! every second while another holds it, and every `renew` after a try that
//! failed. A leader that goes `gate - renew` without a renewal the
//! primary applied, whose write the store refuses, or that sees positive
//! evidence the primary is no longer the master steps down. Replicas or
//! sentinels that are missing or out of reach are no such evidence.

use core::time::Duration;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use nativelink_error::Error;
use nativelink_util::leadership::{Leadership, Role};
use nativelink_util::metrics::record_unreplicated_lease_renewal;
use nativelink_util::spawn;
use nativelink_util::store_trait::{LeaseAnswer, SchedulerStore, is_not_the_master};
use nativelink_util::task::JoinHandleDropGuard;
use tokio::task::JoinError;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tracing::{info, warn};
use uuid::Uuid;

use crate::pod_facts::PodFacts;
use crate::worker::ADOPTION_WINDOW;

/// The lease's numbers, from the worker timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseTiming {
    /// How often the lease is renewed, or tried for after a try that
    /// failed; also one attempt's deadline, the count of replicas included.
    pub renew: Duration,
    /// How long after the send of the last confirmed renewal the leader
    /// writes nothing and yields nothing to a worker.
    pub gate: Duration,
    /// The lease's time to live in the store.
    pub ttl: Duration,
    /// How long a worker not heard from is held before its operations are
    /// requeued.
    pub hold: Duration,
}

impl LeaseTiming {
    /// The longest the store is unreachable during its own failover: the
    /// chart's sentinel declares a master down after 5 s, and promotion and
    /// reconnection take about 3 s more.
    pub const STORE_FAILOVER: Duration = Duration::from_secs(8);

    /// Five renewals per worker timeout, the keepalive ratio with one to
    /// spare, and never more than 6 s apart.
    #[must_use]
    pub fn for_worker_timeout(worker_timeout: Duration) -> Self {
        let renew = (worker_timeout / 5).min(Duration::from_secs(6));
        let gate = Self::STORE_FAILOVER + renew * 2;
        Self {
            renew,
            gate,
            ttl: gate + renew,
            hold: worker_timeout * 2 + ADOPTION_WINDOW,
        }
    }

    /// How long an attempt waits for a replica to acknowledge its write:
    /// half of the attempt's own deadline, so the attempt is answered
    /// whether one does or not.
    #[must_use]
    pub fn confirm_within(&self) -> Duration {
        self.renew / 2
    }

    /// A leader with no renewal the primary applied for this long steps
    /// down, before its gate falls.
    #[must_use]
    pub const fn step_down_after(&self) -> Duration {
        self.gate.saturating_sub(self.renew)
    }
}

/// The lease as the store keeps it.
#[async_trait]
pub trait LeaderLease: Send + Sync {
    async fn acquire(
        &self,
        token: &str,
        ttl: Duration,
        admin_address: &str,
        confirm_within: Duration,
    ) -> Result<LeaseAnswer, Error>;

    async fn renew(
        &self,
        value: &str,
        ttl: Duration,
        confirm_within: Duration,
    ) -> Result<Option<i64>, Error>;

    async fn release(&self, value: &str) -> Result<(), Error>;

    /// `not_the_master` with the evidence, when there is positive evidence
    /// that the store's primary is no longer the master.
    async fn check_master(&self, _within: Duration) -> Result<(), Error> {
        Ok(())
    }
}

/// The scheduler leader lease kept in the scheduler store.
pub struct StoreLeaderLease<S> {
    store: Arc<S>,
}

impl<S> core::fmt::Debug for StoreLeaderLease<S> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StoreLeaderLease").finish_non_exhaustive()
    }
}

impl<S> StoreLeaderLease<S> {
    pub const fn new(store: Arc<S>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl<S: SchedulerStore> LeaderLease for StoreLeaderLease<S> {
    async fn acquire(
        &self,
        token: &str,
        ttl: Duration,
        admin_address: &str,
        confirm_within: Duration,
    ) -> Result<LeaseAnswer, Error> {
        self.store
            .acquire_lease(token, ttl, admin_address, confirm_within)
            .await
    }

    async fn renew(
        &self,
        value: &str,
        ttl: Duration,
        confirm_within: Duration,
    ) -> Result<Option<i64>, Error> {
        self.store.renew_lease(value, ttl, confirm_within).await
    }

    async fn release(&self, value: &str) -> Result<(), Error> {
        self.store.release_lease(value).await
    }

    async fn check_master(&self, within: Duration) -> Result<(), Error> {
        self.store.check_lease_master(within).await
    }
}

/// What a new leader does before it opens: rebuilds the state the last
/// one left.
#[async_trait]
pub trait StateReplay: Send + Sync {
    /// Also replaces `pods` with the pod facts the journal holds.
    async fn replay(&self, pods: &Arc<PodFacts>) -> Result<(), Error>;

    /// Stops what the replay began, as this process steps down.
    async fn end(&self) {}
}

/// What leading starts and what stepping down stops, in the scheduler.
#[async_trait]
pub trait LeaderDuties: Send + Sync {
    /// Rebuilds the state the last leader left, before this one opens. It
    /// runs in a task of its own while the lease task goes on renewing, so
    /// however long it takes the lease is kept.
    async fn prepare(&self) -> Result<(), Error> {
        Ok(())
    }

    /// Opens: workers and clients are accepted, and the matcher and sweeps
    /// run.
    async fn take_over(&self);

    /// Ends every worker stream and closes the connections that carry the
    /// scheduler's services. The gate is closed and nothing is written.
    async fn step_down(&self, reason: &str);
}

/// How soon a standby that found the lease another's tries again, so a
/// released or expired lease is taken within it rather than a renewal on.
const STANDBY_POLL: Duration = Duration::from_secs(1);

/// How often a leader whose renewals no replica acknowledges says so.
const UNREPLICATED_WARN_EVERY: Duration = Duration::from_mins(1);

/// Counts a lease write no replica acknowledged, warning at most once
/// every `UNREPLICATED_WARN_EVERY` while they go on.
fn note_replicas(replicas: i64, warned: &mut Option<Instant>) {
    if replicas >= 1 {
        if warned.take().is_some() {
            info!("A replica of the store acknowledges the scheduler lease again");
        }
        return;
    }
    record_unreplicated_lease_renewal();
    if warned.is_none_or(|at| at.elapsed() >= UNREPLICATED_WARN_EVERY) {
        warn!(
            "No replica of the store acknowledged the scheduler lease; leading on, but a store failover now could lose it"
        );
        *warned = Some(Instant::now());
    }
}

fn new_token(instance: &str) -> String {
    format!("{instance}/{}", Uuid::new_v4().simple())
}

type Preparing = Option<JoinHandleDropGuard<Result<(), Error>>>;

/// The replay's outcome once it ends; never while there is none.
async fn prepared(preparing: &mut Preparing) -> Result<Result<(), Error>, JoinError> {
    match preparing {
        Some(task) => task.await,
        None => core::future::pending().await,
    }
}

/// The lease task. Ends when `shutdown` turns true, stepping down and
/// releasing the lease first if it leads, or when `duties` is gone.
pub async fn run_lease(
    lease: Arc<dyn LeaderLease>,
    leadership: Arc<Leadership>,
    timing: LeaseTiming,
    duties: Weak<dyn LeaderDuties>,
    instance: String,
    admin_address: String,
) {
    // Ended, however the task ends, aborted included.
    struct Ended<'a>(&'a Leadership);
    impl Drop for Ended<'_> {
        fn drop(&mut self) {
            self.0.end_lease();
        }
    }
    let _ended = Ended(&leadership);
    let mut shutdown = leadership.watch_stop();
    let mut tick = interval(timing.renew);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // A token is drawn per attempt, and kept until the attempt is answered:
    // an acquire whose reply was lost is recognised when it is sent again.
    let mut token = new_token(&instance);
    // The value this process leads under, and when the last renewal the
    // store confirmed was sent.
    let mut held: Option<(Arc<str>, Instant)> = None;
    let mut unreplicated_warned: Option<Instant> = None;
    // The replay a new leader runs before it opens; dropped, it stops.
    let mut preparing: Preparing = None;
    loop {
        // A refusal or a shutdown is seen before the next renewal, however
        // slow the last one was.
        tokio::select! {
            biased;
            done = prepared(&mut preparing) => {
                preparing = None;
                match done {
                    Ok(Ok(())) => {
                        if held.is_some() {
                            if let Some(duties) = duties.upgrade() {
                                duties.take_over().await;
                            }
                            leadership.set_role(Role::Leader);
                            info!("Leading: the scheduler's state is replayed");
                        }
                    }
                    failed => {
                        warn!(?failed, "Could not replay the scheduler's state");
                        if let Some((value, _)) = held.take() {
                            step_down(&*lease, &leadership, &duties, &value, timing, "the state could not be replayed").await;
                            token = new_token(&instance);
                        }
                    }
                }
                continue;
            }
            () = leadership.wait_refused() => {
                preparing = None;
                if let Some((value, _)) = held.take() {
                    step_down(&*lease, &leadership, &duties, &value, timing, "the store refused a write").await;
                    token = new_token(&instance);
                }
                continue;
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    drop(preparing.take());
                    if let Some((value, _)) = held.take() {
                        step_down(&*lease, &leadership, &duties, &value, timing, "shutting down").await;
                    }
                    return;
                }
                continue;
            }
            _ = tick.tick() => {}
        }
        if duties.strong_count() == 0 {
            return;
        }
        let Some((value, _)) = held.clone() else {
            let sent = Instant::now();
            let attempt = timeout(
                timing.renew,
                lease.acquire(&token, timing.ttl, &admin_address, timing.confirm_within()),
            )
            .await;
            match attempt {
                Ok(Ok(answer)) if answer.ours => {
                    note_replicas(answer.replicas, &mut unreplicated_warned);
                    let value: Arc<str> = Arc::from(answer.value);
                    if leadership.extend(&value, leadership.gate(), sent + timing.gate) {
                        held = Some((value.clone(), sent));
                        info!(lease = %value, "Took the scheduler lease; replaying the state before opening");
                        leadership.set_role(Role::Starting);
                        let duties = duties.clone();
                        preparing = Some(spawn!("scheduler_lease_prepare", async move {
                            match duties.upgrade() {
                                Some(duties) => duties.prepare().await,
                                None => Ok(()),
                            }
                        }));
                    }
                    token = new_token(&instance);
                }
                Ok(Ok(answer)) => {
                    leadership.observe(Some(Arc::from(answer.value)));
                    leadership.set_role(Role::Standby);
                    token = new_token(&instance);
                    tick.reset_after(STANDBY_POLL.min(timing.renew));
                }
                // The reply was lost or late: the same token goes again.
                Ok(Err(err)) => warn!(?err, "Could not try for the scheduler lease"),
                Err(_) => warn!("Trying for the scheduler lease timed out"),
            }
            continue;
        };
        let seen = leadership.gate();
        let sent = Instant::now();
        let attempt = timeout(
            timing.renew,
            lease.renew(&value, timing.ttl, timing.confirm_within()),
        )
        .await;
        match attempt {
            Ok(Ok(Some(replicas))) => {
                note_replicas(replicas, &mut unreplicated_warned);
                if leadership.extend(&value, seen, sent + timing.gate) {
                    held = Some((value.clone(), sent));
                }
                // After the gate moved, so a slow answer holds nothing up.
                if let Ok(Err(err)) = timeout(
                    timing.confirm_within(),
                    lease.check_master(timing.confirm_within()),
                )
                .await
                    && is_not_the_master(&err)
                {
                    held = None;
                    preparing = None;
                    step_down(
                        &*lease,
                        &leadership,
                        &duties,
                        &value,
                        timing,
                        &err.message_string(),
                    )
                    .await;
                    token = new_token(&instance);
                    continue;
                }
            }
            Ok(Err(err)) if is_not_the_master(&err) => {
                held = None;
                preparing = None;
                step_down(
                    &*lease,
                    &leadership,
                    &duties,
                    &value,
                    timing,
                    &err.message_string(),
                )
                .await;
                token = new_token(&instance);
                continue;
            }
            Ok(Ok(None)) => {
                held = None;
                preparing = None;
                step_down(
                    &*lease,
                    &leadership,
                    &duties,
                    &value,
                    timing,
                    "the lease is another's",
                )
                .await;
                token = new_token(&instance);
                continue;
            }
            Ok(Err(err)) => warn!(?err, "Could not renew the scheduler lease"),
            Err(_) => warn!("Renewing the scheduler lease timed out"),
        }
        if let Some((value, confirmed)) = held.clone()
            && Instant::now() >= confirmed + timing.step_down_after()
        {
            held = None;
            preparing = None;
            step_down(
                &*lease,
                &leadership,
                &duties,
                &value,
                timing,
                "no renewal applied in time",
            )
            .await;
            token = new_token(&instance);
        }
    }
}

/// Steps down in order: no longer leading, the gate closed, every worker
/// stream ended and connection closed, standby reported, then the lease
/// released if the store answers in time.
async fn step_down(
    lease: &dyn LeaderLease,
    leadership: &Leadership,
    duties: &Weak<dyn LeaderDuties>,
    value: &str,
    timing: LeaseTiming,
    reason: &str,
) {
    warn!(reason, "Stepping down as the scheduler leader");
    leadership.set_role(Role::Starting);
    leadership.close();
    if let Some(duties) = duties.upgrade() {
        duties.step_down(reason).await;
    }
    leadership.set_role(Role::Standby);
    if let Ok(Err(err)) = timeout(timing.renew, lease.release(value)).await {
        warn!(?err, "Could not release the scheduler lease");
    }
}
