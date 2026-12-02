// Copyright 2026 Trace Machina, Inc. All rights reserved.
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

use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::borrow::Cow;
use std::env;
use std::sync::{Arc, RwLock};

use bytes::Bytes;
use clap::{Parser, ValueEnum};
use futures::TryStreamExt;
use nativelink_config::stores::{RedisMode, RedisSpec};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_store::redis_store::RedisStore;
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::DigestInfo;
use nativelink_util::store_trait::{
    RemoveItemCallback, SchedulerCurrentVersionProvider, SchedulerIndexProvider, SchedulerStore,
    SchedulerStoreDataProvider, SchedulerStoreDecodeTo, SchedulerStoreKeyProvider, StoreDriver,
    StoreKey, StoreLike, TrueValue, UploadSizeInfo,
};
use nativelink_util::telemetry::init_tracing;
use nativelink_util::{background_spawn, spawn};
use rand::Rng;
use tokio::time::sleep;
use tracing::{error, info};

// Define test structures that implement the scheduler traits
#[derive(Debug, Clone, PartialEq)]
struct TestSchedulerData {
    key: String,
    content: String,
    version: i64,
}

#[derive(Debug)]
struct TestSchedulerReturn {
    version: i64,
}

impl SchedulerStoreKeyProvider for TestSchedulerData {
    type Versioned = TrueValue; // Using versioned storage

    fn get_key(&self) -> StoreKey<'static> {
        StoreKey::Str(Cow::Owned(self.key.clone()))
    }
}

impl SchedulerStoreDataProvider for TestSchedulerData {
    fn try_into_bytes(self) -> Result<Bytes, Error> {
        Ok(Bytes::from(self.content))
    }

    fn get_indexes(&self) -> Result<Vec<(&'static str, Bytes)>, Error> {
        // Add some test indexes - need to use 'static strings
        Ok(vec![
            ("test_index", Bytes::from("test_value")),
            (
                "content_prefix",
                Bytes::from(self.content.chars().take(10).collect::<String>()),
            ),
        ])
    }
}

impl SchedulerStoreDecodeTo for TestSchedulerData {
    type DecodeOutput = TestSchedulerReturn;

    fn decode(version: i64, _data: Bytes) -> Result<Self::DecodeOutput, Error> {
        Ok(TestSchedulerReturn { version })
    }
}

impl SchedulerCurrentVersionProvider for TestSchedulerData {
    fn current_version(&self) -> i64 {
        self.version
    }
}

struct SearchByContentPrefix {
    prefix: String,
}

impl SchedulerIndexProvider for SearchByContentPrefix {
    const KEY_PREFIX: &'static str = "test:";
    const INDEX_NAME: &'static str = "content_prefix";
    type Versioned = TrueValue;

    fn index_value(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.prefix)
    }
}

impl SchedulerStoreKeyProvider for SearchByContentPrefix {
    type Versioned = TrueValue;

    fn get_key(&self) -> StoreKey<'static> {
        StoreKey::Str(Cow::Owned("dummy_key".to_string()))
    }
}

impl SchedulerStoreDecodeTo for SearchByContentPrefix {
    type DecodeOutput = TestSchedulerReturn;

    fn decode(version: i64, data: Bytes) -> Result<Self::DecodeOutput, Error> {
        TestSchedulerData::decode(version, data)
    }
}

const MAX_KEY: u16 = 1024;

/// Wrapper type for CLI parsing since we can't implement foreign traits on foreign types.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum RedisModeArg {
    Cluster,
    Sentinel,
    #[default]
    Standard,
}

impl From<RedisModeArg> for RedisMode {
    fn from(arg: RedisModeArg) -> Self {
        match arg {
            RedisModeArg::Standard => Self::Standard,
            RedisModeArg::Sentinel => Self::Sentinel,
            RedisModeArg::Cluster => Self::Cluster,
        }
    }
}

