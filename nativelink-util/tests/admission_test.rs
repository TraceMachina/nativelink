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

use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_util::admission::{
    Budgets, CHARGE_WAIT, ObjectStorePools, TransferBudget, local_ports, pod_memory_bytes,
};
use pretty_assertions::assert_eq;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

#[nativelink_test]
async fn the_port_range_is_read_as_the_kernel_writes_it() -> Result<(), Error> {
    assert_eq!(local_ports("32768\t60999\n"), Some(28_232));
    assert_eq!(local_ports("1024 1024"), Some(1));
    assert_eq!(local_ports("60999 32768"), None);
    assert_eq!(local_ports("32768"), None);
    assert_eq!(local_ports("low high"), None);
    Ok(())
}

#[nativelink_test]
async fn budgets_derive_from_ports_and_memory_unless_configured() -> Result<(), Error> {
    let unknown = Budgets::derive(None, None, 0, 0);
    assert_eq!(
        unknown.object_store_requests, 9_410,
        "a third of the Linux default range"
    );
    assert_eq!(unknown.object_store_downloads(), 3_136);
    assert_eq!(unknown.find_missing_in_flight(), 2_352);
    assert_eq!(unknown.transfer_bytes, GIB);

    let pod = Budgets::derive(Some("50000 51023"), Some(16 * GIB), 0, 0);
    assert_eq!(pod.object_store_requests, 341);
    assert_eq!(pod.object_store_downloads(), 113);
    assert_eq!(pod.transfer_bytes, 4 * GIB);

    let tiny = Budgets::derive(Some("50000 50009"), Some(128 * MIB), 0, 0);
    assert_eq!(
        tiny.object_store_requests, 16,
        "never below one upload's blocks"
    );
    assert_eq!(tiny.transfer_bytes, 64 * MIB, "never below the floor");

    let configured = Budgets::derive(Some("32768 60999"), Some(16 * GIB), 100, 3 * GIB);
    assert_eq!(configured.object_store_requests, 100);
    assert_eq!(configured.transfer_bytes, 3 * GIB);
    Ok(())
}

#[nativelink_test]
async fn stores_of_one_provider_share_its_pools() -> Result<(), Error> {
    let shard_a = ObjectStorePools::shared("admission-test-shared", "account", false);
    let shard_b = ObjectStorePools::shared("admission-test-shared", "account", false);
    let before = shard_b.requests_available();
    let _request = shard_a.request().await;
    let _download = shard_a.download().await;
    assert_eq!(shard_b.requests_available(), before - 1);
    assert_eq!(shard_b.downloads_available(), before / 3 - 1);
    assert_eq!(
        shard_a.read_limit(),
        None,
        "no read limit unless a store asks"
    );

    let other = ObjectStorePools::shared("admission-test-other", "account", false);
    assert_eq!(other.requests_available(), before);
    Ok(())
}

#[nativelink_test]
async fn read_limits_are_per_domain_and_only_for_stores_that_ask() -> Result<(), Error> {
    let adaptive = ObjectStorePools::shared("admission-test-domains", "one", true);
    let same = ObjectStorePools::shared("admission-test-domains", "one", true);
    let other = ObjectStorePools::shared("admission-test-domains", "two", true);
    let fixed = ObjectStorePools::shared("admission-test-domains", "one", false);
    let max = adaptive.read_limit().unwrap();
    adaptive.record_read_throttled();
    assert_eq!(same.read_limit(), Some(max / 2));
    assert_eq!(other.read_limit(), Some(max), "another account is not cut");
    fixed.record_read_throttled();
    assert_eq!(
        same.read_limit(),
        Some(max / 2),
        "a store that did not ask cuts nothing"
    );
    Ok(())
}

/// Ten throttles 200 ms apart, a 2 s storm, leave a quarter of the limit.
#[nativelink_test(start_paused = true)]
async fn a_throttle_storm_cuts_a_read_limit_to_a_quarter_at_most() -> Result<(), Error> {
    let pools = ObjectStorePools::new("admission-test-storm", 4_000, 400, true);
    for _ in 0..10 {
        pools.record_read_throttled();
        tokio::time::sleep(Duration::from_millis(201)).await;
    }
    assert_eq!(pools.read_limit(), Some(100));
    Ok(())
}

#[nativelink_test(start_paused = true)]
async fn a_transfer_waits_its_turn_and_gives_up_after_the_wait() -> Result<(), Error> {
    let budget = TransferBudget::new(MIB);
    let first = budget.charge(768 * 1024).await?;
    let second = budget.charge(768 * 1024);
    tokio::pin!(second);
    assert!(
        futures::poll!(&mut second).is_pending(),
        "waits while the first holds the budget"
    );
    drop(first);
    let second = second.await?;

    let third = budget.charge(768 * 1024).await.unwrap_err();
    assert_eq!(third.code, Code::Unavailable);
    drop(second);
    assert_eq!(budget.available_bytes(), MIB);
    assert_eq!(CHARGE_WAIT, Duration::from_secs(30));
    Ok(())
}

#[nativelink_test(start_paused = true)]
async fn a_cancelled_wait_leaves_the_queue() -> Result<(), Error> {
    let budget = TransferBudget::new(MIB);
    let held = budget.charge(MIB).await?;
    {
        let cancelled = budget.charge(MIB);
        tokio::pin!(cancelled);
        assert!(futures::poll!(&mut cancelled).is_pending());
    }
    drop(held);
    let _small = budget.charge(1024).await?;
    let _rest = budget.charge(MIB - 1024).await?;
    Ok(())
}

#[nativelink_test]
async fn a_transfer_larger_than_the_whole_budget_is_refused_at_once() -> Result<(), Error> {
    let budget = TransferBudget::new(MIB);
    let err = budget.charge(2 * MIB).await.unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);
    assert!(err.to_string().contains("1048576 bytes in all"), "{err}");
    let _all = budget.charge_at_most_all(2 * MIB).await?;
    assert_eq!(budget.available_bytes(), 0);
    let _nothing = budget.charge(0).await?;
    Ok(())
}

/// A cgroup v1 pod is sized from its own limit, or the host's memory when
/// that is smaller.
#[nativelink_test]
async fn memory_comes_from_cgroup_v2_then_v1_then_the_host() -> Result<(), Error> {
    let host = Some(64 * GIB / 1024);
    assert_eq!(
        pod_memory_bytes(Some(4 * GIB / 1024), Some("2147483648\n"), host),
        Some(4 * GIB)
    );
    assert_eq!(
        pod_memory_bytes(None, Some("2147483648\n"), host),
        Some(2 * GIB)
    );
    assert_eq!(
        pod_memory_bytes(None, Some("9223372036854771712\n"), host),
        Some(64 * GIB),
        "v1 unlimited"
    );
    assert_eq!(
        pod_memory_bytes(None, Some("137438953472\n"), host),
        Some(64 * GIB),
        "a v1 limit above the host"
    );
    assert_eq!(pod_memory_bytes(None, None, host), Some(64 * GIB));
    assert_eq!(pod_memory_bytes(None, Some("garbage"), None), None);
    Ok(())
}
