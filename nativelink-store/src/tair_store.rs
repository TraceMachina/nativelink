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

use core::marker::PhantomData;
use core::pin::Pin;
use core::time::Duration;
use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use nativelink_config::stores::RedisSpec;
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_util::health_utils::{HealthRegistryBuilder, HealthStatus, HealthStatusIndicator};
use nativelink_util::store_trait::{
    BoolValue, ListingCompleteness, RemoveItemCallback, SchedulerCurrentVersionProvider,
    SchedulerIndexProvider, SchedulerStore, SchedulerStoreDataProvider, SchedulerStoreDecodeTo,
    SchedulerStoreKeyProvider, StoreDriver, StoreKey,
};
use redis::aio::{ConnectionLike, ConnectionManager};
use redis::cluster_async::ClusterConnection;
use tracing::{debug, error, info, warn};

use crate::redis_store::{
    ClusterRedisManager, DATA_FIELD_NAME, FINGERPRINT_CREATE_INDEX_HEX, LUA_VERSION_SET_SCRIPT,
    RedisManager, RedisStore, RedisSubscriptionManager, StandardRedisManager, VERSION_FIELD_NAME,
};
use crate::tair_utils::{create_index, run_tft_search, update_tairsearch_document_with_version};

// Each TairSearch index is identified by the same schema fingerprint hex used
// by `RedisStore` so schema revisions roll over to a new index name.
macro_rules! get_index_name {
    ($store_key_prefix: expr, $prefix:expr) => {
        format!(
            "{}tair_search_{}_{}",
            $store_key_prefix,
            $prefix.strip_suffix("_").unwrap_or($prefix),
            FINGERPRINT_CREATE_INDEX_HEX
        )
    };
}

/// Default TTL applied to versioned Tair hash writes when the caller does not
/// specify one, bounding retention for records whose `TairSearch` documents do
/// not expire automatically with the underlying hash.
const DEFAULT_TAIR_VERSIONED_TTL: Duration = Duration::from_hours(24 * 7);

/// A [`StoreDriver`] and [`SchedulerStore`] implementation backed by Tair
/// (Redis-compatible) with `TairSearch` (`TFT.*`) secondary indexing.
///
/// Wraps [`RedisStore`] to reuse connection management, blob storage, health
/// checks, and versioned hash CAS via [`LUA_VERSION_SET_SCRIPT`], overriding
/// only the scheduler indexing and search operations.
///
/// `TFT.*` commands are intentionally executed outside Lua scripts and Redis
/// transactions because `TairSearch` rejects blocking module commands called
/// from Lua.
#[derive(MetricsComponent)]
pub struct TairStore<C, M>
where
    C: ConnectionLike + Clone + Sync,
    M: RedisManager<C> + Sync,
{
    redis_store: Arc<RedisStore<C, M>>,
    pub_sub_channel: Option<String>,
    #[metric(help = "Prefix to append to all keys before sending to Tair")]
    key_prefix: String,
    update_if_version_matches_script: redis::Script,
    _connection_type: PhantomData<C>,
}

impl<C, M> core::fmt::Debug for TairStore<C, M>
where
    C: ConnectionLike + Clone + Sync,
    M: RedisManager<C> + Sync,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TairStore")
            .field("pub_sub_channel", &self.pub_sub_channel)
            .field("key_prefix", &self.key_prefix)
            .finish_non_exhaustive()
    }
}

impl TairStore<ConnectionManager, StandardRedisManager<ConnectionManager>> {
    /// Create a new `TairStore` backed by a standalone Tair/Redis instance.
    pub async fn new_standard(spec: RedisSpec) -> Result<Arc<Self>, Error> {
        let pub_sub_channel = spec.experimental_pub_sub_channel.clone();
        let key_prefix = spec.key_prefix.clone();
        let redis_store = RedisStore::new_standard(spec).await?;
        Ok(Arc::new(Self {
            redis_store,
            pub_sub_channel,
            update_if_version_matches_script: redis::Script::new(LUA_VERSION_SET_SCRIPT),
            key_prefix,
            _connection_type: PhantomData,
        }))
    }
}

