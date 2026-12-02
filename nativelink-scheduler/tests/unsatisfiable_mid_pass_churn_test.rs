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

//! A matching pass leaves an action it would fail as unsatisfiable alone
//! when the fleet changed while the pass ran, since a worker that just
//! joined might run it. A worker of a kind the fleet already has changes
//! nothing, and must not put the failure off: in a pool that scales up and
//! down, some pass or other always has a worker joining in the middle.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::poll;
use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::UpdateForWorker;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionInfo, ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::ClientStateManager;
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::{Semaphore, mpsc};
use utils::scheduler_utils::{
    Backend, BackendScheduler, gated_scheduler_on, make_base_action_info,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
const TIMEOUT_S: u64 = 60;
/// Real time a step may take before the test calls it stuck.
const STUCK: Duration = Duration::from_secs(10);

/// A worker with no GPU; the receiver keeps its stream open.
async fn add_cpu_worker(
    scheduler: &SimpleScheduler,
    name: &str,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    let (tx, rx) = mpsc::channel(16);
    scheduler
        .add_worker(Worker::new(
            WorkerId(name.to_string()),
            PlatformProperties::default(),
            tx,
            NOW_TIME,
            1,
        ))
        .await?;
    Ok(rx)
}

#[nativelink_test]
async fn a_worker_of_a_kind_already_there_joining_mid_pass_does_not_put_the_failure_off()
-> Result<(), Error> {
    for backend in Backend::ALL {
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        // A pass reads the queue when `listing` has a permit for it, and is
        // handed each action when `handing` has one.
        let listing = Arc::new(Semaphore::new(0));
        let handing = Arc::new(Semaphore::new(0));
        let BackendScheduler {
            scheduler,
            task_change_notify,
            fake_redis: _fake_redis,
            ..
        } = gated_scheduler_on(
            backend,
            &SimpleSpec {
                supported_platform_properties: Some(HashMap::from([(
                    "gpu_count".to_string(),
                    PropertyType::Minimum,
                )])),
                unsatisfiable_action_timeout_s: TIMEOUT_S,
                // The clock moves while nothing polls the client.
                client_action_timeout_s: 1_000_000,
                ..SimpleSpec::default()
            },
            handing.clone(),
            Some(listing.clone()),
            OperationId::default,
        )
        .await?;
        let _first_worker = add_cpu_worker(&scheduler, "first").await?;
        // No other scheduler has workers, and that has been known for long
        // enough to be relied on.
        scheduler.set_peer_schedulers_for_test(Vec::new()).await;
        MockClock::advance(Duration::from_secs(TIMEOUT_S));
        scheduler.set_peer_schedulers_for_test(Vec::new()).await;

        let base = make_base_action_info(
            UNIX_EPOCH + MockClock::time(),
            DigestInfo::new([2u8; 32], 512),
        );
        let mut listener = scheduler
            .add_action(
                OperationId::default(),
                Arc::new(ActionInfo {
                    platform_properties: HashMap::from([(
                        "gpu_count".to_string(),
                        "1".to_string(),
                    )]),
                    ..(*base).clone()
                }),
            )
            .await?;

        // One pass sees that no worker can run the action; its time starts.
        listing.add_permits(1);
        handing.add_permits(1);
        tokio::time::timeout(STUCK, async {
            while scheduler.next_wake_for_test().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{backend:?}: no pass found the action unsatisfiable"));

        MockClock::advance(Duration::from_secs(TIMEOUT_S));
        scheduler.set_peer_schedulers_for_test(Vec::new()).await;
        // Two passes begin, noting the fleet as it is, and wait to read the
        // queue: the scheduler's own, then one started here.
        task_change_notify.notify_one();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let pass = scheduler.do_try_match_for_test();
        tokio::pin!(pass);
        assert!(poll!(&mut pass).is_pending(), "{backend:?}");
        // While they wait, a worker like the first joins. Both passes then
        // read the queue; one that begins after the join gets no turn.
        let _second_worker = add_cpu_worker(&scheduler, "second").await?;
        listing.add_permits(2);
        handing.add_permits(2);

        let failed = async {
            let mut pass_ended = false;
            loop {
                let (state, _) = tokio::select! {
                    changed = listener.changed() => changed?,
                    // Our own pass, if it is the one that got to read.
                    result = &mut pass, if !pass_ended => {
                        pass_ended = true;
                        result?;
                        continue;
                    }
                };
                if let ActionStage::Completed(result) = &state.stage {
                    return Ok::<_, Error>(result.error.clone());
                }
            }
        };
        let error = tokio::time::timeout(STUCK, failed)
            .await
            .unwrap_or_else(|_| {
                panic!("{backend:?}: the pass the worker joined in left the action queued")
            })?
            .unwrap_or_else(|| panic!("{backend:?}: the action finished without an error"));
        assert_eq!(
            error.code,
            Code::FailedPrecondition,
            "{backend:?}: {error:?}"
        );
    }
    Ok(())
}
