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

//! A worker whose actions run in cgroup leaves says when an action's
//! processes have ended, and the scheduler gives that action's memory to
//! the next while its outputs upload. Memory is never given to two running
//! processes at once, and the slots still bound what uploads.

use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_error::Error;
use nativelink_sim::{Action, Event, Outcome, Report, Scenario, Step, WorkerSpec};

const ACTIONS: u32 = 4;
const SLOTS: u64 = 3;

/// The scheduler releases memory early only with the live veto on. The
/// simulated workers report no load, so it never vetoes them.
fn reserves_memory(spec: &mut SimpleSpec) {
    spec.supported_platform_properties
        .get_or_insert_with(Default::default)
        .insert("memory_kb".to_string(), PropertyType::Minimum);
    spec.live_memory_veto = Some("memory_kb".to_string());
}

/// Four actions that each need 600 of the worker's 1,000 KiB, run for a
/// second and upload for ten.
fn scenario(cgroup_leaves: bool) -> Scenario {
    let worker = WorkerSpec::default()
        .max_inflight(SLOTS)
        .property("memory_kb", "1000");
    let mut scenario = Scenario::new("upload-release", 3)
        .spec(reserves_memory)
        .workers(
            1,
            if cgroup_leaves {
                worker.cgroup_leaves()
            } else {
                worker
            },
        );
    for seed in 1..=ACTIONS {
        scenario = scenario.at(
            100,
            Step::execute(
                &format!("op{seed}"),
                Action::new(seed)
                    .run_ms(1_000)
                    .upload_ms(10_000)
                    .property("memory_kb", "600"),
            ),
        );
    }
    scenario
}

/// The most of `starts` not yet matched by an `ends`, over the trace.
fn most_at_once(
    report: &Report,
    starts: impl Fn(&Event) -> bool,
    ends: impl Fn(&Event) -> bool,
) -> usize {
    let (mut now, mut most) = (0usize, 0usize);
    for record in &report.records {
        if starts(&record.event) {
            now += 1;
            most = most.max(now);
        } else if ends(&record.event) {
            now = now.saturating_sub(1);
        }
    }
    most
}

/// Processes running at once on the worker.
fn most_running(report: &Report) -> usize {
    most_at_once(
        report,
        |event| matches!(event, Event::ExecStart { .. }),
        |event| matches!(event, Event::ExecEnd { .. }),
    )
}

/// Actions the worker held at once, from dispatch to result.
fn most_held(report: &Report) -> usize {
    most_at_once(
        report,
        |event| matches!(event, Event::Dispatch { .. }),
        |event| matches!(event, Event::Result { .. }),
    )
}

/// When the last client heard its action finish.
fn last_done_ms(report: &Report) -> u64 {
    report
        .records
        .iter()
        .filter(|record| matches!(record.event, Event::ClientDone { .. }))
        .map(|record| record.at_ms)
        .max()
        .unwrap_or(u64::MAX)
}

#[test]
fn memory_goes_to_the_next_action_while_outputs_upload() -> Result<(), Error> {
    let held_whole = scenario(false).run()?;
    let released = scenario(true).run()?;
    for (held_whole, released) in held_whole.iter().zip(&released) {
        let backend = released.backend;
        for report in [held_whole, released] {
            for seed in 1..=ACTIONS {
                assert_eq!(
                    report.outcomes().get(&format!("op{seed}")),
                    Some(&Some(Outcome::Exited(0))),
                    "{backend:?}\n{}",
                    report.trace()
                );
            }
            assert_eq!(
                most_running(report),
                1,
                "{backend:?}: two processes shared memory for one\n{}",
                report.trace()
            );
        }
        assert_eq!(
            most_held(held_whole),
            1,
            "{backend:?}: memory came back before the result\n{}",
            held_whole.trace()
        );
        assert_eq!(
            most_held(released),
            usize::try_from(SLOTS).unwrap(),
            "{backend:?}: uploads overlap up to the slots, no further\n{}",
            released.trace()
        );
        assert!(
            last_done_ms(released) < last_done_ms(held_whole),
            "{backend:?}: done at {} ms with the release, {} ms without",
            last_done_ms(released),
            last_done_ms(held_whole)
        );
    }
    Ok(())
}
