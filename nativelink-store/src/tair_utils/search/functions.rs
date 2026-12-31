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

use std::collections::HashMap;

use futures::Stream;
use redis::aio::ConnectionLike;
use redis::{ErrorKind, RedisError};
use serde_json::Value;
use tracing::debug;

use crate::tair_utils::search::types::RedisCursorData;

pub(crate) fn build_query_with_cursor(
    original_query: &Value,
    index: &str,
    cursor: Option<u64>,
) -> Result<String, RedisError> {
    let mut query_obj = match original_query {
        Value::Object(obj) => obj.clone(),
        _ => serde_json::Map::new(),
    };

    query_obj.insert("reply_with_keys_cursor".to_string(), Value::Bool(true));

    if let Some(cursor_val) = cursor {
        query_obj.insert(
            "keys_cursor".to_string(),
            serde_json::json!({ index: cursor_val }),
        );
    }

    serde_json::to_string(&Value::Object(query_obj)).map_err(|e| {
        RedisError::from((ErrorKind::Parse, "Failed to serialize query", e.to_string()))
    })
}

pub(crate) async fn execute_tft_msearch<C>(
    con: &mut C,
    index: &str,
    query: &Value,
    cursor: Option<u64>,
) -> Result<RedisCursorData, RedisError>
where
    C: ConnectionLike + Send,
{
    let query_json = build_query_with_cursor(query, index, cursor)?;
    debug!("TFT.MSEARCH 1 {:?} {:?}", index, query_json);
    redis::cmd("TFT.MSEARCH")
        .arg("1")
        .arg(index)
        .arg(&query_json)
        .query_async(con)
        .await
}

/// Calls `TFT.MSEARCH` in Tair, returning a stream of `_source` JSON objects
/// until the `keys_cursor` is exhausted.
pub(crate) async fn tft_search<C, Q>(
    client: C,
    index: String,
    query: Q,
) -> Result<impl Stream<Item = Result<HashMap<String, Value>, RedisError>> + Send, RedisError>
where
    C: ConnectionLike + Clone + Send + 'static,
    Q: serde::Serialize,
{
    struct State<C> {
        client: C,
        index: String,
        data: RedisCursorData,
        original_query: Value,
    }

    let original_query = serde_json::to_value(&query).map_err(|e| {
        RedisError::from((ErrorKind::Parse, "Failed to serialize query", e.to_string()))
    })?;

    let mut initial_con = client.clone();
    let data: RedisCursorData = tokio::time::timeout(
        core::time::Duration::from_secs(5),
        execute_tft_msearch(&mut initial_con, &index, &original_query, None),
    )
    .await
    .unwrap_or_else(|_| {
        Err(RedisError::from((
            ErrorKind::Io,
            "TFT.MSEARCH initial fetch timed out",
        )))
    })?;

    let state = State {
        client,
        index,
        data,
        original_query,
    };

    Ok(futures::stream::unfold(
        Some(state),
        move |maybe_state| async move {
            let mut state = maybe_state?;

            if let Some(json_map) = state.data.data.pop_front() {
                return Some((Ok(json_map), Some(state)));
            }

            if state.data.cursor >= state.data.total {
                return None;
            }

            let mut con = state.client.clone();
            let data_res: Result<RedisCursorData, RedisError> = tokio::time::timeout(
                core::time::Duration::from_secs(5),
                execute_tft_msearch(
                    &mut con,
                    &state.index,
                    &state.original_query,
                    Some(state.data.cursor),
                ),
            )
            .await
            .unwrap_or_else(|_| {
                Err(RedisError::from((
                    ErrorKind::Io,
                    "TFT.MSEARCH page fetch timed out",
                )))
            });

            state.data = match data_res {
                Ok(data) => data,
                Err(err) => return Some((Err(err), None)),
            };

            state
                .data
                .data
                .pop_front()
                .map(|json_map| (Ok(json_map), Some(state)))
        },
    ))
}
