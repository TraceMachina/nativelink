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

#![cfg(target_os = "linux")]

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output};

use nativelink_util::abort::CORE_DUMP_ON_ABORT;

const CHILD: &str = "NATIVELINK_ABORT_TEST_CHILD";

/// Runs `test` again in a child process with `env` set, where it installs
/// the handler and calls `crash`.
fn crash_in_a_child(test: &str, env: &[(&str, &str)], crash: fn()) -> Output {
    if std::env::var_os(CHILD).is_some() {
        // A child that keeps the default abort would leave a core file here.
        let no_core = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: setrlimit only reads the limit it is given.
        unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const no_core) };
        nativelink_util::abort::exit_on_abort();
        crash();
        unreachable!("the crash returned");
    }
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, "1")
        .env_remove(CORE_DUMP_ON_ABORT)
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

/// An exit status, where an abort left to its default is a death by signal:
/// the kernel only dumps core for the signal.
fn assert_exited_without_a_core_dump(output: &Output) {
    assert_eq!(output.status.code(), Some(134), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("exiting without a core dump"),
        "{output:?}"
    );
}

fn deeper(depth: u64) -> u64 {
    if depth == u64::MAX {
        return 0;
    }
    let frame = [depth; 512];
    core::hint::black_box(&frame);
    deeper(depth + 1).wrapping_add(frame[1])
}

#[test]
fn an_abort_exits_without_a_core_dump() {
    let output = crash_in_a_child("an_abort_exits_without_a_core_dump", &[], || {
        std::process::abort();
    });
    assert_exited_without_a_core_dump(&output);
}

#[test]
fn a_stack_overflow_exits_without_a_core_dump() {
    // Under AddressSanitizer its own SIGSEGV handler would report the overflow
    // and exit 1 before Rust's overflow handler runs; no-op in other builds.
    let output = crash_in_a_child(
        "a_stack_overflow_exits_without_a_core_dump",
        &[("ASAN_OPTIONS", "handle_segv=0")],
        || {
            core::hint::black_box(deeper(0));
        },
    );
    assert_exited_without_a_core_dump(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("has overflowed its stack"),
        "{output:?}"
    );
}

/// With the opt-in the abort keeps its default: death by SIGABRT, whose
/// default action dumps core.
#[test]
fn an_abort_keeps_its_core_dump_when_asked() {
    let output = crash_in_a_child(
        "an_abort_keeps_its_core_dump_when_asked",
        &[(CORE_DUMP_ON_ABORT, "1")],
        || {
            std::process::abort();
        },
    );
    assert_eq!(output.status.signal(), Some(libc::SIGABRT), "{output:?}");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("exiting without a core dump"),
        "{output:?}"
    );
}
