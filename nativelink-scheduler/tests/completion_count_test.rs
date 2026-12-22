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

//! `execution.completed.count` counts each completion exactly once, by the
//! state manager, whichever way the action completed. That the count's
//! series stay bounded however many actions complete is
//! `execution_completed_count_cardinality_test.rs`.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Once};
use std::time::SystemTime;

use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::ActionResult as ProtoActionResult;
use nativelink_scheduler::awaited_action_db::AwaitedActionDb;
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler_state_manager::SimpleSchedulerStateManager;
use nativelink_scheduler::worker_registry::WorkerRegistry;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionUniqueKey, ActionUniqueQualifier, OperationId,
    WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::metrics::{EXECUTION_RESULT, EXECUTION_WORKER_ID};
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, MatchingEngineStateManager, OperationFilter,
    OperationStageFlags, UpdateOperationType, WorkerStateManager,
};
use opentelemetry::metrics::{
    Counter, InstrumentBuilder, InstrumentProvider, Meter, MeterProvider, SyncInstrument,
};
use opentelemetry::{InstrumentationScope, KeyValue, global};
use tokio::sync::Notify;

const NOW_TIME: u64 = 10_000;
const CLIENT_ACTION_TIMEOUT: Duration = Duration::from_mins(5);

/// One series of `execution.completed.count`: its attributes, sorted by key.
type Series = Vec<(String, String)>;

/// Every `execution.completed.count` series recorded so far and its total.
#[derive(Default)]
struct Recorder(Mutex<HashMap<Series, u64>>);

impl Recorder {
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    fn series(&self) -> Vec<(Series, u64)> {
        let mut series: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(series, value)| (series.clone(), *value))
            .collect();
        series.sort();
        series
    }
}

#[derive(Clone)]
struct RecordingMeterProvider(Arc<Recorder>);

impl MeterProvider for RecordingMeterProvider {
    fn meter_with_scope(&self, _scope: InstrumentationScope) -> Meter {
        Meter::new(Arc::new(self.clone()))
    }
}

impl InstrumentProvider for RecordingMeterProvider {
    fn u64_counter(&self, builder: InstrumentBuilder<'_, Counter<u64>>) -> Counter<u64> {
        Counter::new(Arc::new(RecordingInstrument {
            recorder: self.0.clone(),
            enabled: builder.name == "execution.completed.count",
        }))
    }
}

struct RecordingInstrument {
    recorder: Arc<Recorder>,
    enabled: bool,
}

impl SyncInstrument<u64> for RecordingInstrument {
    fn measure(&self, value: u64, attributes: &[KeyValue]) {
        if !self.enabled {
            return;
        }
        let mut series: Series = attributes
            .iter()
            .map(|attr| (attr.key.to_string(), attr.value.to_string()))
            .collect();
        series.sort();
        *self.recorder.0.lock().unwrap().entry(series).or_default() += value;
    }
}

/// `EXECUTION_METRICS` binds its instruments to whichever meter provider is
/// global when it is first touched, so one recorder serves every test in this
/// binary and the tests take turns on it.
static RECORDER: LazyLock<Arc<Recorder>> = LazyLock::new(Arc::default);
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn install_recorder() -> Arc<Recorder> {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| global::set_meter_provider(RecordingMeterProvider(RECORDER.clone())));
    RECORDER.clear();
    RECORDER.clone()
}

fn make_system_time(add_time: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(NOW_TIME + add_time))
        .unwrap()
}

fn action_info(digest: u8) -> Arc<ActionInfo> {
    let action_digest = DigestInfo::new([digest; 32], 512);
    Arc::new(ActionInfo {
        command_digest: action_digest,
        input_root_digest: action_digest,
        timeout: Duration::ZERO,
        platform_properties: HashMap::default(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: make_system_time(0),
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: "main".to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: action_digest,
        }),
    })
}

fn state_manager() -> Arc<
    SimpleSchedulerStateManager<
        impl AwaitedActionDb,
        MockInstantWrapped,
        fn() -> MockInstantWrapped,
    >,
> {
    let task_change_notify = Arc::new(Notify::new());
    SimpleSchedulerStateManager::new(
        5,
        Duration::from_mins(2),
        CLIENT_ACTION_TIMEOUT,
        Duration::from_mins(15),
        memory_awaited_action_db_factory(0, &task_change_notify, MockInstantWrapped::default),
        MockInstantWrapped::default,
        Some(Arc::new(WorkerRegistry::new())),
    )
}

