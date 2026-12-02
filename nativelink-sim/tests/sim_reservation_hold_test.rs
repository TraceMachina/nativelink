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

//! The reservation hold through the production worker and gRPC path.

use core::time::Duration;

use nativelink_config::schedulers::{PropertyType, ReservationHoldSpec};
use nativelink_error::Error;
use nativelink_sim::{Action, Event, Scenario, Step, WorkerSpec};

const HOLD_AFTER_S: u64 = 30;
const MAX_HOLD_S: u64 = 120;
const BIG_SEED: u32 = 1_000_000;
const BIG_AT_MS: u64 = 20_000;

/// Four workers of 20 memory units that run up to five actions each, and
/// small actions of 4 units arriving one a second, each running ten
/// seconds: half the fleet's room, so every worker runs two or three. A
/// 16 unit action submitted into that is one completion from fitting a
/// worker most of the time, but the matcher spreads the small ones and the
/// room never forms on its own. Held, it is dispatched within the hold's
/// bounds, on both backends.
#[test]
fn a_big_action_under_steady_small_load_gets_a_worker_within_the_hold_bounds() -> Result<(), Error>
{
    let mut scenario = Scenario::new("reservation-hold-steady-load", 11)
        .spec(|spec| {
            let mut properties = spec
                .supported_platform_properties
                .take()
                .unwrap_or_default();
            properties.insert("memory_kb".to_string(), PropertyType::Minimum);
            spec.supported_platform_properties = Some(properties);
            spec.reservation_hold = Some(ReservationHoldSpec {
                hold_after_s: HOLD_AFTER_S,
                max_hold_s: MAX_HOLD_S,
                max_held_workers: 1,
            });
        })
        .workers(
            4,
            WorkerSpec::default()
                .max_inflight(5)
                .property("memory_kb", "20"),
        )
        .at(
            BIG_AT_MS,
            Step::execute(
                "big",
                Action::new(BIG_SEED)
                    .property("memory_kb", "16")
                    .run_ms(10_000),
            ),
        )
        .settle(Duration::from_mins(5));
    for second in 0..240u32 {
        scenario = scenario.at(
            u64::from(second) * 1_000,
            Step::execute(
                &format!("small{second}"),
                Action::new(second)
                    .property("memory_kb", "4")
                    .run_ms(10_000),
            ),
        );
    }
    let big = Action::new(BIG_SEED).label();
    for report in scenario.run()? {
        let dispatched_ms = report
            .records
            .iter()
            .find(|r| matches!(&r.event, Event::Dispatch { action, .. } if *action == big))
            .map(|r| r.at_ms - BIG_AT_MS);
        assert!(
            dispatched_ms.is_some_and(|ms| ms <= (HOLD_AFTER_S + MAX_HOLD_S) * 1_000),
            "{:?}: dispatched {dispatched_ms:?} ms after it was submitted",
            report.backend
        );
    }
    Ok(())
}
