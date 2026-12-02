// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

mod utils {
    pub(crate) mod scheduler_utils;
}

use futures::{StreamExt, join};
use nativelink_config::schedulers::{
    HistoricalResourceSpec, PlatformPropertyAddition, PlatformPropertyReplacement,
    PropertyModification, PropertyModifierSpec, PropertyType, SchedulerSpec, SimpleSpec,
};
use nativelink_config::stores::MemorySpec;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_metric::{MetricFieldData, MetricKind, MetricsComponent};
use nativelink_proto::build::bazel::remote::execution::v2::RequestMetadata;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker;
use nativelink_scheduler::default_scheduler_factory::scheduler_factory;
use nativelink_scheduler::historical_resource_scheduler::HistoricalResourceScheduler;
use nativelink_scheduler::known_platform_property_provider::KnownPlatformPropertyProvider;
use nativelink_scheduler::mock_scheduler::MockActionScheduler;
use nativelink_scheduler::property_modifier_scheduler::PropertyModifierScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::action_messages::{
    ActionStage, ActionState, ActionUniqueQualifier, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{ClientStateManager, OperationFilter};
use nativelink_util::origin_event::{BAZEL_METADATA_KEY, request_metadata_to_baggage};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use nativelink_util::store_trait::Store;
use opentelemetry::KeyValue;
use opentelemetry::baggage::BaggageExt;
use opentelemetry::context::{Context, FutureExt as OtelFutureExt};
use pretty_assertions::assert_eq;
use tokio::sync::{mpsc, watch};
use utils::scheduler_utils::{
    Backend, BackendScheduler, INSTANCE_NAME, TokioWatchActionStateResult, make_base_action_info,
    scheduler_on,
};

struct TestContext {
    mock_scheduler: Arc<MockActionScheduler>,
    modifier_scheduler: PropertyModifierScheduler,
}

fn make_modifier_scheduler(modifications: Vec<PropertyModification>) -> TestContext {
    let mock_scheduler = Arc::new(MockActionScheduler::new());
    let config = PropertyModifierSpec {
        modifications,
        scheduler: Box::new(SchedulerSpec::Simple(SimpleSpec::default())),
    };
    let modifier_scheduler = PropertyModifierScheduler::new(&config, mock_scheduler.clone());
    TestContext {
        mock_scheduler,
        modifier_scheduler,
    }
}

#[nativelink_test]
async fn add_action_adds_property() -> Result<(), Error> {
    let name = "name".to_string();
    let value = "value".to_string();
    let context =
        make_modifier_scheduler(vec![PropertyModification::Add(PlatformPropertyAddition {
            name: name.clone(),
            value: value.clone(),
        })]);
    let action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::zero_digest());
    let (_forward_watch_channel_tx, forward_watch_channel_rx) =
        watch::channel(Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest: action_info.unique_qualifier.digest(),
            last_transition_timestamp: SystemTime::now(),
        }));
    let client_operation_id = OperationId::default();
    let (_, (passed_client_operation_id, action_info)) = join!(
        context
            .modifier_scheduler
            .add_action(client_operation_id.clone(), action_info.clone()),
        context
            .mock_scheduler
            .expect_add_action(Ok(Box::new(TokioWatchActionStateResult::new(
                client_operation_id.clone(),
                action_info,
                forward_watch_channel_rx
            )))),
    );
    assert_eq!(client_operation_id, passed_client_operation_id);
    assert_eq!(
        HashMap::from([(name, value)]),
        action_info.platform_properties
    );
    Ok(())
}

