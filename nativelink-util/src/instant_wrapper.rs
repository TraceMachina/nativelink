// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

use core::fmt::Debug;
use core::future::Future;
use core::time::Duration;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use mock_instant::thread_local::MockClock;

use crate::metrics::record_steady_minus_wall;

/// Wrapper used to abstract away which underlying Instant impl we are using.
/// This is needed for testing.
pub trait InstantWrapper: Send + Sync + Unpin + Debug + 'static {
    fn from_secs(secs: u64) -> Self;
    fn unix_timestamp(&self) -> u64;
    fn now(&self) -> SystemTime;
    fn elapsed(&self) -> Duration;
    fn sleep(self, duration: Duration) -> impl Future<Output = ()> + Send + Sync + 'static;
}

impl InstantWrapper for SystemTime {
    fn from_secs(secs: u64) -> Self {
        Self::UNIX_EPOCH
            .checked_add(Duration::from_secs(secs))
            .unwrap()
    }

    fn unix_timestamp(&self) -> u64 {
        self.duration_since(UNIX_EPOCH).unwrap().as_secs()
    }

    fn now(&self) -> SystemTime {
        Self::now()
    }

    fn elapsed(&self) -> Duration {
        <Self>::elapsed(self).unwrap()
    }

    async fn sleep(self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

pub fn default_instant_wrapper() -> impl InstantWrapper {
    SystemTime::now()
}

/// The wall time this process first read, moved on by the monotonic clock
/// since. A step of the system clock does not move it, so elapsed time judged
/// on it can neither time out live work nor keep dead work alive.
#[must_use]
pub fn steady_now() -> SystemTime {
    static ANCHOR: OnceLock<SteadyAnchor> = OnceLock::new();
    ANCHOR
        .get_or_init(|| SteadyAnchor {
            wall: SystemTime::now(),
            mono: Instant::now(),
        })
        .at(Instant::now())
}

/// Reads the steady clock and the wall clock together, and records how far
/// apart they are.
pub fn sample_steady_clock() -> (SystemTime, SystemTime) {
    let (steady, wall) = (steady_now(), SystemTime::now());
    record_steady_minus_wall(steady, wall);
    (steady, wall)
}

#[derive(Debug, Clone, Copy)]
struct SteadyAnchor {
    wall: SystemTime,
    mono: Instant,
}

impl SteadyAnchor {
    fn at(&self, mono: Instant) -> SystemTime {
        self.wall + mono.saturating_duration_since(self.mono)
    }
}

/// A point on the steady clock (`steady_now`).
#[derive(Debug, Clone, Copy)]
pub struct SteadyInstant(SystemTime);

impl SteadyInstant {
    #[must_use]
    pub fn now() -> Self {
        Self(steady_now())
    }
}

impl InstantWrapper for SteadyInstant {
    fn from_secs(secs: u64) -> Self {
        Self(UNIX_EPOCH + Duration::from_secs(secs))
    }

    fn unix_timestamp(&self) -> u64 {
        self.0
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    fn now(&self) -> SystemTime {
        steady_now()
    }

    fn elapsed(&self) -> Duration {
        steady_now().duration_since(self.0).unwrap_or_default()
    }

    async fn sleep(self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// Our mocked out instant that we can pass to our `EvictionMap`: a point on
/// the mock clock, kept as `MockClock::time()` (time since the Unix epoch in
/// tests that set it). Like `SystemTime`'s, `from_secs` is that second and
/// `unix_timestamp` is the instant's own, not the clock's current time, so
/// code that stores a timestamp and judges its age later behaves in a test
/// as it does in production.
#[derive(Debug, Clone, Copy)]
pub struct MockInstantWrapped(Duration);

impl Default for MockInstantWrapped {
    fn default() -> Self {
        Self(MockClock::time())
    }
}

impl InstantWrapper for MockInstantWrapped {
    fn from_secs(secs: u64) -> Self {
        Self(Duration::from_secs(secs))
    }

    fn unix_timestamp(&self) -> u64 {
        self.0.as_secs()
    }

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + MockClock::time()
    }

    fn elapsed(&self) -> Duration {
        MockClock::time().saturating_sub(self.0)
    }

    async fn sleep(self, duration: Duration) {
        let baseline = self.elapsed();
        loop {
            tokio::task::yield_now().await;
            if self.elapsed().saturating_sub(baseline) >= duration {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_time_does_not_follow_a_step_of_the_wall_clock() {
        // Anchored far from the system clock, so a reading of the system
        // clock in place of the anchor cannot pass.
        let mono = Instant::now();
        let anchor = SteadyAnchor {
            wall: UNIX_EPOCH + Duration::from_secs(1_000),
            mono,
        };
        assert_eq!(
            anchor.at(mono + Duration::from_secs(5)),
            UNIX_EPOCH + Duration::from_secs(1_005)
        );
        assert_eq!(anchor.at(mono), UNIX_EPOCH + Duration::from_secs(1_000));
    }
}
