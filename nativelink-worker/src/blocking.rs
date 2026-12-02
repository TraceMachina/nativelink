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

//! Where the worker's blocking work runs: never on a thread that polls its
//! tasks.
//!
//! The scheduler keeps a worker for as long as it hears from it, and what it
//! hears is sent by tasks. A `/proc` read, a cgroup read, a `statvfs`, a
//! `realpath` walk or a `fork` on a thread those tasks share delays all of
//! them, so each goes through [`off_runtime`].
//!
//! The functions that make such calls say so by calling [`enter`]. That costs
//! one thread-local read and does nothing unless the thread was marked with
//! [`mark_async_thread`], which only a test does: it marks the one thread
//! its runtime polls on and then asserts, with [`calls_on_this_thread`], that
//! none of them ran there.

use core::cell::Cell;

use nativelink_error::{Code, Error, make_err};
use nativelink_util::spawn_blocking;

thread_local! {
    static ASYNC_THREAD: Cell<bool> = const { Cell::new(false) };
    static CALLS: Cell<u64> = const { Cell::new(0) };
}

/// Runs `work` on the blocking pool and returns what it returned. `what`
/// names the work in its span. The error is the pool refusing or losing the
/// task, which happens only while the runtime shuts down.
pub async fn off_runtime<T, F>(what: &'static str, work: F) -> Result<T, Error>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    spawn_blocking!("worker_blocking", work, what)
        .await
        .map_err(|err| {
            make_err!(
                Code::Internal,
                "Blocking work `{what}` did not finish: {err}"
            )
        })
}

/// Says that the caller is about to make a blocking system call. Counted
/// when the thread was marked by [`mark_async_thread`].
pub fn enter() {
    if ASYNC_THREAD.get() {
        CALLS.set(CALLS.get() + 1);
    }
}

/// Marks the calling thread as one that polls async tasks, so a blocking
/// call made on it from now on is counted.
pub fn mark_async_thread() {
    ASYNC_THREAD.set(true);
}

/// How many blocking calls were made on the calling thread since it was
/// marked.
pub fn calls_on_this_thread() -> u64 {
    CALLS.get()
}
