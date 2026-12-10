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

//! Pure async flush-barrier coalescer, used by the macOS backend.
//!
//! Parameterized over the blocking flush callback so the coalescing state
//! machine (round handoff, accumulation window, error propagation, and
//! cancellation safety) is tested apart from the `F_FULLFSYNC` FFI in
//! `macos.rs`.

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::sync::Arc;

use nativelink_error::{Code, Error, make_err};
use nativelink_util::{background_spawn, spawn_blocking};

/// Default accumulation window when multiple writers share a round: trades ~3ms
/// of publish latency (roughly one device flush) for amortizing a burst into a
/// single barrier. A solo writer skips this window.
pub(super) const DEFAULT_ACCUMULATION_WINDOW: Duration = Duration::from_millis(3);

/// Blocking callback invoked once per coalesced flush round.
pub(super) type FlushFn = Arc<dyn Fn() -> Result<(), Error> + Send + Sync>;

/// Coalesces concurrent durability barrier requests into shared flush rounds.
pub(super) struct FlushCoalescer {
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
    pub(super) fn spawn(flush_fn: FlushFn, accumulation_window: Duration) -> Arc<Self> {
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
    pub(super) async fn commit(&self) -> Result<(), Error> {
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

    pub(super) fn full_flush_count(&self) -> u64 {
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
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use core::time::Duration;
    use std::sync::{Arc, mpsc};

    use futures::future::try_join_all;
    use nativelink_error::{Code, Error, make_err};
    use nativelink_macro::nativelink_test;
    use nativelink_util::spawn;

    use super::FlushCoalescer;

    /// Helper that waits until `coalescer`'s currently open round has at least
    /// `expected` subscribed waiters.
    async fn wait_for_waiters(coalescer: &FlushCoalescer, expected: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while coalescer.current_round.lock().result_tx.receiver_count() < expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for committers to subscribe to round");
    }

    /// Deterministically verifies on every platform (not just macOS) that N
    /// concurrent committers arriving while round 1 is executing all coalesce
    /// into a single shared round 2 (exact flush count = 2, no sleeps).
    #[nativelink_test]
    async fn coalesces_concurrent_commits_into_single_shared_round() -> Result<(), Error> {
        const BURST_WRITERS: usize = 16;

        let calls = Arc::new(AtomicU64::new(0));
        let round1_entered = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(parking_lot::Mutex::new(release_rx));

        let calls_clone = calls.clone();
        let entered_clone = round1_entered.clone();
        let coalescer = FlushCoalescer::spawn(
            Arc::new(move || {
                let call_idx = calls_clone.fetch_add(1, Ordering::SeqCst);
                if call_idx == 0 {
                    entered_clone.notify_one();
                    release_rx
                        .lock()
                        .recv()
                        .expect("test dropped release channel");
                }
                Ok(())
            }),
            Duration::ZERO,
        );

        // Start round 1 and wait until it is inside `flush_fn` (so round 2 is
        // now open and accepting waiters).
        let c1 = coalescer.clone();
        let first_writer = spawn!("coalescer_test_first", async move { c1.commit().await });
        round1_entered.notified().await;

        // Queue `BURST_WRITERS` concurrent commits into round 2 while round 1
        // is still blocked.
        let mut burst = Vec::with_capacity(BURST_WRITERS);
        for _ in 0..BURST_WRITERS {
            let c = coalescer.clone();
            burst.push(spawn!(
                "coalescer_test_burst",
                async move { c.commit().await }
            ));
        }
        wait_for_waiters(&coalescer, BURST_WRITERS).await;

        // Release round 1; round 2 must serve all `BURST_WRITERS` in one flush.
        release_tx.send(()).expect("release round 1");

        first_writer
            .await
            .map_err(|e| Error::from_std_err(Code::Internal, &e))??;
        for handle in burst {
            handle
                .await
                .map_err(|e| Error::from_std_err(Code::Internal, &e))??;
        }

        assert_eq!(coalescer.full_flush_count(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// Durability invariant: a committer arriving after round 1 has already
    /// started MUST wait for a subsequent round 2 rather than receiving round
    /// 1's result.
    #[nativelink_test]
    async fn commit_after_round_starts_waits_for_next_round() -> Result<(), Error> {
        let calls = Arc::new(AtomicU64::new(0));
        let round1_entered = Arc::new(tokio::sync::Notify::new());
        let round2_entered = Arc::new(tokio::sync::Notify::new());
        let (r1_tx, r1_rx) = mpsc::channel::<()>();
        let (r2_tx, r2_rx) = mpsc::channel::<()>();
        let r1_rx = Arc::new(parking_lot::Mutex::new(r1_rx));
        let r2_rx = Arc::new(parking_lot::Mutex::new(r2_rx));

        let calls_clone = calls.clone();
        let r1_entered_clone = round1_entered.clone();
        let r2_entered_clone = round2_entered.clone();
        let coalescer = FlushCoalescer::spawn(
            Arc::new(move || {
                let idx = calls_clone.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    r1_entered_clone.notify_one();
                    r1_rx.lock().recv().expect("release round 1");
                } else if idx == 1 {
                    r2_entered_clone.notify_one();
                    r2_rx.lock().recv().expect("release round 2");
                }
                Ok(())
            }),
            Duration::ZERO,
        );

        let c1 = coalescer.clone();
        let writer1 = spawn!("coalescer_boundary_w1", async move { c1.commit().await });
        round1_entered.notified().await;

        let c2 = coalescer.clone();
        let writer2_done = Arc::new(AtomicBool::new(false));
        let writer2_done_clone = writer2_done.clone();
        let writer2 = spawn!("coalescer_boundary_w2", async move {
            let res = c2.commit().await;
            writer2_done_clone.store(true, Ordering::SeqCst);
            res
        });
        wait_for_waiters(&coalescer, 1).await;

        // Finish round 1: writer 1 completes, and writer 2 must enter round 2.
        r1_tx.send(()).expect("release round 1");
        writer1
            .await
            .map_err(|e| Error::from_std_err(Code::Internal, &e))??;
        round2_entered.notified().await;
        assert!(
            !writer2_done.load(Ordering::SeqCst),
            "writer arriving after round 1 started must not complete before round 2 finishes"
        );

        r2_tx.send(()).expect("release round 2");
        writer2
            .await
            .map_err(|e| Error::from_std_err(Code::Internal, &e))??;
        assert_eq!(coalescer.full_flush_count(), 2);
        Ok(())
    }

    /// A solo writer must bypass the accumulation window so uncontended
    /// commits pay zero artificial delay.
    #[nativelink_test]
    async fn solo_writer_skips_accumulation_window() -> Result<(), Error> {
        let coalescer = FlushCoalescer::spawn(Arc::new(|| Ok(())), Duration::from_mins(1));
        tokio::time::timeout(Duration::from_secs(5), coalescer.commit())
            .await
            .expect("solo writer waited on accumulation window")?;
        assert_eq!(coalescer.full_flush_count(), 1);
        Ok(())
    }

    #[nativelink_test]
    async fn propagates_flush_errors_to_all_waiters_and_recovers() -> Result<(), Error> {
        let calls = Arc::new(AtomicU64::new(0));
        let should_fail = Arc::new(AtomicBool::new(false));
        let round1_entered = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(parking_lot::Mutex::new(release_rx));

        let calls_clone = calls.clone();
        let should_fail_clone = should_fail.clone();
        let entered_clone = round1_entered.clone();
        let coalescer = FlushCoalescer::spawn(
            Arc::new(move || {
                let idx = calls_clone.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    entered_clone.notify_one();
                    release_rx.lock().recv().expect("release round 1");
                }
                if should_fail_clone.load(Ordering::SeqCst) {
                    return Err(make_err!(Code::Internal, "simulated device flush failure"));
                }
                Ok(())
            }),
            Duration::ZERO,
        );

        // Hold round 1 so all 4 waiters share round 2 deterministically.
        let c1 = coalescer.clone();
        let primer = spawn!("coalescer_err_primer", async move { c1.commit().await });
        round1_entered.notified().await;

        let mut waiters = Vec::with_capacity(4);
        for _ in 0..4 {
            let c = coalescer.clone();
            waiters.push(spawn!(
                "coalescer_err_waiter",
                async move { c.commit().await }
            ));
        }
        wait_for_waiters(&coalescer, 4).await;

        // Flip failure on before round 2 runs, then release round 1.
        should_fail.store(true, Ordering::SeqCst);
        release_tx.send(()).expect("release round 1");

        // Round 1 saw `should_fail == true` only after recv, so primer also errors.
        let _primer_res = primer
            .await
            .map_err(|e| Error::from_std_err(Code::Internal, &e))?;

        for handle in waiters {
            let result = handle
                .await
                .map_err(|e| Error::from_std_err(Code::Internal, &e))?;
            let err = result.expect_err("expected flush error to propagate");
            assert!(
                err.to_string().contains("simulated device flush failure"),
                "unexpected error: {err}"
            );
        }

        // Subsequent round after transient error must succeed cleanly.
        should_fail.store(false, Ordering::SeqCst);
        try_join_all([coalescer.commit()]).await?;
        assert_eq!(coalescer.full_flush_count(), 3);
        Ok(())
    }

    #[nativelink_test]
    async fn dropping_one_waiter_does_not_break_sibling_waiters() -> Result<(), Error> {
        let calls = Arc::new(AtomicU64::new(0));
        let round1_entered = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(parking_lot::Mutex::new(release_rx));

        let calls_clone = calls.clone();
        let entered_clone = round1_entered.clone();
        let coalescer = FlushCoalescer::spawn(
            Arc::new(move || {
                if calls_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                    entered_clone.notify_one();
                    release_rx.lock().recv().expect("release round 1");
                }
                Ok(())
            }),
            Duration::ZERO,
        );

        let c1 = coalescer.clone();
        let first = spawn!("coalescer_cancel_first", async move { c1.commit().await });
        round1_entered.notified().await;

        let c_drop = coalescer.clone();
        let dropped_waiter = spawn!(
            "coalescer_cancel_drop",
            async move { c_drop.commit().await }
        );
        let c_keep = coalescer.clone();
        let kept_waiter = spawn!(
            "coalescer_cancel_keep",
            async move { c_keep.commit().await }
        );
        wait_for_waiters(&coalescer, 2).await;

        // Dropping the JoinHandleDropGuard aborts the waiter before round 2
        // runs; the sibling must still succeed.
        drop(dropped_waiter);
        release_tx.send(()).expect("release round 1");

        first
            .await
            .map_err(|e| Error::from_std_err(Code::Internal, &e))??;
        kept_waiter
            .await
            .map_err(|e| Error::from_std_err(Code::Internal, &e))??;
        assert_eq!(coalescer.full_flush_count(), 2);
        Ok(())
    }

    #[nativelink_test]
    async fn dropping_coalescer_stops_background_task() -> Result<(), Error> {
        struct DropSignal(Arc<tokio::sync::Notify>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        let dropped = Arc::new(tokio::sync::Notify::new());
        let signal = DropSignal(dropped.clone());
        let coalescer = FlushCoalescer::spawn(
            Arc::new(move || {
                let _keep = &signal;
                Ok(())
            }),
            Duration::ZERO,
        );

        // Run one commit so the background task has entered its wait loop, then
        // drop the last strong handle.
        coalescer.commit().await?;
        drop(coalescer);

        tokio::time::timeout(Duration::from_secs(5), dropped.notified())
            .await
            .expect("background flusher task did not exit after FlushCoalescer drop");
        Ok(())
    }
}
