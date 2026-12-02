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

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use nativelink_worker::cgroup_leaf::{
    CgroupFs, Delegated, LeafCounters, LeafEnd, LeafPool, LeafStall, RealFs, Refusal, Takeover,
    delegate, leaf_end, memory_figure_kb, near_own_limit, parse_full_total, parse_procs,
    read_stall,
};
use nativelink_worker::running_actions_manager::bound_kill_escalates;

const GIB_KB: u64 = 1024 * 1024;
/// What the actions' bound keeps back for the worker at most.
const RESERVE_KB: u64 = 512 * 1024;

/// A cgroup tree in a temporary directory: every call goes to the real
/// filesystem, writes are recorded, and a write or `mkdir` can be made to
/// fail with a given kind a given number of times.
struct FakeFs {
    writes: Mutex<Vec<(PathBuf, String)>>,
    failures: Mutex<Vec<(&'static str, io::ErrorKind, usize)>>,
}

impl FakeFs {
    const fn new() -> Self {
        Self {
            writes: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
        }
    }

    /// The call on a path ending in `suffix` fails `times` times.
    fn fail(self, suffix: &'static str, kind: io::ErrorKind, times: usize) -> Self {
        self.failures.lock().unwrap().push((suffix, kind, times));
        self
    }

    fn injected(&self, path: &Path) -> Option<io::Error> {
        let mut failures = self.failures.lock().unwrap();
        let failure = failures
            .iter_mut()
            .find(|(suffix, _, times)| *times > 0 && path.ends_with(suffix))?;
        failure.2 -= 1;
        Some(io::Error::from(failure.1))
    }

    fn written(&self, suffix: &str) -> Vec<String> {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.ends_with(suffix))
            .map(|(_, contents)| contents.clone())
            .collect()
    }
}

impl CgroupFs for FakeFs {
    fn read(&self, path: &Path) -> io::Result<String> {
        RealFs.read(path)
    }
    fn write(&self, path: &Path, contents: &str) -> io::Result<()> {
        if let Some(err) = self.injected(path) {
            return Err(err);
        }
        self.writes
            .lock()
            .unwrap()
            .push((path.to_path_buf(), contents.to_string()));
        RealFs.write(path, contents)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        if let Some(err) = self.injected(path) {
            return Err(err);
        }
        RealFs.create_dir(path)?;
        // A new cgroup comes with its files.
        cgroup(path, &[], Some("max"));
        leaf_usage(path, 0);
        Ok(())
    }
    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_dir_all(path)
    }
    fn list_dirs(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        RealFs.list_dirs(path)
    }
    fn exists(&self, path: &Path) -> bool {
        RealFs.exists(path)
    }
}

/// Sets a fake leaf's memory: `anon_bytes` nobody can reclaim.
fn leaf_usage(dir: &Path, anon_bytes: u64) {
    std::fs::write(dir.join("memory.current"), anon_bytes.to_string()).unwrap();
    std::fs::write(dir.join("memory.stat"), format!("anon {anon_bytes}\n")).unwrap();
    std::fs::write(dir.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
    std::fs::write(dir.join("cpu.stat"), "usage_usec 0\n").unwrap();
}

/// Writes a cgroup's files into `dir`.
fn cgroup(dir: &Path, procs: &[u32], memory_max: Option<&str>) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("cgroup.controllers"),
        "cpuset cpu io memory pids\n",
    )
    .unwrap();
    let procs: Vec<String> = procs.iter().map(ToString::to_string).collect();
    std::fs::write(dir.join("cgroup.procs"), procs.join("\n")).unwrap();
    std::fs::write(dir.join("cgroup.subtree_control"), "").unwrap();
    if let Some(memory_max) = memory_max {
        std::fs::write(dir.join("memory.max"), memory_max).unwrap();
    }
}

fn take(fs: &FakeFs, mount_root: &Path, own: &Path, ours: &[u32]) -> Result<Delegated, Refusal> {
    let ours: HashSet<u32> = ours.iter().copied().collect();
    delegate(
        fs,
        &Takeover {
            mount_root,
            own,
            ours: &ours,
            overhead_kb: 2 * GIB_KB,
        },
    )
}