impl TairStore<ClusterConnection, ClusterRedisManager<ClusterConnection>> {
    /// Create a new `TairStore` backed by a Tair cluster.
    pub async fn new_cluster(spec: RedisSpec) -> Result<Arc<Self>, Error> {
        let pub_sub_channel = spec.experimental_pub_sub_channel.clone();
        let key_prefix = spec.key_prefix.clone();
        let redis_store = RedisStore::new_cluster(spec).await?;
        Ok(Arc::new(Self {
            redis_store,
            pub_sub_channel,
            update_if_version_matches_script: redis::Script::new(LUA_VERSION_SET_SCRIPT),
            key_prefix,
            _connection_type: PhantomData,
        }))
    }
}

impl<C, M> TairStore<C, M>
where
    C: ConnectionLike + Clone + Sync,
    M: RedisManager<C> + Sync,
{
    /// Construct a `TairStore` from a pre-built `RedisStore`.
    pub fn from_redis_store(
        redis_store: Arc<RedisStore<C, M>>,
        pub_sub_channel: Option<String>,
        key_prefix: String,
    ) -> Self {
        Self {
            redis_store,
            pub_sub_channel,
            update_if_version_matches_script: redis::Script::new(LUA_VERSION_SET_SCRIPT),
            key_prefix,
            _connection_type: PhantomData,
        }
    }
}

#[async_trait]
impl<C, M> StoreDriver for TairStore<C, M>
where
    C: ConnectionLike + Clone + Send + Sync + Unpin + 'static,
    M: RedisManager<C> + Unpin + Send + Sync + 'static,
{
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn shutdown(self: Pin<&Self>) -> Result<(), Error> {
        Pin::new(self.redis_store.as_ref()).shutdown().await
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Pin::new(self.redis_store.as_ref())
            .has_with_results(keys, results)
            .await
    }

    fn max_upload_size(&self) -> u64 {
        self.redis_store.max_upload_size()
    }

    async fn list(
        self: Pin<&Self>,
        range: (
            core::ops::Bound<StoreKey<'_>>,
            core::ops::Bound<StoreKey<'_>>,
        ),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        Pin::new(self.redis_store.as_ref())
            .list(range, handler)
            .await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: nativelink_util::buf_channel::DropCloserReadHalf,
        upload_size: nativelink_util::store_trait::UploadSizeInfo,
    ) -> Result<u64, Error> {
        Pin::new(self.redis_store.as_ref())
            .update(key, reader, upload_size)
            .await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut nativelink_util::buf_channel::DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        Pin::new(self.redis_store.as_ref())
            .get_part(key, writer, offset, length)
            .await
    }

    fn inner_store(&self, digest: Option<StoreKey>) -> &dyn StoreDriver {
        self.redis_store.inner_store(digest)
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send> {
        self
    }

    fn register_health(self: Arc<Self>, registry: &mut HealthRegistryBuilder) {
        self.redis_store.clone().register_health(registry);
    }

    fn register_remove_callback(
        self: Arc<Self>,
        callback: Arc<dyn RemoveItemCallback>,
    ) -> Result<(), Error> {
        self.redis_store.clone().register_remove_callback(callback)
    }
}

#[async_trait]
impl<C, M> HealthStatusIndicator for TairStore<C, M>
where
    C: ConnectionLike + Clone + Send + Sync + Unpin + 'static,
    M: RedisManager<C> + Unpin + Send + Sync + 'static,
{
    fn get_name(&self) -> &'static str {
        "TairStore"
    }

    async fn check_health(&self, namespace: Cow<'static, str>) -> HealthStatus {
        self.redis_store.check_health(namespace).await
    }
}

