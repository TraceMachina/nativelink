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

/// Makes an abort (a stack overflow, a failed allocation, a panic while
/// panicking) end the process at once with status 134, without a core dump.
///
/// Left to the default, an abort dumps core, and while the kernel writes the
/// dump to a piped `core_pattern` handler the process keeps its listening
/// sockets: clients and TCP probes still connect, and nothing answers. With
/// systemd-coredump and a heap of several GiB that lasts until the handler's
/// own 5 minute limit. As a container's PID 1 the process also cannot be
/// killed by its own SIGABRT, so the C library falls back to a SIGSEGV, which
/// dumps core the same way.
#[cfg(target_os = "linux")]
pub fn exit_on_abort() {
    extern "C" fn exit_134(_signal: libc::c_int) {
        const MESSAGE: &[u8] = b"Aborted; exiting without a core dump\n";
        // SAFETY: write and _exit are async-signal-safe.
        unsafe {
            libc::write(libc::STDERR_FILENO, MESSAGE.as_ptr().cast(), MESSAGE.len());
            libc::_exit(134);
        }
    }
    // SAFETY: a zeroed sigaction is a valid empty mask and no flags; the
    // handler only calls async-signal-safe functions. SA_ONSTACK keeps it on
    // the alternate stack when the abort comes from a stack overflow.
    unsafe {
        let mut action: libc::sigaction = core::mem::zeroed();
        action.sa_sigaction = exit_134 as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_ONSTACK;
        libc::sigaction(libc::SIGABRT, &raw const action, core::ptr::null_mut());
    }
}

/// Elsewhere an abort keeps its default: no container init or piped core
/// handler holds the process open.
#[cfg(not(target_os = "linux"))]
pub const fn exit_on_abort() {}
