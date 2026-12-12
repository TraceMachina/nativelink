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

//! The process every action runs under: the worker's child, which forks the
//! action and stays as its parent until everything the action started is
//! gone, as Bazel's `process-wrapper` does for a local action
//! (`src/main/tools/process-tools-linux.cc`, `TerminateAndWaitForAll`).
//!
//! The stub is a child subreaper (`PR_SET_CHILD_SUBREAPER`), so a process the
//! action orphans is reparented to it, not to the worker, whatever session
//! or group the process moved to: the action's processes are exactly the
//! stub's descendants (`crate::process_tree`). When the action's own
//! process exits, the stub kills what is left, reaps it, and exits with the
//! action's status, so nothing outlives its action to hold a port, a file
//! or memory that the next action would be charged for.
//!
//! Before it exits it writes a [`StubReport`] to a pipe the worker holds:
//! the CPU time of everything it reaped, which the kernel totals exactly
//! (`getrusage(RUSAGE_CHILDREN)`), including processes too short-lived for
//! any sample to see.
//!
//! Once the action is forked, the fork execs an executable that takes over
//! as the stub ([`stub_main`]), as `process-wrapper` is a separate process
//! image. A fork that stayed as the stub would be a copy-on-write copy of
//! the worker: its resident set would count the worker's pages, so the
//! kernel's OOM killer, which ranks a process by its resident set, would
//! rank every stub about as high as the worker, and taking one would free
//! almost nothing and fail its action. After the exec its memory is only
//! the pages it touches.
//!
//! By default the executable is the worker's own, re-exec'd in stub mode
//! with [`STUB_ARG`] as its first argument, as `runc` re-execs itself for
//! `runc init`: every way the worker is run (an install, `bazel run`,
//! `cargo run`) has it, and its `main` calls [`run_if_stub`] before anything
//! else, so in stub mode nothing of the worker starts. As `runc` does, it is
//! named by `/proc/self/exe` ([`StubExec::running_executable`]), never by a
//! path on disk, so the stub is always the image that is running: a binary
//! replaced or removed after the worker started neither changes nor breaks
//! it. `action_stub_path` names another executable that speaks the same
//! arguments instead, such as `nativelink-action-stub`, a small binary
//! built from this file alone, which is what the tests exec. If the exec
//! fails, or no executable is given, the fork runs the same loop in place
//! ([`run_stub_with`]), so an action is never lost to the exec; its report
//! then says so ([`StubReport::in_fork`]), and the worker logs it.
//!
//! Everything [`fork_stub`] does runs between `fork` and `exec` in a copy of
//! a multi-threaded process, so it is async-signal-safe: system calls only,
//! no allocation, no locks. [`run_stub_with`] keeps to the same rules, since
//! it is also the fallback there. Nothing here depends on the rest of the
//! crate, so the executable is built from this file alone.

use std::ffi::{CStr, CString};
use std::io::Error;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// What the stub reports when the action is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StubReport {
    /// User CPU time of every process the stub reaped, and of what those
    /// reaped, in microseconds.
    pub user_cpu_us: u64,
    /// System CPU time of the same, in microseconds.
    pub system_cpu_us: u64,
    /// How many processes were still running, or waiting to be reaped, when
    /// the action's own process exited.
    pub stragglers: u32,
    /// Whether the stub ran in the fork, a copy of the worker, rather than
    /// as the executable it should have exec'd: the exec failed, or the
    /// worker gave none. The action ran as usual, but its stub held the
    /// worker's pages, which the worker logs (see the module docs).
    pub in_fork: bool,
}

/// The report's size on the pipe: two little-endian `u64`s and two
/// `u32`s, the second a word of flags ([`IN_FORK_FLAG`]).
pub const REPORT_LEN: usize = 24;

/// The flag in the report's last word for [`StubReport::in_fork`].
const IN_FORK_FLAG: u32 = 1;

