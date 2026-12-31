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

use bytes::Bytes;
use nativelink_error::{Code, Error, make_err};
use redis::aio::ConnectionLike;
use tracing::info;

use crate::redis_store::{DATA_FIELD_NAME, VERSION_FIELD_NAME};

fn get_tft_create_index_query_from_indexes(
    indexes: Vec<(&'static str, Bytes)>,
) -> serde_json::Value {
    let mut properties = serde_json::Map::new();

    properties.insert(
        DATA_FIELD_NAME.to_string(),
        serde_json::json!({ "type": "text" }),
    );
    properties.insert(
        VERSION_FIELD_NAME.to_string(),
        serde_json::json!({ "type": "long" }),
    );

    for (field_name, _value) in indexes {
        properties.insert(
            field_name.to_string(),
            serde_json::json!({ "type": "keyword" }),
        );
    }

    serde_json::json!({
        "mappings": {
            "_source": {
                "enabled": true
            },
            "properties": properties
        },
        "settings": {}
    })
}

fn get_tft_create_index_args_from_indexes(
    index_name: String,
    indexes: Vec<(&'static str, Bytes)>,
) -> Result<(String, String), Error> {
    let query = get_tft_create_index_query_from_indexes(indexes);
    let query_json = serde_json::to_string(&query)
        .map_err(|e| make_err!(Code::Internal, "Failed to serialize query: {}", e))?;
    Ok((index_name, query_json))
}

/// Ensure that a `TairSearch` index exists, creating it if necessary.
pub(crate) async fn create_index<C>(
    con: &mut C,
    index_name: String,
    indexes: Vec<(&'static str, Bytes)>,
) -> Result<(), Error>
where
    C: ConnectionLike + Send,
{
    let (index_name, query_json) = get_tft_create_index_args_from_indexes(index_name, indexes)?;
    info!("TFT.CREATEINDEX {:?} {:?}", index_name, query_json);

    let create_result: redis::RedisResult<redis::Value> = redis::cmd("TFT.CREATEINDEX")
        .arg(&index_name)
        .arg(&query_json)
        .query_async(con)
        .await;

    match create_result {
        Ok(_) => Ok(()),
        // Another scheduler replica may create the same index concurrently.
        Err(e)
            if e.code() == Some("ERR")
                && e.detail() == Some(format!("index [{index_name}] already exists").as_str()) =>
        {
            Ok(())
        }
        Err(e) => Err(make_err!(
            Code::Internal,
            "Failed to create TairSearch index: {}",
            e
        )),
    }
}
