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

//! What a worker holds across its connections to the scheduler: the
//! operations it runs, the results it produced that the scheduler has not
//! settled yet, and the tasks that run the actions. A connection only
//! carries messages; when one is lost, a scheduler that adopts the worker
//! finds all of this still here on the next.

use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures::Future;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::ExecuteResult;
use parking_lot::Mutex;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

#[derive(Debug, Default)]
struct Book {
    /// From the dispatch until the action produced its result (or was
    /// given up). Each holds one of the worker's slots.
    running: BTreeSet<String>,
    /// Of `running`, those whose processes have all ended while their
    /// outputs upload.
    uploading: BTreeSet<String>,
    /// Produced and not yet settled: sent and acknowledged, or sent to a
    /// scheduler that does not acknowledge.
    outbox: BTreeMap<String, ExecuteResult>,
    /// When each result in the outbox first went out, on any connection.
    first_sent: BTreeMap<String, Instant>,
}

#[derive(Debug)]
pub struct Held {
    book: Mutex<Book>,
    /// Marked on every change to the book, for whoever waits on one.
    changed: watch::Sender<()>,
    /// The actions' tasks; dropped with the worker, which ends them.
    actions: Mutex<JoinSet<()>>,
    /// A single-use worker took its action.
    spent: AtomicBool,
    /// The worker's runtime stopped running tasks: what it holds is not
    /// kept across the next lost connection.
    // Not cleared when the runtime recovers: that runtime handles the loss
    // only once it runs again, after the GoingAway that gave the work up.
    forfeited: AtomicBool,
    /// Action Cache saves still going; a completion waits for a slot.
    pub(crate) ac_saves: Arc<Semaphore>,
}

/// How many Action Cache saves a worker keeps going at once.
const AC_SAVES_IN_FLIGHT: usize = 64;

impl Default for Held {
    fn default() -> Self {
        Self {
            book: Mutex::default(),
            changed: watch::channel(()).0,
            actions: Mutex::default(),
            spent: AtomicBool::new(false),
            forfeited: AtomicBool::new(false),
            ac_saves: Arc::new(Semaphore::new(AC_SAVES_IN_FLIGHT)),
        }
    }
}

impl Held {
    /// Changes from now on; see [`watch::Receiver::changed`].
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    fn mark_changed(&self) {
        self.changed.send_replace(());
    }

    /// The operation was dispatched here and holds a slot from now on.
    pub fn dispatched(&self, operation_id: &str) {
        self.book.lock().running.insert(operation_id.to_string());
        self.mark_changed();
    }

    /// The operation's action is done: its slot is free and its result, if
    /// any, waits to be settled. Returns false, keeping nothing, for an
    /// operation no longer held (given up by [`Self::forget`]).
    pub fn finished(&self, operation_id: &str, result: Option<ExecuteResult>) -> bool {
        let held = {
            let mut book = self.book.lock();
            let held = book.running.remove(operation_id);
            book.uploading.remove(operation_id);
            if held && let Some(result) = result {
                book.outbox.insert(operation_id.to_string(), result);
            }
            held
        };
        self.mark_changed();
        held
    }

    /// The result of `operation_id` needs sending no more: the scheduler
    /// has it, or does not want it. Returns whether one was held.
    pub fn settled(&self, operation_id: &str) -> bool {
        let settled = {
            let mut book = self.book.lock();
            book.first_sent.remove(operation_id);
            book.outbox.remove(operation_id).is_some()
        };
        if settled {
            self.mark_changed();
        }
        settled
    }

    /// The results waiting to be settled.
    pub fn results(&self) -> Vec<ExecuteResult> {
        self.book.lock().outbox.values().cloned().collect()
    }

    /// `operation_id`'s result went out; the first time is kept.
    pub fn sent(&self, operation_id: &str) {
        let mut book = self.book.lock();
        if book.outbox.contains_key(operation_id) {
            book.first_sent
                .entry(operation_id.to_string())
                .or_insert_with(Instant::now);
        }
    }

    /// When `operation_id`'s held result first went out.
    pub fn first_sent(&self, operation_id: &str) -> Option<Instant> {
        self.book.lock().first_sent.get(operation_id).copied()
    }

    /// Every process of `operation_id` has ended and its outputs upload;
    /// nothing for an operation no longer running here.
    pub fn mark_uploading(&self, operation_id: &str) {
        let mut book = self.book.lock();
        if book.running.contains(operation_id) {
            book.uploading.insert(operation_id.to_string());
        }
    }

    /// The operations whose outputs upload after their processes ended.
    pub fn uploading(&self) -> Vec<String> {
        self.book.lock().uploading.iter().cloned().collect()
    }

