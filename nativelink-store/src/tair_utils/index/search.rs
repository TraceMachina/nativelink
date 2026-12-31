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
use nativelink_error::Error;
use nativelink_util::store_trait::{SchedulerIndexProvider, SchedulerStoreDecodeTo};
use redis::RedisError;
use redis::aio::ConnectionLike;
use serde_json::Value;

use crate::redis_store::DEFAULT_MAX_COUNT_PER_CURSOR;
use crate::tair_utils::search;

/// Run a `TairSearch` query.
pub(crate) async fn run_tft_search<K, C>(
    client: C,
    index_name: String,
    index_value: String,
) -> Result<impl Stream<Item = Result<HashMap<String, Value>, RedisError>> + Send, Error>
where
    K: SchedulerIndexProvider + SchedulerStoreDecodeTo + Send,
    C: ConnectionLike + Clone + Send + 'static,
{
    let query = build_query::<K>(index_value);
    Ok(search::tft_search(client, index_name, query).await?)
}

fn build_query<K: SchedulerIndexProvider>(index_value: String) -> Value {
    let mut query_obj = serde_json::Map::new();
    let mut term_obj = serde_json::Map::new();
    term_obj.insert(K::INDEX_NAME.to_string(), Value::String(index_value));
    let mut query_term = serde_json::Map::new();
    query_term.insert("term".to_string(), Value::Object(term_obj));
    query_obj.insert("query".to_string(), Value::Object(query_term));

    if let Some(sort_key) = K::MAYBE_SORT_KEY {
        let mut sort_item = serde_json::Map::new();
        sort_item.insert(
            sort_key.to_string(),
            serde_json::json!({ "order": if K::SORT_DESCENDING { "desc" } else { "asc" } }),
        );
        query_obj.insert(
            "sort".to_string(),
            serde_json::json!(vec![Value::Object(sort_item)]),
        );
    }

    query_obj.insert(
        "size".to_string(),
        Value::Number(DEFAULT_MAX_COUNT_PER_CURSOR.into()),
    );
    Value::Object(query_obj)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use nativelink_util::store_trait::{SchedulerIndexProvider, TrueValue};

    use super::build_query;

    struct Sorted<const DESC: bool>;
    impl<const DESC: bool> SchedulerIndexProvider for Sorted<DESC> {
        const KEY_PREFIX: &'static str = "aa_";
        const INDEX_NAME: &'static str = "state";
        const MAYBE_SORT_KEY: Option<&'static str> = Some("sort_key");
        const SORT_DESCENDING: bool = DESC;
        type Versioned = TrueValue;

        fn index_value(&self) -> Cow<'_, str> {
            Cow::Borrowed("Queued")
        }
    }

    #[test]
    fn tair_preserves_provider_queue_order() {
        for (query, direction) in [
            (build_query::<Sorted<true>>("Queued".into()), "desc"),
            (build_query::<Sorted<false>>("Queued".into()), "asc"),
        ] {
            assert_eq!(query["sort"][0]["sort_key"]["order"], direction);
            assert_eq!(query["query"]["term"]["state"], "Queued");
        }
    }
}
