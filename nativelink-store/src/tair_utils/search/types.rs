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

use std::collections::{HashMap, VecDeque};

use redis::{FromRedisValue, ParsingError, Value as RedisValue};
use serde_json::Value as JsonValue;

#[derive(Debug, Default)]
pub(crate) struct RedisCursorData {
    pub total: u64,
    pub cursor: u64,
    pub data: VecDeque<HashMap<String, JsonValue>>,
}

impl FromRedisValue for RedisCursorData {
    fn from_redis_value(value: RedisValue) -> Result<Self, ParsingError> {
        let json_str: String = match value {
            RedisValue::BulkString(b) => String::from_utf8_lossy(&b).into_owned(),
            RedisValue::SimpleString(s) => s,
            RedisValue::VerbatimString { text, .. } => text,
            other => {
                return Err(ParsingError::from(format!(
                    "Expected string or bulk string value from TFT.MSEARCH, got {other:?}"
                )));
            }
        };

        let json_value: serde_json::Value = serde_json::from_str(&json_str).map_err(|e| {
            ParsingError::from(format!("Failed to parse JSON from TFT.MSEARCH: {e}"))
        })?;

        let serde_json::Value::Object(json_map) = json_value else {
            return Err(ParsingError::from("Expected JSON object from TFT.MSEARCH"));
        };

        let mut output = Self::default();

        if let Some(hits_map) = json_map.get("hits").and_then(|v| v.as_object()) {
            if let Some(total_count) = hits_map
                .get("total")
                .and_then(|v| v.as_object())
                .and_then(|v| v.get("value"))
                .and_then(serde_json::Value::as_u64)
            {
                output.total = total_count;
            }

            if let Some(hits_array) = hits_map.get("hits").and_then(|v| v.as_array()) {
                output.data.reserve(hits_array.len());
                for hit_value in hits_array {
                    let source_map = hit_value
                        .as_object()
                        .and_then(|hit_map| hit_map.get("_source"))
                        .and_then(|source_value| source_value.as_object())
                        .cloned()
                        .unwrap_or_default();

                    let json_map: HashMap<String, JsonValue> = source_map.into_iter().collect();
                    output.data.push_back(json_map);
                }
            }
        }

        if let Some(cursor_map) = json_map
            .get("aux_info")
            .and_then(|v| v.as_object())
            .and_then(|aux| aux.get("keys_cursor"))
            .and_then(|v| v.as_object())
        {
            for val in cursor_map.values() {
                if let Some(cursor_val) = val.as_u64() {
                    output.cursor = cursor_val;
                    break;
                }
            }
        }

        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use redis::{FromRedisValue, Value as RedisValue};

    use super::RedisCursorData;

    #[test]
    fn parses_hits_total_and_keys_cursor() {
        let payload = serde_json::json!({
            "hits": {
                "total": { "value": 2 },
                "hits": [
                    { "_source": { "data": "first", "version": 1 } }
                ]
            },
            "aux_info": {
                "keys_cursor": { "tair_search_aa_3e762c15": 1 }
            }
        })
        .to_string();

        let parsed =
            RedisCursorData::from_redis_value(RedisValue::BulkString(payload.into_bytes()))
                .expect("valid TFT.MSEARCH JSON should parse");
        assert_eq!(parsed.total, 2);
        assert_eq!(parsed.cursor, 1);
        assert_eq!(parsed.data.len(), 1);
        assert_eq!(parsed.data[0]["data"], "first");
        assert_eq!(parsed.data[0]["version"], 1);
    }

    #[test]
    fn rejects_non_string_and_non_object_values() {
        assert!(RedisCursorData::from_redis_value(RedisValue::Int(42)).is_err());
        assert!(RedisCursorData::from_redis_value(RedisValue::SimpleString("[]".into())).is_err());
    }
}
