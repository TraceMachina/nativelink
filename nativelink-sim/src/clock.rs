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

//! One virtual clock for every component: tokio's, paused. The scheduler,
//! its db and the worker API read it through `SimInstant` and
//! `SimClock::steady`, as production reads its steady clock; the execution
//! server stamps from `SimClock::now`, as production stamps from the wall
//! clock; the workers and the simulated actions sleep on it directly. A jump
//! moves what `now` reads, the way an NTP step does, and neither `steady`
//! nor any timer sees it.
//!
//! On the memory backend the clock moves only when every task is waiting on
//! a timer, so work costs no virtual time and a timeout fires exactly when
//! its duration has passed. The fake Redis is reached over a socket, and a
//! paused runtime that is idle while a reply is on its way jumps straight
//! to the next timer, a connect timeout included; there the runner keeps
//! the runtime busy and steps time itself, holding each step until the
//! store stops answering.
//!
//! Either way the runner waits in rounds, and a round is one trip through
//! the run queue: every task that was runnable when it began has run once.

use core::cell::Cell;
use core::future::Future;
use core::time::Duration;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nativelink_util::background_spawn;
use nativelink_util::instant_wrapper::InstantWrapper;
use tokio::time::Instant;

/// Where virtual time starts. Not zero: a zero timestamp reads as unset in
/// places.
pub const EPOCH_OFFSET: Duration = Duration::from_secs(1_000_000);

thread_local! {
    static START: Cell<Option<Instant>> = const { Cell::new(None) };
    static JUMPED: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// How far one manual step moves the clock.
pub const STEP: Duration = Duration::from_millis(10);

/// The most rounds a step waits for a busy store to go quiet.
const MAX_QUIET_ROUNDS: usize = 1_000;

/// Rounds in a row without a store command before a busy step ends. A command
/// is counted when the store runs it, and one round can pass with none
/// while others are still between a client and the store: an operation is
/// several round trips, and a client waiting for a connection permit sends
/// only once a reply frees one. Ending the step there lets time run ahead
/// of the store, and under load the store then serves a few hundred
/// commands a simulated second where Redis serves tens of thousands.
const QUIET_ROUNDS_TO_STEP: usize = 3;

/// A counter of work outside the runtime's view, such as the commands a
/// store has answered; a manual step waits while it moves.
pub type ActivityProbe = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Clone, Default)]
pub struct SimClock {
    /// Set when time is stepped by hand.
    activity: Option<ActivityProbe>,
}

impl core::fmt::Debug for SimClock {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SimClock")
            .field("stepped", &self.activity.is_some())
            .finish()
    }
}

impl SimClock {
    /// Starts virtual time on this thread. Call once per run, inside the
    /// paused runtime, before anything reads the time.
    pub fn start() -> Self {
        START.set(Some(Instant::now()));
        JUMPED.set(Duration::ZERO);
        Self { activity: None }
    }

    /// Steps time by hand, waiting at each step until `activity` stops
    /// moving. The caller keeps the runtime from going idle.
    #[must_use]
    pub fn stepped(mut self, activity: ActivityProbe) -> Self {
        self.activity = Some(activity);
        self
    }

    fn steady_elapsed() -> Duration {
        START.get().map_or(Duration::ZERO, |start| start.elapsed())
    }

    fn elapsed() -> Duration {
        Self::steady_elapsed() + JUMPED.get()
    }

    /// Milliseconds since the run started, jumps included.
    pub fn now_ms() -> u64 {
        u64::try_from(Self::elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// The wall clock: what the execution server stamps with, jumps
    /// included.
    pub fn now() -> SystemTime {
        UNIX_EPOCH + EPOCH_OFFSET + Self::elapsed()
    }

    /// The steady clock the scheduler and the worker API judge time on, as
    /// production's `steady_now`: the start's wall time moved on by the
    /// timers, so a jump does not move it.
    pub fn steady() -> SystemTime {
        UNIX_EPOCH + EPOCH_OFFSET + Self::steady_elapsed()
    }

    /// One round: every task that is runnable now runs once, and time does
    /// not move. The runtime is single-threaded and takes tasks from its
    /// run queue first in, first out, so a task spawned now is behind all of
    /// them, and when it has run so have they. What they woke is the next
    /// round's. Yielding does not give this: the runner polls the caller
    /// again after every `event_interval` tasks, which a scenario sets to
    /// one.
    pub async fn yield_all() {
        drop(background_spawn!("sim_round", async {}).await);
    }

    /// Lets `by` of virtual time pass: timer by timer, each as soon as
    /// nothing is left to run, or in manual steps.
    pub async fn advance(&self, by: Duration) {
        let Some(activity) = &self.activity else {
            tokio::time::sleep(by).await;
            return;
        };
        let mut left = by;
        while !left.is_zero() {
            let step = left.min(STEP);
            let start = activity();
            tokio::time::advance(step).await;
            Self::yield_all().await;
            let mut quiet = 0;
            for _ in 0..MAX_QUIET_ROUNDS {
                let before = activity();
                Self::yield_all().await;
                let after = activity();
                quiet = if after == before { quiet + 1 } else { 0 };
                // A step with no command at all is idle and ends at once.
                if quiet == QUIET_ROUNDS_TO_STEP || after == start {
                    break;
                }
            }
            left -= step;
        }
    }

    /// Moves what `now` reads forward by `by`; timers do not see it. Forward
    /// only, as a clock that steps back breaks `Instant` arithmetic.
    pub fn jump(by: Duration) {
        JUMPED.set(JUMPED.get() + by);
    }
}

/// `InstantWrapper` over the virtual clock, for the scheduler and its db:
/// production's `SteadyInstant` with `SimClock::steady` in place of
/// `steady_now`, method for method. `from_secs(0)` is the epoch, so a fresh
/// subscriber's keepalive is long overdue, as in production, and `elapsed`
/// does not see a jump, as the steady clock does not see an NTP step.
#[derive(Debug, Clone, Copy)]
pub struct SimInstant(SystemTime);

impl SimInstant {
    pub fn now() -> Self {
        Self(SimClock::steady())
    }
}

impl InstantWrapper for SimInstant {
    fn from_secs(secs: u64) -> Self {
        Self(UNIX_EPOCH + Duration::from_secs(secs))
    }

    fn unix_timestamp(&self) -> u64 {
        self.0.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }

    fn now(&self) -> SystemTime {
        SimClock::steady()
    }

    fn elapsed(&self) -> Duration {
        SimClock::steady()
            .duration_since(self.0)
            .unwrap_or_default()
    }

    fn sleep(self, duration: Duration) -> impl Future<Output = ()> + Send + Sync + 'static {
        tokio::time::sleep(duration)
    }
}