impl StubReport {
    pub fn to_bytes(self) -> [u8; REPORT_LEN] {
        let mut bytes = [0u8; REPORT_LEN];
        bytes[0..8].copy_from_slice(&self.user_cpu_us.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.system_cpu_us.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.stragglers.to_le_bytes());
        let flags = if self.in_fork { IN_FORK_FLAG } else { 0 };
        bytes[20..24].copy_from_slice(&flags.to_le_bytes());
        bytes
    }

    pub fn from_bytes(bytes: &[u8; REPORT_LEN]) -> Self {
        let u64_at = |at: usize| {
            let mut word = [0u8; 8];
            word.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(word)
        };
        let u32_at = |at: usize| {
            let mut word = [0u8; 4];
            word.copy_from_slice(&bytes[at..at + 4]);
            u32::from_le_bytes(word)
        };
        Self {
            user_cpu_us: u64_at(0),
            system_cpu_us: u64_at(8),
            stragglers: u32_at(16),
            in_fork: u32_at(20) & IN_FORK_FLAG != 0,
        }
    }

    /// The total CPU time, in milliseconds.
    pub const fn cpu_time_ms(&self) -> u64 {
        self.user_cpu_us.saturating_add(self.system_cpu_us) / 1_000
    }
}

/// The worker's end of the report pipe, and the stub's.
#[derive(Debug)]
pub struct ReportPipe {
    /// Non-blocking, so a stub that died without writing reads as no
    /// report instead of a wait.
    pub read: OwnedFd,
    /// Close-on-exec, so the action loses it at its `exec`; the stub clears
    /// the flag on its own copy before it execs its executable. The worker
    /// drops its copy once the action is spawned.
    pub write: OwnedFd,
}

