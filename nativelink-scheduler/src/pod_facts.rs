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

//! What the scheduler keeps per worker pod rather than per registration: a
//! drain an operator posted for the pod, and when the pod last ran an
//! action. A container restarted in its pod registers under a new id, so
//! these are keyed by the pod, journaled, and outlive a failover.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use nativelink_util::metrics::record_undecodable_journal_record;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::error;

use crate::journal::{JournalSink, defer, fact_line};

/// A pod with no registration for this long loses its facts.
pub const EXPIRE_AFTER: Duration = Duration::from_hours(1);

/// At most one `busy` record per pod this often; memory holds the latest.
pub const BUSY_RECORD_EVERY: Duration = Duration::from_secs(5);

/// The pod a worker id belongs to: the id without the UUID a worker
/// appends to its name, hyphenated or bare, with no separator. The chart
/// names each worker after its pod (`${HOSTNAME}`). Workers outside the
/// chart that share one configured name are one pod here: a drain of it
/// drains them all. `None` for an id without a UUID.
#[must_use]
pub fn pod_of(worker_id: &str) -> Option<&str> {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    let hyphenated =
        |s: &str| s.split('-').map(str::len).eq([8, 4, 4, 4, 12]) && s.split('-').all(hex);
    let tail = |n: usize| {
        let at = worker_id.len().checked_sub(n).filter(|at| *at > 0)?;
        worker_id
            .is_char_boundary(at)
            .then(|| (&worker_id[..at], &worker_id[at..]))
    };
    if let Some((pod, uuid)) = tail(36)
        && hyphenated(uuid)
    {
        return Some(pod);
    }
    tail(32).filter(|(_, uuid)| hex(uuid)).map(|(pod, _)| pod)
}

/// Who drained a registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainSource {
    /// The admin API: a pod drain, or v1's per-worker drain.
    Admin,
    /// The worker itself, going away.
    Worker,
    /// The outcome tripwire.
    Scheduler,
}

impl DrainSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Worker => "worker",
            Self::Scheduler => "scheduler",
        }
    }

    /// A source a newer image wrote reads as `admin`: the drain is kept.
    fn parse(source: &str) -> Self {
        match source {
            "worker" => Self::Worker,
            "scheduler" => Self::Scheduler,
            _ => Self::Admin,
        }
    }
}

/// A drain and when it took effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Drain {
    pub since_ms: u64,
    pub source: DrainSource,
}