#[nativelink_test]
async fn add_action_overwrites_property() -> Result<(), Error> {
    let name = "name".to_string();
    let original_value = "value".to_string();
    let replaced_value = "replaced".to_string();
    let context =
        make_modifier_scheduler(vec![PropertyModification::Add(PlatformPropertyAddition {
            name: name.clone(),
            value: replaced_value.clone(),
        })]);
    let mut action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::zero_digest())
        .as_ref()
        .clone();
    action_info
        .platform_properties
        .insert(name.clone(), original_value);
    let action_info = Arc::new(action_info);
    let (_forward_watch_channel_tx, forward_watch_channel_rx) =
        watch::channel(Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest: action_info.unique_qualifier.digest(),
            last_transition_timestamp: SystemTime::now(),
        }));
    let client_operation_id = OperationId::default();
    let (_, (passed_client_operation_id, action_info)) = join!(
        context
            .modifier_scheduler
            .add_action(client_operation_id.clone(), action_info.clone()),
        context
            .mock_scheduler
            .expect_add_action(Ok(Box::new(TokioWatchActionStateResult::new(
                client_operation_id.clone(),
                action_info,
                forward_watch_channel_rx
            )))),
    );
    assert_eq!(client_operation_id, passed_client_operation_id);
    assert_eq!(
        HashMap::from([(name, replaced_value)]),
        action_info.platform_properties
    );
    Ok(())
}

#[nativelink_test]
async fn add_action_property_added_after_remove() -> Result<(), Error> {
    let name = "name".to_string();
    let value = "value".to_string();
    let context = make_modifier_scheduler(vec![
        PropertyModification::Remove(name.clone()),
        PropertyModification::Add(PlatformPropertyAddition {
            name: name.clone(),
            value: value.clone(),
        }),
    ]);
    let action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::zero_digest());
    let (_forward_watch_channel_tx, forward_watch_channel_rx) =
        watch::channel(Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest: action_info.unique_qualifier.digest(),
            last_transition_timestamp: SystemTime::now(),
        }));
    let client_operation_id = OperationId::default();
    let (_, (passed_client_operation_id, action_info)) = join!(
        context
            .modifier_scheduler
            .add_action(client_operation_id.clone(), action_info.clone()),
        context
            .mock_scheduler
            .expect_add_action(Ok(Box::new(TokioWatchActionStateResult::new(
                client_operation_id.clone(),
                action_info,
                forward_watch_channel_rx
            )))),
    );
    assert_eq!(client_operation_id, passed_client_operation_id);
    assert_eq!(
        HashMap::from([(name, value)]),
        action_info.platform_properties
    );
    Ok(())
}

#[nativelink_test]
async fn add_action_property_remove_after_add() -> Result<(), Error> {
    let name = "name".to_string();
    let value = "value".to_string();
    let context = make_modifier_scheduler(vec![
        PropertyModification::Add(PlatformPropertyAddition {
            name: name.clone(),
            value,
        }),
        PropertyModification::Remove(name.clone()),
    ]);
    let action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::zero_digest());
    let (_forward_watch_channel_tx, forward_watch_channel_rx) =
        watch::channel(Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest: action_info.unique_qualifier.digest(),
            last_transition_timestamp: SystemTime::now(),
        }));
    let client_operation_id = OperationId::default();
    let (_, (passed_client_operation_id, action_info)) = join!(
        context
            .modifier_scheduler
            .add_action(client_operation_id.clone(), action_info.clone()),
        context
            .mock_scheduler
            .expect_add_action(Ok(Box::new(TokioWatchActionStateResult::new(
                client_operation_id.clone(),
                action_info,
                forward_watch_channel_rx
            )))),
    );
    assert_eq!(client_operation_id, passed_client_operation_id);
    assert_eq!(HashMap::from([]), action_info.platform_properties);
    Ok(())
}

