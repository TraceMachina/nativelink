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

//! Verifies that `scheduler.matching.dispatched` counts only actions actually
//! sent to a worker, not dispatches requeued because the worker's channel was
//! full.

use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker;
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::operation_state_manager::ClientStateManager;
use nativelink_util::platform_properties::PlatformProperties;
use opentelemetry::metrics::{
    Counter, InstrumentBuilder, InstrumentProvider, Meter, MeterProvider, SyncInstrument,
};
use opentelemetry::{InstrumentationScope, KeyValue, global};
use pretty_assertions::assert_eq;
use tokio::sync::{Notify, mpsc};
use utils::scheduler_utils::make_base_action_info;

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;

#[derive(Clone)]
struct MatchingDispatchedProvider(Arc<AtomicU64>);

impl MeterProvider for MatchingDispatchedProvider {
    fn meter_with_scope(&self, _scope: InstrumentationScope) -> Meter {
        Meter::new(Arc::new(self.clone()))
    }
}

impl InstrumentProvider for MatchingDispatchedProvider {
    fn u64_counter(&self, builder: InstrumentBuilder<'_, Counter<u64>>) -> Counter<u64> {
        Counter::new(Arc::new(MatchingDispatchedInstrument {
            count: self.0.clone(),
            enabled: builder.name == "scheduler.matching.dispatched",
        }))
    }
}

struct MatchingDispatchedInstrument {
    count: Arc<AtomicU64>,
    enabled: bool,
}

impl SyncInstrument<u64> for MatchingDispatchedInstrument {
    fn measure(&self, value: u64, _attributes: &[KeyValue]) {
        if self.enabled {
            self.count.fetch_add(value, Ordering::SeqCst);
        }
    }
}

#[nativelink_test]
async fn full_worker_channel_does_not_increment_matching_dispatched_metric() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let matching_dispatched = Arc::new(AtomicU64::new(0));
    global::set_meter_provider(MatchingDispatchedProvider(matching_dispatched.clone()));

    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, worker_scheduler) = SimpleScheduler::new_with_callback(
        &SimpleSpec::default(),
        memory_awaited_action_db_factory(0, &task_change_notify, MockInstantWrapped::default),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );

    let worker_id = WorkerId("worker-full".to_string());
    // Capacity 1: ConnectionResult fills the channel, so the first StartAction fails with ResourceExhausted.
    let (tx, mut rx) = mpsc::channel(1);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::new(HashMap::new()),
            tx,
            NOW_TIME,
            1,
        ))
        .await?;

    let _listener = scheduler
        .add_action(
            OperationId::default(),
            make_base_action_info(
                UNIX_EPOCH + Duration::from_secs(NOW_TIME),
                DigestInfo::new([7u8; 32], 128),
            ),
        )
        .await?;

    scheduler.do_try_match_for_test().await?;
    assert_eq!(
        matching_dispatched.load(Ordering::SeqCst),
        0,
        "scheduler.matching.dispatched must not count a dispatch refused by a full channel"
    );

    // Drain ConnectionResult, lift pause via keepalive, and match again.
    let connected = rx.recv().await.unwrap();
    assert!(matches!(
        connected.update,
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    worker_scheduler
        .worker_keep_alive_received(&worker_id, NOW_TIME + 1, None)
        .await?;
    scheduler.do_try_match_for_test().await?;

    let started = rx.recv().await.unwrap();
    assert!(matches!(
        started.update,
        Some(update_for_worker::Update::StartAction(_))
    ));
    assert_eq!(
        matching_dispatched.load(Ordering::SeqCst),
        1,
        "scheduler.matching.dispatched must increment once the action is actually sent"
    );
    Ok(())
}
