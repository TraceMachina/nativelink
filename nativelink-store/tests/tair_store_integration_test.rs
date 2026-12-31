// Copyright 2024-2026 Trace Machina, Inc. All rights reserved.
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

use std::borrow::Cow;

use bytes::Bytes;
use futures::{StreamExt, pin_mut};
use nativelink_config::stores::{RedisMode, RedisSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_store::tair_store::TairStore;
use nativelink_util::store_trait::{
    SchedulerCurrentVersionProvider, SchedulerIndexProvider, SchedulerStore,
    SchedulerStoreDataProvider, SchedulerStoreDecodeTo, SchedulerStoreKeyProvider, StoreKey,
    TrueValue,
};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct TestOperation {
    operation_id: String,
    action: String,
    priority: u32,
    version: i64,
}

impl SchedulerStoreDataProvider for TestOperation {
    fn try_into_bytes(self) -> Result<Bytes, Error> {
        let json = serde_json::to_string(&self)
            .map_err(|e| make_err!(Code::Internal, "Failed to serialize TestOperation: {}", e))?;
        Ok(Bytes::from(json))
    }

    fn get_indexes(&self) -> Result<Vec<(&'static str, Bytes)>, Error> {
        Ok(vec![
            ("action", Bytes::from(self.action.clone())),
            ("operation_id", Bytes::from(self.operation_id.clone())),
            ("priority", Bytes::from(self.priority.to_string())),
        ])
    }
}

impl SchedulerStoreDecodeTo for TestOperation {
    type DecodeOutput = Self;

    fn decode(version: i64, data: Bytes) -> Result<Self::DecodeOutput, Error> {
        let mut operation: Self = serde_json::from_slice(&data)
            .map_err(|e| make_err!(Code::Internal, "Failed to deserialize TestOperation: {}", e))?;
        operation.version = version;
        Ok(operation)
    }
}

impl SchedulerStoreKeyProvider for TestOperation {
    type Versioned = TrueValue;

    fn get_key(&self) -> StoreKey<'static> {
        StoreKey::new_str(&self.operation_id).into_owned()
    }

    fn get_prefix(&self) -> Cow<'_, str> {
        Cow::Borrowed("test_operation")
    }
}

impl SchedulerCurrentVersionProvider for TestOperation {
    fn current_version(&self) -> i64 {
        self.version
    }
}

impl SchedulerIndexProvider for TestOperation {
    const KEY_PREFIX: &'static str = "test_operation";
    const INDEX_NAME: &'static str = "action";
    const MAYBE_SORT_KEY: Option<&'static str> = Some("priority");
    type Versioned = TrueValue;

    fn index_value(&self) -> Cow<'_, str> {
        Cow::Owned(self.action.clone())
    }
}

fn tair_spec_from_env() -> Result<RedisSpec, Error> {
    let uri = std::env::var("TAIR_URI").map_err(|_| {
        make_err!(
            Code::InvalidArgument,
            "TAIR_URI must be set when running ignored Tair integration tests"
        )
    })?;
    if uri.is_empty() {
        return Err(make_err!(
            Code::InvalidArgument,
            "TAIR_URI must not be empty"
        ));
    }
    let mut spec: RedisSpec = serde_json::from_value(serde_json::json!({
        "addresses": [uri],
        "key_prefix": "test_",
    }))
    .map_err(|e| make_err!(Code::InvalidArgument, "Invalid RedisSpec: {e}"))?;
    spec.mode = RedisMode::Standard;
    Ok(spec)
}

#[nativelink_test]
#[ignore = "requires a reachable TairSearch instance via TAIR_URI"]
async fn test_tair_store_update_data_with_real_tair() -> Result<(), Error> {
    let tair_store = TairStore::new_standard(tair_spec_from_env()?).await?;

    let test_operation = TestOperation {
        operation_id: "test-operation-123".to_string(),
        action: "test-action".to_string(),
        priority: 5,
        version: 0,
    };

    let _ = tair_store
        .as_ref()
        .update_data(test_operation.clone(), None)
        .await?;

    let decoded_operation = tair_store
        .as_ref()
        .get_and_decode(test_operation.clone())
        .await?
        .ok_or_else(|| make_err!(Code::NotFound, "Operation not found after update"))?;

    assert_eq!(decoded_operation.operation_id, test_operation.operation_id);
    assert_eq!(decoded_operation.action, test_operation.action);
    assert_eq!(decoded_operation.priority, test_operation.priority);
    Ok(())
}

#[nativelink_test]
#[ignore = "requires a reachable TairSearch instance via TAIR_URI"]
async fn test_tair_store_search_by_index_prefix_with_real_tair() -> Result<(), Error> {
    let tair_store = TairStore::new_standard(tair_spec_from_env()?).await?;

    let action = "test".to_string();
    let test_operations = vec![
        TestOperation {
            operation_id: "test-operation-priority-1".to_string(),
            action: action.clone(),
            priority: 1,
            version: 0,
        },
        TestOperation {
            operation_id: "test-operation-priority-2".to_string(),
            action: action.clone(),
            priority: 2,
            version: 0,
        },
        TestOperation {
            operation_id: "test-operation-priority-2-duplicate".to_string(),
            action: action.clone(),
            priority: 2,
            version: 0,
        },
        TestOperation {
            operation_id: "test-operation-priority-5".to_string(),
            action: action.clone(),
            priority: 5,
            version: 0,
        },
    ];

    for operation in &test_operations {
        let mut current_operation = operation.clone();
        let update_result = tair_store
            .as_ref()
            .update_data(current_operation.clone(), None)
            .await?;
        if update_result.is_none() {
            let existing = tair_store
                .as_ref()
                .get_and_decode(current_operation.clone())
                .await?
                .ok_or_else(|| {
                    make_err!(
                        Code::NotFound,
                        "Document {} not found",
                        operation.operation_id
                    )
                })?;
            current_operation.version = existing.version;
            tair_store
                .as_ref()
                .update_data(current_operation, None)
                .await?;
        }
    }

    let search_key = TestOperation {
        operation_id: String::new(),
        action: action.clone(),
        priority: 2,
        version: 0,
    };

    let mut found_operations = Vec::new();
    let stream = tair_store
        .as_ref()
        .search_by_index_prefix(search_key)
        .await?;
    pin_mut!(stream);

    while let Some(result) = stream.next().await {
        found_operations.push(result?);
    }

    assert!(
        found_operations.len() >= 3,
        "Should find at least 3 operations with action = test"
    );
    let mut last_priority = None;
    for operation in found_operations {
        assert_eq!(operation.action, action);
        if let Some(last) = last_priority {
            assert!(
                operation.priority >= last,
                "Operations are not sorted by priority"
            );
        }
        last_priority = Some(operation.priority);
    }

    Ok(())
}