#[nativelink_test]
async fn add_action_property_replace() -> Result<(), Error> {
    let name = "name".to_string();
    let new_name = "new_name".to_string();
    let value = "value".to_string();
    let context = make_modifier_scheduler(vec![PropertyModification::Replace(
        PlatformPropertyReplacement {
            name: name.clone(),
            value: None,
            new_name: new_name.clone(),
            new_value: None,
        },
    )]);
    let mut action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::zero_digest());
    Arc::make_mut(&mut action_info)
        .platform_properties
        .insert(name, value.clone());
    let (_forward_watch_channel_tx, forward_watch_channel_rx) =
        watch::channel(Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest: action_info.unique_qualifier.digest(),
            last_transition_timestamp: SystemTime::now(),
        }));
    let client_operation_id = OperationId::default();
    let (_, (passed_client_operation_id, action_info)) = join!(
        context
            .modifier_scheduler
            .add_action(client_operation_id.clone(), action_info.clone()),
        context
            .mock_scheduler
            .expect_add_action(Ok(Box::new(TokioWatchActionStateResult::new(
                client_operation_id.clone(),
                action_info,
                forward_watch_channel_rx
            )))),
    );
    assert_eq!(client_operation_id, passed_client_operation_id);
    assert_eq!(
        HashMap::from([(new_name, value)]),
        action_info.platform_properties
    );
    Ok(())
}

#[nativelink_test]
async fn add_action_property_replace_match_value() -> Result<(), Error> {
    let name = "name".to_string();
    let new_name = "new_name".to_string();
    let value = "value".to_string();
    let context = make_modifier_scheduler(vec![PropertyModification::Replace(
        PlatformPropertyReplacement {
            name: name.clone(),
            value: Some(value.clone()),
            new_name: new_name.clone(),
            new_value: None,
        },
    )]);
    let mut action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::zero_digest());
    Arc::make_mut(&mut action_info)
        .platform_properties
        .insert(name.clone(), value.clone());
    let (_forward_watch_channel_tx, forward_watch_channel_rx) =
        watch::channel(Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest: action_info.unique_qualifier.digest(),
            last_transition_timestamp: SystemTime::now(),
        }));
    let client_operation_id = OperationId::default();
    let (_, (passed_client_operation_id, action_info)) = join!(
        context
            .modifier_scheduler
            .add_action(client_operation_id.clone(), action_info.clone()),
        context
            .mock_scheduler
            .expect_add_action(Ok(Box::new(TokioWatchActionStateResult::new(
                client_operation_id.clone(),
                action_info,
                forward_watch_channel_rx
            )))),
    );
    assert_eq!(client_operation_id, passed_client_operation_id);
    assert_eq!(
        HashMap::from([(new_name, value)]),
        action_info.platform_properties
    );
    Ok(())
}

#[nativelink_test]
async fn add_action_property_replace_value() -> Result<(), Error> {
    let name = "name".to_string();
    let new_name = "new_name".to_string();
    let value = "value".to_string();
    let value_two = "value_two".to_string();
    let context = make_modifier_scheduler(vec![PropertyModification::Replace(
        PlatformPropertyReplacement {
            name: name.clone(),
            value: None,
            new_name: new_name.clone(),
            new_value: Some(value_two.clone()),
        },
    )]);
    let mut action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::zero_digest());
    Arc::make_mut(&mut action_info)
        .platform_properties
        .insert(name.clone(), value.clone());
    let (_forward_watch_channel_tx, forward_watch_channel_rx) =
        watch::channel(Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest: action_info.unique_qualifier.digest(),
            last_transition_timestamp: SystemTime::now(),
        }));
    let client_operation_id = OperationId::default();
    let (_, (passed_client_operation_id, action_info)) = join!(
        context
            .modifier_scheduler
            .add_action(client_operation_id.clone(), action_info.clone()),
        context
            .mock_scheduler
            .expect_add_action(Ok(Box::new(TokioWatchActionStateResult::new(
                client_operation_id.clone(),
                action_info,
                forward_watch_channel_rx
            )))),
    );
    assert_eq!(client_operation_id, passed_client_operation_id);
    assert_eq!(
        HashMap::from([(new_name, value_two)]),
        action_info.platform_properties
    );
    Ok(())
}

