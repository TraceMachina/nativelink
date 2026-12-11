// Copyright 2026 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Business Source License, Version 1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may request a copy of the License by emailing contact@nativelink.com.
//
// Use of this module requires an enterprise license agreement, which can be
// attained by emailing contact@nativelink.com or signing up for Nativelink
// Cloud at app.nativelink.com.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Worker affinity for actions with large inputs.
//!
//! Developed in conjunction with one of Trace Machina's customers, whose
//! critical path was dominated by actions that download many gigabytes of
//! inputs. A worker
//! that ran such an action keeps most of those inputs in its local store, so
//! the next run of the same kind of action there skips most of the download.
//!
//! The `historical_resource` layer already learns, per key, what each kind
//! of action uses from the usage the workers report. This module learns
//! where each key ran and how much it fetched, and the matcher reads it:
//!
//! - A key is an action's target and mnemonic, or, when the client names
//!   no target, its command: never a mnemonic alone, which would send a
//!   whole class of actions to the same few workers.
//! - What a key costs on a cold worker is measured from its attempts on
//!   workers that had not run it: the bytes they fetched (bytes already in
//!   the local store do not count) and how long the fetch took, each new
//!   measurement weighing half, so one slow outlier fades. Attempts where
//!   the inputs already were do not lower it: that is the affinity working.
//! - Only a key whose cold fetch is at least `min_input_bytes` gets
//!   affinity. Everything else is matched as before.
//! - Such an action is offered first to at most `candidates` workers that
//!   could take it: not draining or paused, large enough, and not a worker
//!   it failed on nor on such a worker's node. The ones that ran it most
//!   recently lead; workers its key ranks highest by rendezvous hashing fill
//!   the set, so cold runs converge on the same few workers and warm them.
//! - When none of those is free and some other worker is, the action waits
//!   only if one of them holds its inputs, and only until a deadline:
//!   `max_wait_s` after it was queued, capped by the key's cold fetch time.
//!   After the deadline any worker that can run it takes it. The wait never
//!   outlasts the download it is meant to save, and an action is never kept
//!   from a free worker indefinitely, nor from a worker held for it.

use core::hash::BuildHasher;
use core::num::NonZeroUsize;
use core::time::Duration;
use std::collections::HashSet;
use std::hash::{BuildHasherDefault, DefaultHasher};
use std::time::SystemTime;

use lru::LruCache;
use nativelink_config::schedulers::WorkerAffinitySpec;
use nativelink_error::{Error, make_input_err};
use nativelink_util::action_messages::WorkerId;
use parking_lot::Mutex;

use crate::resource_sketch::SketchKey;
use crate::worker::ActionInfoWithProps;

/// The most candidates a configuration may ask for.
pub const MAX_CANDIDATES: usize = 16;

/// The key affinity is learned and looked up under: the resource hints'
/// key when the client names a target, else the command. Never a mnemonic
/// alone: one large `CppCompile` would otherwise send every compile to the
/// same few workers.
#[must_use]
pub fn key_for(action_info: &ActionInfoWithProps) -> SketchKey {
    let metadata = action_info.origin_metadata.bazel_metadata.as_ref();
    let target = metadata
        .map(|m| m.target_id.as_str())
        .filter(|target| !target.is_empty());
    SketchKey::for_attempt(
        target,
        target.and_then(|_| metadata.map(|m| m.action_mnemonic.as_str())),
        &action_info.inner.command_digest.to_string(),
    )
}

/// A new measurement weighs half: one outlier halves with every one after.
const fn blend(old: u64, new: u64) -> u64 {
    old / 2 + new / 2 + (old & new & 1)
}

/// What is remembered about one key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Record {
    /// The workers that ran the key most recently, most recent first, at
    /// most `candidates` of them.
    workers: Vec<WorkerId>,
    /// The input bytes an attempt fetched on a worker that had not run
    /// the key, blended over such attempts.
    cold_input_bytes: u64,
    /// How long that fetch took, blended the same way.
    cold_fetch_ms: u64,
    /// Seconds since the Unix epoch of the last attempt.
    last_seen_s: u64,
}

/// How one queued action is to be placed: where it is preferred, and how
/// long it may wait for one of those workers while another is free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffinityPlan {
    key: SketchKey,
    /// The workers that ran the key, most recent first.
    warm: Vec<WorkerId>,
    candidates: usize,
    max_wait: Duration,
}

impl AffinityPlan {
    /// The workers the action is preferred on, best first: the warm workers
    /// that are `eligible` (statically able to run it) and not in `avoid`,
    /// then eligible workers by the key's rendezvous rank, to at most
    /// `candidates` in all.
    #[must_use]
    pub fn pool(&self, eligible: &HashSet<WorkerId>, avoid: &[WorkerId]) -> Vec<WorkerId> {
        let usable = |id: &WorkerId| eligible.contains(id) && !avoid.contains(id);
        let mut pool: Vec<WorkerId> = self
            .warm
            .iter()
            .filter(|id| usable(id))
            .take(self.candidates)
            .cloned()
            .collect();
        let missing = self.candidates - pool.len();
        if missing > 0 {
            let mut ranked: Vec<(u64, &WorkerId)> = eligible
                .iter()
                .filter(|id| usable(id) && !pool.contains(id))
                .map(|id| (rendezvous_weight(&self.key, id), id))
                .collect();
            // Highest weight first; the id breaks a tie so the order never
            // depends on the set's iteration order.
            ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.0.cmp(&b.1.0)));
            pool.extend(ranked.into_iter().take(missing).map(|(_, id)| id.clone()));
        }
        pool
    }

    /// The key the plan is for.
    #[must_use]
    pub const fn key(&self) -> &SketchKey {
        &self.key
    }

    /// Whether `worker` ran the key before, so has its inputs.
    #[must_use]
    pub fn is_warm(&self, worker: &WorkerId) -> bool {
        self.warm.contains(worker)
    }

    /// Until when an action last queued at `queued_since` may wait for a
    /// preferred worker while another is free. `None` when it may not wait.
    #[must_use]
    pub fn wait_until(&self, queued_since: SystemTime) -> Option<SystemTime> {
        if self.max_wait.is_zero() {
            return None;
        }
        queued_since.checked_add(self.max_wait)
    }
}

