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

use nativelink_util::volume_floor::{VolumeFloor, VolumeSpace};

const SIZE: u64 = 10_000;

const fn space(free: u64) -> VolumeSpace {
    VolumeSpace { size: SIZE, free }
}

#[test]
fn nothing_is_evicted_at_or_above_five_percent_free() {
    let mut floor = VolumeFloor::default();
    assert_eq!(floor.plan(space(500), 9_000), None);
    assert_eq!(floor.plan(space(5_000), 5_000), None);
}

#[test]
fn a_store_evicts_its_share_of_the_way_back_to_six_percent() {
    let mut floor = VolumeFloor::default();
    // 4 percent free, so 200 bytes short of 6 percent; the store holds half
    // of the 9,600 bytes in use.
    assert_eq!(floor.plan(space(400), 4_800), Some(100));
    // A store that holds little of a full volume gives little.
    assert_eq!(floor.plan(space(400), 96), Some(2));
}

#[test]
fn two_stores_on_one_volume_evict_one_shortfall() {
    let mut first = VolumeFloor::default();
    let mut second = VolumeFloor::default();
    let shares = first.plan(space(400), 6_000).unwrap() + second.plan(space(400), 3_600).unwrap();
    assert_eq!(shares, 200);
}

#[test]
fn two_ineffective_steps_stop_it_until_free_space_returns_or_the_store_grows() {
    let mut floor = VolumeFloor::default();
    assert!(floor.plan(space(400), 4_800).is_some());
    assert!(!floor.record(100, 400, 410, 4_700), "one ineffective step");
    assert!(floor.plan(space(400), 4_700).is_some());
    assert!(floor.record(100, 400, 400, 4_600), "the second stops it");
    assert!(floor.stopped());
    assert_eq!(floor.plan(space(400), 4_600), None);
    assert_eq!(
        floor.plan(space(600), 4_600),
        None,
        "6 percent is not above it"
    );
    // Growth that puts back what the two steps evicted does not restart it.
    assert_eq!(floor.plan(space(400), 4_601), None);
    assert_eq!(floor.plan(space(400), 4_800), None);
    assert!(floor.stopped());

    // Free space back above 6 percent restarts it.
    assert_eq!(floor.plan(space(601), 4_600), None);
    assert!(!floor.stopped());
    assert!(floor.plan(space(400), 4_600).is_some());

    // So does the store growing past what it held before the stopped steps.
    assert!(!floor.record(100, 400, 400, 4_500));
    assert!(
        floor.record(0, 400, 400, 4_500),
        "evicting nothing is ineffective"
    );
    assert_eq!(floor.plan(space(400), 4_600), None);
    assert!(floor.plan(space(400), 4_601).is_some());
}

#[test]
fn an_effective_step_resets_the_count() {
    let mut floor = VolumeFloor::default();
    assert!(!floor.record(100, 400, 400, 4_700));
    assert!(
        !floor.record(100, 400, 450, 4_600),
        "half of what it evicted"
    );
    assert!(!floor.record(100, 400, 400, 4_500));
    assert!(!floor.stopped());
}

#[cfg(target_family = "unix")]
#[test]
fn reads_a_real_volume() {
    let space = nativelink_util::volume_floor::read_volume_space(".").unwrap();
    assert!(space.size > 0);
    assert!(space.free <= space.size);
}