#[nativelink_test]
async fn add_action_property_remove() -> Result<(), Error> {
    let name = "name".to_string();
    let value = "value".to_string();
    let context = make_modifier_scheduler(vec![PropertyModification::Remove(name.clone())]);
    let mut action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::zero_digest())
        .as_ref()
        .clone();
    action_info.platform_properties.insert(name, value);
    let action_info = Arc::new(action_info);
    let (_forward_watch_channel_tx, forward_watch_channel_rx) =
        watch::channel(Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest: action_info.unique_qualifier.digest(),
            last_transition_timestamp: SystemTime::now(),
        }));
    // let platform_property_manager = Arc::new(PlatformPropertyManager::new(HashMap::new()));
    let client_operation_id = OperationId::default();
    let (_, (passed_client_operation_id, action_info)) = join!(
        context
            .modifier_scheduler
            .add_action(client_operation_id.clone(), action_info.clone()),
        context
            .mock_scheduler
            .expect_add_action(Ok(Box::new(TokioWatchActionStateResult::new(
                client_operation_id.clone(),
                action_info,
                forward_watch_channel_rx
            )))),
    );
    assert_eq!(client_operation_id, passed_client_operation_id);
    assert_eq!(HashMap::from([]), action_info.platform_properties);
    Ok(())
}

#[nativelink_test]
async fn find_by_client_operation_id_call_passed() -> Result<(), Error> {
    let context = make_modifier_scheduler(vec![]);
    let client_operation_id = OperationId::default();
    let (actual_result, actual_filter) = join!(
        context
            .modifier_scheduler
            .filter_operations(OperationFilter {
                client_operation_id: Some(client_operation_id.clone()),
                ..Default::default()
            }),
        context
            .mock_scheduler
            .expect_filter_operations(Ok(Box::pin(futures::stream::empty()))),
    );
    assert_eq!(true, actual_result.unwrap().next().await.is_none());
    assert_eq!(
        OperationFilter {
            client_operation_id: Some(client_operation_id),
            ..Default::default()
        },
        actual_filter
    );
    Ok(())
}

#[nativelink_test]
async fn remove_adds_to_underlying_manager() -> Result<(), Error> {
    let name = "name".to_string();
    let context = make_modifier_scheduler(vec![PropertyModification::Remove(name.clone())]);
    let known_properties = Vec::new();
    let instance_name_fut = context
        .mock_scheduler
        .expect_get_known_properties(Ok(known_properties));
    let known_props_fut = context
        .modifier_scheduler
        .get_known_properties(INSTANCE_NAME);
    let (actual_instance_name, known_props) = join!(instance_name_fut, known_props_fut);
    assert_eq!(Ok(vec![name]), known_props);
    assert_eq!(actual_instance_name, INSTANCE_NAME);
    Ok(())
}

#[nativelink_test]
async fn remove_retains_type_in_underlying_manager() -> Result<(), Error> {
    let name = "name".to_string();
    let context = make_modifier_scheduler(vec![PropertyModification::Remove(name.clone())]);
    let known_properties = vec![name.clone()];
    let instance_name_fut = context
        .mock_scheduler
        .expect_get_known_properties(Ok(known_properties));
    let known_props_fut = context
        .modifier_scheduler
        .get_known_properties(INSTANCE_NAME);
    let (_, known_props) = join!(instance_name_fut, known_props_fut);
    assert_eq!(Ok(vec![name]), known_props);
    Ok(())
}

#[nativelink_test]
async fn replace_retains_type_in_underlying_manager() -> Result<(), Error> {
    let name = "name".to_string();
    let context = make_modifier_scheduler(vec![PropertyModification::Replace(
        PlatformPropertyReplacement {
            name: name.clone(),
            value: None,
            new_name: "new_name".to_string(),
            new_value: None,
        },
    )]);
    let known_properties = vec![name.clone()];
    let instance_name_fut = context
        .mock_scheduler
        .expect_get_known_properties(Ok(known_properties));
    let known_props_fut = context
        .modifier_scheduler
        .get_known_properties(INSTANCE_NAME);
    let (_, known_props) = join!(instance_name_fut, known_props_fut);
    assert_eq!(Ok(vec![name]), known_props);
    Ok(())
}

/// What a metrics publish emits: each value with the path of the groups it
/// was published under.
#[derive(Clone, Default)]
struct MetricsCollector {
    groups: Arc<std::sync::Mutex<Vec<String>>>,
    stack: Arc<std::sync::Mutex<Vec<usize>>>,
    leaves: Arc<std::sync::Mutex<Vec<String>>>,
}

