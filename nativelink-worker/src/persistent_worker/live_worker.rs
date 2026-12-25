// Copyright 2024 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Business Source License, Version 1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may request a copy of the License by emailing contact@nativelink.com.
//
// Use of this module requires an enterprise license agreement, which can be
// attained by emailing contact@nativelink.com or signing up for Nativelink
// Cloud at app.nativelink.com.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `LiveWorker`: one long-lived persistent-worker child process.
//!
//! A `LiveWorker` wraps a child process started with the action's tool +
//! startup-flag prefix + `--persistent_worker`. It owns the child's stdin/stdout
//! and exposes `dispatch(request) -> response` for the pool to invoke.
//!
//! Lifecycle:
//! - `spawn` → ready, never-used
//! - `dispatch` writes the request, reads the response, updates `last_used`
//!   and `request_count`
//! - `shutdown` closes stdin, waits a grace period, SIGKILLs the process
//!   group and only then reaps the process, waiting at most the grace
//!   again; a drop SIGKILLs the group at once
//!
//! v1 is single-request-per-worker (no multiplex). The pool serializes
//! concurrent acquires of the same worker via its data structure.

use core::time::Duration;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;

use bytes::BytesMut;
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_util::background_spawn;
use parking_lot::Mutex;
use prost::Message as ProstMessage;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tracing::{debug, warn};

use super::exec_root::ExecRoot;
use super::protocol::{WireFormat, WorkRequest, WorkResponse};

/// How much of a worker process's stderr is kept, from the end. It is quoted
/// in the error when the process dies or answers garbage, which is the only
/// place a tool that fails to start (a jar it cannot find, a flag it does not
/// know) says why.
const STDERR_TAIL_BYTES: usize = 4096;

/// Default time we wait for a single `WorkResponse` after writing a request.
/// Beyond this we kill the worker and surface a `DeadlineExceeded` error.
/// Callers may override via `LiveWorker::dispatch_with_timeout`.
const DEFAULT_DISPATCH_TIMEOUT: Duration = Duration::from_mins(10);

/// How often a process's exit is checked while waiting for it unreaped.
#[cfg(unix)]
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// `si_code` of a child that exited on its own, the same on every unix.
#[cfg(unix)]
const CLD_EXITED: i32 = 1;

/// Waits for `exit` at most `grace`. Past it the process is stuck where even
/// SIGKILL does not reach it yet (uninterruptible I/O); it is logged once and
/// left for the runtime to reap, so it never holds up a drain or a slot.
async fn within_grace<T>(
    grace: Duration,
    pid: Option<u32>,
    exit: impl Future<Output = T>,
) -> Option<T> {
    let exited = tokio::time::timeout(grace, exit).await.ok();
    if exited.is_none() {
        warn!(
            ?pid,
            ?grace,
            "Persistent worker did not exit after SIGKILL; no longer waiting for it"
        );
    }
    exited
}

/// How long an idle process stays promised to the action admitted to run in
/// it. One that has not taken it by then was cancelled, ran one-shot or is
/// still fetching its inputs, and another may.
const PROMISE_LASTS: Duration = Duration::from_mins(1);

/// One persistent-worker child process.
#[derive(Debug)]
pub struct LiveWorker {
    /// Spawned child process. Kept on the struct so its Drop kills the process
    /// when the worker is dropped without `shutdown` being called.
    child: Child,
    /// Registered with the reaper for as long as the child is ours to wait on.
    _owned: crate::reaper::OwnedChild,
    /// The process's id, which is also its process group.
    pid: Option<u32>,
    group_killed: bool,
    /// Taken to close the pipe on shutdown.
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    /// Wire format we negotiated at spawn (immutable for this worker's lifetime).
    wire_format: WireFormat,
    /// Number of successful `dispatch` calls completed.
    request_count: u64,
    /// When the last `dispatch` finished. Used by the pool's idle eviction.
    last_used: Instant,
    /// The process's memory at the end of its last request, in KiB.
    memory_kb: u64,
    /// When, while idle, its memory was last counted for an action admitted
    /// to run in it.
    promised_at: Option<Instant>,
    /// Working directory the child runs in.
    working_dir: PathBuf,
    /// The exec root the pool made for this process, when it made one; it
    /// is removed with the worker.
    exec_root: Option<ExecRoot>,
    /// The last `STDERR_TAIL_BYTES` the process wrote to stderr.
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
}

