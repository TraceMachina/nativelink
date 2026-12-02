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

//! One timer wheel keyed by deadline for everything the scheduler times out.
//! A key has one deadline; when it comes due its owner judges the key again
//! against the state and arms it for later if it is not due after all. The
//! full scans that used to find these are kept as backstops that count what
//! they find late.

use core::time::Duration;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use nativelink_util::action_messages::{OperationId, WorkerId};
use nativelink_util::metrics::record_liveness_backstop;
use parking_lot::Mutex;
use tokio::sync::Notify;

/// Most keys one pass of the wheel hands out; the next pass runs at once
/// while more are due.
pub const MAX_DUE_PER_PASS: usize = 1_000;

/// How late past its deadline a backstop scan must find something before it
/// counts it as the wheel's miss: a fire racing the scan is not one.
pub const BACKSTOP_SLACK: Duration = Duration::from_secs(2);

/// What a deadline is for. Each purpose is its own key, so arming one never
/// moves another's deadline.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Due {
    /// A connected worker's silence.
    Lease(WorkerId),
    /// A kill the worker has not answered.
    Kill(WorkerId, OperationId),
    /// The end of a worker's hold.
    HoldEnd(WorkerId),
    /// The operation's client lease.
    Client(OperationId),
    /// The executing action's timeout and ceiling.
    Ceiling(OperationId),
}

#[derive(Debug, Default)]
struct Wheel {
    by_deadline: BTreeMap<(SystemTime, u64), Due>,
    by_key: HashMap<Due, (SystemTime, u64)>,
    seq: u64,
}

/// The deadlines, on the scheduler's clock. The mutex is a leaf: held for
/// one change and never across an `.await`.
#[derive(Debug, Default)]
pub struct LivenessWheel {
    wheel: Mutex<Wheel>,
    nearer: Notify,
    backstops: AtomicU64,
}

impl LivenessWheel {
    /// Sets `key` to come due at `at`, replacing its earlier deadline.
    pub fn arm(&self, key: Due, at: SystemTime) {
        let nearer = {
            let mut wheel = self.wheel.lock();
            if let Some(slot) = wheel.by_key.remove(&key) {
                wheel.by_deadline.remove(&slot);
            }
            wheel.seq += 1;
            let slot = (at, wheel.seq);
            let nearer = wheel
                .by_deadline
                .first_key_value()
                .is_none_or(|(first, _)| slot < *first);
            wheel.by_deadline.insert(slot, key.clone());
            wheel.by_key.insert(key, slot);
            nearer
        };
        if nearer {
            self.nearer.notify_one();
        }
    }

    pub fn disarm(&self, key: &Due) {
        let mut wheel = self.wheel.lock();
        if let Some(slot) = wheel.by_key.remove(key) {
            wheel.by_deadline.remove(&slot);
        }
    }

    /// Takes up to `limit` keys due by `now`, earliest first.
    pub fn pop_due(&self, now: SystemTime, limit: usize) -> Vec<Due> {
        let mut wheel = self.wheel.lock();
        let mut due = Vec::new();
        while due.len() < limit {
            let Some(entry) = wheel.by_deadline.first_entry() else {
                break;
            };
            if entry.key().0 > now {
                break;
            }
            let key = entry.remove();
            wheel.by_key.remove(&key);
            due.push(key);
        }
        due
    }

    pub fn deadline(&self, key: &Due) -> Option<SystemTime> {
        self.wheel.lock().by_key.get(key).map(|(at, _)| *at)
    }

    pub fn next_deadline(&self) -> Option<SystemTime> {
        self.wheel
            .lock()
            .by_deadline
            .first_key_value()
            .map(|((at, _), _)| *at)
    }

    pub fn len(&self) -> usize {
        self.wheel.lock().by_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        *self.wheel.lock() = Wheel::default();
    }

    /// A backstop scan made a judgement this wheel should have made.
    pub fn note_backstop(&self, kind: &'static str) {
        self.backstops.fetch_add(1, Ordering::Relaxed);
        record_liveness_backstop(kind);
    }

    /// How many judgements the backstops made late, since start.
    pub fn backstops(&self) -> u64 {
        self.backstops.load(Ordering::Relaxed)
    }

    /// Resolves once a key is armed nearer than every other.
    pub async fn nearer_armed(&self) {
        self.nearer.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn worker(name: &str) -> WorkerId {
        WorkerId(name.to_string())
    }

    #[test]
    fn an_arm_replaces_only_its_own_key() {
        let wheel = LivenessWheel::default();
        wheel.arm(Due::Lease(worker("w")), at(10));
        wheel.arm(Due::Kill(worker("w"), OperationId::from("op")), at(60));
        // A kill armed later does not move the lease's nearer deadline.
        assert_eq!(wheel.deadline(&Due::Lease(worker("w"))), Some(at(10)));
        wheel.arm(Due::Lease(worker("w")), at(20));
        assert_eq!(wheel.len(), 2);
        assert_eq!(wheel.pop_due(at(15), 10), Vec::<Due>::new());
        assert_eq!(wheel.pop_due(at(20), 10), vec![Due::Lease(worker("w"))]);
    }

    #[test]
    fn due_keys_come_out_earliest_first_and_bounded() {
        let wheel = LivenessWheel::default();
        for i in 0..5u64 {
            wheel.arm(
                Due::Ceiling(OperationId::from(format!("op{i}").as_str())),
                at(10 - i),
            );
        }
        let first = wheel.pop_due(at(100), 3);
        assert_eq!(
            first,
            vec![
                Due::Ceiling(OperationId::from("op4")),
                Due::Ceiling(OperationId::from("op3")),
                Due::Ceiling(OperationId::from("op2")),
            ]
        );
        assert_eq!(wheel.pop_due(at(100), 3).len(), 2);
        assert!(wheel.is_empty());
    }

    #[test]
    fn a_disarmed_key_never_comes_due() {
        let wheel = LivenessWheel::default();
        wheel.arm(Due::Client(OperationId::from("op")), at(1));
        wheel.disarm(&Due::Client(OperationId::from("op")));
        assert!(wheel.pop_due(at(100), 10).is_empty());
        assert_eq!(wheel.next_deadline(), None);
    }
}