#[derive(Default)]
struct NameOf(String);

impl tracing::field::Visit for NameOf {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "__name" {
            self.0 = value.to_string();
        }
    }
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn core::fmt::Debug) {
        if field.name() == "__name" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for MetricsCollector {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "nativelink_metric"
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut name = NameOf::default();
        span.record(&mut name);
        let mut groups = self.groups.lock().unwrap();
        groups.push(name.0);
        tracing::span::Id::from_u64(groups.len() as u64)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut name = NameOf::default();
        event.record(&mut name);
        let groups = self.groups.lock().unwrap();
        let mut path: Vec<&str> = self
            .stack
            .lock()
            .unwrap()
            .iter()
            .map(|id| groups[*id - 1].as_str())
            .filter(|group| !group.is_empty())
            .collect();
        path.push(&name.0);
        self.leaves.lock().unwrap().push(path.join("/"));
    }
    fn enter(&self, span: &tracing::span::Id) {
        self.stack
            .lock()
            .unwrap()
            .push(usize::try_from(span.into_u64()).unwrap());
    }
    fn exit(&self, _: &tracing::span::Id) {
        self.stack.lock().unwrap().pop();
    }
}

/// Every leaf a publish of `component` emits.
fn published(component: &dyn KnownPlatformPropertyProvider) -> Vec<String> {
    let collector = MetricsCollector::default();
    tracing::subscriber::with_default(collector.clone(), || {
        MetricsComponent::publish(component, MetricKind::Component, MetricFieldData::default())
    })
    .expect("metrics publish");
    collector.leaves.lock().unwrap().clone()
}

/// However the simple scheduler is wrapped, its queue is published through
/// the wrappers, so the queued count does not go missing from the metrics
/// the moment a wrapper is configured.
#[nativelink_test]
async fn queued_actions_are_published_through_every_wrapper() -> Result<(), Error> {
    let hints_file = std::env::temp_dir().join(format!("hints-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&hints_file, "[]").unwrap();
    let simple = serde_json::json!({ "simple": {} });
    let modifier = |inner| serde_json::json!({ "property_modifier": { "modifications": [], "scheduler": inner } });
    let historical = |inner| serde_json::json!({ "historical_resource": { "hints_file": hints_file, "scheduler": inner } });
    let compositions = [
        ("simple", simple.clone()),
        ("property_modifier > simple", modifier(simple.clone())),
        ("historical_resource > simple", historical(simple.clone())),
        (
            "property_modifier > historical_resource > simple",
            modifier(historical(simple.clone())),
        ),
        (
            "cache_lookup > property_modifier > simple",
            serde_json::json!({ "cache_lookup": { "ac_store": "ac", "scheduler": modifier(simple.clone()) } }),
        ),
    ];
    let stores = StoreManager::new();
    stores.add_store("ac", Store::new(MemoryStore::new(&MemorySpec::default())))?;
    for (composition, spec) in compositions {
        for queued in [0u8, 1, 3] {
            let case = format!("{composition}, {queued} queued");
            let spec: SchedulerSpec = serde_json::from_value(spec.clone()).unwrap();
            let (scheduler, _worker_scheduler, _) = scheduler_factory(&spec, &stores, None).await?;
            let scheduler = scheduler.expect("an action scheduler");
            let mut listeners = Vec::new();
            for digest in 0..queued {
                let mut action_info =
                    make_base_action_info(UNIX_EPOCH, DigestInfo::new([digest; 32], 1));
                // Past the cache lookup at once, so it is queued on return.
                let (ActionUniqueQualifier::Cacheable(unique_key)
                | ActionUniqueQualifier::Uncacheable(unique_key)) =
                    action_info.unique_qualifier.clone();
                Arc::make_mut(&mut action_info).unique_qualifier =
                    ActionUniqueQualifier::Uncacheable(unique_key);
                listeners.push(
                    scheduler
                        .add_action(OperationId::default(), action_info)
                        .await?,
                );
            }

            let leaves = published(scheduler.as_ref());
            assert_eq!(
                leaves
                    .iter()
                    .filter(|leaf| leaf.ends_with("matching_engine_state_manager/max_job_retries"))
                    .count(),
                1,
                "{case}: the simple scheduler is published once: {leaves:?}"
            );
            let in_queue: HashSet<&str> = leaves
                .iter()
                .filter(|leaf| leaf.contains("matching_engine_state_manager/"))
                .filter_map(|leaf| leaf.split_once("sorted_action_infos/queued/"))
                .filter_map(|(_, rest)| rest.split('/').next())
                .collect();
            assert_eq!(in_queue.len(), usize::from(queued), "{case}: {leaves:?}");
            // The clients waited throughout.
            drop(listeners);
        }
    }
    drop(std::fs::remove_file(hints_file));
    Ok(())
}

/// A key in an action that the matcher has no rule of its own for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyClass {
    /// Declared as a minimum, with a value that is not a number, and
    /// removed by the property modifier before it is parsed.
    Removed,
    /// Declared as ignorable; no worker has to have it.
    Ignorable,
    /// Not declared at all.
    Undeclared,
    /// A disk size from a hint, where the ladder sizes only CPU and memory.
    UnreservedHint,
}

/// What the one worker has for the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerSide {
    Absent,
    Same,
    Different,
}

