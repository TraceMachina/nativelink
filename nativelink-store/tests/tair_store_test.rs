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

use core::time::Duration;
use std::borrow::Cow;
use std::sync::Arc;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_store::redis_store::{
    ClusterRedisManager, DEFAULT_MAX_CHUNK_UPLOADS_PER_UPDATE, DEFAULT_MAX_COUNT_PER_CURSOR,
    LUA_VERSION_SET_SCRIPT, RedisStore,
};
use nativelink_store::tair_store::TairStore;
use nativelink_util::store_trait::{
    SchedulerCurrentVersionProvider, SchedulerIndexProvider, SchedulerStore,
    SchedulerStoreDataProvider, SchedulerStoreDecodeTo, SchedulerStoreKeyProvider, StoreKey,
    TrueValue,
};
use pretty_assertions::assert_eq;
use redis::Value;
use redis_test::{MockCmd, MockRedisConnection};

const DEFAULT_READ_CHUNK_SIZE: usize = 1024;
const DEFAULT_SCAN_COUNT: usize = 10_000;
const DEFAULT_MAX_PERMITS: usize = 100;

fn mock_uuid_generator() -> String {
    "550e8400-e29b-41d4-a716-446655440000".to_string()
}

async fn make_mock_redis_store(
    mut commands: Vec<MockCmd>,
    key_prefix: String,
    pub_sub_channel: Option<String>,
) -> RedisStore<MockRedisConnection, ClusterRedisManager<MockRedisConnection>> {
    let script = redis::Script::new(LUA_VERSION_SET_SCRIPT);
    commands.insert(
        0,
        MockCmd::new(
            redis::cmd("SCRIPT").arg("LOAD").arg(LUA_VERSION_SET_SCRIPT),
            Ok(Value::BulkString(script.get_hash().as_bytes().to_vec())),
        ),
    );
    let mock_connection = MockRedisConnection::new(commands);
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    RedisStore::new_from_builder_and_parts(
        pub_sub_channel,
        mock_uuid_generator,
        key_prefix,
        DEFAULT_READ_CHUNK_SIZE,
        DEFAULT_MAX_CHUNK_UPLOADS_PER_UPDATE,
        DEFAULT_SCAN_COUNT,
        DEFAULT_MAX_PERMITS,
        DEFAULT_MAX_COUNT_PER_CURSOR,
        Duration::from_secs(4),
        None,
        rx,
        ClusterRedisManager::new(mock_connection).await.unwrap(),
    )
    .await
    .unwrap()
}

#[derive(Debug, PartialEq, Eq)]
struct TestSchedulerDataVersioned {
    key: String,
    content: String,
    version: i64,
}

impl SchedulerStoreKeyProvider for TestSchedulerDataVersioned {
    type Versioned = TrueValue;

    fn get_key(&self) -> StoreKey<'static> {
        StoreKey::new_str(&self.key).into_owned()
    }
}

impl SchedulerStoreDataProvider for TestSchedulerDataVersioned {
    fn try_into_bytes(self) -> Result<Bytes, Error> {
        Ok(Bytes::from(self.content))
    }

    fn get_indexes(&self) -> Result<Vec<(&'static str, Bytes)>, Error> {
        Ok(vec![
            ("test_index", Bytes::from_static(b"test_value")),
            ("content_prefix", Bytes::from(self.content.clone())),
        ])
    }
}

impl SchedulerCurrentVersionProvider for TestSchedulerDataVersioned {
    fn current_version(&self) -> i64 {
        self.version
    }
}

impl SchedulerStoreDecodeTo for TestSchedulerDataVersioned {
    type DecodeOutput = Self;

    fn decode(version: i64, data: Bytes) -> Result<Self::DecodeOutput, Error> {
        Ok(Self {
            key: String::new(),
            content: String::from_utf8(data.to_vec()).unwrap(),
            version,
        })
    }
}

struct SearchByContentPrefix {
    prefix: String,
}

impl SchedulerIndexProvider for SearchByContentPrefix {
    const KEY_PREFIX: &'static str = "test:";
    const INDEX_NAME: &'static str = "content_prefix";
    const MAYBE_SORT_KEY: Option<&'static str> = Some("sort_key");
    type Versioned = TrueValue;

    fn index_value(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.prefix)
    }
}

impl SchedulerStoreDecodeTo for SearchByContentPrefix {
    type DecodeOutput = TestSchedulerDataVersioned;

    fn decode(version: i64, data: Bytes) -> Result<Self::DecodeOutput, Error> {
        TestSchedulerDataVersioned::decode(version, data)
    }
}

fn tair_versioned_write() -> MockCmd {
    MockCmd::new(
        redis::cmd("EVALSHA")
            .arg(redis::Script::new(LUA_VERSION_SET_SCRIPT).get_hash())
            .arg(1)
            .arg("tenant/test:key")
            .arg("0")
            .arg(604_800)
            .arg(b"payload".as_slice())
            .arg("")
            .arg("test_index")
            .arg(b"test_value".as_slice())
            .arg("content_prefix")
            .arg(b"payload".as_slice()),
        Ok(Value::Array(vec![Value::Int(1), Value::Int(1)])),
    )
}