/// The mount root and, under it, the worker's cgroup with an 8 GiB limit
/// holding `procs`.
fn container(procs: &[u32]) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let mount_root = dir.path().to_path_buf();
    cgroup(&mount_root, &[], None);
    let own = mount_root.join("pod").join("container");
    cgroup(&own, procs, Some(&(8 * GIB_KB * 1024).to_string()));
    (dir, mount_root, own)
}

#[test]
fn delegation_moves_every_process_and_bounds_the_actions() {
    let (_dir, mount_root, own) = container(&[1, 7]);
    let fs = FakeFs::new();
    let delegated = take(&fs, &mount_root, &own, &[1, 7, 0]).unwrap();
    assert_eq!(delegated.root, own);
    assert_eq!(delegated.actions, own.join("actions"));
    assert_eq!(delegated.bound_kb, Some(8 * GIB_KB - RESERVE_KB));
    assert_eq!(fs.written("worker/cgroup.procs"), ["1", "7"]);
    assert_eq!(fs.written("container/cgroup.subtree_control"), ["+memory"]);
    assert_eq!(fs.written("actions/cgroup.subtree_control"), ["+memory"]);
    assert_eq!(
        fs.written("actions/memory.max"),
        [((8 * GIB_KB - RESERVE_KB) * 1024).to_string()]
    );
}

/// The bound keeps back a small reserve for the worker process, not the
/// whole overhead the advertised memory is sized by: an action alone at the
/// worker's whole reservation with its headroom (22 GiB of a 24 GiB
/// container advertising 2 GiB less) fits under it, as it fits the
/// container without leaves. An overhead below the reserve is kept whole.
#[test]
fn the_bound_keeps_back_a_small_reserve_not_the_whole_overhead() {
    let bound_with = |overhead_kb: u64| {
        let (_dir, mount_root, own) = container(&[1]);
        std::fs::write(own.join("memory.max"), (24 * GIB_KB * 1024).to_string()).unwrap();
        delegate(
            &FakeFs::new(),
            &Takeover {
                mount_root: &mount_root,
                own: &own,
                ours: &HashSet::from([1]),
                overhead_kb,
            },
        )
        .unwrap()
        .bound_kb
    };
    assert_eq!(bound_with(2 * GIB_KB), Some(24 * GIB_KB - RESERVE_KB));
    assert_eq!(bound_with(256 * 1024), Some(24 * GIB_KB - 256 * 1024));
}

#[test]
fn a_limit_above_the_cgroup_bounds_the_actions() {
    let (_dir, mount_root, own) = container(&[1]);
    std::fs::write(own.join("memory.max"), "max").unwrap();
    std::fs::write(
        own.parent().unwrap().join("memory.max"),
        (4 * GIB_KB * 1024).to_string(),
    )
    .unwrap();
    let fs = FakeFs::new();
    let delegated = take(&fs, &mount_root, &own, &[1]).unwrap();
    assert_eq!(delegated.bound_kb, Some(4 * GIB_KB - RESERVE_KB));
}

#[test]
fn without_a_limit_the_actions_are_unbounded() {
    let (_dir, mount_root, own) = container(&[1]);
    std::fs::write(own.join("memory.max"), "max").unwrap();
    let fs = FakeFs::new();
    let delegated = take(&fs, &mount_root, &own, &[1]).unwrap();
    assert_eq!(delegated.bound_kb, None);
    assert!(fs.written("actions/memory.max").is_empty());
}

#[test]
fn the_hierarchy_root_is_never_delegated() {
    let (_dir, mount_root, _own) = container(&[]);
    let fs = FakeFs::new();
    assert_eq!(
        take(&fs, &mount_root, &mount_root, &[1]),
        Err(Refusal::HierarchyRoot)
    );
    assert!(fs.writes.lock().unwrap().is_empty());
}

#[test]
fn a_shared_cgroup_is_refused() {
    let (_dir, mount_root, own) = container(&[1, 99]);
    let fs = FakeFs::new();
    assert_eq!(
        take(&fs, &mount_root, &own, &[1]),
        Err(Refusal::Shared { pid: 99 })
    );
    assert!(fs.writes.lock().unwrap().is_empty());
    assert!(!own.join("worker").exists());
}