impl<C, M> SchedulerStore for TairStore<C, M>
where
    C: ConnectionLike + Clone + Send + Sync + Unpin + 'static,
    M: RedisManager<C> + Send + Sync + 'static,
{
    type SubscriptionManager = RedisSubscriptionManager;

    async fn subscription_manager(&self) -> Result<Arc<RedisSubscriptionManager>, Error> {
        self.redis_store.subscription_manager().await
    }

    async fn update_data<T>(&self, data: T, expiry: Option<Duration>) -> Result<Option<i64>, Error>
    where
        T: SchedulerStoreDataProvider
            + SchedulerStoreKeyProvider
            + SchedulerCurrentVersionProvider
            + Send,
    {
        let key = data.get_key();
        let key_str = self.redis_store.encode_key(&key);
        if <T as SchedulerStoreKeyProvider>::Versioned::VALUE {
            debug!("Processing versioned data update for key: {:?}", key_str);
            let maybe_index = data.get_indexes().err_tip(|| {
                format!("Err getting index in TairStore::update_data::versioned for {key_str:?}")
            })?;
            let index_name = get_index_name!(self.key_prefix, &data.get_prefix());
            let current_version = data.current_version();

            let data_bytes = data.try_into_bytes().err_tip(|| {
                format!("Could not convert value to bytes in TairStore::update_data::versioned for {key_str:?}")
            })?;

            let mut client = self.redis_store.get_client().await?;
            let con = &mut client.connection_manager;

            // Run the standard hash CAS Lua script with an empty publish
            // channel (`ARGV[4] = ""`). `TFT.*` commands are not allowed
            // inside Lua scripts or transactions in TairSearch, so we mirror
            // the document and publish change notices only after the Lua CAS
            // succeeds.
            let ttl_secs = expiry.unwrap_or(DEFAULT_TAIR_VERSIONED_TTL).as_secs();
            let mut script_invocation = self.update_if_version_matches_script.key(key_str.as_ref());
            let mut script_invocation = script_invocation
                .arg(format!("{current_version}"))
                .arg(ttl_secs)
                .arg(data_bytes.to_vec())
                .arg("");
            for (name, value) in maybe_index.clone() {
                script_invocation = script_invocation.arg(name).arg(value.to_vec());
            }

            let (success, new_version): (bool, i64) = script_invocation
                .invoke_async(con)
                .await
                .err_tip(|| format!("In TairStore::update_data::versioned for {key:?}"))?;
            if !success {
                warn!(
                    "Tair version conflict updating key {key} expected={current_version} found={new_version}"
                );
                return Ok(None);
            }

            // Mirror the committed record into the TairSearch index. If the
            // index does not exist yet, create it on demand and retry once.
            let index_vec: Vec<(String, Bytes)> = maybe_index
                .clone()
                .into_iter()
                .map(|(name, value)| (name.to_string(), value))
                .collect();
            let data_string = String::from_utf8_lossy(&data_bytes).to_string();
            let key_owned = key_str.to_string();

            if let Err(e) = update_tairsearch_document_with_version(
                con,
                index_name.clone(),
                key_owned.clone(),
                new_version,
                data_string.clone(),
                index_vec.clone(),
            )
            .await
            {
                if e.code == Code::NotFound {
                    info!("Tair index {index_name} not exists: {e:?}, creating");
                    create_index(con, index_name.clone(), maybe_index.clone())
                        .await
                        .err_tip(|| format!("Failed to create Tair index for {key_str:?}"))?;
                    update_tairsearch_document_with_version(
                        con,
                        index_name.clone(),
                        key_owned.clone(),
                        new_version,
                        data_string.clone(),
                        index_vec.clone(),
                    )
                    .await
                    .err_tip(|| format!("In TairStore::update_data::versioned for {key_str:?}"))?;
                } else {
                    error!(
                        "Error in update_tairsearch_document_with_version for key: {:?}, error: {}",
                        key_str, e
                    );
                    return Err(e).err_tip(|| {
                        format!("In TairStore::update_data::versioned for {key_str:?}")
                    });
                }
            }

            if let Some(pub_sub_channel) = &self.pub_sub_channel {
                let _: i64 = redis::cmd("PUBLISH")
                    .arg(pub_sub_channel)
                    .arg(key_str.as_ref())
                    .query_async(con)
                    .await
                    .err_tip(|| {
                        format!("In TairStore::update_data::versioned publish for {key_str:?}")
                    })?;
            }
            Ok(Some(new_version))
        } else {
            debug!(
                "Processing non-versioned data update for key: {:?}",
                key_str
            );
            self.redis_store.update_data(data, expiry).await
        }
    }

    async fn search_by_index_prefix<K>(
        &self,
        index: K,
    ) -> Result<
        impl Stream<Item = Result<<K as SchedulerStoreDecodeTo>::DecodeOutput, Error>> + Send,
        Error,
    >
    where
        K: SchedulerIndexProvider + SchedulerStoreDecodeTo + Send,
        <K as SchedulerStoreDecodeTo>::DecodeOutput: Send,
    {
        self.search_by_index_prefix_tracked(index)
            .await
            .map(|(stream, _)| stream)
    }

    async fn search_by_index_prefix_tracked<K>(
        &self,
        index: K,
    ) -> Result<
        (
            impl Stream<Item = Result<<K as SchedulerStoreDecodeTo>::DecodeOutput, Error>> + Send,
            ListingCompleteness,
        ),
        Error,
    >
    where
        K: SchedulerIndexProvider + SchedulerStoreDecodeTo + Send,
        <K as SchedulerStoreDecodeTo>::DecodeOutput: Send,
    {
        // Tair term values are JSON strings, not RediSearch query expressions.
        let index_value = index.index_value().into_owned();
        let index_name = get_index_name!(self.key_prefix, K::KEY_PREFIX);
        let client_with_permit = self.redis_store.get_client().await?;
        let connection = client_with_permit.connection_manager.clone();
        // Drop the permit before consuming the stream so we do not hold it
        // across pagination.
        drop(client_with_permit);

        let stream = run_tft_search::<K, _>(connection, index_name, index_value).await?;
        let completeness = ListingCompleteness::new();
        let stream_completeness = completeness.clone();

        Ok((
            stream.map(move |result| {
                let redis_map = match result
                    .err_tip(|| "Error in stream of TairStore::search_by_index_prefix")
                {
                    Ok(map) => map,
                    Err(err) => {
                        stream_completeness.mark_incomplete();
                        return Err(err);
                    }
                };
                let bytes_data = redis_map
                    .get(DATA_FIELD_NAME)
                    .and_then(|v| v.as_str())
                    .map(|s| Bytes::from(s.to_string()))
                    .ok_or_else(|| {
                        make_err!(
                            Code::Internal,
                            "Missing data field in TairStore::search_by_index_prefix in {:?}",
                            redis_map
                        )
                    })?;
                let version = if <K as SchedulerIndexProvider>::Versioned::VALUE {
                    redis_map
                        .get(VERSION_FIELD_NAME)
                        .and_then(serde_json::Value::as_i64)
                        .ok_or_else(|| {
                            make_err!(
                                Code::Internal,
                                "Missing version field in TairStore::search_by_index_prefix in {:?}",
                                redis_map
                            )
                        })?
                } else {
                    0
                };
                K::decode(version, bytes_data)
                    .err_tip(|| "In TairStore::search_by_index_prefix::decode")
            }),
            completeness,
        ))
    }

    async fn count_by_index_prefix<K>(&self, index: K) -> Result<u64, Error>
    where
        K: SchedulerIndexProvider + Send,
    {
        let value = index.index_value();
        let index_name = get_index_name!(self.key_prefix, K::KEY_PREFIX);
        let query = if value.is_empty() {
            serde_json::json!({"match_all": {}})
        } else {
            serde_json::json!({"term": {K::INDEX_NAME: value}})
        };
        let query =
            serde_json::json!({"query": query, "size": 0, "track_total_hits": true}).to_string();
        let mut client = self.redis_store.get_client().await?;
        let response: String = tokio::time::timeout(
            Duration::from_secs(5),
            redis::cmd("TFT.MSEARCH")
                .arg("1")
                .arg(&index_name)
                .arg(query)
                .query_async(&mut client.connection_manager),
        )
        .await
        .map_err(|_| make_err!(Code::DeadlineExceeded, "Tair count timed out"))?
        .err_tip(|| format!("Counting Tair index {index_name}"))?;
        let response: serde_json::Value = serde_json::from_str(&response)
            .map_err(|err| Error::from_std_err(Code::Internal, &err))
            .err_tip(|| "Decoding Tair count response")?;
        response["hits"]["total"]["value"]
            .as_u64()
            .err_tip(|| "Missing total in Tair count response")
    }

    async fn get_and_decode<K>(
        &self,
        key: K,
    ) -> Result<Option<<K as SchedulerStoreDecodeTo>::DecodeOutput>, Error>
    where
        K: SchedulerStoreKeyProvider + SchedulerStoreDecodeTo + Send,
    {
        self.redis_store.get_and_decode(key).await
    }

    async fn get_many_and_decode<K>(
        &self,
        keys: Vec<K>,
    ) -> Vec<Result<Option<K::DecodeOutput>, Error>>
    where
        K: SchedulerStoreKeyProvider + SchedulerStoreDecodeTo + Send,
        K::DecodeOutput: Send,
    {
        self.redis_store.get_many_and_decode(keys).await
    }
}
