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

//! The id a worker names itself by, kept in a file beside its work
//! directory. A process restarted in place (a container restarted in its
//! pod after an OOM kill, say) reconnects under the id of the one that
//! died and reports nothing running, so the scheduler requeues what that
//! one ran at once instead of holding it for the adoption window.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use tracing::warn;
use uuid::Uuid;

/// An id no process has used: `name` and a random UUID.
pub fn fresh(name: &str) -> String {
    format!("{name}{}", Uuid::new_v4().hyphenated())
}

/// The longest id a scheduler takes from a worker.
const MAX_WORKER_ID_LEN: usize = 256;

/// `worker_id` if a scheduler takes it (at most 256 bytes, no spaces or
/// control characters), or else none: the scheduler names the worker, as
/// it named every worker before, and the worker keeps nothing across a
/// lost connection. A worker sending an id the scheduler refuses would
/// never register.
pub fn sendable(worker_id: String) -> String {
    if worker_id.len() <= MAX_WORKER_ID_LEN
        && !worker_id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return worker_id;
    }
    warn!(
        %worker_id,
        "A scheduler refuses this id (over 256 bytes, or with spaces or control characters); this worker lets the scheduler name it and keeps nothing across a lost connection"
    );
    String::new()
}

/// The id kept beside `work_directory`, or a fresh one kept there from now
/// on. The file comes back locked, and stays locked while it lives, so two
/// live processes never share an id: one that finds the lock taken uses a
/// fresh id, as does one that cannot use the file, with a warning.
pub fn kept_beside(work_directory: &Path, name: &str) -> (String, Option<File>) {
    let Some(dir_name) = work_directory.file_name() else {
        warn!(
            work_directory = %work_directory.display(),
            "No file beside this work directory to keep the worker id in; a restart of this process gets a new id"
        );
        return (fresh(name), None);
    };
    let path = work_directory.with_file_name(format!("{}.worker_id", dir_name.to_string_lossy()));
    match kept_in(&path, name) {
        Ok(Some((id, file))) => (id, Some(file)),
        Ok(None) => {
            warn!(
                path = %path.display(),
                "Another live worker process keeps its id in this file; this one takes a new id"
            );
            (fresh(name), None)
        }
        Err(err) => {
            warn!(
                path = %path.display(),
                ?err,
                "Could not keep the worker id in this file; a restart of this process gets a new id"
            );
            (fresh(name), None)
        }
    }
}

/// `None` when another open file holds the lock.
fn kept_in(path: &Path, name: &str) -> io::Result<Option<(String, File)>> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(err)) => return Err(err),
    }
    let mut stored = Vec::new();
    file.read_to_end(&mut stored)?;
    // The host the id was written on, then the id.
    let host = this_host().unwrap_or_default();
    let stored = str::from_utf8(&stored)
        .ok()
        .and_then(|stored| stored.split_once('\n'))
        .map(|(stored_host, id)| (stored_host, id.trim()))
        .filter(|(_, id)| {
            id.strip_prefix(name)
                .is_some_and(|rest| Uuid::parse_str(rest).is_ok())
        });
    match stored {
        Some((stored_host, id)) if stored_host == host => {
            return Ok(Some((id.to_string(), file)));
        }
        Some((stored_host, _)) => warn!(
            path = %path.display(),
            stored_host,
            host,
            "This worker id was kept on another host (a copied volume?); this worker takes a new id"
        ),
        None => {}
    }
    let id = fresh(name);
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(format!("{host}\n{id}").as_bytes())?;
    Ok(Some((id, file)))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn this_host() -> Option<String> {
    let mut name = [0u8; 256];
    // SAFETY: gethostname writes at most `name.len()` bytes into `name`.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) } != 0 {
        return None;
    }
    let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
    String::from_utf8(name[..end].to_vec()).ok()
}

/// shortcut: no host is read here, so an id file copied from another host
/// is taken as this one's; read the host name here too once a worker runs
/// on such a platform.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const fn this_host() -> Option<String> {
    None
}
