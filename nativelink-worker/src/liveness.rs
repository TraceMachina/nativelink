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

//! The runtime that carries what tells the scheduler a worker is alive.
//!
//! A scheduler evicts a worker it has not heard from within its worker
//! timeout and requeues everything the worker holds. The keepalive is a task,
//! so it is sent as late as the runtime it runs on is busy, and the runtime
//! that runs actions gets busy: a starved worker looked dead and lost its
//! work while it was healthy. The keepalive, the connection that carries it
//! and the free memory reading it reports therefore run on a runtime of their
//! own, with one thread that does nothing else.
//!
//! What stays on the main runtime is the worker's work: the run loop that
//! reads the scheduler's stream, and the actions. A main runtime that is
//! busy for a while no longer costs the worker its registration. One that
//! is stuck is: each keepalive leaves a task on the main runtime that moves
//! a counter, and the keepalive stops once the counter has not moved for
//! [`MAIN_RUNTIME_STALL_BOUND`], so the scheduler evicts the worker and
//! requeues what it holds, which nothing on a stuck runtime would finish.

use core::future::Future;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::sync::Arc;

use futures::{Stream, StreamExt};
use nativelink_error::{Code, Error, make_err};
use nativelink_util::task::JoinHandleDropGuard;
use opentelemetry::context::{Context, FutureExt};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::{Instrument, info, warn};

use crate::capacity::FreeMemory;

/// How often a keepalive goes out: twice per endpoint timeout. The number
/// that matters is the scheduler's worker timeout, which a worker is not
/// told; when it is, this is the one place the period is derived.
pub fn keepalive_period(endpoint_timeout: Duration) -> Duration {
    endpoint_timeout / 2
}

/// How long the main runtime may go without running a task before the
/// keepalive stops speaking for the worker. Six of the scheduler's default
/// worker timeouts (10 s): before the keepalive had a runtime of its own a
/// runtime this late cost the worker its registration after one, and the
/// separation exists so that a runtime that is only busy keeps it; no
/// blocking call left on that runtime takes a minute. A runtime a minute
/// behind is taken as stuck, and a stuck worker is better evicted, its
/// actions requeued, than kept registered while it reads no dispatch.
pub const MAIN_RUNTIME_STALL_BOUND: Duration = Duration::from_mins(1);

/// What the keepalive asks before each send: has the main runtime run a task
/// within the bound, on the keepalive's own clock? Each call leaves one small
/// task on the main runtime (never more than one waiting), which moves a
/// counter when it runs; a counter that stands still is a runtime that runs
/// nothing. The main runtime is not given a timer of its own to keep.
#[derive(Debug)]
pub struct StallWatch {
    /// `None` when there was no runtime to watch: never stuck.
    main: Option<Handle>,
    ran: Arc<AtomicU64>,
    probe_waiting: Arc<AtomicBool>,
    bound: Duration,
    last_count: u64,
    last_moved: Instant,
    stuck: bool,
}

impl StallWatch {
    pub fn new(main: Option<Handle>, bound: Duration, now: Instant) -> Self {
        Self {
            main,
            ran: Arc::default(),
            probe_waiting: Arc::default(),
            bound,
            last_count: 0,
            last_moved: now,
            stuck: false,
        }
    }

    /// Whether the main runtime has run none of the tasks this watch left on
    /// it for longer than the bound at `now`. Says so in the log once when
    /// that starts and once when it ends.
    pub fn stuck(&mut self, now: Instant) -> bool {
        let Some(main) = &self.main else {
            return false;
        };
        if !self.probe_waiting.swap(true, Ordering::Relaxed) {
            let (ran, waiting) = (self.ran.clone(), self.probe_waiting.clone());
            // Detached: dropping a handle does not cancel the task.
            drop(main.spawn(async move {
                ran.fetch_add(1, Ordering::Relaxed);
                waiting.store(false, Ordering::Relaxed);
            }));
        }
        let count = self.ran.load(Ordering::Relaxed);
        if count != self.last_count {
            self.last_count = count;
            self.last_moved = now;
            if self.stuck {
                info!("The worker's runtime runs tasks again; keepalives resume");
            }
            self.stuck = false;
            return false;
        }
        let still = now.saturating_duration_since(self.last_moved);
        if still > self.bound && !self.stuck {
            warn!(
                still_s = still.as_secs(),
                "The worker's runtime has run no task for longer than its stall bound; keepalives stop so the scheduler evicts this worker and requeues its actions"
            );
            self.stuck = true;
        }
        self.stuck
    }
}