#[test]
fn a_restarted_worker_takes_its_parent_and_sweeps() {
    let (_dir, mount_root, own) = container(&[]);
    cgroup(&own.join("worker"), &[5], None);
    cgroup(&own.join("actions"), &[], None);
    cgroup(&own.join("actions").join("s0"), &[40], None);
    cgroup(&own.join("actions").join("s1"), &[], None);
    let fs = FakeFs::new();
    let delegated = take(&fs, &mount_root, &own.join("worker"), &[5]).unwrap();
    assert_eq!(delegated.root, own);
    assert_eq!(delegated.swept, 2);
    assert_eq!(fs.written("s0/cgroup.kill"), ["1"]);
    assert!(!own.join("actions").join("s0").exists());
    assert!(!own.join("worker").join("worker").exists());
}

#[test]
fn each_delegation_failure_keeps_the_sampler() {
    let (_dir, mount_root, own) = container(&[1]);
    std::fs::remove_file(own.join("cgroup.controllers")).unwrap();
    assert_eq!(
        take(&FakeFs::new(), &mount_root, &own, &[1]),
        Err(Refusal::NotCgroupV2)
    );

    let (_dir, mount_root, own) = container(&[1]);
    std::fs::write(own.join("cgroup.controllers"), "cpu pids\n").unwrap();
    assert_eq!(
        take(&FakeFs::new(), &mount_root, &own, &[1]),
        Err(Refusal::NoMemoryController)
    );

    let (_dir, mount_root, own) = container(&[1]);
    let fs = FakeFs::new().fail("container/worker", io::ErrorKind::ReadOnlyFilesystem, 1);
    assert_eq!(take(&fs, &mount_root, &own, &[1]), Err(Refusal::ReadOnly));

    let (_dir, mount_root, own) = container(&[1]);
    let fs = FakeFs::new().fail("actions/memory.max", io::ErrorKind::PermissionDenied, 1);
    assert!(matches!(
        take(&fs, &mount_root, &own, &[1]),
        Err(Refusal::Failed { .. })
    ));
}

#[test]
fn ebusy_is_retried_then_given_up() {
    let (_dir, mount_root, own) = container(&[1]);
    let fs = FakeFs::new().fail(
        "container/cgroup.subtree_control",
        io::ErrorKind::ResourceBusy,
        4,
    );
    assert!(take(&fs, &mount_root, &own, &[1]).is_ok());
    // Every pass moved everything again.
    assert_eq!(fs.written("worker/cgroup.procs").len(), 5);

    let (_dir, mount_root, own) = container(&[1]);
    let fs = FakeFs::new().fail(
        "container/cgroup.subtree_control",
        io::ErrorKind::ResourceBusy,
        5,
    );
    assert_eq!(take(&fs, &mount_root, &own, &[1]), Err(Refusal::Busy));
}

#[test]
fn pinning_the_cgroup_dir_keeps_the_capacity_reads_at_the_taken_cgroup() {
    let dir = PathBuf::from("/sys/fs/cgroup/taken-for-this-test");
    nativelink_worker::capacity::pin_cgroup_dir(dir.clone());
    assert_eq!(nativelink_worker::capacity::cgroup_dir(), dir);
}

#[test]
fn written_outputs_are_not_counted_and_mapped_files_are() {
    const MIB: u64 = 1024 * 1024;
    // 10 MiB anonymous, 200 MiB of page cache of which 20 MiB is mapped, and
    // 2 MiB of slab of which half is reclaimable.
    let stat = format!(
        "anon {}\nfile {}\nactive_file {}\ninactive_file {}\nfile_mapped {}\nslab_reclaimable {}\n",
        10 * MIB,
        200 * MIB,
        150 * MIB,
        50 * MIB,
        20 * MIB,
        MIB
    );
    let current = 212 * MIB;
    assert_eq!(memory_figure_kb(&stat, current, 0), 31 * 1024);
    assert_eq!(memory_figure_kb(&stat, current, 4 * MIB), 35 * 1024);
}

#[test]
fn a_leftover_past_64_mib_retires_the_leaf() {
    let dir = tempfile::tempdir().unwrap();
    let actions = dir.path().join("actions");
    cgroup(&actions, &[], Some("max"));
    let pool = LeafPool::new(FakeFs::new(), actions);
    let (first, _) = pool.take(None).unwrap();
    assert!(pool.give_back(first.clone()));
    leaf_usage(&first, 100 * 1024 * 1024);
    let (second, start) = pool.take(None).unwrap();
    assert_ne!(second, first, "a leaf holding 100 MiB is not handed on");
    assert!(!first.exists(), "the retired leaf is removed");
    assert_eq!(start.memory_kb, 0);
}

