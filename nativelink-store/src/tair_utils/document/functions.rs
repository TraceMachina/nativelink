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

use nativelink_error::{Code, Error, make_err};
use redis::aio::ConnectionLike;
use tracing::{debug, error};

use crate::redis_store::{DATA_FIELD_NAME, VERSION_FIELD_NAME};

/// Upsert a `TairSearch` document via `TFT.UPDATEDOCFIELD`.
///
/// Maps the exact `ERR index [<index_name>] not exists` wire error to
/// [`Code::NotFound`] so the caller can lazily create the index and retry once
/// without masking unrelated errors (such as `NOPERM`).
pub(crate) async fn update_tairsearch_document_with_version<C, S>(
    con: &mut C,
    index_name: String,
    document_key: String,
    version: i64,
    data: String,
    indexes: S,
) -> Result<(), Error>
where
    C: ConnectionLike + Send,
    S: IntoIterator<Item = (String, bytes::Bytes)>,
{
    let mut doc_map = serde_json::Map::new();
    doc_map.insert(DATA_FIELD_NAME.to_string(), serde_json::Value::String(data));
    doc_map.insert(
        VERSION_FIELD_NAME.to_string(),
        serde_json::Value::Number(version.into()),
    );

    for (field_name, field_value) in indexes {
        doc_map.insert(
            field_name,
            serde_json::Value::String(String::from_utf8_lossy(&field_value).to_string()),
        );
    }

    let doc_json = serde_json::to_string(&doc_map)
        .map_err(|e| make_err!(Code::Internal, "Failed to serialize document: {}", e))?;

    debug!(
        "TFT.UPDATEDOCFIELD {:?} {:?} {:?}",
        index_name, document_key, doc_json
    );

    let result: redis::RedisResult<redis::Value> = redis::cmd("TFT.UPDATEDOCFIELD")
        .arg(&index_name)
        .arg(&document_key)
        .arg(&doc_json)
        .query_async(con)
        .await;

    match result {
        Ok(response) => {
            debug!(
                "TFT.UPDATEDOCFIELD successful for document: {}, response: {:?}",
                document_key, response
            );
            Ok(())
        }
        Err(e) => {
            let code = if e.code() == Some("ERR")
                && e.detail() == Some(format!("index [{index_name}] not exists").as_str())
            {
                Code::NotFound
            } else {
                Code::Internal
            };
            error!(
                "TFT.UPDATEDOCFIELD failed for document: {}, error: {}",
                doc_json, e
            );
            Err(make_err!(
                code,
                "Failed to update document in TairSearch: {} - document {}: {}",
                e,
                document_key,
                doc_json
            ))
        }
    }
}