impl LiveWorker {
    /// Spawn a new persistent worker.
    ///
    /// `executable` is the resolved tool path (absolute, or relative to
    /// `working_dir`). `startup_args` are the flags that the worker is launched
    /// with once — these become part of the `WorkerKey`. The Bazel-conventional
    /// `--persistent_worker` flag is appended automatically.
    pub fn spawn(
        executable: &Path,
        startup_args: &[String],
        wire_format: WireFormat,
        working_dir: &Path,
        env: &[(String, String)],
        instance_name: &str,
        namespaced: bool,
    ) -> Result<Self, Error> {
        let mut cmd = Command::new(executable);
        cmd.args(startup_args)
            .arg("--persistent_worker")
            .current_dir(working_dir)
            // The action's environment and nothing else, as for a one-shot
            // action; the environment is part of the worker's key.
            .env_clear()
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // WorkResponse.output carries per-action diagnostics. The child
            // stderr stream is process-lifetime data and cannot be attributed
            // safely to a single request; only its tail is kept, for the
            // error when the process fails.
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Its own process group, so the resource sampler can attribute the
        // process and its children to the request being served.
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(target_os = "linux")]
        if namespaced {
            use std::os::unix::ffi::OsStrExt;
            let working_dir_c = std::ffi::CString::new(working_dir.as_os_str().as_bytes())
                .err_tip(|| "Persistent worker working directory is not a valid C string")?;
            let action_dir_c = working_dir_c.clone();
            // SAFETY: configure_namespace is async-signal-safe and meant for pre_exec.
            unsafe {
                cmd.pre_exec(move || {
                    crate::namespace_utils::configure_namespace(
                        false,
                        None,
                        &working_dir_c,
                        &action_dir_c,
                    )
                });
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = namespaced;

        debug!(
            ?executable,
            ?startup_args,
            ?wire_format,
            ?instance_name,
            "Spawning persistent worker"
        );

        let mut child = cmd.spawn().err_tip(|| {
            format!(
                "Spawning persistent worker {} with args {startup_args:?} and instance {}",
                executable.display(),
                instance_name,
            )
        })?;
        // Ours until shutdown waits on it, however long it idles; the
        // reaper leaves it alone.
        let owned = crate::reaper::OwnedChild::new(child.id());
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| make_err!(Code::Internal, "Persistent worker child has no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| make_err!(Code::Internal, "Persistent worker child has no stdout"))?;
        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_BYTES)));
        if let Some(mut stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            // Ends when the process closes stderr, which it does by exiting.
            drop(background_spawn!("persistent_worker_stderr", async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut tail = tail.lock();
                    tail.extend(&buf[..n]);
                    let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                    tail.drain(..excess);
                }
            }));
        }

        Ok(Self {
            pid: child.id(),
            group_killed: false,
            child,
            _owned: owned,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            wire_format,
            request_count: 0,
            last_used: Instant::now(),
            memory_kb: 0,
            promised_at: None,
            working_dir: working_dir.to_path_buf(),
            exec_root: None,
            stderr_tail,
        })
    }

    /// Give the worker the exec root it was spawned in, to stage requests
    /// into and to remove with it.
    pub(crate) fn attach_exec_root(&mut self, exec_root: ExecRoot) {
        self.exec_root = Some(exec_root);
    }

    pub(crate) const fn exec_root(&self) -> Option<&ExecRoot> {
        self.exec_root.as_ref()
    }

    /// What the process last wrote to stderr, lossily decoded.
    pub fn stderr_tail(&self) -> String {
        let tail = self.stderr_tail.lock();
        let (a, b) = tail.as_slices();
        let mut bytes = Vec::with_capacity(a.len() + b.len());
        bytes.extend_from_slice(a);
        bytes.extend_from_slice(b);
        String::from_utf8_lossy(&bytes).trim().to_string()
    }

    pub const fn wire_format(&self) -> WireFormat {
        self.wire_format
    }

    /// The worker process's id, which is also its process group.
    pub const fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub const fn request_count(&self) -> u64 {
        self.request_count
    }

    pub const fn last_used(&self) -> Instant {
        self.last_used
    }

    pub const fn memory_kb(&self) -> u64 {
        self.memory_kb
    }

    pub(crate) const fn set_memory_kb(&mut self, memory_kb: u64) {
        self.memory_kb = memory_kb;
    }

    /// Whether an action admitted to run in this idle process has yet to
    /// take it.
    pub(crate) fn is_promised(&self) -> bool {
        self.promised_at
            .is_some_and(|at| at.elapsed() < PROMISE_LASTS)
    }

    pub(crate) fn set_promised(&mut self, promised: bool) {
        self.promised_at = promised.then(Instant::now);
    }

    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    /// Whether the process was ended by a signal (the OOM killer, a node
    /// draining, anything outside it), as opposed to exiting on its own or
    /// still running. Waits up to `wait` for the exit, since the pipes close
    /// a moment before it is reported.
    pub async fn ended_by_signal(&mut self, wait: Duration) -> bool {
        self.wait_for_exit(wait).await == Some(true)
    }

    /// Returns true if the child process has already exited.
    pub fn is_dead(&mut self) -> bool {
        #[cfg(unix)]
        return self.peek_exit().is_some();
        #[cfg(not(unix))]
        matches!(self.child.try_wait(), Ok(Some(_)) | Err(_))
    }

    /// Whether the process has exited, and whether by a signal, without
    /// reaping it: until it is reaped its pid, and so its group id, cannot
    /// be reused, and the group can still be killed safely.
    #[cfg(unix)]
    fn peek_exit(&self) -> Option<bool> {
        let pid = libc::id_t::try_from(self.pid?).ok()?;
        // SAFETY: waitid writes only into `info`, and WNOWAIT leaves the
        // child to be reaped later.
        let mut info: libc::siginfo_t = unsafe { core::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &raw mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc != 0 {
            // Reaped already: gone, by whatever means.
            return Some(false);
        }
        // SAFETY: waitid fills `si_pid` for a child that has exited and
        // leaves it zero otherwise.
        (unsafe { info.si_pid() } != 0).then_some(info.si_code != CLD_EXITED)
    }

    /// Waits up to `within` for the process to exit, without reaping it:
    /// `Some(by_signal)` once it has, `None` if it is still running.
    // Windows waits on the child itself.
    #[cfg_attr(unix, allow(clippy::needless_pass_by_ref_mut))]
    async fn wait_for_exit(&mut self, within: Duration) -> Option<bool> {
        #[cfg(unix)]
        {
            let deadline = tokio::time::Instant::now() + within;
            loop {
                if let Some(by_signal) = self.peek_exit() {
                    return Some(by_signal);
                }
                if tokio::time::Instant::now() >= deadline {
                    return None;
                }
                tokio::time::sleep(EXIT_POLL_INTERVAL).await;
            }
        }
        #[cfg(not(unix))]
        tokio::time::timeout(within, self.child.wait())
            .await
            .ok()
            .map(|_| false)
    }

    /// Send a single `WorkRequest` and read the matching `WorkResponse`. On
    /// any I/O error or response framing error, the worker is considered
    /// dead — the caller (pool) must not return it to the idle set.
    pub async fn dispatch(&mut self, request: &WorkRequest) -> Result<WorkResponse, Error> {
        self.dispatch_with_timeout(request, DEFAULT_DISPATCH_TIMEOUT)
            .await
    }

    pub async fn dispatch_with_timeout(
        &mut self,
        request: &WorkRequest,
        timeout: Duration,
    ) -> Result<WorkResponse, Error> {
        if request.request_id != 0 {
            return Err(make_err!(
                Code::InvalidArgument,
                "v1 persistent workers do not support multiplex; request_id must be 0, got {}",
                request.request_id
            ));
        }

        let bytes = request.encode_framed(self.wire_format)?;
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| make_err!(Code::Aborted, "Persistent worker stdin is closed"))?;
        let written = match stdin.write_all(&bytes).await {
            Ok(()) => stdin.flush().await,
            Err(err) => Err(err),
        };
        if let Err(err) = written {
            // Most often the process already exited: say why.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let tail = self.stderr_tail();
            let err = Error::from_std_err(Code::Aborted, &err)
                .append("Writing WorkRequest to persistent worker stdin");
            return Err(if tail.is_empty() {
                err
            } else {
                err.append(format!("Persistent worker stderr (last bytes): {tail}"))
            });
        }

        let read_fut = read_response(&mut self.stdout, self.wire_format);
        let response = if let Ok(result) = tokio::time::timeout(timeout, read_fut).await {
            match result {
                Ok(response) => response,
                Err(err) => {
                    // The process is gone or out of step. Its stderr says
                    // why, once the pipe has drained.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let tail = self.stderr_tail();
                    return Err(if tail.is_empty() {
                        err
                    } else {
                        err.append(format!("Persistent worker stderr (last bytes): {tail}"))
                    });
                }
            }
        } else {
            warn!(
                ?timeout,
                "Persistent worker did not respond before deadline; killing child"
            );
            self.kill();
            return Err(make_err!(
                Code::DeadlineExceeded,
                "Persistent worker did not respond within {timeout:?}"
            ));
        };

        if response.request_id != 0 {
            // v1 contract: workers MUST echo request_id 0. If a tool ever
            // produces a multiplex-style id we don't know what to do with the
            // response — fail conservatively rather than misroute output.
            return Err(make_err!(
                Code::Internal,
                "Persistent worker returned non-zero request_id={}; v1 does not support multiplex",
                response.request_id
            ));
        }

        self.request_count += 1;
        self.last_used = Instant::now();
        Ok(response)
    }

    /// SIGKILL to the process group, as for a one-shot action, so what the
    /// tool forked goes with it. The process is reaped when it is ended.
    fn kill(&mut self) {
        self.kill_group();
        drop(self.child.start_kill());
    }

    fn kill_group(&mut self) {
        if self.group_killed {
            return;
        }
        self.group_killed = true;
        #[cfg(target_family = "unix")]
        if let Some(pgid) = self.pid {
            crate::running_actions_manager::signal_process_group(pgid, libc::SIGKILL);
        }
    }

    /// Gracefully drain: close stdin so the worker observes EOF and exits on
    /// its own, wait up to `grace`, then SIGKILL the group: whether or not
    /// the process left by itself, what it forked goes too. The process is
    /// not reaped yet, so its group id is still its own; see [`Self::reap`].
    pub async fn stop(&mut self, grace: Duration) {
        // Dropping stdin closes the pipe, which most well-behaved workers
        // interpret as "no more work, please exit".
        drop(self.stdin.take());
        if self.wait_for_exit(grace).await.is_some() {
            debug!(pid = ?self.pid, "Persistent worker exited cleanly");
        } else {
            warn!(
                ?grace,
                "Persistent worker did not exit within grace; SIGKILLing"
            );
        }
        self.kill();
    }

    /// Reaps the process after [`Self::stop`], waiting at most `grace`.
    pub async fn reap(mut self, grace: Duration) {
        drop(within_grace(grace, self.pid, self.child.wait()).await);
    }

    /// [`Self::stop`], then [`Self::reap`].
    pub async fn shutdown(mut self, grace: Duration) {
        self.stop(grace).await;
        self.reap(grace).await;
    }
}

