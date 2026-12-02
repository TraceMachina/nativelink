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

//! A worker is lost and its hold runs out while every store reply is slow.
//! Its operations are requeued in memory under the worker lock, and the
//! store is waited for after the lock is let go, so an idle worker is given
//! them within a few store replies, not after one reply per requeued
//! operation.

use core::time::Duration;

use nativelink_error::Error;
use nativelink_sim::{Action, Event, Outcome, Scenario, Stage, Step, WorkerSpec};

const LOST: u32 = 10;
const LATENCY_MS: u64 = 1_500;
const LOST_AT_MS: u64 = 6_000;
const JOINS_AT_MS: u64 = 6_500;
/// Before the lost worker's hold runs out, on either backend.
const SLOW_FROM_MS: u64 = 60_000;

fn lost_worker_under_a_slow_store() -> Scenario {
    let mut scenario = Scenario::new("lost-worker-requeue-under-a-slow-store", 47)
        .workers(1, WorkerSpec::default().max_inflight(u64::from(LOST)));
    for action in 1..=LOST {
        scenario = scenario.at(
            0,
            Step::execute(&format!("c{action}"), Action::new(action).run_ms(60_000)),
        );
    }
    scenario
        .at(LOST_AT_MS, Step::KillWorker { worker: 0 })
        .at(
            JOINS_AT_MS,
            Step::add_workers(1, WorkerSpec::default().max_inflight(u64::from(LOST))),
        )
        .at(
            SLOW_FROM_MS,
            Step::RedisLatency {
                ms: Some(LATENCY_MS),
            },
        )
        .at(SLOW_FROM_MS + 60_000, Step::RedisLatency { ms: None })
        .settle(Duration::from_mins(3))
}

#[test]
fn a_lost_workers_requeue_under_a_slow_store_holds_up_no_dispatch() -> Result<(), Error> {
    for report in &lost_worker_under_a_slow_store().run()? {
        let at = |what: &dyn Fn(&Event) -> bool| {
            report
                .records
                .iter()
                .find(|r| r.at_ms > LOST_AT_MS && what(&r.event))
                .map_or_else(
                    || panic!("{:?}: {}", report.backend, report.trace()),
                    |r| r.at_ms,
                )
        };
        let requeued = at(&|e| {
            matches!(
                e,
                Event::ClientStage {
                    stage: Stage::Queued,
                    ..
                }
            )
        });
        let first = at(&|e| matches!(e, Event::Dispatch { worker, .. } if worker == "w1"));
        // The requeue's batch and the pass's, a reply or two each; with the
        // lock held across every requeue's reply it was ten.
        assert!(
            first < requeued + 4 * LATENCY_MS,
            "{:?}: requeued at {requeued} ms, the idle worker given work at {first} ms",
            report.backend
        );
        for (op, outcome) in report.outcomes() {
            assert_eq!(
                outcome,
                Some(Outcome::Exited(0)),
                "{:?}: {op} did not finish",
                report.backend
            );
        }
    }
    Ok(())
}
