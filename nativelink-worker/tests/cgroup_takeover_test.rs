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

//! The takeover of this test process's own cgroup. Alone in its binary: it
//! moves the process, and the capacity reads are pinned once per process.

#[cfg(target_os = "linux")]
mod live {
    use std::io;
    use std::path::{Path, PathBuf};

    use nativelink_worker::capacity::{cgroup_dir, memory_is_limited};
    use nativelink_worker::cgroup_leaf::{CgroupFs, RealFs, Refusal, delegate_live};

    /// The live tree, where bounding the actions fails.
    struct BoundFails;

    impl CgroupFs for BoundFails {
        fn read(&self, path: &Path) -> io::Result<String> {
            RealFs.read(path)
        }
        fn write(&self, path: &Path, contents: &str) -> io::Result<()> {
            if path.ends_with("actions/memory.max") {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            RealFs.write(path, contents)
        }
        fn create_dir(&self, path: &Path) -> io::Result<()> {
            RealFs.create_dir(path)
        }
        fn remove_dir(&self, path: &Path) -> io::Result<()> {
            RealFs.remove_dir(path)
        }
        fn list_dirs(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
            RealFs.list_dirs(path)
        }
        fn exists(&self, path: &Path) -> bool {
            RealFs.exists(path)
        }
    }

    #[test]
    fn a_refusal_after_the_move_leaves_the_capacity_reads_as_they_were() {
        if std::env::var("NL_TEST_CGROUP").as_deref() != Ok("delegated") {
            eprintln!("SKIP: NL_TEST_CGROUP is not delegated");
            return;
        }
        // This process alone in a limited cgroup, as a worker in its pod.
        let own = PathBuf::from("/sys/fs/cgroup").join(format!("takeover-{}", std::process::id()));
        std::fs::create_dir(&own).unwrap();
        std::fs::write(own.join("memory.max"), (1u64 << 30).to_string()).unwrap();
        std::fs::write(own.join("cgroup.procs"), std::process::id().to_string()).unwrap();
        let before = (cgroup_dir(), memory_is_limited());
        assert_eq!(before, (own, true));

        assert!(matches!(
            delegate_live(&BoundFails, 0),
            Err(Refusal::Failed { .. })
        ));
        assert!(
            std::fs::read_to_string("/proc/self/cgroup")
                .unwrap()
                .trim_end()
                .ends_with("/worker"),
            "the refusal came after the move"
        );
        assert_eq!((cgroup_dir(), memory_is_limited()), before);
    }
}
