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

//! A filesystem store's floor on its volume's free space: below 5 percent
//! free it evicts its share of what brings the volume back to 6 percent.

/// A volume's size net of the root reserve, and what of it is free, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeSpace {
    pub size: u64,
    pub free: u64,
}

/// Below this percent of the volume free, the floor evicts. The worker's disk
/// accountant keeps the same reserve.
pub const RESERVE_PERCENT: u64 = 5;

/// What the floor brings free space back to.
const TARGET_PERCENT: u64 = 6;

/// Steps in a row that free less than half of what they evicted before the
/// floor stops.
const INEFFECTIVE_STEPS: u32 = 2;

/// Reads the volume holding `path`; `None` where that is not possible.
#[cfg(target_family = "unix")]
pub fn read_volume_space(path: &str) -> Option<VolumeSpace> {
    let c_path = std::ffi::CString::new(path).ok()?;
    let mut stat: libc::statvfs = unsafe { core::mem::zeroed() };
    // SAFETY: `c_path` is a valid C string and `stat` a zeroed structure the
    // call fills in.
    if unsafe { libc::statvfs(c_path.as_ptr(), &raw mut stat) } != 0 {
        return None;
    }
    let fragment = widen(stat.f_frsize);
    // Blocks only root may use are never room.
    let root_only = widen(stat.f_bfree).saturating_sub(widen(stat.f_bavail));
    Some(VolumeSpace {
        size: widen(stat.f_blocks)
            .saturating_sub(root_only)
            .saturating_mul(fragment),
        free: widen(stat.f_bavail).saturating_mul(fragment),
    })
}

/// `statvfs` fields are u32 or u64 depending on the platform.
#[cfg(target_family = "unix")]
fn widen(value: impl Into<u64>) -> u64 {
    value.into()
}

#[cfg(not(target_family = "unix"))]
pub const fn read_volume_space(_path: &str) -> Option<VolumeSpace> {
    None
}

fn percent_of(size: u64, percent: u64) -> u64 {
    u64::try_from(u128::from(size) * u128::from(percent) / 100).unwrap_or(u64::MAX)
}

/// The floor's state for one store.
#[derive(Clone, Copy, Debug, Default)]
pub struct VolumeFloor {
    ineffective_steps: u32,
    /// What the ineffective steps in a row evicted.
    ineffective_bytes: u64,
    /// Once stopped, the store's bytes past which it starts again: its bytes
    /// when it stopped plus what the stopped steps evicted.
    resume_above: Option<u64>,
}

impl VolumeFloor {
    /// Bytes the store should evict now, if any: its share, by what it holds
    /// of the volume's used bytes, of what brings free space to 6 percent.
    pub fn plan(&mut self, space: VolumeSpace, store_bytes: u64) -> Option<u64> {
        let target = percent_of(space.size, TARGET_PERCENT);
        if let Some(resume_above) = self.resume_above {
            if space.free <= target && store_bytes <= resume_above {
                return None;
            }
            *self = Self::default();
        }
        if space.free >= percent_of(space.size, RESERVE_PERCENT) {
            return None;
        }
        let used = space.size.saturating_sub(space.free);
        if used == 0 {
            return None;
        }
        let shortfall = target - space.free;
        let share = u128::from(shortfall) * u128::from(store_bytes) / u128::from(used);
        let share = u64::try_from(share).unwrap_or(u64::MAX);
        (share > 0).then_some(share)
    }

    /// Records a step: what it evicted, and free space before it and once its
    /// deletes were done. Returns true when this step stopped the floor.
    pub const fn record(
        &mut self,
        evicted: u64,
        free_before: u64,
        free_after: u64,
        store_bytes: u64,
    ) -> bool {
        if evicted > 0 && free_after.saturating_sub(free_before) >= evicted / 2 {
            self.ineffective_steps = 0;
            self.ineffective_bytes = 0;
            return false;
        }
        self.ineffective_steps += 1;
        self.ineffective_bytes = self.ineffective_bytes.saturating_add(evicted);
        if self.ineffective_steps < INEFFECTIVE_STEPS {
            return false;
        }
        // Growth that only puts back what those steps evicted is no reason
        // to try again.
        self.resume_above = Some(store_bytes.saturating_add(self.ineffective_bytes));
        true
    }

    /// Whether the floor has stopped after steps that freed little.
    pub const fn stopped(&self) -> bool {
        self.resume_above.is_some()
    }
}