    /// Whether `operation_id` was dispatched here and has not finished.
    pub fn is_running(&self, operation_id: &str) -> bool {
        self.book.lock().running.contains(operation_id)
    }

    /// Whether `operation_id`'s result still waits to be settled.
    pub fn holds_result(&self, operation_id: &str) -> bool {
        self.book.lock().outbox.contains_key(operation_id)
    }

    /// Slots taken: the actions running, or dispatched and about to.
    pub fn in_flight(&self) -> u64 {
        self.book.lock().running.len() as u64
    }

    pub fn holds_nothing(&self) -> bool {
        let book = self.book.lock();
        book.running.is_empty() && book.outbox.is_empty()
    }

    /// What the worker tells a scheduler it holds: what it runs, and what it
    /// finished and has not heard is settled. A finished operation left out
    /// would be requeued before its result arrived.
    pub fn report(&self) -> Vec<String> {
        let book = self.book.lock();
        book.running
            .iter()
            .chain(book.outbox.keys())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Forgets everything held, for a scheduler that has requeued it or
    /// will: a result that still comes is dropped. Returns how many actions
    /// and how many produced results were given up. The caller stops the
    /// actions' processes, then their tasks with [`Self::abort`].
    pub fn forget(&self) -> (usize, usize) {
        let given_up = {
            let mut book = self.book.lock();
            let given_up = (book.running.len(), book.outbox.len());
            book.running.clear();
            book.uploading.clear();
            book.outbox.clear();
            book.first_sent.clear();
            given_up
        };
        self.mark_changed();
        given_up
    }

    /// Ends the actions' tasks. Only once their processes are stopped: a
    /// task owns its action, and ending it first leaves the action's
    /// process group to a kill that no longer finds it.
    pub fn abort(&self) {
        self.actions.lock().abort_all();
    }

    /// Runs an action's task for as long as the worker lives, if
    /// `operation_id` is still held: one given up while its acknowledgement
    /// was on the way must not start. Returns whether it started.
    pub fn spawn_if_running(
        &self,
        operation_id: &str,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> bool {
        let book = self.book.lock();
        if !book.running.contains(operation_id) {
            drop(book);
            drop(task);
            return false;
        }
        let mut actions = self.actions.lock();
        while actions.try_join_next().is_some() {}
        actions.spawn(task);
        true
    }

    pub fn spend(&self) {
        self.spent.store(true, Ordering::Release);
    }

    pub fn spent(&self) -> bool {
        self.spent.load(Ordering::Acquire)
    }

    /// Nothing held is kept across the next lost connection.
    pub fn forfeit(&self) {
        self.forfeited.store(true, Ordering::Release);
    }

    /// Whether [`Self::forfeit`] was called since the last time this was.
    pub fn take_forfeit(&self) -> bool {
        self.forfeited.swap(false, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn result(operation_id: &str) -> ExecuteResult {
        ExecuteResult {
            operation_id: operation_id.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn a_result_is_held_until_settled_and_reported_meanwhile() {
        let held = Held::default();
        held.dispatched("a");
        held.dispatched("b");
        assert_eq!(held.in_flight(), 2);
        assert!(held.finished("a", Some(result("a"))));
        assert_eq!(held.in_flight(), 1);
        assert_eq!(held.report(), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(held.results(), vec![result("a")]);
        assert!(held.settled("a"));
        assert!(!held.settled("a"));
        assert_eq!(held.report(), vec!["b".to_string()]);
    }

    #[test]
    fn an_operation_uploads_from_its_processes_ending_until_it_finishes() {
        let held = Held::default();
        held.dispatched("a");
        held.dispatched("b");
        held.mark_uploading("a");
        held.mark_uploading("gone");
        assert_eq!(held.uploading(), vec!["a".to_string()]);
        assert!(held.finished("a", Some(result("a"))));
        assert!(held.uploading().is_empty());
        held.mark_uploading("b");
        held.forget();
        assert!(held.uploading().is_empty());
    }

    #[test]
    fn what_was_given_up_stays_given_up() {
        let held = Held::default();
        held.dispatched("running");
        held.dispatched("done");
        held.finished("done", Some(result("done")));
        assert_eq!(held.forget(), (1, 1));
        assert!(held.holds_nothing());
        // The stopped action ends later, with nothing left to keep it for.
        assert!(!held.finished("running", Some(result("running"))));
        assert!(held.holds_nothing());
    }

    #[test]
    fn a_forfeit_is_taken_once() {
        let held = Held::default();
        assert!(!held.take_forfeit());
        held.forfeit();
        assert!(held.take_forfeit());
        assert!(!held.take_forfeit());
    }
}
