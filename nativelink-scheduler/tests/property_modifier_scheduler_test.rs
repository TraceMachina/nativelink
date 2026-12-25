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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

mod utils {
    pub(crate) mod scheduler_utils;
}

use futures::{StreamExt, join};
use nativelink_config::schedulers::{
    PlatformPropertyAddition, PlatformPropertyConditionalAddition, PlatformPropertyReplacement,
    PropertyModification, PropertyModifierSpec, SchedulerSpec, SimpleSpec,
};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_scheduler::known_platform_property_provider::KnownPlatformPropertyProvider;
use nativelink_scheduler::mock_scheduler::MockActionScheduler;
use nativelink_scheduler::property_modifier_scheduler::PropertyModifierScheduler;
use nativelink_util::action_messages::{ActionStage, ActionState, OperationId};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{ClientStateManager, OperationFilter};
use pretty_assertions::assert_eq;
use tokio::sync::watch;
use utils::scheduler_utils::{INSTANCE_NAME, TokioWatchActionStateResult, make_base_action_info};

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

/// The platform properties the nested scheduler receives for an action that
/// sets `properties`, after `modifications`.
async fn properties_after(
    modifications: Vec<PropertyModification>,
    properties: &[(&str, &str)],
) -> HashMap<String, String> {
    let context = make_modifier_scheduler(modifications);
    let mut action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::zero_digest())
        .as_ref()
        .clone();
    action_info.platform_properties = properties
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    let action_info = Arc::new(action_info);
    let (_forward_watch_channel_tx, forward_watch_channel_rx) =
        watch::channel(Arc::new(ActionState {
            client_operation_id: OperationId::default(),
            stage: ActionStage::Queued,
            action_digest: action_info.unique_qualifier.digest(),
            last_transition_timestamp: SystemTime::now(),
        }));
    let client_operation_id = OperationId::default();
    let (_, (_, action_info)) = join!(
        context
            .modifier_scheduler
            .add_action(client_operation_id.clone(), action_info.clone()),
        context
            .mock_scheduler
            .expect_add_action(Ok(Box::new(TokioWatchActionStateResult::new(
                client_operation_id,
                action_info,
                forward_watch_channel_rx
            )))),
    );
    action_info.platform_properties
}

fn default_pool() -> PropertyModification {
    PropertyModification::Default(PlatformPropertyAddition {
        name: "pool".to_string(),
        value: "default".to_string(),
    })
}

#[nativelink_test]
async fn property_modifier_default_adds_when_absent() -> Result<(), Error> {
    assert_eq!(
        HashMap::from([
            ("cpu_arch".to_string(), "arm64".to_string()),
            ("pool".to_string(), "default".to_string()),
        ]),
        properties_after(vec![default_pool()], &[("cpu_arch", "arm64")]).await
    );
    Ok(())
}

#[nativelink_test]
async fn property_modifier_default_keeps_the_clients_value() -> Result<(), Error> {
    assert_eq!(
        HashMap::from([("pool".to_string(), "gpu".to_string())]),
        properties_after(vec![default_pool()], &[("pool", "gpu")]).await
    );
    Ok(())
}

fn pool_role_stamp() -> Vec<PropertyModification> {
    vec![
        PropertyModification::AddWhenPresent(PlatformPropertyConditionalAddition {
            when_present: "persistentWorkerKey".to_string(),
            name: "pool-role".to_string(),
            value: "persistent-workers".to_string(),
        }),
        PropertyModification::Default(PlatformPropertyAddition {
            name: "pool-role".to_string(),
            value: "general".to_string(),
        }),
    ]
}

fn props(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect()
}

#[nativelink_test]
async fn stamp_follows_key() -> Result<(), Error> {
    assert_eq!(
        props(&[("OSFamily", "Linux"), ("pool-role", "general")]),
        properties_after(pool_role_stamp(), &[("OSFamily", "Linux")]).await
    );
    assert_eq!(
        props(&[
            ("OSFamily", "Linux"),
            ("persistentWorkerKey", "abc123"),
            ("pool-role", "persistent-workers"),
        ]),
        properties_after(
            pool_role_stamp(),
            &[("OSFamily", "Linux"), ("persistentWorkerKey", "abc123")]
        )
        .await
    );
    Ok(())
}

#[nativelink_test]
async fn stamp_ignores_empty_key() -> Result<(), Error> {
    assert_eq!(
        props(&[("persistentWorkerKey", ""), ("pool-role", "general")]),
        properties_after(pool_role_stamp(), &[("persistentWorkerKey", "")]).await
    );
    Ok(())
}

#[nativelink_test]
async fn stamp_overwrites_client_value() -> Result<(), Error> {
    assert_eq!(
        props(&[
            ("persistentWorkerKey", "abc123"),
            ("pool-role", "persistent-workers")
        ]),
        properties_after(
            pool_role_stamp(),
            &[("persistentWorkerKey", "abc123"), ("pool-role", "general")]
        )
        .await
    );
    assert_eq!(
        props(&[("pool-role", "mine")]),
        properties_after(pool_role_stamp(), &[("pool-role", "mine")]).await
    );
    Ok(())
}

#[nativelink_test]
async fn stamp_is_independent_of_the_pool_pin() -> Result<(), Error> {
    let mut modifications = pool_role_stamp();
    modifications.push(default_pool());
    assert_eq!(
        props(&[
            ("persistentWorkerKey", "abc123"),
            ("pool", "gpu"),
            ("pool-role", "persistent-workers"),
        ]),
        properties_after(
            modifications,
            &[("persistentWorkerKey", "abc123"), ("pool", "gpu")]
        )
        .await
    );
    Ok(())
}

#[nativelink_test]
async fn add_when_present_reports_its_condition_as_known() -> Result<(), Error> {
    let context = make_modifier_scheduler(pool_role_stamp());
    let (_, known_props) = join!(
        context
            .mock_scheduler
            .expect_get_known_properties(Ok(Vec::new())),
        context
            .modifier_scheduler
            .get_known_properties(INSTANCE_NAME),
    );
    assert_eq!(Ok(vec!["persistentWorkerKey".to_string()]), known_props);
    Ok(())
}
