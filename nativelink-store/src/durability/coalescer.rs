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

//! Pure async flush-barrier coalescer.
//!
//! Parameterized over the blocking flush callback so the coalescing state
//! machine (round handoff, accumulation window, error propagation, and
//! cancellation safety) is compiled and unit-tested on every OS, while the
//! macOS-specific `F_FULLFSYNC` FFI stays isolated in `sys/macos.rs`.

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::sync::Arc;

use nativelink_error::{Code, Error, make_err};
use nativelink_util::{background_spawn, spawn_blocking};

/// Default accumulation window when multiple writers share a round: trades ~3ms
/// of publish latency (roughly one device flush) for amortizing a burst into a
/// single barrier. A solo writer skips this window.
pub const DEFAULT_ACCUMULATION_WINDOW: Duration = Duration::from_millis(3);

/// Blocking callback invoked once per coalesced flush round.
pub type FlushFn = Arc<dyn Fn() -> Result<(), Error> + Send + Sync>;

/// Coalesces concurrent durability barrier requests into shared flush rounds.
pub struct FlushCoalescer {
    /// The round currently accepting waiters. Swapped out by the flusher right
    /// before it flushes, so writers arriving after the flush begins land in
    /// the next round.
    current_round: parking_lot::Mutex<Arc<FlushRound>>,
    /// Wakes the flusher task. Writers notify after subscribing to their round,
    /// so a wakeup can never be observed before its waiter.
    wake: Arc<tokio::sync::Notify>,
    /// Blocking flush operation invoked once per round.
    flush_fn: FlushFn,
    /// Optional accumulation window applied only when multiple waiters are in
    /// the current round.
    accumulation_window: Duration,
    /// Number of blocking flushes actually executed.
    full_flush_count: Arc<AtomicU64>,
}

