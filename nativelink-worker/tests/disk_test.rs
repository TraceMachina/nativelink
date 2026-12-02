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

use std::collections::HashMap;

use nativelink_worker::disk::{
    OVERLAYFS_SUPER_MAGIC, TMPFS_MAGIC, VolumeKind, VolumeProbe, report_volumes, volume_kind,
};

/// Answers from a table, by path.
#[derive(Debug, Default)]
struct Scripted {
    types: HashMap<&'static str, i64>,
}

impl VolumeProbe for Scripted {
    fn filesystem_type(&self, path: &str) -> Option<i64> {
        self.types.get(path).copied()
    }
}

#[test]
fn filesystems_are_told_apart_by_their_type() {
    assert_eq!(volume_kind(OVERLAYFS_SUPER_MAGIC), VolumeKind::Overlay);
    assert_eq!(volume_kind(TMPFS_MAGIC), VolumeKind::Memory);
    // ext4 and xfs.
    assert_eq!(volume_kind(0xef53), VolumeKind::Disk);
    assert_eq!(volume_kind(0x5846_5342), VolumeKind::Disk);
}

#[test]
fn an_overlay_under_any_directory_is_reported() {
    let probe = Scripted {
        types: HashMap::from([("/work", 0xef53), ("/cas", OVERLAYFS_SUPER_MAGIC)]),
    };
    assert!(report_volumes(
        &probe,
        &[("work directory", "/work"), ("store", "/cas")]
    ));
    assert!(!report_volumes(&probe, &[("work directory", "/work")]));
    // Unreadable is not overlay.
    assert!(!report_volumes(&probe, &[("store", "/missing")]));
}

#[cfg(target_os = "linux")]
#[test]
fn the_kernel_names_the_root_filesystem() {
    use nativelink_worker::disk::SystemProbe;
    assert!(SystemProbe.filesystem_type("/").is_some());
    assert!(SystemProbe.filesystem_type("/no/such/path").is_none());
}

#[test]
fn the_written_figure_is_the_peak_and_the_private_one_the_latest() {
    use nativelink_worker::disk::{ActionDisk, DirectorySample};
    let disk = ActionDisk::default();
    disk.record(DirectorySample {
        written_kb: 300,
        private_kb: 500,
    });
    // The action deleted some of it since.
    disk.record(DirectorySample {
        written_kb: 100,
        private_kb: 200,
    });
    assert_eq!(disk.written_peak_kb(), 300);
    assert_eq!(disk.private_kb(), 200);
}

/// Fourteen actions whose walks take a second each are a fourteen second
/// round on one permit: the pool grows until a round fits ten seconds, and
/// no further.
#[test]
fn walk_permits_grow_until_a_round_fits_the_interval() {
    use core::time::Duration;

    use nativelink_worker::disk::WalkPool;
    let pool = WalkPool::new(4);
    let walkers: Vec<_> = (0..14).map(|_| pool.walker()).collect();
    for walker in &walkers {
        walker.walked(Duration::from_secs(1));
    }
    assert_eq!(pool.permits(), 2);
    assert_eq!(pool.available(), 2, "two walks may run at once");
    // A walker that leaves takes its time out of the round.
    drop(walkers);
    let pool = WalkPool::new(2);
    let slow: Vec<_> = (0..40).map(|_| pool.walker()).collect();
    for walker in &slow {
        walker.walked(Duration::from_secs(1));
    }
    assert_eq!(pool.permits(), 2, "never past its maximum");
}

mod accountant {
    use core::sync::atomic::{AtomicU64, Ordering};
    use core::time::Duration;
    use std::sync::Arc;
    use std::time::Instant;

    use futures::future::BoxFuture;
    use nativelink_macro::nativelink_test;
    use nativelink_util::action_messages::OperationId;
    use nativelink_worker::disk::{
        ActionDisk, ControlOutcome, DELETE_WAIT, DISK_FLOOR_KB, DirectorySample, DiskAccountant,
        DiskConsumer, DiskSettings, Figures, Held, INEFFECTIVE_HOLD, VolumeStat, room_kb,
    };

    const GIB: u64 = 1 << 20;

    /// A cache with scripted counts that evicts down to its floor of
    /// leased and pinned bytes.
    #[derive(Debug, Default)]
    struct Cache {
        bytes: AtomicU64,
        uncharged: AtomicU64,
        budget: u64,
        floor: u64,
        set_budget: AtomicU64,
        deleting: AtomicU64,
    }