/// The weight of `worker` for `key` in rendezvous (highest random weight)
/// hashing: each key ranks every worker, the ranking of the workers that
/// remain is unchanged when one leaves, and different keys spread over
/// different workers.
fn rendezvous_weight(key: &SketchKey, worker: &WorkerId) -> u64 {
    BuildHasherDefault::<DefaultHasher>::default().hash_one((key, &worker.0))
}

/// Where each key with large inputs ran, learned from the workers' usage
/// reports and read by the matcher.
pub struct WorkerAffinity {
    candidates: usize,
    min_input_bytes: u64,
    max_wait: Duration,
    window_s: u64,
    records: Mutex<LruCache<SketchKey, Record>>,
}

impl core::fmt::Debug for WorkerAffinity {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WorkerAffinity")
            .field("candidates", &self.candidates)
            .field("min_input_bytes", &self.min_input_bytes)
            .field("max_wait", &self.max_wait)
            .field("keys", &self.records.lock().len())
            .finish_non_exhaustive()
    }
}

impl WorkerAffinity {
    /// Rejects a configuration the matcher cannot honour.
    pub fn validate(spec: &WorkerAffinitySpec, learn_from_workers: bool) -> Result<(), Error> {
        if !learn_from_workers {
            return Err(make_input_err!(
                "historical_resource.worker_affinity requires learn_from_workers: where each action ran and what it fetched is learned from the usage workers report"
            ));
        }
        if spec.candidates == 0 || spec.candidates > MAX_CANDIDATES {
            return Err(make_input_err!(
                "historical_resource.worker_affinity.candidates must be between 1 and {MAX_CANDIDATES}, got {}",
                spec.candidates
            ));
        }
        if spec.max_keys == 0 {
            return Err(make_input_err!(
                "historical_resource.worker_affinity.max_keys must be above zero"
            ));
        }
        Ok(())
    }

    /// `window` is the resource window: a key not run for that long is
    /// forgotten, as the resource hints forget it.
    #[must_use]
    pub fn new(spec: &WorkerAffinitySpec, window: Duration) -> Self {
        Self {
            candidates: spec.candidates.clamp(1, MAX_CANDIDATES),
            min_input_bytes: spec.min_input_bytes,
            max_wait: Duration::from_secs(spec.max_wait_s),
            window_s: window.as_secs().max(1),
            records: Mutex::new(LruCache::new(
                NonZeroUsize::new(spec.max_keys).unwrap_or(NonZeroUsize::MIN),
            )),
        }
    }

    /// Records that `worker` ran an attempt of `key` and fetched
    /// `fetched_bytes` of its inputs from the CAS (not those its local store
    /// already held) in `input_fetch_ms`. Only a key with an attempt at or
    /// above `min_input_bytes` is remembered, so small actions cost no
    /// memory. A remembered key takes every attempt; only one on a worker
    /// that had not run the key measures what a cold worker pays. A worker
    /// that had, and whose cache served the inputs, reports few bytes, and
    /// it is exactly the worker the key should return to.
    pub fn observe(
        &self,
        key: &SketchKey,
        worker: &WorkerId,
        fetched_bytes: u64,
        input_fetch_ms: u64,
        now_s: u64,
    ) {
        let mut records = self.records.lock();
        let record = match records.get_mut(key) {
            Some(record) => {
                if now_s.saturating_sub(record.last_seen_s) > self.window_s {
                    *record = Record::default();
                }
                record
            }
            None if fetched_bytes >= self.min_input_bytes => {
                records.push(key.clone(), Record::default());
                records
                    .get_mut(key)
                    .expect("the record was inserted just now")
            }
            None => return,
        };
        if record.workers.is_empty() {
            record.cold_input_bytes = fetched_bytes;
            record.cold_fetch_ms = input_fetch_ms;
        } else if !record.workers.contains(worker) {
            record.cold_input_bytes = blend(record.cold_input_bytes, fetched_bytes);
            record.cold_fetch_ms = blend(record.cold_fetch_ms, input_fetch_ms);
        }
        record.last_seen_s = record.last_seen_s.max(now_s);
        record.workers.retain(|id| id != worker);
        record.workers.insert(0, worker.clone());
        record.workers.truncate(self.candidates);
    }

    /// How an action of `key` is to be placed, or `None` when the key gets
    /// no affinity: unknown, forgotten, or its inputs are small. A read does
    /// not refresh the key's place in the LRU; only a run does.
    #[must_use]
    pub fn plan(&self, key: &SketchKey, now_s: u64) -> Option<AffinityPlan> {
        let records = self.records.lock();
        let record = records.peek(key)?;
        if record.cold_input_bytes < self.min_input_bytes
            || record.workers.is_empty()
            || now_s.saturating_sub(record.last_seen_s) > self.window_s
        {
            return None;
        }
        let fetch = Duration::from_millis(record.cold_fetch_ms);
        Some(AffinityPlan {
            key: key.clone(),
            warm: record.workers.clone(),
            candidates: self.candidates,
            max_wait: if fetch.is_zero() {
                self.max_wait
            } else {
                self.max_wait.min(fetch)
            },
        })
    }

    /// Keys remembered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.lock().len()
    }

    /// Whether no key is remembered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.lock().is_empty()
    }
}