/// One pod's facts as the journal's records leave them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayedPod {
    pub drain: Option<Drain>,
    pub last_busy_ms: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DrainBody {
    since_ms: u64,
    source: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct BusyBody {
    last_busy_ms: u64,
}

/// A pod's `drain` fact; `None` deletes it.
fn drain_line(pod: &str, drain: Option<Drain>) -> String {
    match drain {
        Some(drain) => fact_line(
            "drain",
            pod,
            &DrainBody {
                since_ms: drain.since_ms,
                source: drain.source.as_str().to_string(),
            },
        ),
        None => fact_line("drain", pod, &()),
    }
}

/// A pod's `busy` fact; `None` deletes it.
fn busy_line(pod: &str, last_busy_ms: Option<u64>) -> String {
    match last_busy_ms {
        Some(last_busy_ms) => fact_line("busy", pod, &BusyBody { last_busy_ms }),
        None => fact_line("busy", pod, &()),
    }
}

/// The pods the replayed `drain` and `busy` facts describe. A body that
/// does not read is counted and left out.
#[must_use]
pub fn replayed_pods(
    drains: impl IntoIterator<Item = (String, String)>,
    busy: impl IntoIterator<Item = (String, String)>,
) -> HashMap<String, ReplayedPod> {
    let mut pods: HashMap<String, ReplayedPod> = HashMap::new();
    let not_read = |kind: &str, pod: &str| {
        record_undecodable_journal_record();
        error!(
            kind,
            pod, "A pod fact of the scheduler's journal does not read; skipped"
        );
    };
    for (pod, body) in drains {
        match serde_json::from_str::<DrainBody>(&body)
            .ok()
            .map(|body| (body.since_ms, DrainSource::parse(&body.source)))
        {
            Some((since_ms, source)) => {
                pods.entry(pod).or_default().drain = Some(Drain { since_ms, source });
            }
            None => not_read("drain", &pod),
        }
    }
    for (pod, body) in busy {
        match serde_json::from_str::<BusyBody>(&body) {
            Ok(busy) => pods.entry(pod).or_default().last_busy_ms = Some(busy.last_busy_ms),
            Err(_) => not_read("busy", &pod),
        }
    }
    pods
}

/// Milliseconds since the epoch.
#[must_use]
pub fn epoch_ms(at: SystemTime) -> u64 {
    u64::try_from(
        at.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

#[derive(Debug)]
struct Pod {
    drain: Option<Drain>,
    last_busy_ms: Option<u64>,
    busy_recorded_ms: Option<u64>,
    registrations: u32,
    /// In memory only: the takeover, or the last add or removal of a
    /// registration. An hour after it, a pod with none is forgotten.
    last_registered_at: SystemTime,
}

impl Pod {
    const fn new(now: SystemTime) -> Self {
        Self {
            drain: None,
            last_busy_ms: None,
            busy_recorded_ms: None,
            registrations: 0,
            last_registered_at: now,
        }
    }
}

#[derive(Debug, Default)]
struct State {
    pods: HashMap<String, Pod>,
    journal: Option<Arc<dyn JournalSink>>,
    /// When the last replay that may have lost state ended.
    partial_replay_at: Option<SystemTime>,
}

impl State {
    /// Forgets the pods an hour without a registration, deleting their
    /// facts from the journal too.
    fn expire(&mut self, now: SystemTime) {
        let expired: Vec<String> = self
            .pods
            .iter()
            .filter(|(_, pod)| {
                pod.registrations == 0
                    && now
                        .duration_since(pod.last_registered_at)
                        .is_ok_and(|idle| idle >= EXPIRE_AFTER)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in expired {
            let Some(pod) = self.pods.remove(&name) else {
                continue;
            };
            if pod.drain.is_some() {
                self.push(drain_line(&name, None));
            }
            if pod.last_busy_ms.is_some() {
                self.push(busy_line(&name, None));
            }
        }
    }

    fn push(&self, line: String) -> Option<u64> {
        let journal = self.journal.as_ref()?;
        let ticket = journal.push(vec![line]);
        // Inside a worker's update, its answer waits for this record too.
        defer(journal, ticket);
        Some(ticket)
    }

    fn note_busy(&mut self, pod: &str, now: SystemTime) {
        let ms = epoch_ms(now);
        let Some(entry) = self.pods.get_mut(pod) else {
            return;
        };
        entry.last_busy_ms = entry.last_busy_ms.max(Some(ms));
        let due = entry.busy_recorded_ms.is_none_or(|at| {
            ms >= at.saturating_add(u64::try_from(BUSY_RECORD_EVERY.as_millis()).unwrap_or(0))
        });
        if due && self.journal.is_some() {
            entry.busy_recorded_ms = Some(ms);
            let line = busy_line(pod, entry.last_busy_ms);
            self.push(line);
        }
    }
}

/// The scheduler's clock, as the pod facts read it.
pub type PodClock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// The pod facts of one scheduler. Its lock is a leaf: taken alone or
/// under the scheduler's, never across an await.
#[derive(Default)]
pub struct PodFacts(Mutex<State>, OnceLock<PodClock>);

impl core::fmt::Debug for PodFacts {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("PodFacts")
            .field(&self.0)
            .finish_non_exhaustive()
    }
}

/// What a view reads of a pod.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PodView {
    pub drain: Option<Drain>,
    pub last_busy_ms: Option<u64>,
}

impl PodFacts {
    /// Replaces the facts with a replay's, each pod counted as registered
    /// at `now` so that none expires before its workers can reconnect.
    /// Records go to `journal` from here on.
    pub fn load(
        &self,
        replayed: HashMap<String, ReplayedPod>,
        partial: bool,
        journal: Arc<dyn JournalSink>,
        now: SystemTime,
    ) {
        let mut state = self.0.lock();
        state.pods = replayed
            .into_iter()
            .map(|(name, replayed)| {
                let mut pod = Pod::new(now);
                pod.drain = replayed.drain;
                pod.last_busy_ms = replayed.last_busy_ms;
                (name, pod)
            })
            .collect();
        state.journal = Some(journal);
        if partial {
            state.partial_replay_at = Some(now);
        }
    }

    /// A registration of `worker_id` connected at `now`: its pod's drain.
    pub fn registered(&self, worker_id: &str, now: SystemTime) -> Option<Drain> {
        let pod = pod_of(worker_id)?;
        let mut state = self.0.lock();
        let entry = state
            .pods
            .entry(pod.to_string())
            .or_insert_with(|| Pod::new(now));
        entry.registrations += 1;
        entry.last_registered_at = now;
        entry.drain
    }

    /// A registration of `worker_id` left at `now`, holding actions when
    /// `busy`.
    pub fn unregistered(&self, worker_id: &str, now: SystemTime, busy: bool) {
        let Some(pod) = pod_of(worker_id) else {
            return;
        };
        let mut state = self.0.lock();
        if let Some(entry) = state.pods.get_mut(pod) {
            entry.registrations = entry.registrations.saturating_sub(1);
            entry.last_registered_at = now;
        }
        if busy {
            state.note_busy(pod, now);
        }
    }

    /// Reads the time with the scheduler's clock from here on.
    pub fn set_clock(&self, clock: PodClock) {
        drop(self.1.set(clock));
    }

    /// The scheduler's clock, or the system's before one is set.
    #[must_use]
    pub fn now(&self) -> SystemTime {
        self.1.get().map_or_else(SystemTime::now, |clock| clock())
    }

    /// A registration of `worker_id` ran its last action until `now`.
    pub fn went_idle(&self, worker_id: &str, now: SystemTime) {
        if let Some(pod) = pod_of(worker_id) {
            self.0.lock().note_busy(pod, now);
        }
    }

    /// Drains `pod`, or lifts its drain; a pod already draining keeps its
    /// first drain. Answers the pod's drain and the ticket of the record
    /// written for it, to wait on; no ticket without a journal or when
    /// there was nothing to lift.
    pub fn set_drain(
        &self,
        pod: &str,
        draining: bool,
        now: SystemTime,
    ) -> (Option<Drain>, Option<u64>) {
        let mut state = self.0.lock();
        if !draining && !state.pods.contains_key(pod) {
            return (None, None);
        }
        let entry = state
            .pods
            .entry(pod.to_string())
            .or_insert_with(|| Pod::new(now));
        if !draining {
            entry.drain = None;
        } else if entry.drain.is_none() {
            entry.drain = Some(Drain {
                since_ms: epoch_ms(now),
                source: DrainSource::Admin,
            });
        }
        let drain = entry.drain;
        // Written again when unchanged: the record that changed it may have
        // been dropped, and only a record of this post can be waited for.
        let ticket = state.push(drain_line(pod, drain));
        (drain, ticket)
    }

    /// The pod's drain, if it has one.
    pub fn drain_of(&self, pod: &str) -> Option<Drain> {
        self.0.lock().pods.get(pod).and_then(|pod| pod.drain)
    }

    /// The facts of every pod, after forgetting those an hour without a
    /// registration.
    pub fn view(&self, now: SystemTime) -> HashMap<String, PodView> {
        let mut state = self.0.lock();
        state.expire(now);
        state
            .pods
            .iter()
            .map(|(name, pod)| {
                (
                    name.clone(),
                    PodView {
                        drain: pod.drain,
                        last_busy_ms: pod.last_busy_ms,
                    },
                )
            })
            .collect()
    }

    /// The records a snapshot carries: what memory holds, after forgetting
    /// the pods an hour without a registration.
    pub fn snapshot_lines(&self, now: SystemTime) -> Vec<String> {
        let mut state = self.0.lock();
        state.expire(now);
        let mut lines = Vec::new();
        for (name, pod) in &state.pods {
            if let Some(drain) = pod.drain {
                lines.push(drain_line(name, Some(drain)));
            }
            if let Some(ms) = pod.last_busy_ms {
                lines.push(busy_line(name, Some(ms)));
            }
        }
        lines
    }

    /// The journal the records go to, once a replay set it.
    pub fn journal(&self) -> Option<Arc<dyn JournalSink>> {
        self.0.lock().journal.clone()
    }

    /// When the last replay that may have lost state ended.
    pub fn partial_replay_at(&self) -> Option<SystemTime> {
        self.0.lock().partial_replay_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "0f8c2d3e-4a5b-4c6d-8e9f-0a1b2c3d4e5f";
    const BARE: &str = "0f8c2d3e4a5b4c6d8e9f0a1b2c3d4e5f";

    #[test]
    fn the_pod_is_the_id_without_its_uuid() {
        // The chart's shape: `${HOSTNAME}` and a hyphenated UUID, no separator.
        let pod = "nativelink-workers-cpu-5d8f9c7b6-x2k4p";
        assert_eq!(pod_of(&format!("{pod}{UUID}")), Some(pod));
        assert_eq!(pod_of(&format!("{pod}{BARE}")), Some(pod));
        assert_eq!(pod_of(&format!("workers-12{UUID}")), Some("workers-12"));
        assert_eq!(pod_of(&format!("workers-1{UUID}")), Some("workers-1"));
        // A separator is part of the pod name, as the provisioner reads it.
        assert_eq!(pod_of(&format!("workers-12-{UUID}")), Some("workers-12-"));
        assert_eq!(pod_of(UUID), None);
        assert_eq!(pod_of("worker-without-uuid"), None);
        assert_eq!(pod_of(&format!("w{}", &UUID[..35])), None);
    }

    /// Keeps what is pushed, each record answered at once.
    #[derive(Debug, Default)]
    struct Lines(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl JournalSink for Lines {
        fn push(&self, lines: Vec<String>) -> u64 {
            let mut kept = self.0.lock();
            kept.extend(lines);
            kept.len() as u64
        }

        async fn durable(&self, _ticket: u64) -> Result<(), nativelink_error::Error> {
            Ok(())
        }

        async fn read(&self) -> Result<crate::journal::Replayed, nativelink_error::Error> {
            Ok(crate::journal::Replayed::default())
        }

        fn begin(&self, _source: Arc<dyn crate::journal::SnapshotSource>) {}
    }

    #[test]
    fn busy_records_are_coalesced_per_pod_and_memory_keeps_the_latest() {
        let facts = PodFacts::default();
        let lines = Arc::new(Lines::default());
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000);
        facts.load(HashMap::new(), false, lines.clone(), t0);
        let worker = format!("pod-a{UUID}");
        facts.registered(&worker, t0);
        facts.went_idle(&worker, t0);
        facts.went_idle(&worker, t0 + Duration::from_secs(2));
        facts.unregistered(&worker, t0 + Duration::from_secs(3), true);
        facts.went_idle(&worker, t0 + BUSY_RECORD_EVERY);
        assert_eq!(
            *lines.0.lock(),
            vec![
                r#"fact busy pod-a {"last_busy_ms":1000000}"#.to_string(),
                r#"fact busy pod-a {"last_busy_ms":1005000}"#.to_string(),
            ]
        );
        assert_eq!(
            facts.view(t0 + BUSY_RECORD_EVERY)["pod-a"].last_busy_ms,
            Some(1_005_000)
        );
    }

    #[test]
    fn a_repeated_drain_keeps_its_first_time() {
        let facts = PodFacts::default();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000);
        let (first, _) = facts.set_drain("pod-a", true, t0);
        let (again, _) = facts.set_drain("pod-a", true, t0 + Duration::from_secs(5));
        assert_eq!(first, again);
        assert_eq!(first.map(|drain| drain.since_ms), Some(1_000_000));
        assert_eq!(facts.set_drain("pod-b", false, t0), (None, None));
    }

    #[test]
    fn a_pod_without_registrations_expires_an_hour_after_its_last() {
        let facts = PodFacts::default();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000);
        let worker = format!("pod-a{UUID}");
        facts.set_drain("pod-a", true, t0);
        assert!(facts.registered(&worker, t0).is_some());
        let later = t0 + EXPIRE_AFTER * 2;
        assert!(facts.view(later).contains_key("pod-a"), "registered");
        facts.unregistered(&worker, later, false);
        assert!(facts.view(later + EXPIRE_AFTER / 2).contains_key("pod-a"));
        assert!(facts.snapshot_lines(later + EXPIRE_AFTER).is_empty());
    }
}