#[test]
fn a_small_leftover_is_the_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let actions = dir.path().join("actions");
    cgroup(&actions, &[], Some("max"));
    let pool = LeafPool::new(FakeFs::new(), actions);
    let (first, _) = pool.take(None).unwrap();
    assert!(pool.give_back(first.clone()));
    leaf_usage(&first, 8 * 1024 * 1024);
    let (again, start) = pool.take(None).unwrap();
    assert_eq!(again, first);
    assert_eq!(start.memory_kb, 8 * 1024);
}

#[test]
fn a_leaf_whose_limit_stays_is_not_reused() {
    let dir = tempfile::tempdir().unwrap();
    let actions = dir.path().join("actions");
    cgroup(&actions, &[], Some("max"));
    let pool = LeafPool::new(
        FakeFs::new().fail("s0/memory.max", io::ErrorKind::PermissionDenied, 1),
        actions,
    );
    let (leaf, _) = pool.take(None).unwrap();
    assert!(!pool.give_back(leaf.clone()));
    assert_eq!(pool.free_len(), 0);
    assert!(!leaf.exists(), "the leaf is removed");
}

#[test]
fn the_leafs_own_oom_count_tells_its_limit_from_one_above() {
    let start = LeafCounters {
        oom: 1,
        oom_kill: 3,
        ..LeafCounters::default()
    };
    let at = |oom, oom_kill| LeafCounters {
        oom,
        oom_kill,
        ..LeafCounters::default()
    };
    assert_eq!(leaf_end(start, at(1, 3)), LeafEnd::NoKernelKill);
    assert_eq!(
        leaf_end(start, at(2, 3)),
        LeafEnd::OwnLimit,
        "an allocation refused at its own limit, with no kill"
    );
    assert_eq!(leaf_end(start, at(2, 4)), LeafEnd::OwnLimit);
    assert_eq!(leaf_end(start, at(1, 5)), LeafEnd::AboveTheLeaf);
}

#[test]
fn the_bounds_own_oom_count_tells_a_refusal_there_from_a_kill() {
    let start = LeafCounters {
        oom: 1,
        oom_kill: 3,
        bound_oom: 7,
        ..LeafCounters::default()
    };
    let at = |oom, oom_kill, bound_oom| LeafCounters {
        oom,
        oom_kill,
        bound_oom,
        ..LeafCounters::default()
    };
    assert_eq!(
        leaf_end(start, at(1, 3, 8)),
        LeafEnd::RefusedAtTheBound,
        "an allocation refused at the bound, with no kill"
    );
    assert_eq!(leaf_end(start, at(1, 4, 8)), LeafEnd::AboveTheLeaf);
    assert_eq!(leaf_end(start, at(2, 3, 8)), LeafEnd::OwnLimit);
    assert_eq!(leaf_end(start, at(1, 3, 7)), LeafEnd::NoKernelKill);
}

#[test]
fn a_bound_kill_escalates_the_unreserved_and_those_over_their_line() {
    assert!(bound_kill_escalates(None, 0, false));
    assert!(bound_kill_escalates(Some((1000, 1200)), 1300, false));
    assert!(!bound_kill_escalates(Some((1000, 1200)), 1100, false));
    assert!(!bound_kill_escalates(Some((1000, 1200)), 0, false));
}

/// An action alone under the bound filled it itself, whatever its last
/// sample read: a fill that fast is between samples.
#[test]
fn a_bound_kill_of_an_action_alone_there_escalates() {
    assert!(bound_kill_escalates(Some((1000, 1200)), 0, true));
    assert!(bound_kill_escalates(Some((1000, 1200)), 1100, true));
}