impl ReportPipe {
    pub fn new() -> Result<Self, Error> {
        let mut fds: [libc::c_int; 2] = [0; 2];
        // SAFETY: fds is a two-element array on the stack, as pipe2 needs.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: pipe2 returned two new descriptors that nothing else owns.
        let (read, write) = unsafe {
            use std::os::fd::FromRawFd;
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        };
        // SAFETY: fcntl on a descriptor we own, with integer arguments.
        let flags = unsafe { libc::fcntl(read.as_raw_fd(), libc::F_GETFL) };
        // SAFETY: as above.
        if flags < 0
            || unsafe { libc::fcntl(read.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(Error::last_os_error());
        }
        Ok(Self { read, write })
    }

    /// The stub's report, once the stub has exited: `None` when it wrote
    /// none (it was killed, or it could not be started).
    pub fn read_report(read: &OwnedFd) -> Option<StubReport> {
        let mut bytes = [0u8; REPORT_LEN];
        // SAFETY: bytes is on the stack and REPORT_LEN long.
        let n = unsafe { libc::read(read.as_raw_fd(), bytes.as_mut_ptr().cast(), REPORT_LEN) };
        (usize::try_from(n).ok() == Some(REPORT_LEN)).then(|| StubReport::from_bytes(&bytes))
    }
}

fn exit(status: i32) -> ! {
    // SAFETY: It is always safe to _exit.
    unsafe { libc::_exit(status) };
}

fn errno() -> libc::c_int {
    // SAFETY: reading errno is always safe.
    unsafe { *libc::__errno_location() }
}

/// Closes every descriptor except `keep`.
///
/// # Safety
///
/// Only for a process about to run nothing but the stub's own loop.
unsafe fn close_all_fds_except(keep: libc::c_int) {
    // SAFETY: closing descriptors has no memory safety considerations; the
    // stub uses none but `keep`.
    unsafe {
        if keep > 0 {
            libc::syscall(libc::SYS_close_range, 0, keep - 1, 0);
        }
        if libc::syscall(libc::SYS_close_range, keep + 1, libc::c_uint::MAX, 0) == 0 {
            return;
        }
        // Before Linux 5.9: every descriptor up to the limit, one by one.
        let mut rlim = core::mem::MaybeUninit::<libc::rlimit>::uninit();
        let max_fd = if libc::getrlimit(libc::RLIMIT_NOFILE, rlim.as_mut_ptr()) == 0 {
            let cur = rlim.assume_init().rlim_cur;
            if cur == libc::RLIM_INFINITY {
                0x0001_0000
            } else {
                libc::c_int::try_from(cur).unwrap_or(0x0001_0000)
            }
        } else {
            4096
        };
        for fd in 0..max_fd {
            if fd != keep {
                libc::close(fd);
            }
        }
    }
}

/// Sends SIGKILL to every child of this process, as listed by
/// `/proc/thread-self/children` (the stub is single-threaded, so its one
/// thread's children are all of its children). Returns `false` when the
/// list cannot be read (a kernel without `CONFIG_PROC_CHILDREN`).
fn kill_children() -> bool {
    // SAFETY: open with a static path and integer flags.
    let fd = unsafe {
        libc::open(
            c"/proc/thread-self/children".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    let mut buffer = [0u8; 512];
    let mut pid: libc::pid_t = 0;
    let mut in_number = false;
    loop {
        // SAFETY: buffer is on the stack and its length is passed.
        let n = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        let Ok(n) = usize::try_from(n) else { break };
        if n == 0 {
            break;
        }
        for &byte in &buffer[..n] {
            if byte.is_ascii_digit() {
                pid = pid
                    .saturating_mul(10)
                    .saturating_add(libc::pid_t::from(byte - b'0'));
                in_number = true;
            } else if in_number {
                // SAFETY: an unreaped child's pid cannot be reused, so this
                // signals only our own child.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                pid = 0;
                in_number = false;
            }
        }
    }
    if in_number {
        // SAFETY: as above.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    // SAFETY: fd was opened above.
    unsafe { libc::close(fd) };
    true
}

/// Kills and reaps everything left under the stub once the action's own
/// process is gone: each pass kills the stub's children, whose own children
/// are then reparented to the stub for the next pass, until `waitpid`
/// reports no child left. Returns how many processes it reaped.
fn terminate_and_wait_for_all() -> u32 {
    let mut reaped = 0u32;
    loop {
        if !kill_children() {
            // Without the list there is nothing to kill by; what is left is
            // the worker's to end by the session.
            return reaped;
        }
        let mut status = 0;
        // SAFETY: status is on the stack.
        let res = unsafe { libc::waitpid(-1, &raw mut status, 0) };
        if res > 0 {
            reaped = reaped.saturating_add(1);
        } else if errno() == libc::ECHILD {
            return reaped;
        }
        // EINTR: list and wait again.
    }
}

/// Microseconds in a `timeval`.
fn micros(time: libc::timeval) -> u64 {
    u64::try_from(time.tv_sec)
        .unwrap_or(0)
        .saturating_mul(1_000_000)
        .saturating_add(u64::try_from(time.tv_usec).unwrap_or(0))
}

/// Writes the report and exits as the action did: with its exit code, or by
/// the signal that killed it.
fn report_and_exit(
    report_fd: libc::c_int,
    status: libc::c_int,
    stragglers: u32,
    in_fork: bool,
) -> ! {
    let mut usage = core::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: usage is on the stack; getrusage only writes it, and a failed
    // call leaves the zeroes, which report no CPU.
    unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) };
    // SAFETY: an all-zero rusage is valid, and getrusage writes a valid one.
    let usage = unsafe { usage.assume_init() };
    let bytes = StubReport {
        user_cpu_us: micros(usage.ru_utime),
        system_cpu_us: micros(usage.ru_stime),
        stragglers,
        in_fork,
    }
    .to_bytes();
    // SAFETY: bytes is on the stack. A short or failed write leaves the
    // worker with no report, which it treats as such.
    unsafe { libc::write(report_fd, bytes.as_ptr().cast(), bytes.len()) };

    if libc::WIFSIGNALED(status) {
        let mut sigset = core::mem::MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: sigset is on the stack; raise is always safe, and _exit
        // below is the fallback.
        unsafe {
            libc::sigemptyset(sigset.as_mut_ptr());
            libc::sigaddset(sigset.as_mut_ptr(), libc::WTERMSIG(status));
            libc::sigprocmask(libc::SIG_UNBLOCK, sigset.as_ptr(), core::ptr::null_mut());
            libc::signal(libc::WTERMSIG(status), libc::SIG_DFL);
            libc::raise(libc::WTERMSIG(status));
        }
        exit(128 + libc::WTERMSIG(status));
    }
    exit(libc::WEXITSTATUS(status));
}

/// The hidden first argument that puts an executable in stub mode: the
/// worker's own (see [`run_if_stub`]) or any other that speaks the stub's
/// arguments, `<executable> --nativelink-action-stub <report_fd>
/// <action_pid>` ([`stub_main`]).
pub const STUB_ARG: &str = "--nativelink-action-stub";

/// [`STUB_ARG`] as the C string [`fork_stub`] passes, so that it need not
/// allocate one.
const STUB_ARG_C: &CStr = c"--nativelink-action-stub";

/// The stub's executable, prepared before the action is spawned so that
/// [`fork_stub`] can exec it without allocating: by default the worker's
/// own, re-exec'd in stub mode ([`StubExec::running_executable`]), or
/// another that speaks the same arguments, such as `nativelink-action-stub`
/// ([`StubExec::new`]; see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubExec {
    path: CString,
}

/// The running process's own executable, as the kernel names it.
const PROC_SELF_EXE: &CStr = c"/proc/self/exe";

impl StubExec {
    /// The worker's own executable, named by `/proc/self/exe` and never
    /// resolved to a path on disk, as `runc` re-execs itself: the exec in
    /// the fork then always starts the image that is running, so a binary
    /// replaced or removed on disk after the worker started neither changes
    /// nor breaks the stub. Errs only when `/proc/self/exe` cannot be read
    /// (no procfs), where there is no way to name the image.
    ///
    /// An action's stub then shows `exe` as its `comm` (`/proc/<pid>/comm`,
    /// what `ps` and `top` name it), the basename of the path it was
    /// exec'd by, where a stub exec'd by [`StubExec::new`] shows its file's
    /// name.
    pub fn running_executable() -> Result<Self, Error> {
        let path = Path::new(std::ffi::OsStr::from_bytes(PROC_SELF_EXE.to_bytes()));
        if !std::fs::metadata(path)?.is_file() {
            return Err(Error::other(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        Ok(Self {
            path: PROC_SELF_EXE.to_owned(),
        })
    }

    /// The executable at `path`, which must be a regular file this process
    /// may execute: a missing or unusable stub is an error here, at the
    /// worker's start, rather than an exec that fails for every action. A
    /// relative `path` is resolved now, against the current directory,
    /// since the exec happens in the action's.
    pub fn new(path: &Path) -> Result<Self, Error> {
        let path = std::fs::canonicalize(path)?;
        if !std::fs::metadata(&path)?.is_file() {
            return Err(Error::other(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        let path = CString::new(path.as_os_str().as_bytes()).map_err(Error::other)?;
        // SAFETY: path is a valid C string and access only reads it.
        if unsafe { libc::access(path.as_ptr(), libc::X_OK) } != 0 {
            return Err(Error::last_os_error());
        }
        Ok(Self { path })
    }
}

/// Room for an `i32` in decimal: a sign, ten digits and the closing NUL.
const DECIMAL_LEN: usize = 12;

/// Writes `value` into `out` as a NUL-terminated decimal string, without
/// allocating.
fn write_decimal(value: i32, out: &mut [u8; DECIMAL_LEN]) {
    let mut digits = [0u8; 10];
    let mut rest = value.unsigned_abs();
    let mut len = 0;
    loop {
        digits[len] = b'0' + u8::try_from(rest % 10).unwrap_or(0);
        rest /= 10;
        len += 1;
        if rest == 0 {
            break;
        }
    }
    let mut pos = 0;
    if value < 0 {
        out[pos] = b'-';
        pos += 1;
    }
    while len > 0 {
        len -= 1;
        out[pos] = digits[len];
        pos += 1;
    }
    out[pos] = 0;
}

/// Points the standard streams at `/dev/null`, so the stub's executable
/// starts with them open: Rust's runtime opens `/dev/null` for any that is
/// closed and aborts if it cannot, which would end the stub after the exec,
/// where there is no falling back. Returns `false` if it could not, and the
/// stub then runs in place. Only after every other descriptor but the
/// report's is closed, and the report's is not one of the three.
fn null_stdio() -> bool {
    // SAFETY: open with a static path and integer flags is
    // async-signal-safe.
    let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) };
    if null < 0 {
        return false;
    }
    for target in 0..=2 {
        // SAFETY: dup2 on descriptors this process holds is
        // async-signal-safe.
        if target != null && unsafe { libc::dup2(null, target) } < 0 {
            return false;
        }
    }
    if null > 2 {
        // SAFETY: null was opened above and is no longer needed.
        unsafe { libc::close(null) };
    }
    true
}

/// The argument vector the stub's executable is exec'd with,
/// `[path, STUB_ARG, report_fd, action_pid, NULL]`, written without
/// allocating: the two numbers go into the caller's buffers, which, with
/// `path`, must outlive every use of the pointers returned.
fn stub_argv(
    path: &CStr,
    report_fd: libc::c_int,
    action_pid: libc::pid_t,
    report_fd_arg: &mut [u8; DECIMAL_LEN],
    action_pid_arg: &mut [u8; DECIMAL_LEN],
) -> [*const libc::c_char; 5] {
    write_decimal(report_fd, report_fd_arg);
    write_decimal(action_pid, action_pid_arg);
    [
        path.as_ptr(),
        STUB_ARG_C.as_ptr(),
        report_fd_arg.as_ptr().cast(),
        action_pid_arg.as_ptr().cast(),
        core::ptr::null(),
    ]
}

/// Replaces this process, the action's parent, with the stub's executable,
/// which takes over as the stub ([`stub_main`]). Returns only if it could
/// not, leaving the process as it was for [`run_stub_with`] to run in place.
fn exec_stub(stub: &StubExec, report_fd: libc::c_int, action_pid: libc::pid_t) {
    if (0..=2).contains(&report_fd) || !null_stdio() {
        return;
    }
    // The report pipe is close-on-exec, so the action loses it; the stub's
    // executable needs it.
    // SAFETY: fcntl on a descriptor with integer arguments is
    // async-signal-safe.
    if report_fd >= 0 && unsafe { libc::fcntl(report_fd, libc::F_SETFD, 0) } != 0 {
        return;
    }
    let mut report_fd_arg = [0u8; DECIMAL_LEN];
    let mut action_pid_arg = [0u8; DECIMAL_LEN];
    let argv = stub_argv(
        &stub.path,
        report_fd,
        action_pid,
        &mut report_fd_arg,
        &mut action_pid_arg,
    );
    let envp: [*const libc::c_char; 1] = [core::ptr::null()];
    // SAFETY: path, argv and envp are NUL-terminated and live on the stack
    // or in the prepared StubExec across the call; execve is
    // async-signal-safe and returns only on failure.
    unsafe { libc::execve(stub.path.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
}

/// Blocks SIGTERM and SIGCHLD, which the stub takes by `sigwaitinfo`, and
/// returns the set. A signal that arrives while they are blocked stays
/// pending, across an `exec` too.
fn block_stub_signals() -> libc::sigset_t {
    let mut sigset = core::mem::MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: sigset is on the stack and initialized here by sigemptyset;
    // these calls are async-signal-safe.
    unsafe {
        libc::sigemptyset(sigset.as_mut_ptr());
        libc::sigaddset(sigset.as_mut_ptr(), libc::SIGTERM);
        libc::sigaddset(sigset.as_mut_ptr(), libc::SIGCHLD);
        libc::sigprocmask(libc::SIG_BLOCK, sigset.as_ptr(), core::ptr::null_mut());
        sigset.assume_init()
    }
}

/// Forks the action under a stub. For `pre_exec`, after any namespace has
/// been entered: in the child, which goes on to exec the action, it
/// returns `Ok`; the parent becomes the stub and never returns.
///
/// The parent execs `stub`, the stub's own executable, so that the stub
/// does not hold a copy of the worker's memory (see the module docs). If
/// `stub` is `None` or the exec fails, the parent runs the stub in place,
/// and its report says so ([`StubReport::in_fork`]).
///
/// The stub passes a SIGTERM on to the action, so the action gets the grace
/// the worker's `kill_grace_ms` promises, reaps as children exit, and when
/// the action's process exits, ends the rest (see the module docs). The
/// action gets `PR_SET_PDEATHSIG`, so a stub that is killed takes the
/// action's own process with it.
///
/// # Safety
///
/// Only in `pre_exec`. `report_fd` is the write end of a [`ReportPipe`],
/// or -1 for no report. `stub` was prepared before the spawn.
pub unsafe fn fork_stub(report_fd: libc::c_int, stub: Option<&StubExec>) -> Result<(), Error> {
    // SAFETY: We are in pre_exec, an async-signal-safe context, and stay
    // in it.
    match unsafe { libc::fork() } {
        0 => {
            // SAFETY: prctl with integer arguments is async-signal-safe.
            if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } != 0 {
                exit(1);
            }
            Ok(())
        }
        pid if pid > 0 => {
            // Before the exec, so that an orphan of the action, or a
            // SIGTERM, that comes while the executable starts is still the
            // stub's: the subreaper flag and the blocked mask both survive
            // `execve`.
            // SAFETY: prctl with integer arguments is async-signal-safe. If
            // it fails, orphans go to the worker as they did before stubs.
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
            block_stub_signals();
            // SAFETY: the stub uses no descriptor but the report's from here.
            unsafe { close_all_fds_except(report_fd) };
            if let Some(stub) = stub {
                exec_stub(stub, report_fd, pid);
            }
            run_stub_with(report_fd, pid, true)
        }
        _ => Err(Error::last_os_error()),
    }
}

/// The stub's loop, as the parent of the action's process `action_pid`:
/// reaps whatever exits, passes a SIGTERM on to the action, and when the
/// action's own process exits, ends the rest, writes the report to
/// `report_fd` (-1 for none) and exits as the action did.
///
/// It makes this process a child subreaper and blocks the signals it waits
/// for itself, since it begins in a fresh executable ([`stub_main`]); both
/// are no-ops when [`fork_stub`] has done them already. For the stub's own
/// executable; the fork's fallback is [`run_stub_with`].
pub fn run_stub(report_fd: libc::c_int, action_pid: libc::pid_t) -> ! {
    run_stub_with(report_fd, action_pid, false)
}

/// [`run_stub`], with `in_fork` saying whether this process is the fork
/// itself, a copy of the worker, running the stub in place because the exec
/// failed or none was given: the report carries it
/// ([`StubReport::in_fork`]), so the fallback is never silent. It is
/// async-signal-safe, so it can run in place in the fork.
pub fn run_stub_with(report_fd: libc::c_int, action_pid: libc::pid_t, in_fork: bool) -> ! {
    // SAFETY: prctl with integer arguments is async-signal-safe. If it
    // fails, orphans go to the worker as they did before stubs.
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    let sigset = block_stub_signals();

    loop {
        // Reap whatever has exited; the action's own process ends the
        // action.
        loop {
            let mut status = 0;
            // SAFETY: status is on the stack.
            let res = unsafe { libc::waitpid(-1, &raw mut status, libc::WNOHANG) };
            if res == action_pid {
                let stragglers = terminate_and_wait_for_all();
                report_and_exit(report_fd, status, stragglers, in_fork);
            } else if res == 0 {
                break;
            } else if res < 0 {
                if errno() == libc::EINTR {
                    continue;
                }
                // ECHILD with the action never reaped cannot happen; treat
                // it as an action that vanished.
                exit(255);
            }
        }

        let mut siginfo = core::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        // SAFETY: sigset is initialized and siginfo is on the stack.
        let sig = unsafe { libc::sigwaitinfo(&raw const sigset, siginfo.as_mut_ptr()) };
        if sig == libc::SIGTERM {
            // SAFETY: action_pid is our unreaped child.
            unsafe { libc::kill(action_pid, libc::SIGTERM) };
        }
    }
}

/// Whether `pid`, a positive pid, is a child of this process that has not
/// been reaped. Does not reap it.
fn is_unreaped_child(pid: libc::pid_t) -> bool {
    let Ok(id) = libc::id_t::try_from(pid) else {
        return false;
    };
    let mut info = core::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: info is on the stack; with WNOWAIT, waitid only reports.
    let res = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    res == 0
}

/// The `main` of an executable in stub mode, the worker's own (through
/// [`run_if_stub`]) or `nativelink-action-stub`'s, which [`fork_stub`]
/// execs as the action's parent with the arguments
/// `--nativelink-action-stub <report_fd> <action_pid>` ([`STUB_ARG`]): the
/// report pipe's write end (-1 for none) and the action's process, its
/// child. Not meant to be run by hand; with any other arguments it says so
/// and exits with status 2.
pub fn stub_main() -> ! {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let parsed = match args.as_slice() {
        [stub_arg, report_fd, action_pid] if stub_arg.as_os_str() == STUB_ARG => report_fd
            .to_str()
            .and_then(|report_fd| report_fd.parse::<libc::c_int>().ok())
            .zip(
                action_pid
                    .to_str()
                    .and_then(|action_pid| action_pid.parse::<libc::pid_t>().ok()),
            ),
        _ => None,
    };
    let Some((report_fd, action_pid)) = parsed.filter(|&(report_fd, action_pid)| {
        report_fd >= -1 && action_pid > 0 && is_unreaped_child(action_pid)
    }) else {
        eprintln!(
            "usage: <executable> {STUB_ARG} <report_fd> <action_pid>\n\
             The NativeLink worker runs this as the parent of an action's \
             process; it is not meant to be run by hand."
        );
        std::process::exit(2);
    };
    run_stub(report_fd, action_pid)
}

/// Runs this process as the action's stub, and never returns, if its first
/// argument is [`STUB_ARG`]: the worker's executable re-exec'd by
/// [`fork_stub`]. Otherwise it returns at once. The worker's `main` calls it
/// first, before it starts a thread, a runtime or anything else, so that in
/// stub mode none of the worker runs and its memory is only the pages the
/// stub touches.
pub fn run_if_stub() {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == STUB_ARG)
    {
        stub_main();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the C string at `ptr`, one of [`stub_argv`]'s.
    fn arg(ptr: *const libc::c_char) -> String {
        assert!(!ptr.is_null());
        // SAFETY: every non-null pointer stub_argv returns is a
        // NUL-terminated string that the test keeps alive while it reads.
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn stub_arg_c_is_stub_arg() {
        assert_eq!(STUB_ARG_C.to_str(), Ok(STUB_ARG));
    }

    #[test]
    fn stub_argv_puts_the_stub_arg_first() {
        let path = c"/usr/bin/nativelink";
        let mut report_fd_arg = [0u8; DECIMAL_LEN];
        let mut action_pid_arg = [0u8; DECIMAL_LEN];
        let argv = stub_argv(
            path,
            -1,
            2_147_483_647,
            &mut report_fd_arg,
            &mut action_pid_arg,
        );
        assert_eq!(arg(argv[0]), "/usr/bin/nativelink");
        assert_eq!(arg(argv[1]), STUB_ARG);
        assert_eq!(arg(argv[2]), "-1");
        assert_eq!(arg(argv[3]), "2147483647");
        assert!(argv[4].is_null());
    }

    #[test]
    fn report_round_trips_with_in_fork() {
        for in_fork in [false, true] {
            let report = StubReport {
                user_cpu_us: 1_234_567,
                system_cpu_us: 89,
                stragglers: 3,
                in_fork,
            };
            let bytes = report.to_bytes();
            assert_eq!(bytes.len(), REPORT_LEN);
            assert_eq!(StubReport::from_bytes(&bytes), report);
        }
        assert!(!StubReport::from_bytes(&[0u8; REPORT_LEN]).in_fork);
    }

    #[test]
    fn running_executable_is_proc_self_exe_unresolved() {
        let stub = StubExec::running_executable().expect("procfs is mounted");
        assert_eq!(stub.path.as_c_str(), PROC_SELF_EXE);
    }
}