/// The worker's free memory in KiB, as `capacity::free_memory_kb` reads it.
pub type FreeMemoryFn = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// How often the free memory figure is read. The keepalive that reports it
/// goes out no more often than this by default.
const FREE_MEMORY_REFRESH: Duration = Duration::from_secs(1);

/// Keeps `free` at what `read` reports, every [`FREE_MEMORY_REFRESH`] on
/// `liveness`, whose own blocking pool does the reading, so a main pool busy
/// with file work cannot age the figure a keepalive carries. Neither
/// admission nor the keepalive reads a file; the first figure is read when
/// the worker is built. Ends when the guard drops.
pub fn spawn_free_memory_refresh(
    liveness: &LivenessRuntime,
    free: Arc<FreeMemory>,
    read: FreeMemoryFn,
) -> JoinHandleDropGuard<()> {
    liveness.spawn("free_memory", async move {
        loop {
            tokio::time::sleep(FREE_MEMORY_REFRESH).await;
            let read = read.clone();
            let figure = crate::blocking::off_runtime("free_memory", move || read())
                .await
                .ok()
                .flatten();
            free.set(figure);
        }
    })
}

/// A runtime for the keepalive and the scheduler connection. Cheap to clone;
/// a dedicated one ends with its last clone.
#[derive(Debug, Clone)]
pub struct LivenessRuntime {
    handle: Handle,
    /// Dropped with the last clone, which ends the thread driving a
    /// dedicated runtime. `None` for a runtime someone else drives.
    _stop: Option<Arc<oneshot::Sender<()>>>,
    /// The runtime the caller was on when this one was made, the one that
    /// runs the actions; see [`Self::stall_watch`].
    main: Option<Handle>,
}

impl LivenessRuntime {
    /// A runtime of its own on a thread of its own, which is what a worker
    /// process uses.
    pub fn dedicated() -> Result<Self, Error> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the keepalive's own runtime, the point of this module"
        )]
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| make_err!(Code::Internal, "Could not build the keepalive runtime: {e}"))?;
        Self::on_its_own_thread(runtime)
    }

    /// Drives `runtime` on a new thread until the last clone of the result
    /// is dropped. For a caller that builds the runtime itself, as a test
    /// with a paused clock does.
    pub fn on_its_own_thread(runtime: Runtime) -> Result<Self, Error> {
        let handle = runtime.handle().clone();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        #[expect(
            clippy::disallowed_methods,
            reason = "the keepalive's own thread, the point of this module"
        )]
        std::thread::Builder::new()
            .name("worker-keepalive".to_string())
            .spawn(move || {
                let _ = crate::qos::set_user_initiated();
                #[expect(
                    clippy::disallowed_methods,
                    reason = "this thread exists to drive the keepalive runtime"
                )]
                runtime.block_on(async move {
                    // An error is the sender dropped: time to stop.
                    let _stopped = stop_rx.await;
                });
                // A cgroup read still in flight must not hold the exit.
                runtime.shutdown_background();
            })
            .map_err(|e| make_err!(Code::Internal, "Could not start the keepalive thread: {e}"))?;
        Ok(Self {
            handle,
            _stop: Some(Arc::new(stop_tx)),
            main: Handle::try_current().ok(),
        })
    }

    /// The runtime the caller is on: no separation. What a worker built
    /// without a runtime of its own gets, which keeps a test on one clock.
    pub fn current() -> Self {
        Self {
            handle: Handle::current(),
            _stop: None,
            main: Handle::try_current().ok(),
        }
    }

    /// A watch over the main runtime, for a task on this runtime, whose
    /// clock it reads.
    pub fn stall_watch(&self) -> StallWatch {
        StallWatch::new(self.main.clone(), MAIN_RUNTIME_STALL_BOUND, Instant::now())
    }

    /// Starts `task` on this runtime. The task is aborted when the guard
    /// is dropped.
    pub fn spawn<F>(&self, name: &'static str, task: F) -> JoinHandleDropGuard<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let span = tracing::error_span!("liveness", task = name);
        // The caller's telemetry context goes with the task, as with `spawn!`.
        let task = task.instrument(span).with_context(Context::current());
        JoinHandleDropGuard::new(self.handle.spawn(task))
    }

    /// Runs `work` on this runtime and returns its result, so that whatever
    /// it spawns (a connection's tasks) lives here too.
    pub async fn run<T, F>(&self, name: &'static str, work: F) -> Result<T, Error>
    where
        F: Future<Output = Result<T, Error>> + Send + 'static,
        T: Send + 'static,
    {
        self.spawn(name, work)
            .await
            .map_err(|e| make_err!(Code::Internal, "`{name}` did not finish: {e}"))?
    }
}