fn random_key() -> StoreKey<'static> {
    let key = rand::rng().random_range(0..MAX_KEY);
    StoreKey::new_str(&key.to_string()).into_owned()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum TestMode {
    #[default]
    Random,
    Sequential,
}

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    #[arg(value_enum, short, long, default_value_t)]
    redis_mode: RedisModeArg,

    #[arg(value_enum, short, long, default_value_t)]
    mode: TestMode,
}

/// `remove` deletes a digest's value only while its length is not the
/// digest's; the guard is a script the server runs, so only a real Redis
/// shows it.
async fn check_remove_keeps_a_whole_copy<S: StoreDriver>(store: &Arc<S>) -> Result<(), Error> {
    let digest = DigestInfo::new([7; 32], 8);
    store
        .update_oneshot(digest, Bytes::from_static(b"1234"))
        .await?;
    if !Pin::new(store.as_ref()).remove(digest.into()).await? || store.has(digest).await?.is_some()
    {
        return Err(make_err!(Code::Internal, "remove kept a short copy"));
    }
    store
        .update_oneshot(digest, Bytes::from_static(b"12345678"))
        .await?;
    if Pin::new(store.as_ref()).remove(digest.into()).await? || store.has(digest).await? != Some(8)
    {
        return Err(make_err!(Code::Internal, "remove deleted a whole copy"));
    }
    info!("remove drops a short copy and keeps a whole one");
    Ok(())
}