    impl Cache {
        fn holding(bytes: u64, budget: u64) -> Arc<Self> {
            Arc::new(Self {
                bytes: AtomicU64::new(bytes),
                budget,
                ..Default::default()
            })
        }
    }

    impl DiskConsumer for Cache {
        fn path(&self) -> String {
            "/cache".to_string()
        }
        fn bytes(&self) -> u64 {
            self.bytes.load(Ordering::Relaxed)
        }
        fn uncharged_bytes(&self) -> u64 {
            self.uncharged.load(Ordering::Relaxed)
        }
        fn configured_budget(&self) -> u64 {
            self.budget
        }
        fn set_budget(&self, bytes: u64) {
            self.set_budget.store(bytes, Ordering::Relaxed);
        }
        fn evict_to(&self, target: u64) -> BoxFuture<'_, u64> {
            let held = self.bytes.load(Ordering::Relaxed);
            let left = target.max(self.floor).min(held);
            self.bytes.store(left, Ordering::Relaxed);
            Box::pin(core::future::ready(held - left))
        }
        fn evictable_bytes(&self) -> BoxFuture<'_, u64> {
            Box::pin(core::future::ready(
                self.bytes
                    .load(Ordering::Relaxed)
                    .saturating_sub(self.floor),
            ))
        }
        fn deletes_in_flight(&self) -> u64 {
            self.deleting.load(Ordering::Relaxed)
        }
    }

    fn accountant(settings: DiskSettings, consumers: Vec<Arc<dyn DiskConsumer>>) -> DiskAccountant {
        DiskAccountant::new("/work".to_string(), settings, consumers)
    }

    const fn stat(size_gib: u64, free_gib: u64) -> VolumeStat {
        VolumeStat {
            size_kb: size_gib * GIB,
            free_kb: free_gib * GIB,
        }
    }

    fn wrote(written_gib: u64) -> Arc<ActionDisk> {
        let disk = Arc::new(ActionDisk::default());
        disk.record(DirectorySample {
            written_kb: written_gib * GIB,
            private_kb: written_gib * GIB,
        });
        disk
    }

    #[test]
    fn statvfs_blocks_only_root_may_use_are_not_capacity() {
        // 1000 blocks of 4 KiB, 500 free of which 450 to anyone.
        let stat = VolumeStat::from_blocks(1000, 500, 450, 4096);
        assert_eq!(stat.size_kb, 950 * 4);
        assert_eq!(stat.free_kb, 450 * 4);
    }

    #[test]
    fn capacity_comes_only_from_a_limit_or_a_dedicated_disk() {
        let volume = stat(1000, 900);
        // A node's disk says nothing of the pod.
        assert_eq!(
            accountant(DiskSettings::default(), vec![]).capacity_kb(volume),
            None
        );
        let limited = accountant(
            DiskSettings {
                limit_kb: Some(200 * GIB),
                ..Default::default()
            },
            vec![],
        );
        assert_eq!(limited.capacity_kb(volume), Some(200 * GIB));
        // The downward API's figure only lowers a known limit...
        let cross_checked = accountant(
            DiskSettings {
                limit_kb: Some(200 * GIB),
                ephemeral_limit_kb: Some(160 * GIB),
                ..Default::default()
            },
            vec![],
        );
        assert_eq!(cross_checked.capacity_kb(volume), Some(160 * GIB));
        // ...and gives none on its own: without a container limit it reads
        // the node's allocatable storage.
        let ephemeral_alone = accountant(
            DiskSettings {
                ephemeral_limit_kb: Some(160 * GIB),
                ..Default::default()
            },
            vec![],
        );
        assert_eq!(ephemeral_alone.capacity_kb(volume), None);
        // Never more than the volume holds.
        assert_eq!(limited.capacity_kb(stat(100, 50)), Some(100 * GIB));
        let dedicated = accountant(
            DiskSettings {
                dedicated: true,
                ..Default::default()
            },
            vec![],
        );
        assert_eq!(dedicated.capacity_kb(volume), Some(1000 * GIB));
        dedicated.set_overlay(true);
        assert_eq!(
            dedicated.capacity_kb(volume),
            None,
            "an overlay is never dedicated"
        );
    }

    /// A 270 GiB limit and a 150 GB store leave 122,475,369 KiB for actions.
    #[test]
    fn the_advertised_room_is_the_capacity_less_the_reserve_and_the_caches() {
        let store: Arc<dyn DiskConsumer> = Arc::new(Cache {
            budget: 150_000_000_000,
            ..Default::default()
        });
        let disk = accountant(
            DiskSettings {
                limit_kb: Some(270 * GIB),
                ..Default::default()
            },
            vec![store],
        );
        assert_eq!(
            disk.derived_action_room_kb(stat(1000, 900)),
            Some(122_475_369)
        );
        assert_eq!(
            accountant(DiskSettings::default(), vec![]).derived_action_room_kb(stat(1000, 900)),
            None
        );
    }

    #[test]
    fn a_negative_room_reads_zero() {
        let figures = Figures {
            capacity_kb: None,
            reserve_kb: 10 * GIB,
            action_room_kb: Some(GIB),
            free_kb: GIB,
            limit_binds: false,
        };
        assert_eq!(room_kb(figures, Held::default()), 0);
        let held = Held {
            held_kb: 5 * GIB,
            ..Default::default()
        };
        assert_eq!(
            room_kb(
                Figures {
                    reserve_kb: 0,
                    free_kb: 100 * GIB,
                    ..figures
                },
                held
            ),
            0,
            "held past the advertisement is no room, not a wrapped one"
        );
    }

    /// An action that reserved 4 GiB and wrote 3 has 1 GiB still to write;
    /// the 3 are already gone from the free space and are not taken again.
    #[test]
    fn written_bytes_are_counted_once() {
        let disk = accountant(DiskSettings::default(), vec![]);
        disk.admit(
            &OperationId::default(),
            4 * GIB,
            false,
            None,
            false,
            wrote(3),
        )
        .unwrap();
        // 100 GiB volume, reserve 5 GiB; 20 GiB free after the 3 written.
        assert_eq!(disk.publish(Some(stat(100, 20))), Some(14 * GIB));
    }

    /// Sixteen actions of 1 GiB preparing at once against 10 GiB of room:
    /// exactly ten get it.
    #[test]
    fn many_actions_share_one_budget() {
        let disk = accountant(DiskSettings::default(), vec![]);
        let admitted = core::sync::atomic::AtomicUsize::new(0);
        // 200 GiB volume, reserve 10 GiB, 20 GiB free: 10 GiB of room.
        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| {
                    if disk
                        .admit(
                            &OperationId::default(),
                            GIB,
                            false,
                            Some(stat(200, 20)),
                            false,
                            Arc::new(ActionDisk::default()),
                        )
                        .is_ok()
                    {
                        admitted.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        let admitted = admitted.into_inner();
        assert_eq!(admitted, 10);
    }

    /// Something else fills the volume while an admitted action runs: it
    /// keeps its admission, the next one is refused, and the room shown to
    /// the scheduler falls with the free space.
    #[test]
    fn disk_filling_during_a_run() {
        let disk = accountant(DiskSettings::default(), vec![]);
        let running = OperationId::default();
        disk.admit(
            &running,
            4 * GIB,
            false,
            Some(stat(100, 40)),
            false,
            wrote(0),
        )
        .unwrap();
        assert_eq!(disk.publish(Some(stat(100, 40))), Some(31 * GIB));
        // 30 GiB written by someone else.
        let refusal = disk
            .admit(
                &OperationId::default(),
                2 * GIB,
                false,
                Some(stat(100, 10)),
                false,
                wrote(0),
            )
            .unwrap_err();
        assert_eq!(refusal.room_kb, GIB);
        assert!(
            refusal.to_string().contains("Not enough free disk"),
            "{refusal}"
        );
        assert_eq!(disk.publish(Some(stat(100, 10))), Some(GIB));
        // Alone, the same action would run: waiting frees nothing.
        disk.release(&running);
        disk.admit(
            &OperationId::default(),
            50 * GIB,
            true,
            Some(stat(100, 10)),
            false,
            wrote(0),
        )
        .unwrap();
    }

    /// Under a limit the worker's own counts carry what the node's free
    /// space cannot: the store's blobs, its temp files and executable
    /// variants, and what each action keeps beyond the store.
    #[test]
    fn the_tallies_count_what_the_kubelet_counts() {
        let store = Arc::new(Cache {
            bytes: AtomicU64::new(60 * GIB * 1024),
            uncharged: AtomicU64::new(5 * GIB * 1024),
            ..Default::default()
        });
        let disk = accountant(
            DiskSettings {
                limit_kb: Some(100 * GIB),
                ..Default::default()
            },
            vec![store],
        );
        assert!(disk.walks_every_action());
        // An unreserved action holding 10 GiB of copied inputs.
        let copied = Arc::new(ActionDisk::default());
        copied.record(DirectorySample {
            written_kb: 0,
            private_kb: 10 * GIB,
        });
        disk.admit(&OperationId::default(), 0, false, None, false, copied)
            .unwrap();
        // The node shows 500 GiB free; the limit leaves 100 - 75 = 25, less
        // the 5 GiB reserve.
        assert_eq!(disk.publish(Some(stat(1000, 500))), Some(20 * GIB));
    }

    #[test]
    fn below_the_floor_only_a_lone_action_is_admitted() {
        let disk = accountant(DiskSettings::default(), vec![]);
        // 100 GiB volume, reserve 5 GiB, 5.5 GiB free: half a GiB of room.
        let nearly_full = Some(VolumeStat {
            size_kb: 100 * GIB,
            free_kb: 5 * GIB + GIB / 2,
        });
        let unreserved = |floor, alone| {
            disk.admit(
                &OperationId::default(),
                0,
                alone,
                nearly_full,
                floor,
                Arc::new(ActionDisk::default()),
            )
        };
        let refusal = unreserved(true, false).unwrap_err();
        assert!(
            refusal.floor && refusal.room_kb < DISK_FLOOR_KB,
            "{refusal:?}"
        );
        unreserved(true, true).unwrap();
        // An older scheduler does not veto on the floor, so neither does
        // the worker.
        unreserved(false, false).unwrap();
    }

    const GIB_BYTES: u64 = 1 << 30;

    /// A 100 GiB volume given to the worker whole, with a 40 GiB store: 55
    /// GiB advertised for actions, 5 GiB of reserve.
    fn dedicated_with(store: &Arc<Cache>) -> DiskAccountant {
        let disk = accountant(
            DiskSettings {
                dedicated: true,
                ..Default::default()
            },
            vec![store.clone()],
        );
        disk.set_action_room_kb(disk.derived_action_room_kb(stat(100, 100)));
        disk
    }

    /// Something else takes 10 GiB of the volume: the controller evicts
    /// just that from the store, so the advertised room and the floor stay
    /// free on disk.
    #[nativelink_test]
    async fn the_cache_gives_way_to_admitted_actions() {
        let store = Cache::holding(39 * GIB_BYTES, 40 * GIB_BYTES);
        let disk = dedicated_with(&store);
        assert_eq!(disk.derived_action_room_kb(stat(100, 100)), Some(55 * GIB));
        let now = Instant::now();
        // 61 GiB free, the advertised 55, the reserve and the floor: steady.
        assert_eq!(
            disk.control(stat(100, 61), now).await,
            ControlOutcome::Steady
        );
        // 10 GiB of something else.
        let outcome = disk.control(stat(100, 51), now).await;
        assert_eq!(
            outcome,
            ControlOutcome::Stepped {
                shortfall_kb: 10 * GIB,
                evicted_kb: 10 * GIB
            }
        );
        assert_eq!(store.bytes.load(Ordering::Relaxed), 29 * GIB_BYTES);
        assert_eq!(store.set_budget.load(Ordering::Relaxed), 29 * GIB_BYTES);
        // The space came back: the step counted as effective and the room is
        // the advertisement again.
        assert_eq!(
            disk.control(stat(100, 61), now + Duration::from_secs(1))
                .await,
            ControlOutcome::Steady
        );
        assert_eq!(disk.publish(Some(stat(100, 61))), Some(55 * GIB));
    }

    /// A 1 GiB shortfall on a 100 GiB store costs 1 GiB, not the insert
    /// watermark's tenth.
    #[nativelink_test]
    async fn a_step_evicts_only_the_shortfall() {
        let store = Cache::holding(40 * GIB_BYTES, 40 * GIB_BYTES);
        let disk = dedicated_with(&store);
        let outcome = disk.control(stat(100, 59), Instant::now()).await;
        assert_eq!(
            outcome,
            ControlOutcome::Stepped {
                shortfall_kb: 2 * GIB,
                evicted_kb: 2 * GIB
            }
        );
    }

    #[nativelink_test]
    async fn the_controller_waits_for_its_deletes() {
        let store = Cache::holding(40 * GIB_BYTES, 40 * GIB_BYTES);
        let disk = dedicated_with(&store);
        let now = Instant::now();
        assert!(matches!(
            disk.control(stat(100, 50), now).await,
            ControlOutcome::Stepped { .. }
        ));
        store.deleting.store(3, Ordering::Relaxed);
        assert_eq!(
            disk.control(stat(100, 50), now + Duration::from_secs(1))
                .await,
            ControlOutcome::Waiting
        );
        // A stuck unlink does not stop it for good.
        assert_ne!(
            disk.control(stat(100, 61), now + DELETE_WAIT).await,
            ControlOutcome::Waiting
        );
    }

    /// The store's evictions free nothing (another holder keeps the files):
    /// the controller stops lowering for a while rather than empty the
    /// store, then tries again.
    #[nativelink_test]
    async fn an_ineffective_step_stops_lowering() {
        let store = Cache::holding(40 * GIB_BYTES, 40 * GIB_BYTES);
        let disk = dedicated_with(&store);
        let now = Instant::now();
        assert!(matches!(
            disk.control(stat(100, 50), now).await,
            ControlOutcome::Stepped { .. }
        ));
        assert!(matches!(
            disk.control(stat(100, 50), now + Duration::from_secs(1))
                .await,
            ControlOutcome::Ineffective { freed_kb: 0, .. }
        ));
        assert_eq!(
            disk.control(stat(100, 50), now + Duration::from_secs(2))
                .await,
            ControlOutcome::Holding {
                shortfall_kb: 11 * GIB
            }
        );
        assert_eq!(
            store.bytes.load(Ordering::Relaxed),
            29 * GIB_BYTES,
            "nothing more evicted"
        );
        assert!(matches!(
            disk.control(
                stat(100, 50),
                now + INEFFECTIVE_HOLD + Duration::from_secs(2)
            )
            .await,
            ControlOutcome::Stepped { .. }
        ));
    }

    #[nativelink_test]
    async fn the_cache_regrows_to_its_budget() {
        let store = Cache::holding(40 * GIB_BYTES, 40 * GIB_BYTES);
        let disk = dedicated_with(&store);
        let now = Instant::now();
        disk.control(stat(100, 50), now).await;
        // The other files went: spare space, and the budget climbs 1 GiB a
        // turn back to its configured 40.
        let mut turns = 0;
        let mut at = now;
        loop {
            at += Duration::from_secs(1);
            turns += 1;
            assert!(turns < 20, "never got back");
            let outcome = disk.control(stat(100, 70), at).await;
            if store.set_budget.load(Ordering::Relaxed) == 40 * GIB_BYTES {
                break;
            }
            assert!(
                matches!(outcome, ControlOutcome::Regrew | ControlOutcome::Steady),
                "{outcome:?}"
            );
        }
        assert!(turns >= 10, "1 GiB a turn: {turns}");
        assert_eq!(
            disk.control(stat(100, 70), at + Duration::from_secs(1))
                .await,
            ControlOutcome::Steady
        );
    }

    /// Leased and pinned bytes are the floor: a step takes what is above it
    /// and no more.
    #[nativelink_test]
    async fn a_shrink_keeps_leased_and_pinned_entries() {
        let store = Arc::new(Cache {
            bytes: AtomicU64::new(40 * GIB_BYTES),
            budget: 40 * GIB_BYTES,
            floor: 35 * GIB_BYTES,
            ..Default::default()
        });
        let disk = dedicated_with(&store);
        assert_eq!(
            disk.control(stat(100, 50), Instant::now()).await,
            ControlOutcome::Stepped {
                shortfall_kb: 11 * GIB,
                evicted_kb: 5 * GIB
            }
        );
        assert_eq!(disk.evictable_kb().await, 0);
    }

    #[nativelink_test]
    async fn no_controller_without_leases() {
        let store = Cache::holding(40 * GIB_BYTES, 40 * GIB_BYTES);
        let disk = dedicated_with(&store);
        disk.set_controls(false);
        assert_eq!(
            disk.control(stat(100, 10), Instant::now()).await,
            ControlOutcome::Off
        );
        assert_eq!(store.bytes.load(Ordering::Relaxed), 40 * GIB_BYTES);
    }

    /// Without an advertisement the controller keeps only the reserve, the
    /// floor and what admitted actions may still write: it does not stop
    /// at a room of 0, below the floor.
    #[nativelink_test]
    async fn without_an_advertisement_the_floor_stays_free() {
        let store = Cache::holding(40 * GIB_BYTES, 40 * GIB_BYTES);
        let disk = accountant(DiskSettings::default(), vec![store.clone()]);
        disk.admit(
            &OperationId::default(),
            2 * GIB,
            false,
            None,
            false,
            wrote(0),
        )
        .unwrap();
        // 100 GiB volume, reserve 5, 7 free: the 2 GiB still to write and
        // the floor want 1 GiB more.
        assert_eq!(
            disk.control(stat(100, 7), Instant::now()).await,
            ControlOutcome::Stepped {
                shortfall_kb: GIB,
                evicted_kb: GIB
            }
        );
    }

    /// The guard's evict-now takes what the action is short of from the
    /// caches at once, without waiting for the next turn.
    #[nativelink_test]
    async fn the_guard_can_make_room_at_once() {
        let store = Cache::holding(40 * GIB_BYTES, 40 * GIB_BYTES);
        let disk = dedicated_with(&store);
        disk.make_room(5 * GIB, Duration::ZERO).await;
        assert_eq!(store.bytes.load(Ordering::Relaxed), 35 * GIB_BYTES);
        disk.set_controls(false);
        disk.make_room(5 * GIB, Duration::ZERO).await;
        assert_eq!(
            store.bytes.load(Ordering::Relaxed),
            35 * GIB_BYTES,
            "not without leases"
        );
    }

    /// The pod's own limit binds, the caches hold only what they may not
    /// evict, and free space no longer covers what admitted actions may
    /// still write: the action furthest past its reservation is asked to
    /// end, one at a time.
    #[nativelink_test]
    async fn the_pressure_kill_takes_the_action_furthest_over() {
        let store = Arc::new(Cache {
            bytes: AtomicU64::new(80 * GIB_BYTES),
            budget: 80 * GIB_BYTES,
            floor: 80 * GIB_BYTES,
            ..Default::default()
        });
        let disk = accountant(
            DiskSettings {
                limit_kb: Some(100 * GIB),
                ..Default::default()
            },
            vec![store.clone()],
        );
        let admit = |reserved_gib: u64, written_gib: u64| {
            let operation_id = OperationId::default();
            disk.admit(
                &operation_id,
                reserved_gib * GIB,
                false,
                None,
                false,
                wrote(written_gib),
            )
            .unwrap();
            operation_id
        };
        let little = admit(1, 5);
        let most = admit(0, 8);
        let _within = admit(10, 2);
        // The node has 500 GiB free; the limit leaves 100 - 80 - 15 = 5,
        // the reserve alone.
        let node = stat(1000, 500);
        // Nothing is killed for a scheduler that would rerun it at the same
        // size.
        assert_eq!(disk.pressure_kill(node).await, None);
        disk.set_scheduler_property(Some("disk_kb"));
        assert_eq!(
            disk.pressure_kill(node).await.map(|(op, ..)| op),
            Some(most.clone())
        );
        assert_eq!(disk.pressure_kill(node).await, None, "one at a time");
        disk.release(&most);
        // 100 - 80 - 7 = 13 free, 8 still to write for the third, 5 kept:
        // exactly enough, so nothing more is killed.
        assert_eq!(disk.pressure_kill(node).await, None);
        let _bigger = admit(3, 0);
        assert_eq!(
            disk.pressure_kill(node).await.map(|(op, ..)| op),
            Some(little)
        );
    }

    #[nativelink_test]
    async fn no_pressure_kill_for_a_neighbour_or_while_the_caches_can_give() {
        let full_store = |floor| {
            Arc::new(Cache {
                bytes: AtomicU64::new(80 * GIB_BYTES),
                budget: 80 * GIB_BYTES,
                floor,
                ..Default::default()
            })
        };
        let limited = |store: Arc<Cache>| {
            accountant(
                DiskSettings {
                    limit_kb: Some(100 * GIB),
                    ..Default::default()
                },
                vec![store],
            )
        };
        // Something else filled the node's disk: the limit does not bind.
        let disk = limited(full_store(80 * GIB_BYTES));
        disk.set_scheduler_property(Some("disk_kb"));
        disk.admit(&OperationId::default(), 0, false, None, false, wrote(8))
            .unwrap();
        assert_eq!(disk.pressure_kill(stat(1000, 1)).await, None);
        // The store still has 10 GiB it may evict.
        let disk = limited(full_store(70 * GIB_BYTES));
        disk.set_scheduler_property(Some("disk_kb"));
        disk.admit(&OperationId::default(), 0, false, None, false, wrote(8))
            .unwrap();
        assert_eq!(disk.pressure_kill(stat(1000, 500)).await, None);
        // No limit at all: nothing is this worker's to settle.
        let disk = accountant(DiskSettings::default(), vec![full_store(80 * GIB_BYTES)]);
        disk.set_scheduler_property(Some("disk_kb"));
        disk.admit(&OperationId::default(), 0, false, None, false, wrote(8))
            .unwrap();
        assert_eq!(disk.pressure_kill(stat(100, 1)).await, None);
    }

    /// An action whose command has ended is uploading or cleaning up; a
    /// kill shortens neither, and asked of it would hold back every other.
    #[nativelink_test]
    async fn the_pressure_kill_passes_over_an_action_past_its_command() {
        let store = Arc::new(Cache {
            bytes: AtomicU64::new(80 * GIB_BYTES),
            budget: 80 * GIB_BYTES,
            floor: 80 * GIB_BYTES,
            ..Default::default()
        });
        let disk = accountant(
            DiskSettings {
                limit_kb: Some(100 * GIB),
                ..Default::default()
            },
            vec![store],
        );
        disk.set_scheduler_property(Some("disk_kb"));
        let uploading = wrote(12);
        uploading.mark_executed();
        disk.admit(&OperationId::default(), 0, false, None, false, uploading)
            .unwrap();
        let running = OperationId::default();
        disk.admit(&running, 2, false, None, false, wrote(3))
            .unwrap();
        let _within = disk.admit(
            &OperationId::default(),
            10 * GIB,
            false,
            None,
            false,
            wrote(0),
        );
        assert_eq!(
            disk.pressure_kill(stat(1000, 500)).await.map(|(op, ..)| op),
            Some(running),
            "the running action, though the uploading one wrote more"
        );
    }

    /// The kill waits for the caches only while they can still cover the
    /// shortfall: a gigabyte left to evict against an eight-gigabyte
    /// shortfall does not hold it back, ten do.
    #[nativelink_test]
    async fn the_pressure_kill_fires_once_the_caches_cannot_cover_the_shortfall() {
        let shortfall_with = |floor_gib: u64| {
            let store = Arc::new(Cache {
                bytes: AtomicU64::new(80 * GIB_BYTES),
                budget: 80 * GIB_BYTES,
                floor: floor_gib * GIB_BYTES,
                ..Default::default()
            });
            let disk = accountant(
                DiskSettings {
                    limit_kb: Some(100 * GIB),
                    ..Default::default()
                },
                vec![store],
            );
            disk.set_scheduler_property(Some("disk_kb"));
            // 80 in the store and 15 written: 5 free under the limit, the
            // reserve alone, with 8 still to write for the third action.
            disk.admit(&OperationId::default(), GIB, false, None, false, wrote(5))
                .unwrap();
            disk.admit(&OperationId::default(), 0, false, None, false, wrote(8))
                .unwrap();
            disk.admit(
                &OperationId::default(),
                10 * GIB,
                false,
                None,
                false,
                wrote(2),
            )
            .unwrap();
            disk
        };
        let one_left = shortfall_with(79);
        assert!(one_left.pressure_kill(stat(1000, 500)).await.is_some());
        let ten_left = shortfall_with(70);
        assert_eq!(ten_left.pressure_kill(stat(1000, 500)).await, None);
    }

    /// A cache whose first count waits until it is let go, as the store's
    /// does while a large eviction holds the map's lock.
    #[derive(Debug)]
    struct StalledCache {
        entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl DiskConsumer for StalledCache {
        fn path(&self) -> String {
            "/cache".to_string()
        }
        fn bytes(&self) -> u64 {
            let entered = self.entered.lock().unwrap().take();
            if let Some(entered) = entered {
                entered.send(()).unwrap();
                self.gate.lock().unwrap().recv().unwrap();
            }
            0
        }
        fn configured_budget(&self) -> u64 {
            0
        }
        fn set_budget(&self, _bytes: u64) {}
        fn evict_to(&self, _target: u64) -> BoxFuture<'_, u64> {
            Box::pin(core::future::ready(0))
        }
        fn evictable_bytes(&self) -> BoxFuture<'_, u64> {
            Box::pin(core::future::ready(0))
        }
        fn deletes_in_flight(&self) -> u64 {
            0
        }
    }

    /// A cache's count is read before the admitted actions' lock is taken:
    /// while one admission waits on a stalled count, another action's
    /// cleanup does not wait behind it.
    #[test]
    fn a_stalled_cache_count_does_not_hold_the_admitted_actions() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let disk = accountant(
            DiskSettings {
                limit_kb: Some(100 * GIB),
                ..Default::default()
            },
            vec![Arc::new(StalledCache {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                gate: std::sync::Mutex::new(gate_rx),
            })],
        );
        let earlier = OperationId::default();
        disk.admit(&earlier, 0, false, None, false, wrote(0))
            .unwrap();
        let released = core::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                disk.admit(
                    &OperationId::default(),
                    GIB,
                    false,
                    Some(stat(1000, 500)),
                    false,
                    wrote(0),
                )
                .unwrap();
            });
            entered_rx.recv().unwrap();
            scope.spawn(|| {
                disk.release(&earlier);
                released.store(true, Ordering::Release);
            });
            let give_up = Instant::now() + Duration::from_secs(5);
            while !released.load(Ordering::Acquire) && Instant::now() < give_up {
                std::thread::yield_now();
            }
            let in_time = released.load(Ordering::Acquire);
            gate_tx.send(()).unwrap();
            assert!(in_time, "the cleanup waited on the stalled count");
        });
    }

    /// A filesystem store's evicted blobs still queued for their rename are
    /// deletes the controller waits for after a step. The test holds one
    /// blob's path, which the rename needs, as a busy evictor would.
    #[nativelink_test]
    async fn the_controller_waits_for_queued_cleanups() -> Result<(), nativelink_error::Error> {
        use nativelink_config::stores::{EvictionPolicy, FilesystemSpec};
        use nativelink_store::filesystem_store::{FileEntry, FilesystemStore};
        use nativelink_util::common::{DigestInfo, make_temp_path};
        use nativelink_util::store_trait::{StoreKey, StoreLike};

        let store = FilesystemStore::new(&FilesystemSpec {
            content_path: make_temp_path("content_path"),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?;
        let blob = |n: u8| DigestInfo::new([n; 32], 5);
        let disk = accountant(
            DiskSettings {
                dedicated: true,
                ..Default::default()
            },
            vec![store.clone()],
        );
        disk.set_action_room_kb(disk.derived_action_room_kb(stat(100, 100)));
        store.update_oneshot(blob(1), "first".into()).await?;
        let now = Instant::now();
        assert!(matches!(
            disk.control(stat(100, 50), now).await,
            ControlOutcome::Stepped { .. }
        ));
        // Back to no byte budget, so only the count evicts.
        store.set_max_bytes(0);

        store.update_oneshot(blob(2), "other".into()).await?;
        let held = store
            .get_evicting_map()
            .get(&StoreKey::from(blob(2)))
            .await
            .expect("the second blob is in the store");
        let path = held.get_encoded_file_path().read().await;
        // Evicts the second blob, whose rename waits for the path.
        store.update_oneshot(blob(3), "third".into()).await?;
        assert_eq!(DiskConsumer::deletes_in_flight(&*store), 1);
        assert_eq!(
            disk.control(stat(100, 50), now + Duration::from_secs(1))
                .await,
            ControlOutcome::Waiting
        );

        drop(path);
        drop(held);
        store.get_evicting_map().settled().await;
        while DiskConsumer::deletes_in_flight(&*store) != 0 {
            tokio::task::yield_now().await;
        }
        assert_ne!(
            disk.control(stat(100, 61), now + Duration::from_secs(2))
                .await,
            ControlOutcome::Waiting
        );
        Ok(())
    }
}
