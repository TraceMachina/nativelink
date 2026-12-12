// Copyright 2026 The NativeLink Authors. All rights reserved.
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

//! `nativelink-action-stub`: the parent every action runs under, as a small
//! executable of its own, for a worker whose `action_stub_path` names it.
//! By default a worker re-execs its own executable in stub mode instead;
//! this binary speaks the same arguments,
//! `--nativelink-action-stub <report_fd> <action_pid>`. The tests exec it,
//! since a test binary cannot re-exec itself as the stub. See
//! `nativelink_worker::action_stub`.
//!
//! It is built from that module's file alone, with nothing but `std` and
//! `libc`, so it stays small.

#[cfg(target_os = "linux")]
#[allow(
    dead_code,
    unreachable_pub,
    reason = "the worker's half of the module (the report pipe, the fork) is not used here"
)]
#[path = "../action_stub.rs"]
mod action_stub;

#[cfg(target_os = "linux")]
fn main() {
    action_stub::stub_main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("nativelink-action-stub runs only on Linux");
    std::process::exit(2);
}