/// Property modifier over historical resource over the simple scheduler on
/// `backend`, with one worker; returns the stage the action reaches in one
/// matching pass and the properties it was dispatched with.
async fn run_key_through_the_stack(
    backend: Backend,
    class: KeyClass,
    side: WorkerSide,
    hints_file: &str,
) -> Result<(ActionStage, Vec<String>), Error> {
    let (key, action_value, worker_value) = match (class, side) {
        (KeyClass::Removed, WorkerSide::Same) => ("strip", "abc", Some("1")),
        (KeyClass::Removed, _) => ("strip", "abc", Some("2")),
        (KeyClass::Ignorable, _) => ("ignored", "x", Some("y")),
        (KeyClass::Undeclared, _) => ("region", "us", Some("eu")),
        (KeyClass::UnreservedHint, _) => ("disk_kb", "614", Some("1")),
    };
    let worker_value = match side {
        WorkerSide::Absent => None,
        WorkerSide::Same if class != KeyClass::Removed => Some(action_value),
        _ => worker_value,
    };
    let BackendScheduler {
        scheduler,
        fake_redis: _fake_redis,
        ..
    } = scheduler_on(
        backend,
        &SimpleSpec {
            supported_platform_properties: Some(HashMap::from(
                [
                    ("cpu_count", PropertyType::Minimum),
                    ("memory_kb", PropertyType::Minimum),
                    ("disk_kb", PropertyType::Minimum),
                    ("strip", PropertyType::Minimum),
                    ("pool", PropertyType::Exact),
                    ("ignored", PropertyType::Ignore),
                ]
                .map(|(name, kind)| (name.to_string(), kind)),
            )),
            ..SimpleSpec::default()
        },
    )
    .await?;
    let historical_spec: HistoricalResourceSpec = serde_json::from_value(serde_json::json!({
        "hints_file": hints_file,
        "classes": [
            { "name": "s", "cpu_count": 1000, "memory_kb": 2_097_152 },
            { "name": "m", "cpu_count": 2000, "memory_kb": 6_291_456 },
        ],
        "default_class": "m",
        "scheduler": { "simple": {} },
    }))
    .unwrap();
    let historical = HistoricalResourceScheduler::new(
        &historical_spec,
        scheduler.clone(),
        Arc::new(HistoricalResourceScheduler::sketch_from_spec(
            &historical_spec,
        )),
    );
    let stack = PropertyModifierScheduler::new(
        &PropertyModifierSpec {
            modifications: vec![PropertyModification::Remove("strip".to_string())],
            scheduler: Box::new(SchedulerSpec::Simple(SimpleSpec::default())),
        },
        Arc::new(historical),
    );

    let mut worker_properties = HashMap::from([
        (
            "cpu_count".to_string(),
            PlatformPropertyValue::Minimum(4000),
        ),
        (
            "memory_kb".to_string(),
            PlatformPropertyValue::Minimum(8_388_608),
        ),
        ("pool".to_string(), PlatformPropertyValue::Exact("a".into())),
    ]);
    if let Some(value) = worker_value {
        let value = match key {
            "strip" | "disk_kb" => PlatformPropertyValue::Minimum(value.parse().unwrap()),
            "ignored" => PlatformPropertyValue::Ignore(value.to_string()),
            _ => PlatformPropertyValue::Unknown(value.to_string()),
        };
        worker_properties.insert(key.to_string(), value);
    }
    let (tx, mut rx) = mpsc::channel(16);
    scheduler
        .add_worker(Worker::new(
            WorkerId("worker".to_string()),
            PlatformProperties::new(worker_properties),
            tx,
            0,
            0,
        ))
        .await?;

    let mut action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::new([7u8; 32], 1));
    let properties = &mut Arc::make_mut(&mut action_info).platform_properties;
    properties.insert("pool".to_string(), "a".to_string());
    if class != KeyClass::UnreservedHint {
        properties.insert(key.to_string(), action_value.to_string());
    }
    // The hint is found by the action's mnemonic.
    let context = if class == KeyClass::UnreservedHint {
        Context::current_with_baggage(vec![KeyValue::new(
            BAZEL_METADATA_KEY,
            request_metadata_to_baggage(&RequestMetadata {
                action_mnemonic: "Genrule".to_string(),
                ..Default::default()
            }),
        )])
    } else {
        Context::new()
    };
    let listener = stack
        .add_action(OperationId::default(), action_info)
        .with_context(context)
        .await?;
    scheduler.do_try_match_for_test().await?;
    let stage = listener.as_state().await?.0.stage.clone();
    let mut dispatched = Vec::new();
    while let Ok(update) = rx.try_recv() {
        if let Some(update_for_worker::Update::StartAction(start)) = update.update {
            dispatched = start
                .platform
                .unwrap_or_default()
                .properties
                .into_iter()
                .map(|property| property.name)
                .collect();
        }
    }
    Ok((stage, dispatched))
}