fn tair_document_update(response: redis::RedisResult<Value>) -> MockCmd {
    MockCmd::new(
        redis::cmd("TFT.UPDATEDOCFIELD")
            .arg("tenant/tair_search__3e762c15")
            .arg("tenant/test:key")
            .arg(
                serde_json::json!({
                    "data": "payload",
                    "version": 1,
                    "test_index": "test_value",
                    "content_prefix": "payload"
                })
                .to_string(),
            ),
        response,
    )
}

fn tair_index_create(response: redis::RedisResult<Value>) -> MockCmd {
    MockCmd::new(
        redis::cmd("TFT.CREATEINDEX")
            .arg("tenant/tair_search__3e762c15")
            .arg(
                serde_json::json!({
                    "mappings": {
                        "_source": { "enabled": true },
                        "properties": {
                            "data": { "type": "text" },
                            "version": { "type": "long" },
                            "test_index": { "type": "keyword" },
                            "content_prefix": { "type": "keyword" }
                        }
                    },
                    "settings": {}
                })
                .to_string(),
            ),
        response,
    )
}

fn tair_wire_error(message: &str) -> redis::RedisResult<Value> {
    redis::parse_redis_value(format!("-{message}\r\n").as_bytes())?.extract_error()
}

async fn tair_update_with_commands(commands: Vec<MockCmd>) -> Result<Option<i64>, Error> {
    let redis_store = make_mock_redis_store(commands, "tenant/".into(), None).await;
    let store = TairStore::from_redis_store(
        Arc::new(redis_store),
        Some("test-channel".into()),
        "tenant/".into(),
    );
    store
        .update_data(
            TestSchedulerDataVersioned {
                key: "test:key".into(),
                content: "payload".into(),
                version: 0,
            },
            None,
        )
        .await
}

#[nativelink_test]
async fn test_tair_search_preserves_literal_index_values() -> Result<(), Error> {
    for (value, json_value) in [
        ("tenant-a", r#""tenant-a""#),
        ("tenant\"a", r#""tenant\"a""#),
        (r"tenant\a", r#""tenant\\a""#),
        (
            r#"tenant"},"match_all":{},"ignored":"a"#,
            r#""tenant\"},\"match_all\":{},\"ignored\":\"a""#,
        ),
    ] {
        // Use literal wire JSON so escaping is checked independently of the builder.
        let query = format!(
            r#"{{"query":{{"term":{{"content_prefix":{json_value}}}}},"sort":[{{"sort_key":{{"order":"asc"}}}}],"size":{DEFAULT_MAX_COUNT_PER_CURSOR},"reply_with_keys_cursor":true}}"#
        );
        let commands = vec![MockCmd::new(
            redis::cmd("TFT.MSEARCH")
                .arg("1")
                .arg("tenant_tair_search_test:_3e762c15")
                .arg(query),
            Ok(serde_json::json!({
                "hits": {
                    "total": {"value": 1},
                    "hits": [{"_source": {"data": value, "version": 7}}]
                },
                "aux_info": {"keys_cursor": {"tenant_tair_search_test:_3e762c15": 1}}
            })
            .to_string()),
        )];
        let redis_store = make_mock_redis_store(commands, "tenant_".into(), None).await;
        let store = TairStore::from_redis_store(Arc::new(redis_store), None, "tenant_".into());
        let results: Vec<_> = store
            .search_by_index_prefix(SearchByContentPrefix {
                prefix: value.into(),
            })
            .await?
            .try_collect()
            .await?;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, value);
        assert_eq!(results[0].version, 7);
    }
    Ok(())
}

#[nativelink_test]
async fn test_tair_tracked_search_marks_incomplete_on_pagination_error() -> Result<(), Error> {
    let first_query = serde_json::json!({
        "query": { "term": { "content_prefix": "Queued" } },
        "sort": [{ "sort_key": { "order": "asc" } }],
        "size": DEFAULT_MAX_COUNT_PER_CURSOR,
        "reply_with_keys_cursor": true,
    })
    .to_string();
    let second_query = serde_json::json!({
        "query": { "term": { "content_prefix": "Queued" } },
        "sort": [{ "sort_key": { "order": "asc" } }],
        "size": DEFAULT_MAX_COUNT_PER_CURSOR,
        "reply_with_keys_cursor": true,
        "keys_cursor": { "tair_search_test:_3e762c15": 1 },
    })
    .to_string();
    let commands = vec![
        MockCmd::new(
            redis::cmd("TFT.MSEARCH")
                .arg("1")
                .arg("tair_search_test:_3e762c15")
                .arg(first_query),
            Ok(serde_json::json!({
                "hits": {
                    "total": {"value": 2},
                    "hits": [{"_source": {"data": "first", "version": 1}}]
                },
                "aux_info": {"keys_cursor": {"tair_search_test:_3e762c15": 1}}
            })
            .to_string()),
        ),
        MockCmd::new(
            redis::cmd("TFT.MSEARCH")
                .arg("1")
                .arg("tair_search_test:_3e762c15")
                .arg(second_query),
            tair_wire_error("ERR transient pagination error"),
        ),
    ];
    let redis_store = make_mock_redis_store(commands, String::new(), None).await;
    let store = TairStore::from_redis_store(Arc::new(redis_store), None, String::new());
    let (stream, completeness) = store
        .search_by_index_prefix_tracked(SearchByContentPrefix {
            prefix: "Queued".into(),
        })
        .await?;
    tokio::pin!(stream);
    let first = stream.next().await.unwrap()?;
    assert_eq!(first.content, "first");
    assert!(completeness.is_complete());
    assert!(stream.next().await.unwrap().is_err());
    assert!(!completeness.is_complete());
    Ok(())
}

#[nativelink_test]
async fn test_tair_fresh_prefix_creates_index_and_retries_before_publish() -> Result<(), Error> {
    for create_response in [
        Ok(Value::Okay),
        tair_wire_error("ERR index [tenant/tair_search__3e762c15] already exists"),
    ] {
        let commands = vec![
            tair_versioned_write(),
            tair_document_update(tair_wire_error(
                "ERR index [tenant/tair_search__3e762c15] not exists",
            )),
            tair_index_create(create_response),
            tair_document_update(Ok(Value::Okay)),
            MockCmd::new(
                redis::cmd("PUBLISH")
                    .arg("test-channel")
                    .arg("tenant/test:key"),
                Ok(1),
            ),
        ];
        assert_eq!(tair_update_with_commands(commands).await?, Some(1));
    }
    Ok(())
}

#[nativelink_test]
async fn test_tair_index_initialization_preserves_unrelated_errors() {
    for message in [
        "NOPERM index [tenant/tair_search__3e762c15] not exists",
        "ERR index [another-index] not exists",
        "ERR invalid document",
    ] {
        let result = tair_update_with_commands(vec![
            tair_versioned_write(),
            tair_document_update(tair_wire_error(message)),
        ])
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains(message.split_once(' ').unwrap().1)
        );
    }
}

#[nativelink_test]
async fn test_tair_index_creation_failure_does_not_retry_or_publish() {
    let result = tair_update_with_commands(vec![
        tair_versioned_write(),
        tair_document_update(tair_wire_error(
            "ERR index [tenant/tair_search__3e762c15] not exists",
        )),
        tair_index_create(tair_wire_error(
            "NOPERM index [tenant/tair_search__3e762c15] already exists",
        )),
    ])
    .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Failed to create TairSearch index")
    );
}