#[test]
fn a_leaf_beside_a_populated_one_is_not_alone() {
    let dir = tempfile::tempdir().unwrap();
    let actions = dir.path().join("actions");
    cgroup(&actions, &[], Some("max"));
    let pool = LeafPool::new(FakeFs::new(), actions);
    let (ours, _) = pool.take(None).unwrap();
    let (other, _) = pool.take(None).unwrap();
    std::fs::write(ours.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
    assert!(
        !pool.another_leaf_populated(&ours),
        "an idle leaf holds no one"
    );
    std::fs::write(other.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
    assert!(pool.another_leaf_populated(&ours));
    std::fs::remove_file(other.join("cgroup.events")).unwrap();
    assert!(
        pool.another_leaf_populated(&ours),
        "a leaf it cannot read may hold one"
    );
}

#[test]
fn a_leaf_stall_is_read_from_its_growth_not_its_average() {
    let second = core::time::Duration::from_secs(1);
    let mut stall = LeafStall::new(50, 4 * second);
    let start = tokio::time::Instant::now();
    let at = |seconds: u64| start + second * u32::try_from(seconds).unwrap();
    // A reused leaf: its total already holds a long stall of the last action.
    assert!(!stall.observe(900_000_000, true, at(0)));
    assert!(
        !stall.observe(900_000_000, true, at(2)),
        "no growth, no stall"
    );
    // Stalled 75% of each two-second tick from here on.
    let mut total = 900_000_000;
    let mut killed_at = None;
    for tick in 2..=5 {
        total += 1_500_000;
        if stall.observe(total, true, at(2 * tick)) {
            killed_at = Some(2 * tick);
            break;
        }
    }
    assert_eq!(
        killed_at,
        Some(8),
        "four seconds after the first stalled tick, seen at 4 s"
    );
}

#[test]
fn a_stall_below_its_own_limit_kills_nothing() {
    let second = core::time::Duration::from_secs(1);
    let mut stall = LeafStall::new(50, second);
    let start = tokio::time::Instant::now();
    let mut total = 0;
    for tick in 0..10u32 {
        total += 2_000_000;
        assert!(!stall.observe(total, false, start + second * (2 * tick)));
    }
}

#[test]
fn a_stall_reading_parses_its_total_and_the_leafs_own_limit() {
    let pressure = "some avg10=1.00 avg60=0.50 avg300=0.10 total=900\nfull avg10=0.50 avg60=0.20 avg300=0.05 total=456\n";
    assert_eq!(parse_full_total(pressure), Some(456));
    assert!(near_own_limit(95, "100\n"));
    assert!(!near_own_limit(80, "100\n"));
    assert!(!near_own_limit(1 << 40, "max\n"), "no limit of its own");
}

#[test]
fn page_cache_does_not_put_a_leaf_near_its_limit() {
    const MIB: u64 = 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let leaf = dir.path();
    std::fs::write(
        leaf.join("memory.pressure"),
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=9\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=7\n",
    )
    .unwrap();
    std::fs::write(leaf.join("memory.max"), (64 * MIB).to_string()).unwrap();
    // 60 MiB charged, 58 MiB of it the page cache of written outputs.
    std::fs::write(leaf.join("memory.current"), (60 * MIB).to_string()).unwrap();
    std::fs::write(
        leaf.join("memory.stat"),
        format!(
            "anon {}\nactive_file {}\ninactive_file {}\n",
            2 * MIB,
            30 * MIB,
            28 * MIB
        ),
    )
    .unwrap();
    assert_eq!(read_stall(leaf), Some((7, false)));
}

#[test]
fn procs_are_parsed_one_per_line() {
    assert_eq!(parse_procs("1\n27\n\n300\n"), [1, 27, 300]);
    assert!(parse_procs("").is_empty());
}

#[cfg(target_os = "linux")]
mod live {
    use std::io::{BufRead, BufReader};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;

    use nativelink_error::Error;
    use nativelink_macro::nativelink_test;
    use nativelink_worker::cgroup_leaf::{
        LeafCounters, LeafLease, LeafPool, is_in, join_in_child, open_join, read_counters,
    };

    use super::*;

    const MOUNT_ROOT: &str = "/sys/fs/cgroup";

    /// A cgroup of its own under the root the Linux gate took over, ended
    /// and removed with what it holds when dropped.
    struct TestCgroup {
        root: PathBuf,
        pool: Arc<LeafPool>,
    }

    impl Drop for TestCgroup {
        fn drop(&mut self) {
            remove_tree(&self.root);
        }
    }

    fn remove_tree(dir: &Path) {
        for child in RealFs.list_dirs(dir).unwrap_or_default() {
            remove_tree(&child);
        }
        drop(std::fs::write(dir.join("cgroup.kill"), "1"));
        drop(std::fs::remove_dir(dir));
    }

    /// `None`, after checking what the mode promises, unless the gate set
    /// `NL_TEST_CGROUP=delegated`. Read-only, delegation must say so.
    fn test_cgroup(name: &str) -> Option<TestCgroup> {
        match std::env::var("NL_TEST_CGROUP").as_deref() {
            Ok("delegated") => {}
            Ok("read-only") => {
                let own = PathBuf::from(MOUNT_ROOT);
                let ours: HashSet<u32> =
                    parse_procs(&std::fs::read_to_string(own.join("cgroup.procs")).unwrap())
                        .into_iter()
                        .collect();
                let refused = delegate(
                    &RealFs,
                    &Takeover {
                        mount_root: Path::new(MOUNT_ROOT),
                        own: &own,
                        ours: &ours,
                        overhead_kb: 0,
                    },
                );
                assert_eq!(refused, Err(Refusal::ReadOnly));
                return None;
            }
            _ => {
                eprintln!("SKIP: NL_TEST_CGROUP is not set");
                return None;
            }
        }
        let root = PathBuf::from(MOUNT_ROOT).join(format!("t-{name}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let delegated = delegate(
            &RealFs,
            &Takeover {
                mount_root: Path::new(MOUNT_ROOT),
                own: &root,
                ours: &HashSet::new(),
                overhead_kb: 0,
            },
        )
        .unwrap();
        Some(TestCgroup {
            root,
            pool: Arc::new(LeafPool::new(RealFs, delegated.actions)),
        })
    }

    /// `script` under `bash -c` (dash has no job control without a
    /// terminal), joined to `leaf` as the worker joins an action, with its
    /// first line of output read.
    fn spawn_in(leaf: &Path, script: &str) -> (Child, String) {
        let fd = open_join(leaf).unwrap();
        let raw = fd.as_raw_fd();
        let mut command = Command::new("bash");
        command.arg("-c").arg(script).stdout(Stdio::piped());
        // SAFETY: the hook is the worker's own, async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                join_in_child(raw);
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        drop(fd);
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        (child, line.trim().to_string())
    }

    #[test]
    fn a_set_m_job_and_a_setsid_daemon_are_in_the_leaf() {
        let Some(cgroup) = test_cgroup("setm") else {
            return;
        };
        let leaf = cgroup.pool.take(None).unwrap().0;
        let (mut child, ready) = spawn_in(
            &leaf,
            "set -m; sleep 300 & setsid sleep 300 & echo ready; wait",
        );
        assert_eq!(ready, "ready");
        let procs = parse_procs(&std::fs::read_to_string(leaf.join("cgroup.procs")).unwrap());
        assert!(procs.len() >= 3, "{procs:?}");
        assert!(procs.iter().all(|pid| is_in(*pid, &leaf)), "{procs:?}");
        let groups: HashSet<String> = procs
            .iter()
            .filter_map(|pid| {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                stat.rsplit(')')
                    .next()?
                    .split_whitespace()
                    .nth(2)
                    .map(String::from)
            })
            .collect();
        assert!(
            groups.len() >= 2,
            "the job left the shell's group: {groups:?}"
        );
        assert!(cgroup.pool.give_back(leaf.clone()));
        assert_eq!(
            std::fs::read_to_string(leaf.join("cgroup.procs"))
                .unwrap()
                .trim(),
            ""
        );
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        assert_eq!(
            cgroup.pool.take(None).unwrap().0,
            leaf,
            "the leaf is reused"
        );
    }

    #[test]
    fn sigterm_reaches_every_process_in_the_leaf() {
        let Some(cgroup) = test_cgroup("term") else {
            return;
        };
        let leaf = cgroup.pool.take(None).unwrap().0;
        let (mut child, _) = spawn_in(
            &leaf,
            "set -m; sleep 300 & setsid sleep 300 & echo ready; wait",
        );
        assert!(nativelink_worker::cgroup_leaf::signal_leaf(
            &leaf,
            libc::SIGTERM
        ));
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        let deadline = std::time::Instant::now() + core::time::Duration::from_secs(10);
        while !std::fs::read_to_string(leaf.join("cgroup.events"))
            .unwrap()
            .contains("populated 0")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "a process in the leaf outlived SIGTERM"
            );
            std::thread::yield_now();
        }
        assert!(
            !nativelink_worker::cgroup_leaf::signal_leaf(&leaf, libc::SIGKILL),
            "nothing is left to signal"
        );
    }

    const LIMIT_KB: u64 = 64 * 1024;

    #[test]
    fn a_namespaced_action_sees_its_leaf_as_root() {
        let Some(cgroup) = test_cgroup("cgns") else {
            return;
        };
        let leaf = cgroup.pool.take(None).unwrap().0;
        let fd = open_join(&leaf).unwrap();
        let raw = fd.as_raw_fd();
        let escape = cgroup.root.join("worker").join("cgroup.procs");
        let mut command = Command::new("bash");
        command
            .arg("-c")
            .arg(format!(
                "echo \"$(sed -n 's/^0:://p' /proc/self/cgroup) $( (echo 0 > {}) 2>/dev/null && echo escaped || echo contained)\"",
                escape.display()
            ))
            .stdout(Stdio::piped());
        // SAFETY: the worker's own hooks, in the order it adds them.
        unsafe {
            command.pre_exec(move || {
                join_in_child(raw);
                nativelink_worker::namespace_utils::configure_namespace_with_input_mounts(
                    false,
                    None,
                    c"/",
                    c"/",
                    &[],
                    true,
                )
            });
        }
        let output = command.output().unwrap();
        drop(fd);
        let line = String::from_utf8(output.stdout).unwrap();
        let (view, moved) = line.trim().split_once(' ').unwrap();
        assert_eq!(
            view, "/",
            "the action's cgroup namespace is rooted at its leaf"
        );
        let nsdelegate = std::fs::read_to_string("/proc/self/mounts")
            .unwrap()
            .lines()
            .any(|mount| {
                mount.contains(" /sys/fs/cgroup cgroup2 ") && mount.contains("nsdelegate")
            });
        if nsdelegate {
            assert_eq!(moved, "contained");
        } else {
            eprintln!("no nsdelegate on this host: the action {moved} its leaf");
        }
    }

    #[test]
    fn the_kernel_kills_at_the_leafs_limit() {
        let Some(cgroup) = test_cgroup("limit") else {
            return;
        };
        let leaf = cgroup.pool.take(Some(LIMIT_KB)).unwrap().0;
        assert_eq!(
            std::fs::read_to_string(leaf.join("memory.max"))
                .unwrap()
                .trim(),
            (LIMIT_KB * 1024).to_string()
        );
        if leaf.join("memory.swap.max").exists() {
            assert_eq!(
                std::fs::read_to_string(leaf.join("memory.swap.max"))
                    .unwrap()
                    .trim(),
                "0"
            );
        }
        let (mut child, _) = spawn_in(
            &leaf,
            "exec awk 'BEGIN { s = \"x\"; while (length(s) < 268435456) s = s s; print length(s) }'",
        );
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
        let events = std::fs::read_to_string(leaf.join("memory.events")).unwrap();
        assert!(events.contains("oom 1"), "{events}");
    }

    #[test]
    fn a_returned_leaf_holds_no_limit() {
        let Some(cgroup) = test_cgroup("reset") else {
            return;
        };
        let leaf = cgroup.pool.take(Some(LIMIT_KB)).unwrap().0;
        assert!(cgroup.pool.give_back(leaf.clone()));
        assert_eq!(
            std::fs::read_to_string(leaf.join("memory.max"))
                .unwrap()
                .trim(),
            "max"
        );
        let unlimited = cgroup.pool.take(None).unwrap().0;
        assert_eq!(unlimited, leaf);
        assert_eq!(
            std::fs::read_to_string(leaf.join("memory.max"))
                .unwrap()
                .trim(),
            "max"
        );
    }

    #[test]
    fn written_outputs_are_not_counted_as_memory() {
        let Some(cgroup) = test_cgroup("written") else {
            return;
        };
        let leaf = cgroup.pool.take(None).unwrap().0;
        let out = std::env::temp_dir().join(format!("leaf-written-{}", std::process::id()));
        let (mut child, _) = spawn_in(
            &leaf,
            &format!(
                "dd if=/dev/zero of={} bs=1M count=100 conv=fsync 2>/dev/null",
                out.display()
            ),
        );
        child.wait().unwrap();
        let current: u64 = std::fs::read_to_string(leaf.join("memory.current"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let counters = read_counters(&RealFs, &leaf).unwrap();
        std::fs::remove_file(&out).unwrap();
        assert!(
            current > 64 * 1024 * 1024,
            "the page cache is charged: {current}"
        );
        assert!(counters.memory_kb < 32 * 1024, "{counters:?}");
    }

    #[test]
    fn a_dev_shm_leftover_is_not_handed_on() {
        let Some(cgroup) = test_cgroup("shm") else {
            return;
        };
        let leaf = cgroup.pool.take(None).unwrap().0;
        let shm = format!("/dev/shm/leaf-leftover-{}", std::process::id());
        let (mut child, _) = spawn_in(&leaf, &format!("head -c 80M /dev/zero > {shm}"));
        child.wait().unwrap();
        assert!(cgroup.pool.give_back(leaf.clone()));
        let (next, start) = cgroup.pool.take(None).unwrap();
        std::fs::remove_file(&shm).unwrap();
        assert_ne!(
            next, leaf,
            "the next action does not inherit 80 MiB it cannot free"
        );
        assert!(start.memory_kb < 1024, "{start:?}");
    }

    #[test]
    fn the_worker_wide_rule_reads_the_actions_cgroup() {
        let Some(cgroup) = test_cgroup("pressure") else {
            return;
        };
        assert_eq!(
            nativelink_worker::running_actions_manager::monitored_pressure_file(Some(
                cgroup.pool.actions()
            )),
            Ok(cgroup.pool.actions().join("memory.pressure"))
        );
    }

    #[test]
    fn a_leaf_near_its_own_limit_reads_as_near() {
        let Some(cgroup) = test_cgroup("near") else {
            return;
        };
        let (leaf, _) = cgroup.pool.take(Some(LIMIT_KB)).unwrap();
        let (_, idle) = read_stall(&leaf).unwrap();
        assert!(!idle, "an empty leaf is not near its limit");
        // 59 MiB held by a dd blocked writing to a pipe nobody reads, in a
        // 64 MiB leaf.
        let (mut child, _) = spawn_in(
            &leaf,
            "dd if=/dev/zero bs=59M count=1 2>/dev/null | (head -c 1 >/dev/null; echo ready; sleep 300)",
        );
        let (_, near) = read_stall(&leaf).unwrap();
        assert!(cgroup.pool.give_back(leaf));
        child.wait().unwrap();
        assert!(near, "59 MiB of 64 is near the leaf's own limit");
    }

    #[nativelink_test]
    async fn a_pooled_process_runs_in_a_leaf_of_its_own() -> Result<(), Error> {
        use nativelink_worker::persistent_worker::{LiveWorker, WireFormat};
        let Some(cgroup) = test_cgroup("pooled") else {
            return Ok(());
        };
        let dir = tempfile::tempdir().unwrap();
        let worker = LiveWorker::spawn(
            Path::new("/bin/sh"),
            &["-c".to_string(), "sleep 300".to_string()],
            WireFormat::Json,
            dir.path(),
            &[],
            false,
            Some(&cgroup.pool),
        )?;
        let leaf = cgroup.pool.actions().join("p0");
        assert!(is_in(worker.pid().unwrap(), &leaf));
        assert_eq!(cgroup.pool.free_len(), 0, "not one of the reused leaves");
        drop(worker);
        tokio::time::timeout(core::time::Duration::from_secs(10), async {
            while leaf.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the pooled process's leaf goes with it");
        Ok(())
    }

    #[test]
    fn actions_die_before_the_worker() {
        let Some(cgroup) = test_cgroup("oomadj") else {
            return;
        };
        let leaf = cgroup.pool.take(None).unwrap().0;
        let (mut child, adj) = spawn_in(&leaf, "cat /proc/self/oom_score_adj");
        assert_eq!(adj, "1000");
        child.wait().unwrap();
    }

    #[nativelink_test]
    async fn a_cancelled_action_leaves_an_empty_leaf() -> Result<(), Error> {
        let Some(cgroup) = test_cgroup("cancel") else {
            return Ok(());
        };
        let leaf = cgroup.pool.take(None).unwrap().0;
        let (mut child, _) = spawn_in(&leaf, "sleep 300 & echo ready; wait");
        drop(LeafLease::new(
            cgroup.pool.clone(),
            leaf,
            LeafCounters::default(),
        ));
        tokio::time::timeout(core::time::Duration::from_secs(10), async {
            while cgroup.pool.free_len() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the dropped lease gives the leaf back");
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        Ok(())
    }
}