/// Each kind of key the matcher has no rule of its own for reaches a worker
/// through the whole scheduler stack, on both backends: removed and
/// ignorable keys whatever the worker has, an undeclared key unless the
/// worker has it with another value, and a hinted dimension the ladder does
/// not size is dropped before it can strand the action.
#[nativelink_test]
async fn every_kind_of_unknown_key_reaches_a_worker_through_the_stack() -> Result<(), Error> {
    let hints_file = std::env::temp_dir().join(format!("hints-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(
        &hints_file,
        r#"{ "hints": [ { "action_mnemonic": "Genrule", "disk_kb": 614 } ] }"#,
    )
    .unwrap();
    for backend in Backend::ALL {
        for class in [
            KeyClass::Removed,
            KeyClass::Ignorable,
            KeyClass::Undeclared,
            KeyClass::UnreservedHint,
        ] {
            for side in [WorkerSide::Absent, WorkerSide::Same, WorkerSide::Different] {
                let case = format!("{backend:?}, {class:?}, worker {side:?}");
                let (stage, dispatched) =
                    run_key_through_the_stack(backend, class, side, &hints_file.to_string_lossy())
                        .await?;
                if class == KeyClass::Undeclared && side == WorkerSide::Different {
                    assert_eq!(stage, ActionStage::Queued, "{case}");
                    continue;
                }
                assert_eq!(stage, ActionStage::Executing, "{case}");
                for key in ["strip", "disk_kb"] {
                    assert!(
                        !dispatched.contains(&key.to_string()),
                        "{case}: {dispatched:?}"
                    );
                }
            }
        }
    }
    drop(std::fs::remove_file(hints_file));
    Ok(())
}