/// The stream's next message, or an error once `silence` has passed since
/// `heard_at` without one. A message already waiting wins over a silence
/// that ran out while the worker was not looking (its runtime was held).
pub(crate) async fn next_unless_silent<S: Stream + Unpin>(
    stream: &mut S,
    heard_at: Instant,
    silence: Option<Duration>,
) -> Result<Option<S::Item>, Error> {
    let Some((silence, at)) =
        silence.and_then(|silence| Some((silence, heard_at.checked_add(silence)?)))
    else {
        return Ok(stream.next().await);
    };
    // The timeout polls the stream before its deadline.
    tokio::time::timeout_at(at, stream.next())
        .await
        .map_err(|_| {
            make_err!(
                Code::Unavailable,
                "Heard nothing from the scheduler for {} s; taking the connection for lost",
                silence.as_secs()
            )
        })
}

#[cfg(test)]
mod tests {
    use nativelink_macro::nativelink_test;
    use opentelemetry::Context;
    use pretty_assertions::assert_eq;

    use super::*;

    /// A message already waiting is the answer even when the silence ran
    /// out meanwhile, however often the race is run.
    #[nativelink_test(start_paused = true)]
    async fn a_waiting_message_wins_over_an_expired_silence() -> Result<(), Error> {
        for _ in 0..20 {
            let heard_at = Instant::now();
            tokio::time::advance(Duration::from_secs(31)).await;
            let mut waiting = futures::stream::iter([1]);
            let next =
                next_unless_silent(&mut waiting, heard_at, Some(Duration::from_secs(30))).await?;
            assert_eq!(next, Some(1));
        }
        let mut silent = futures::stream::pending::<u8>();
        let heard_at = Instant::now();
        assert!(
            next_unless_silent(&mut silent, heard_at, Some(Duration::from_secs(30)))
                .await
                .is_err()
        );
        Ok(())
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Marker(u32);

    /// The watch calls the main runtime stuck only once the task it left
    /// there has not run for longer than the bound, and not stuck again as
    /// soon as it has.
    #[nativelink_test]
    async fn the_stall_watch_waits_out_the_bound() -> Result<(), Error> {
        let start = Instant::now();
        let mut watch = StallWatch::new(Some(Handle::current()), Duration::from_mins(1), start);
        // Nothing yields to the waiting task between these.
        assert!(!watch.stuck(start + Duration::from_mins(1)));
        assert!(watch.stuck(start + Duration::from_secs(61)));
        assert!(watch.stuck(start + Duration::from_secs(90)));
        tokio::task::yield_now().await;
        assert!(!watch.stuck(start + Duration::from_secs(91)));
        assert!(!watch.stuck(start + Duration::from_secs(150)));
        assert!(watch.stuck(start + Duration::from_secs(152)));
        // With no runtime to watch, never.
        let mut unwatched = StallWatch::new(None, Duration::from_mins(1), start);
        assert!(!unwatched.stuck(start + Duration::from_hours(1)));
        Ok(())
    }

    /// A task on the keepalive's runtime carries the context of the code
    /// that started it, so its spans join the caller's trace.
    #[nativelink_test]
    async fn a_task_keeps_the_callers_telemetry_context() -> Result<(), Error> {
        let liveness = LivenessRuntime::dedicated()?;
        let probe = {
            let _attached = Context::current_with_value(Marker(7)).attach();
            liveness.spawn("context_probe", async {
                Context::current().get::<Marker>().map(|marker| marker.0)
            })
        };
        let seen = probe
            .await
            .map_err(|e| make_err!(Code::Internal, "The probe did not finish: {e}"))?;
        assert_eq!(seen, Some(7));
        Ok(())
    }
}