impl Drop for LiveWorker {
    fn drop(&mut self) {
        self.kill_group();
    }
}

/// Read one framed `WorkResponse` from the worker's stdout.
async fn read_response(
    stdout: &mut BufReader<ChildStdout>,
    format: WireFormat,
) -> Result<WorkResponse, Error> {
    match format {
        WireFormat::Proto => {
            // Length-delimited varint frame. Decode the varint manually because
            // we want to read exactly the right number of bytes without buffering
            // arbitrary data from the worker's pipe.
            let len = read_varint(stdout).await?;
            if len > 64 * 1024 * 1024 {
                return Err(make_err!(
                    Code::OutOfRange,
                    "Persistent worker WorkResponse length {len} exceeds 64 MiB cap"
                ));
            }
            let mut buf = BytesMut::with_capacity(len);
            buf.resize(len, 0);
            stdout
                .read_exact(&mut buf)
                .await
                .err_tip(|| "Reading WorkResponse proto body from persistent worker")?;
            <WorkResponse as ProstMessage>::decode(&buf[..])
                .map_err(|e| make_err!(Code::Internal, "Decoding WorkResponse proto body: {e}"))
        }
        WireFormat::Json => {
            // Newline-delimited JSON.
            let mut line = Vec::with_capacity(256);
            loop {
                let mut byte = [0u8; 1];
                let n = stdout
                    .read(&mut byte)
                    .await
                    .err_tip(|| "Reading WorkResponse JSON byte from persistent worker")?;
                if n == 0 {
                    return Err(make_err!(
                        Code::Aborted,
                        "Persistent worker closed stdout before sending a full JSON response"
                    ));
                }
                if byte[0] == b'\n' {
                    if line.is_empty() {
                        continue; // tolerate blank lines between responses
                    }
                    break;
                }
                line.push(byte[0]);
                if line.len() > 64 * 1024 * 1024 {
                    return Err(make_err!(
                        Code::OutOfRange,
                        "Persistent worker WorkResponse JSON line exceeds 64 MiB cap"
                    ));
                }
            }
            WorkResponse::decode_framed(&line, WireFormat::Json)
        }
    }
}

