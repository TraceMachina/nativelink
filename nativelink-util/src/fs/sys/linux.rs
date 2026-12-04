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

use std::io;
use std::os::unix::io::AsRawFd;

/// Advise the kernel to drop page cache for this file's contents.
pub(crate) fn advise_dontneed(file: &tokio::fs::File) {
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is an open descriptor owned by `file`; `posix_fadvise` has
    // no memory safety preconditions and ignores unsupported filesystems.
    let ret = unsafe { libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED) };
    if ret != 0 {
        tracing::debug!(
            fd,
            ret,
            "posix_fadvise(DONTNEED) returned non-zero (best-effort, ignoring)",
        );
    }
}

/// Enable [`IP_FREEBIND`](`libc::IP_FREEBIND`) before binding a socket.
pub fn set_freebind<F: AsRawFd>(socket: &F) -> Result<(), io::Error> {
    let enable = 1;
    let optlen = libc::socklen_t::try_from(size_of::<libc::c_int>())
        .expect("size of c_int always fits in socklen_t");

    // SAFETY: we pass in a valid fd, initialized optval, and matching optlen.
    let ret = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_FREEBIND,
            core::ptr::addr_of!(enable).cast(),
            optlen,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
