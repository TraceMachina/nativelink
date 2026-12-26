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

use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_util::version::{NATIVELINK_VERSION, warn_on_version_mismatch};

#[nativelink_test]
async fn a_peer_on_the_same_version_is_not_reported() -> Result<(), Error> {
    assert!(!warn_on_version_mismatch("worker-1", NATIVELINK_VERSION));
    assert!(!logs_contain("version mismatch"));
    Ok(())
}

// A peer from before the version was sent reports it empty.
#[nativelink_test]
async fn a_peer_that_sends_no_version_is_not_reported() -> Result<(), Error> {
    assert!(!warn_on_version_mismatch("worker-1", ""));
    assert!(!logs_contain("version mismatch"));
    Ok(())
}

#[nativelink_test]
async fn a_peer_on_another_version_is_reported_with_both_versions() -> Result<(), Error> {
    assert!(warn_on_version_mismatch("worker-1", "0.0.1-other"));
    assert!(logs_contain("version mismatch"));
    assert!(logs_contain("peer_version=\"0.0.1-other\""));
    assert!(logs_contain(&format!(
        "local_version=\"{NATIVELINK_VERSION}\""
    )));
    assert!(logs_contain("peer=worker-1"));
    Ok(())
}