/// Queues an action and returns its operation id and the client's listener.
async fn queue(
    state_mgr: &(impl ClientStateManager + MatchingEngineStateManager),
    digest: u8,
) -> Result<(OperationId, Box<dyn ActionStateResult>), Error> {
    let client = state_mgr
        .add_action(OperationId::default(), action_info(digest))
        .await?;
    let mut queued = MatchingEngineStateManager::filter_operations(
        state_mgr,
        OperationFilter {
            stages: OperationStageFlags::Queued,
            ..Default::default()
        },
    )
    .await?;
    let operation = queued.next().await.expect("one queued operation");
    let operation_id = operation.as_state().await?.0.client_operation_id.clone();
    Ok((operation_id, client))
}

/// Runs a queued action on `worker_id` to `stage`.
async fn run_to(
    state_mgr: &(impl MatchingEngineStateManager + WorkerStateManager),
    operation_id: &OperationId,
    worker_id: &WorkerId,
    stage: ActionStage,
) -> Result<(), Error> {
    state_mgr
        .assign_operation(operation_id, Ok(worker_id))
        .await?;
    state_mgr
        .update_operation(
            operation_id,
            worker_id,
            UpdateOperationType::UpdateWithActionStage(stage),
        )
        .await
}

/// A result whose action exited 0; `ActionResult::default()` carries the
/// internal error exit code.
fn succeeded() -> ActionResult {
    ActionResult {
        exit_code: 0,
        ..ActionResult::default()
    }
}

fn value<'a>(series: &'a Series, key: &str) -> Option<&'a str> {
    series
        .iter()
        .find(|(series_key, _)| series_key == key)
        .map(|(_, value)| value.as_str())
}

/// Asserts the recorder holds exactly one completion and returns its series.
fn one_completion(recorder: &Recorder) -> Series {
    let series = recorder.series();
    let total: u64 = series.iter().map(|(_, value)| value).sum();
    assert_eq!(total, 1, "one completion counted once: {series:?}");
    let (series, _) = series.into_iter().next().unwrap();
    series
}

#[nativelink_test]
async fn an_executed_action_is_counted_once_with_its_worker() -> Result<(), Error> {
    let _serial = SERIAL.lock().await;
    let recorder = install_recorder();
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let state_mgr = state_manager();
    let worker_id = WorkerId::from(String::from("worker"));

    let (operation_id, _client) = queue(state_mgr.as_ref(), 1).await?;
    run_to(
        state_mgr.as_ref(),
        &operation_id,
        &worker_id,
        ActionStage::Completed(succeeded()),
    )
    .await?;

    let series = one_completion(&recorder);
    assert_eq!(value(&series, EXECUTION_RESULT), Some("success"));
    assert_eq!(value(&series, EXECUTION_WORKER_ID), Some("worker"));
    Ok(())
}

#[nativelink_test]
async fn a_cache_hit_is_counted_once() -> Result<(), Error> {
    let _serial = SERIAL.lock().await;
    let recorder = install_recorder();
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let state_mgr = state_manager();
    let worker_id = WorkerId::from(String::from("worker"));

    let (operation_id, _client) = queue(state_mgr.as_ref(), 2).await?;
    run_to(
        state_mgr.as_ref(),
        &operation_id,
        &worker_id,
        ActionStage::CompletedFromCache(ProtoActionResult::default()),
    )
    .await?;

    let series = one_completion(&recorder);
    assert_eq!(value(&series, EXECUTION_RESULT), Some("cache_hit"));
    Ok(())
}

/// A queued action retired because its client went away is a completion too,
/// and is counted once like any other.
#[nativelink_test]
async fn an_abandoned_queued_action_is_counted_once() -> Result<(), Error> {
    let _serial = SERIAL.lock().await;
    let recorder = install_recorder();
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let state_mgr = state_manager();

    let (_operation_id, client) = queue(state_mgr.as_ref(), 3).await?;
    drop(client);
    MockClock::advance(CLIENT_ACTION_TIMEOUT + Duration::from_mins(1));
    assert_eq!(state_mgr.sweep_abandoned_queued_actions().await?, 1);

    one_completion(&recorder);
    Ok(())
}

/// A queued action whose client a lookup by id finds gone is completed there,
/// and is counted once like any other.
#[nativelink_test]
async fn a_queued_action_timed_out_by_a_lookup_is_counted_once() -> Result<(), Error> {
    let _serial = SERIAL.lock().await;
    let recorder = install_recorder();
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let state_mgr = state_manager();

    let (operation_id, client) = queue(state_mgr.as_ref(), 4).await?;
    drop(client);
    MockClock::advance(CLIENT_ACTION_TIMEOUT + Duration::from_mins(1));
    let still_queued = MatchingEngineStateManager::filter_operations(
        state_mgr.as_ref(),
        OperationFilter {
            stages: OperationStageFlags::Queued,
            operation_id: Some(operation_id),
            ..Default::default()
        },
    )
    .await?
    .count()
    .await;
    assert_eq!(still_queued, 0);

    one_completion(&recorder);
    Ok(())
}
