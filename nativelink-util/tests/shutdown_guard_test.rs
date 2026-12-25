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

use core::time::Duration;

use nativelink_macro::nativelink_test;
use nativelink_util::shutdown_guard::{Priority, ShutdownGuard};
use tokio::sync::broadcast;

/// The original's wait must hold while a clone is alive and return once
/// it is dropped. Before, the promotion inside `wait_for` took one off the
/// clone's count, so a single clone looked already gone.
#[nativelink_test]
async fn wait_for_holds_until_the_clone_drops() {
    let mut original = ShutdownGuard::default();
    let clone = original.clone();

    let held =
        tokio::time::timeout(Duration::from_millis(50), original.wait_for(Priority::P0)).await;
    assert!(
        held.is_err(),
        "wait_for returned while a clone was still alive"
    );

    drop(clone);
    tokio::time::timeout(Duration::from_secs(1), original.wait_for(Priority::P0))
        .await
        .expect("wait_for should return once the clone is dropped");
}

/// The production path: the SIGTERM handler broadcasts a clone, a listener
/// receives it (another clone), the buffered value is dropped, and the
/// handler waits. The listener's guard is what has to hold the process.
#[nativelink_test]
async fn a_guard_received_over_a_broadcast_holds_the_wait() {
    let mut original = ShutdownGuard::default();
    let (tx, mut rx) = broadcast::channel::<ShutdownGuard>(4);
    tx.send(original.clone()).expect("send");
    let listener_guard = rx.recv().await.expect("recv");
    drop(tx);
    drop(rx);

    let held =
        tokio::time::timeout(Duration::from_millis(50), original.wait_for(Priority::P0)).await;
    assert!(
        held.is_err(),
        "wait_for returned while the listener still held its guard"
    );

    drop(listener_guard);
    tokio::time::timeout(Duration::from_secs(1), original.wait_for(Priority::P0))
        .await
        .expect("wait_for should return once the listener drops its guard");
}

/// Shutdown tiers must wake strictly in order:
/// `LeastImportant -> P2 -> P1 -> P0`.
#[nativelink_test]
async fn priority_tiers_drain_strictly_in_order() {
    let mut p0_guard = ShutdownGuard::default();
    let mut p1_guard = p0_guard.clone();
    let mut p2_guard = p0_guard.clone();
    let least_guard = p0_guard.clone();

    let p2_task = tokio::spawn(async move {
        p2_guard.wait_for(Priority::P2).await;
        p2_guard
    });
    let p1_task = tokio::spawn(async move {
        p1_guard.wait_for(Priority::P1).await;
        p1_guard
    });
    let p0_task = tokio::spawn(async move {
        p0_guard.wait_for(Priority::P0).await;
    });

    // Give tasks a chance to promote their guards.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!p2_task.is_finished(), "P2 must wait for LeastImportant");
    assert!(!p1_task.is_finished(), "P1 must wait for P2");
    assert!(!p0_task.is_finished(), "P0 must wait for P1");

    // Dropping LeastImportant wakes P2 only (P1 and P0 remain blocked while P2 holds its guard).
    drop(least_guard);
    let p2_held = tokio::time::timeout(Duration::from_secs(1), p2_task)
        .await
        .expect("P2 should wake once LeastImportant drops")
        .expect("p2 task join");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!p1_task.is_finished(), "P1 must wait while P2 holds guard");
    assert!(!p0_task.is_finished(), "P0 must wait while P2 holds guard");

    // Dropping P2 wakes P1 only (P0 remains blocked while P1 holds its guard).
    drop(p2_held);
    let p1_held = tokio::time::timeout(Duration::from_secs(1), p1_task)
        .await
        .expect("P1 should wake once P2 drops")
        .expect("p1 task join");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!p0_task.is_finished(), "P0 must wait while P1 holds guard");

    // Dropping P1 wakes P0.
    drop(p1_held);
    tokio::time::timeout(Duration::from_secs(1), p0_task)
        .await
        .expect("P0 should wake once P1 drops")
        .expect("p0 task join");
}
