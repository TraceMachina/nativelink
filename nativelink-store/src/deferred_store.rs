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

//! A store the process can run without, built when it can be.

use core::fmt;
use core::pin::Pin;
use core::time::Duration;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use nativelink_error::{Code, Error, make_err};
use nativelink_metric::{
    MetricFieldData, MetricKind, MetricPublishKnownKindData, MetricsComponent,
};
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};
use parking_lot::Mutex;
use tokio::sync::OnceCell;
use tokio::time::Instant;
use tracing::{error, info, warn};

/// Builds the store; called again after each failure, at most once a backoff.
pub type BuildStore = Box<dyn Fn() -> BoxFuture<'static, Result<Store, Error>> + Send + Sync>;

/// The wait after the first failed build; it doubles up to the second.
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_mins(1);
/// From this many failed builds on, each is logged as an error.
const ERROR_AFTER_FAILURES: u32 = 5;

#[derive(Debug)]
struct Failures {
    count: u32,
    next_try: Instant,
    last: String,
}

/// A store that could not be built when the process started. Every use
/// builds it if it is not built yet and its backoff has passed, and fails
/// with `Unavailable` until it is; from then on every call goes to it.
pub struct DeferredStore {
    name: String,
    build: BuildStore,
    built: OnceCell<Store>,
    failures: Mutex<Failures>,
}

impl fmt::Debug for DeferredStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeferredStore")
            .field("name", &self.name)
            .field("built", &self.built.initialized())
            .finish_non_exhaustive()
    }
}

impl MetricsComponent for DeferredStore {
    fn publish(
        &self,
        kind: MetricKind,
        field_metadata: MetricFieldData,
    ) -> Result<MetricPublishKnownKindData, nativelink_metric::Error> {
        match self.built.get() {
            Some(store) => store.publish(kind, field_metadata),
            None => Ok(MetricPublishKnownKindData::Component),
        }
    }
}

impl DeferredStore {
    /// `failed` is why the first build, at startup, failed.
    pub fn new(name: String, build: BuildStore, failed: &Error) -> Arc<Self> {
        Arc::new(Self {
            name,
            build,
            built: OnceCell::new(),
            failures: Mutex::new(Failures {
                count: 1,
                next_try: Instant::now() + FIRST_BACKOFF,
                last: failed.to_string(),
            }),
        })
    }

    async fn store(&self) -> Result<&Store, Error> {
        if let Some(store) = self.built.get() {
            return Ok(store);
        }
        {
            let failures = self.failures.lock();
            if Instant::now() < failures.next_try {
                return Err(self.unavailable(&failures.last));
            }
        }
        let built = self
            .built
            .get_or_try_init(|| async {
                let store = (self.build)().await?;
                store.clone().into_inner().post_init().await?;
                Ok::<_, Error>(store)
            })
            .await;
        match built {
            Ok(store) => {
                info!(store = %self.name, "Store is built");
                Ok(store)
            }
            Err(err) => {
                let mut failures = self.failures.lock();
                failures.count = failures.count.saturating_add(1);
                let wait = FIRST_BACKOFF
                    .saturating_mul(
                        1u32.checked_shl(failures.count.saturating_sub(1))
                            .unwrap_or(u32::MAX),
                    )
                    .min(MAX_BACKOFF);
                failures.next_try = Instant::now() + wait;
                failures.last = err.to_string();
                if failures.count >= ERROR_AFTER_FAILURES {
                    error!(store = %self.name, failures = failures.count, ?err, "Store still cannot be built");
                } else {
                    warn!(store = %self.name, failures = failures.count, ?err, "Store cannot be built yet");
                }
                Err(self.unavailable(&failures.last))
            }
        }
    }

    /// The store, built now if it is not yet and its backoff has passed.
    ///
    /// # Errors
    /// `Unavailable` while it cannot be built.
    pub async fn built(&self) -> Result<Store, Error> {
        self.store().await.cloned()
    }

    fn unavailable(&self, why: &str) -> Error {
        make_err!(
            Code::Unavailable,
            "Store '{}' could not be built: {why}",
            self.name
        )
    }
}

#[async_trait]
impl StoreDriver for DeferredStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        // The store is set up when it is built.
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.store().await?.has_with_results(keys, results).await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        upload_size: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.store()
            .await?
            .as_store_driver_pin()
            .update(key, reader, upload_size)
            .await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        self.store()
            .await?
            .get_part(key, writer, offset, length)
            .await
    }

    async fn remove_cached(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        match self.built.get() {
            Some(store) => store.as_store_driver_pin().remove_cached(key).await,
            None => Ok(false),
        }
    }

    fn inner_store(&self, key: Option<StoreKey>) -> &dyn StoreDriver {
        match self.built.get() {
            Some(store) => store.inner_store(key),
            None => self,
        }
    }

    fn as_any<'a>(&'a self) -> &'a (dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        // Only stores nothing reads back are deferred.
        Ok(())
    }
}

default_health_status_indicator!(DeferredStore);