async fn run<S: StoreDriver + SchedulerStore>(
    store: Arc<S>,
    max_loops: usize,
    failed: Arc<RwLock<bool>>,
    mode: TestMode,
) -> Result<(), Error> {
    check_remove_keeps_a_whole_copy(&store).await?;
    let mut count = 0;
    let in_flight = Arc::new(AtomicUsize::new(0));
    let fixed_action_value = if let Ok(str_action_value) = env::var("ACTION_VALUE") {
        Some(str::parse::<usize>(&str_action_value).unwrap())
    } else {
        None
    };

    loop {
        if count % 1000 == 0 {
            info!(
                "Loop count {count}. In flight: {}",
                in_flight.load(Ordering::Relaxed)
            );
            if *failed.read().unwrap() {
                return Err(Error::new(
                    Code::Internal,
                    "Failed in redis_store_tester".to_string(),
                ));
            }
        }
        if count == max_loops {
            loop {
                let remaining = in_flight.load(Ordering::Relaxed);
                if remaining == 0 {
                    return Ok(());
                }
                info!(remaining, "Remaining");
                sleep(Duration::from_secs(1)).await;
            }
        }
        count += 1;
        in_flight.fetch_add(1, Ordering::Relaxed);

        let store_clone = store.clone();
        let local_fail = failed.clone();
        let local_in_flight = in_flight.clone();

        let max_action_value = 7;
        let action_value = if let Some(av) = fixed_action_value {
            av
        } else {
            match mode {
                TestMode::Random => rand::rng().random_range(0..max_action_value),
                TestMode::Sequential => count % max_action_value,
            }
        };

        background_spawn!("action", async move {
            async fn run_action<S: StoreDriver + SchedulerStore>(
                action_value: usize,
                store_clone: Arc<S>,
            ) -> Result<(), Error> {
                match action_value {
                    0 => {
                        store_clone.has(random_key()).await?;
                    }
                    1 => {
                        let (mut tx, rx) = make_buf_channel_pair();
                        tx.send(Bytes::from_static(b"12345")).await?;
                        tx.send_eof()?;
                        store_clone
                            .update(random_key(), rx, UploadSizeInfo::ExactSize(5))
                            .await?;
                    }
                    2 => {
                        let mut results = (0..MAX_KEY).map(|_| None).collect::<Vec<_>>();

                        store_clone
                            .has_with_results(
                                &(0..MAX_KEY)
                                    .map(|i| StoreKey::Str(Cow::Owned(i.to_string())))
                                    .collect::<Vec<_>>(),
                                &mut results,
                            )
                            .await?;
                    }
                    3 => {
                        let key = random_key();
                        store_clone
                            .update_oneshot(key.borrow(), Bytes::from_static(b"1234"))
                            .await?;
                        info!(?key, "Updated");
                    }
                    4 => {
                        let res = store_clone
                            .list(.., |_key| true)
                            .await
                            .err_tip(|| "In list")?;
                        info!(%res, "end list");
                    }
                    5 => {
                        let search_provider = SearchByContentPrefix {
                            prefix: "Searchable".to_string(),
                        };
                        for i in 0..5 {
                            let data = TestSchedulerData {
                                key: format!("test:search_key_{i}"),
                                content: format!("Searchable content #{i}"),
                                version: 0,
                            };

                            store_clone.update_data(data, None).await?;
                        }
                        let search_results: Vec<_> = store_clone
                            .search_by_index_prefix(search_provider)
                            .await?
                            .try_collect()
                            .await?;
                        info!(?search_results, "search results");
                    }
                    _ => {
                        let mut data = TestSchedulerData {
                            key: "test:scheduler_key_1".to_string(),
                            content: "Test scheduler data #1".to_string(),
                            version: 0,
                        };

                        let res = store_clone.get_and_decode(data.clone()).await?;
                        if let Some(existing_data) = res {
                            data.version = existing_data.version + 1;
                        }

                        store_clone
                            .update_data(data, Some(Duration::from_mins(1)))
                            .await?;
                    }
                }
                Ok(())
            }
            match run_action(action_value, store_clone).await {
                Ok(()) => {}
                Err(e) => {
                    error!(?e, "Error!");
                    *local_fail.write().unwrap() = true;
                }
            }
            local_in_flight.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

#[derive(Debug)]
struct LoggingRemoveCallback {}

impl RemoveItemCallback for LoggingRemoveCallback {
    fn callback<'a>(
        &'a self,
        store_key: StoreKey<'a>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        info!(?store_key, "Callback for removed item");
        Box::pin(async {})
    }
}

fn main() -> Result<(), Box<dyn core::error::Error>> {
    let args = Args::parse();
    let redis_mode: RedisMode = args.redis_mode.into();

    let failed = Arc::new(RwLock::new(false));
    let redis_host = env::var("REDIS_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let max_client_permits = env::var("MAX_REDIS_PERMITS")
        .unwrap_or_else(|_| "100".to_string())
        .parse()?;
    let max_loops: usize = env::var("MAX_LOOPS")
        .unwrap_or_else(|_| "2000000".to_string())
        .parse()?;

    #[expect(
        clippy::disallowed_methods,
        reason = "`We need `tokio::runtime::Runtime::block_on` so we can get errors _after_ threads finished"
    )]
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            // The OTLP exporters need to run in a Tokio context.
            spawn!("init tracing", async { init_tracing().await })
                .await?
                .expect("Init tracing should work");

            let redis_port = match redis_mode {
                RedisMode::Standard => 6379,
                RedisMode::Sentinel => 26379,
                RedisMode::Cluster => 7000,
            };
            let addr = match redis_mode {
                RedisMode::Sentinel => format!("redis+sentinel://{redis_host}:{redis_port}/"),
                _ => format!("redis://{redis_host}:{redis_port}/"),
            };
            let spec = RedisSpec {
                addresses: vec![addr],
                connection_timeout_ms: 1000,
                max_client_permits,
                mode: redis_mode,
                ..Default::default()
            };
            match spec.mode {
                RedisMode::Standard | RedisMode::Sentinel => {
                    let store = RedisStore::new_standard(spec).await?;
                    store
                        .clone()
                        .register_remove_callback(Arc::new(LoggingRemoveCallback {}))?;
                    run(store, max_loops, failed.clone(), args.mode).await
                }
                RedisMode::Cluster => {
                    let store = RedisStore::new_cluster(spec).await?;
                    store
                        .clone()
                        .register_remove_callback(Arc::new(LoggingRemoveCallback {}))?;
                    run(store, max_loops, failed.clone(), args.mode).await
                }
            }
        })
        .unwrap();
    if *failed.read().unwrap() {
        return Err(Error::new(Code::Internal, "Failed in redis_store_tester".to_string()).into());
    }
    Ok(())
}