#[nativelink_test]
async fn test_tair_index_retry_failure_does_not_publish() {
    let result = tair_update_with_commands(vec![
        tair_versioned_write(),
        tair_document_update(tair_wire_error(
            "ERR index [tenant/tair_search__3e762c15] not exists",
        )),
        tair_index_create(Ok(Value::Okay)),
        tair_document_update(tair_wire_error(
            "ERR index [tenant/tair_search__3e762c15] not exists",
        )),
    ])
    .await;
    assert_eq!(result.unwrap_err().code, Code::NotFound);
}

#[nativelink_test]
async fn test_tair_count_uses_prefixed_index_and_no_documents() -> Result<(), Error> {
    for prefix in [
        "Searchable",
        "pool_a",
        "tenant-a",
        "tenant\"a",
        r"tenant\a",
        r#"tenant"},"match_all":{},"ignored":"a"#,
        "",
    ] {
        let query = if prefix.is_empty() {
            serde_json::json!({"match_all": {}})
        } else {
            serde_json::json!({"term": {"content_prefix": prefix}})
        };
        let commands = vec![MockCmd::new(
            redis::cmd("TFT.MSEARCH")
                .arg("1")
                .arg("tenant_tair_search_test:_3e762c15")
                .arg(
                    serde_json::json!({"query": query, "size": 0, "track_total_hits": true})
                        .to_string(),
                ),
            Ok(r#"{"hits":{"total":{"relation":"eq","value":1234},"hits":[]}}"#),
        )];
        let redis_store = make_mock_redis_store(commands, "tenant_".to_string(), None).await;
        let store = TairStore::from_redis_store(Arc::new(redis_store), None, "tenant_".to_string());
        assert_eq!(
            store
                .count_by_index_prefix(SearchByContentPrefix {
                    prefix: prefix.to_string(),
                })
                .await?,
            1234
        );
    }
    Ok(())
}

#[nativelink_test]
async fn test_tair_count_rejects_missing_total() -> Result<(), Error> {
    let commands = vec![MockCmd::new(
        redis::cmd("TFT.MSEARCH")
            .arg("1")
            .arg("tair_search_test:_3e762c15")
            .arg(
                serde_json::json!({"query": {"match_all": {}}, "size": 0, "track_total_hits": true})
                    .to_string(),
            ),
        Ok(r#"{"hits":{}}"#),
    )];
    let redis_store = make_mock_redis_store(commands, String::new(), None).await;
    let store = TairStore::from_redis_store(Arc::new(redis_store), None, String::new());
    assert!(
        store
            .count_by_index_prefix(SearchByContentPrefix {
                prefix: String::new(),
            })
            .await
            .is_err()
    );
    Ok(())
}