/// Read a protobuf varint from the reader. Reused for the length prefix of a
/// length-delimited frame.
async fn read_varint(r: &mut BufReader<ChildStdout>) -> Result<usize, Error> {
    let mut result: u64 = 0;
    for shift in (0..64).step_by(7) {
        let mut byte = [0u8; 1];
        let n = r
            .read(&mut byte)
            .await
            .err_tip(|| "Reading varint byte from persistent worker stdout")?;
        if n == 0 {
            return Err(make_err!(
                Code::Aborted,
                "Persistent worker closed stdout while reading varint"
            ));
        }
        result |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            return usize::try_from(result).map_err(|_| {
                make_err!(
                    Code::OutOfRange,
                    "Varint length {result} does not fit in usize"
                )
            });
        }
    }
    Err(make_err!(
        Code::OutOfRange,
        "Varint did not terminate within 10 bytes"
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use nativelink_macro::nativelink_test;

    use super::*;

    const INSTANCE_NAME: &str = "instance_name";

    struct TestWorkerProgram {
        executable: PathBuf,
        startup_args: Vec<String>,
    }

    impl TestWorkerProgram {
        fn startup_args(&self) -> &[String] {
            &self.startup_args
        }
    }

    /// The worker process gets only the environment it is given. The shell
    /// scripts need PATH to find `sleep` wherever the tests run; PowerShell
    /// needs the rest of what Windows sets, so there the whole environment
    /// goes through, as `action_environment` does with its defaults.
    fn path_env() -> Vec<(String, String)> {
        if cfg!(windows) {
            std::env::vars().collect()
        } else {
            vec![(
                "PATH".to_string(),
                std::env::var("PATH").unwrap_or_default(),
            )]
        }
    }

    #[cfg(unix)]
    fn echo_script(working_dir: &Path, unix_body: &str, _windows_body: &str) -> TestWorkerProgram {
        let path = working_dir.join("worker.sh");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(unix_body.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);

        TestWorkerProgram {
            executable: PathBuf::from("/bin/sh"),
            startup_args: vec![path.display().to_string()],
        }
    }

    #[cfg(windows)]
    fn echo_script(working_dir: &Path, _unix_body: &str, windows_body: &str) -> TestWorkerProgram {
        let path = working_dir.join("worker.ps1");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(windows_body.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);

        TestWorkerProgram {
            executable: PathBuf::from("powershell.exe"),
            startup_args: vec![
                "-NoProfile".to_owned(),
                "-ExecutionPolicy".to_owned(),
                "Bypass".to_owned(),
                "-File".to_owned(),
                path.display().to_string(),
            ],
        }
    }

    #[nativelink_test]
    async fn shutdown_kills_unresponsive_worker() {
        // A worker that never reads/writes — shutdown grace expires, we SIGKILL.
        let dir = tempfile::tempdir().unwrap();
        let script = echo_script(dir.path(), "exec sleep 30\n", "Start-Sleep -Seconds 30\n");
        let worker = LiveWorker::spawn(
            &script.executable,
            script.startup_args(),
            WireFormat::Json,
            dir.path(),
            &path_env(),
            INSTANCE_NAME,
            false,
        )
        .unwrap();
        let start = Instant::now();
        worker.shutdown(Duration::from_millis(100)).await;
        // SIGKILL should arrive well within a second.
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[nativelink_test]
    async fn dispatch_json_round_trip() {
        // A worker scripted to read one JSON line and echo a canned response.
        let dir = tempfile::tempdir().unwrap();
        let script = echo_script(
            dir.path(),
            // Read one line, ignore it, emit a fixed response. Newline-terminated.
            "read line\necho '{\"exitCode\":0,\"output\":\"ok\"}'\n",
            "$line = [Console]::In.ReadLine()\n[Console]::Out.WriteLine('{\"exitCode\":0,\"output\":\"ok\"}')\n",
        );
        let mut worker = LiveWorker::spawn(
            &script.executable,
            script.startup_args(),
            WireFormat::Json,
            dir.path(),
            &path_env(),
            INSTANCE_NAME,
            false,
        )
        .unwrap();

        let req = WorkRequest {
            arguments: vec!["compile".into()],
            ..WorkRequest::default()
        };
        let resp = worker.dispatch(&req).await.unwrap();
        assert_eq!(resp.exit_code, 0);
        assert_eq!(resp.output, "ok");
        assert_eq!(worker.request_count(), 1);

        worker.shutdown(Duration::from_secs(1)).await;
    }

    #[nativelink_test]
    async fn dispatch_timeout_kills_worker() {
        let dir = tempfile::tempdir().unwrap();
        // Worker reads, then sleeps forever instead of responding.
        let script = echo_script(
            dir.path(),
            "read line\nexec sleep 60\n",
            "$line = [Console]::In.ReadLine()\nStart-Sleep -Seconds 60\n",
        );
        let mut worker = LiveWorker::spawn(
            &script.executable,
            script.startup_args(),
            WireFormat::Json,
            dir.path(),
            &path_env(),
            INSTANCE_NAME,
            false,
        )
        .unwrap();

        let req = WorkRequest {
            arguments: vec!["compile".into()],
            ..WorkRequest::default()
        };
        let result = worker
            .dispatch_with_timeout(&req, Duration::from_millis(100))
            .await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code, Code::DeadlineExceeded);
        assert!(worker.ended_by_signal(Duration::from_secs(5)).await);
    }

    /// Whether `pid` has exited; a zombie counts, since its parent may be
    /// slow to reap it.
    #[cfg(unix)]
    fn exited(pid: i32) -> bool {
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            return stat
                .rsplit(')')
                .next()
                .is_some_and(|rest| rest.trim_start().starts_with('Z'));
        }
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) != 0 }
    }

    #[cfg(unix)]
    async fn wait_until_exited(pid: i32) -> bool {
        for _ in 0..50 {
            if exited(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// Every way a pooled process is ended takes what it forked into its
    /// group, as a one-shot action's kill does.
    #[cfg(unix)]
    #[nativelink_test]
    async fn kill_takes_children() {
        for (how, after_request) in [
            ("timeout", "exec sleep 60"),
            ("shutdown", "exec sleep 60"),
            ("shutdown", "exit 0"),
            ("drop", "exec sleep 60"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let script = echo_script(
                dir.path(),
                &format!("sleep 60 &\necho $! > helper.pid\nread line\n{after_request}\n"),
                "",
            );
            let mut worker = LiveWorker::spawn(
                &script.executable,
                script.startup_args(),
                WireFormat::Json,
                dir.path(),
                &path_env(),
                INSTANCE_NAME,
                false,
            )
            .unwrap();
            let pid_file = dir.path().join("helper.pid");
            let mut helper = None;
            for _ in 0..50 {
                helper = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|pid| pid.trim().parse::<i32>().ok());
                if helper.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let helper = helper.expect("the tool wrote its helper's pid");
            match how {
                "timeout" => {
                    let err = worker
                        .dispatch_with_timeout(&WorkRequest::default(), Duration::from_millis(100))
                        .await
                        .unwrap_err();
                    assert_eq!(err.code, Code::DeadlineExceeded);
                    assert!(
                        wait_until_exited(helper).await,
                        "the helper outlived the timeout kill"
                    );
                    drop(worker);
                }
                "shutdown" => worker.shutdown(Duration::from_millis(200)).await,
                _ => drop(worker),
            }
            assert!(
                wait_until_exited(helper).await,
                "the helper outlived {how} ({after_request})"
            );
        }
    }

    /// The host pid of the process whose arguments include `marker`.
    #[cfg(target_os = "linux")]
    fn host_pid_of(marker: &str) -> Option<i32> {
        std::fs::read_dir("/proc")
            .ok()?
            .flatten()
            .find_map(|entry| {
                let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
                let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
                cmdline
                    .split(|byte| *byte == 0)
                    .any(|arg| arg == marker.as_bytes())
                    .then_some(pid)
            })
    }

    /// In namespaces the tool is its PID namespace's first process, under a
    /// reaper, and every way it is ended still takes what it forked. The
    /// tool's `$!` is a pid in its own namespace, so the helper is found by
    /// its arguments instead.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn namespaced_kill_takes_children() {
        if !crate::namespace_utils::namespaces_supported(false, false) {
            eprintln!("SKIP: namespaces unavailable");
            return;
        }
        for (case, (how, after_request)) in [
            ("timeout", "exec sleep 60"),
            ("shutdown", "exec sleep 60"),
            ("shutdown", "exit 0"),
            ("drop", "exec sleep 60"),
        ]
        .into_iter()
        .enumerate()
        {
            let marker = format!("60.{}{case}", std::process::id());
            let dir = tempfile::tempdir().unwrap();
            let script = echo_script(
                dir.path(),
                &format!("sleep {marker} &\nread line\n{after_request}\n"),
                "",
            );
            let mut worker = LiveWorker::spawn(
                &script.executable,
                script.startup_args(),
                WireFormat::Json,
                dir.path(),
                &path_env(),
                INSTANCE_NAME,
                true,
            )
            .unwrap();
            let mut helper = None;
            for _ in 0..50 {
                helper = host_pid_of(&marker);
                if helper.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let helper = helper.expect("the namespaced tool started its helper");
            match how {
                "timeout" => {
                    let err = worker
                        .dispatch_with_timeout(&WorkRequest::default(), Duration::from_millis(100))
                        .await
                        .unwrap_err();
                    assert_eq!(err.code, Code::DeadlineExceeded);
                    assert!(
                        wait_until_exited(helper).await,
                        "the helper outlived the timeout kill"
                    );
                    drop(worker);
                }
                "shutdown" => worker.shutdown(Duration::from_millis(200)).await,
                _ => drop(worker),
            }
            assert!(
                wait_until_exited(helper).await,
                "the helper outlived {how} ({after_request}), namespaced"
            );
        }
    }

    /// `stop` kills the group while the leader is still unreaped, so the
    /// group id cannot have been reused; only `reap` lets the pid go.
    #[cfg(unix)]
    #[nativelink_test]
    async fn stop_kills_the_group_before_reaping_its_leader() {
        let dir = tempfile::tempdir().unwrap();
        let script = echo_script(dir.path(), "exit 0\n", "");
        let mut worker = LiveWorker::spawn(
            &script.executable,
            script.startup_args(),
            WireFormat::Json,
            dir.path(),
            &path_env(),
            INSTANCE_NAME,
            false,
        )
        .unwrap();
        let pid = i32::try_from(worker.pid().unwrap()).unwrap();
        worker.stop(Duration::from_secs(5)).await;
        // SAFETY: signal 0 only checks that the process exists.
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            0,
            "reaped before its group was killed"
        );
        worker.reap(Duration::from_secs(5)).await;
        // SAFETY: as above.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    }

    /// A process that does not go even after SIGKILL (stuck in the kernel)
    /// is waited for at most the grace.
    #[nativelink_test]
    async fn a_stuck_exit_is_not_awaited_past_the_grace() {
        let waited = tokio::time::timeout(
            Duration::from_secs(5),
            within_grace(
                Duration::from_millis(100),
                Some(1),
                core::future::pending::<()>(),
            ),
        )
        .await;
        assert_eq!(waited, Ok(None));
    }

    #[nativelink_test]
    async fn rejects_multiplex_request_id() {
        let dir = tempfile::tempdir().unwrap();
        let script = echo_script(
            dir.path(),
            "read line\necho '{\"exitCode\":0}'\n",
            "$line = [Console]::In.ReadLine()\n[Console]::Out.WriteLine('{\"exitCode\":0}')\n",
        );
        let mut worker = LiveWorker::spawn(
            &script.executable,
            script.startup_args(),
            WireFormat::Json,
            dir.path(),
            &path_env(),
            INSTANCE_NAME,
            false,
        )
        .unwrap();
        let req = WorkRequest {
            request_id: 7,
            ..WorkRequest::default()
        };
        let err = worker.dispatch(&req).await.unwrap_err();
        assert_eq!(err.code, Code::InvalidArgument);
        worker.shutdown(Duration::from_secs(1)).await;
    }
}