impl fmt::Debug for FlushCoalescer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlushCoalescer")
            .field("accumulation_window", &self.accumulation_window)
            .field(
                "full_flush_count",
                &self.full_flush_count.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct FlushRound {
    /// Broadcasts the flush outcome to every writer in the round.
    result_tx: tokio::sync::watch::Sender<Option<Result<(), Error>>>,
}

impl FlushRound {
    fn new() -> Arc<Self> {
        let (result_tx, _) = tokio::sync::watch::channel(None);
        Arc::new(Self { result_tx })
    }
}

/// Guarantees a [`FlushRound`]'s waiters always receive a result: if the
/// flusher task is cancelled at an await point (runtime shutdown), waiters
/// must get an error rather than pend forever — their own `Arc<FlushRound>`
/// keeps the channel alive, so a dropped-sender wakeup can never happen.
struct SendOnDrop(Option<Arc<FlushRound>>);

impl SendOnDrop {
    fn finish(mut self, result: Result<(), Error>) {
        if let Some(round) = self.0.take() {
            // Ignore send errors: every waiter may have been cancelled.
            drop(round.result_tx.send(Some(result)));
        }
    }
}

impl Drop for SendOnDrop {
    fn drop(&mut self) {
        if let Some(round) = self.0.take() {
            drop(round.result_tx.send(Some(Err(make_err!(
                Code::Internal,
                "Flush coalescer round task cancelled before completing"
            )))));
        }
    }
}

impl Drop for FlushCoalescer {
    fn drop(&mut self) {
        // Wake the flusher so it observes the dead Weak and exits instead
        // of parking forever.
        self.wake.notify_one();
    }
}

impl FlushCoalescer {
    /// Spawns a coalescer on the current Tokio runtime using `flush_fn`.
    pub fn spawn(flush_fn: FlushFn, accumulation_window: Duration) -> Arc<Self> {
        let coalescer = Arc::new(Self {
            current_round: parking_lot::Mutex::new(FlushRound::new()),
            wake: Arc::new(tokio::sync::Notify::new()),
            flush_fn,
            accumulation_window,
            full_flush_count: Arc::new(AtomicU64::new(0)),
        });

        let weak = Arc::downgrade(&coalescer);
        let wake = coalescer.wake.clone();
        background_spawn!("filesystem_store_flush_coalescer", async move {
            loop {
                wake.notified().await;
                let Some(coalescer) = weak.upgrade() else {
                    return;
                };
                coalescer.flush_one_round().await;
                // Drop the strong ref before parking so the store can be
                // torn down while the flusher is idle.
            }
        });
        coalescer
    }

    /// Waits until a flush round that started after this call has completed.
    pub async fn commit(&self) -> Result<(), Error> {
        let round = self.current_round.lock().clone();
        let mut result_rx = round.result_tx.subscribe();
        // Notify strictly after subscribing: the flusher skips rounds with no
        // receivers, so this ordering makes lost wakeups impossible.
        self.wake.notify_one();
        let result_ref = result_rx
            .wait_for(Option::is_some)
            .await
            .map_err(|_| make_err!(Code::Internal, "Flush coalescer round dropped"))?;
        result_ref
            .clone()
            .unwrap_or_else(|| Err(make_err!(Code::Internal, "Flush round result missing")))
    }

    pub fn full_flush_count(&self) -> u64 {
        self.full_flush_count.load(Ordering::Relaxed)
    }

    async fn flush_one_round(&self) {
        let round = self.current_round.lock().clone();
        if round.result_tx.receiver_count() == 0 {
            // Spurious wakeup (e.g. a permit left over from a round that
            // a previous iteration already served).
            return;
        }
        let send_guard = SendOnDrop(Some(round.clone()));

        if !self.accumulation_window.is_zero() && round.result_tx.receiver_count() > 1 {
            tokio::time::sleep(self.accumulation_window).await;
        }
        // Close the round: writers arriving from here on cannot assume
        // this flush covers them, so they must get a fresh round.
        {
            let mut current = self.current_round.lock();
            if Arc::ptr_eq(&*current, &round) {
                *current = FlushRound::new();
            }
        }
        let flush_fn = self.flush_fn.clone();
        let full_flush_count = self.full_flush_count.clone();
        let flush_result = spawn_blocking!("filesystem_store_full_flush", move || {
            full_flush_count.fetch_add(1, Ordering::Relaxed);
            flush_fn()
        })
        .await
        .unwrap_or_else(|e| {
            Err(Error::from_std_err(Code::Internal, &e).append("Flush coalescer task failed"))
        });
        send_guard.finish(flush_result);
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicU64, Ordering};
    use core::time::Duration;
    use std::sync::Arc;

    use futures::future::try_join_all;
    use nativelink_error::{Code, Error, make_err};
    use nativelink_macro::nativelink_test;

    use super::FlushCoalescer;

    /// Verifies on every platform (not just macOS) that concurrent committers
    /// share a single blocking flush round.
    #[nativelink_test]
    async fn coalesces_concurrent_commits_into_fewer_flushes() -> Result<(), Error> {
        let calls = Arc::new(AtomicU64::new(0));
        let calls_clone = calls.clone();
        let coalescer = FlushCoalescer::spawn(
            Arc::new(move || {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(10));
                Ok(())
            }),
            Duration::from_millis(5),
        );

        let commits = (0..16).map(|_| coalescer.commit());
        try_join_all(commits).await?;

        let count = coalescer.full_flush_count();
        assert_eq!(count, calls.load(Ordering::SeqCst));
        assert!(
            count < 16,
            "expected concurrent commits to coalesce, got {count} flushes for 16 commits"
        );
        Ok(())
    }

    #[nativelink_test]
    async fn propagates_flush_errors_to_all_waiters() {
        let coalescer = FlushCoalescer::spawn(
            Arc::new(|| Err(make_err!(Code::Internal, "simulated device flush failure"))),
            Duration::from_millis(2),
        );

        let results = futures::future::join_all((0..4).map(|_| coalescer.commit())).await;
        for result in results {
            let err = result.expect_err("expected flush error to propagate");
            assert!(
                err.to_string().contains("simulated device flush failure"),
                "unexpected error: {err}"
            );
        }
    }
}
