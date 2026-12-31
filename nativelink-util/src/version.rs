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

use core::fmt::Display;

use tracing::warn;

/// The `NativeLink` release this binary was built from. Cargo sets it from
/// the workspace version; a Bazel build reports `0.0.0`, the same as
/// `nativelink --version`.
pub const NATIVELINK_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Logs a warning when the release `peer` (a worker id, or "scheduler")
/// reported differs from this one, and returns whether it did. An empty
/// `peer_version` is a peer that predates the field; it is not a mismatch.
///
/// Workers and schedulers are expected to run the same release. When they
/// do not, a change to the wire protocol between them can surface as an
/// unrelated-looking error, so the warning names both versions.
pub fn warn_on_version_mismatch(peer: impl Display, peer_version: &str) -> bool {
    if peer_version.is_empty() || peer_version == NATIVELINK_VERSION {
        return false;
    }
    warn!(
        local_version = NATIVELINK_VERSION,
        peer_version,
        %peer,
        "NativeLink version mismatch between worker and scheduler; errors may come from an incompatible protocol change"
    );
    true
}
