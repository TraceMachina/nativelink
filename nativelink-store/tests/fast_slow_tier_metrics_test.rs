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

//! The tier counter, read through a meter of the test's own. A file of its
//! own: the counter takes the global meter at its first use.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nativelink_config::stores::{FastSlowSpec, MemorySpec, RedisSpec, StoreDirection, StoreSpec};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_redis_tester::FakeRedisBackend;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::redis_store::{RedisStore, RedisSubscriptionManager};
use nativelink_util::common::DigestInfo;
use nativelink_util::store_trait::{Store, StoreLike};
use opentelemetry::metrics::{
    Counter, InstrumentBuilder, InstrumentProvider, Meter, MeterProvider, SyncInstrument,
};
use opentelemetry::{InstrumentationScope, KeyValue, global};

/// `store.tier.operations` by its attribute values, joined with commas.
#[derive(Clone, Default)]
struct TierCounts(Arc<Mutex<HashMap<String, u64>>>);

impl SyncInstrument<u64> for TierCounts {
    fn measure(&self, value: u64, attributes: &[KeyValue]) {
        let key: Vec<String> = attributes.iter().map(|kv| kv.value.to_string()).collect();
        *self.0.lock().unwrap().entry(key.join(",")).or_default() += value;
    }
}

impl InstrumentProvider for TierCounts {
    fn u64_counter(&self, builder: InstrumentBuilder<'_, Counter<u64>>) -> Counter<u64> {
        let counts = if builder.name == "store.tier.operations" {
            self.clone()
        } else {
            Self::default()
        };
        Counter::new(Arc::new(counts))
    }
}

impl MeterProvider for TierCounts {
    fn meter_with_scope(&self, _scope: InstrumentationScope) -> Meter {
        Meter::new(Arc::new(self.clone()))
    }
}

/// A Redis cache tier that takes connections and never answers is counted:
/// each wait on it that ends at the cache's bound is a fast-tier `timeout`,
/// and the slow tier serves the read.
#[nativelink_test]
async fn a_hung_cache_tier_counts_as_a_timeout() -> Result<(), Error> {
    let counts = TierCounts::default();
    global::set_meter_provider(counts.clone());

    let fake: FakeRedisBackend<RedisSubscriptionManager> = FakeRedisBackend::new();
    let port = fake.clone().run().await;
    let redis = Store::new(
        RedisStore::new_standard(RedisSpec {
            addresses: vec![format!("redis://127.0.0.1:{port}/")],
            ..Default::default()
        })
        .await?,
    );
    let slow = Store::new(MemoryStore::new(&MemorySpec::default()));
    let store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        redis,
        slow.clone(),
    ));
    let digest = DigestInfo::try_new(&format!("{:064x}", 7), 5)?;
    slow.update_oneshot(digest, "hello".into()).await?;
    fake.silence_listener(port);
    tokio::time::pause();

    assert_eq!(store.get_part_unchunked(digest, 0, None).await?, "hello");
    let counts = counts.0.lock().unwrap().clone();
    assert_eq!(counts.get("fast,timeout"), Some(&1), "{counts:?}");
    assert_eq!(counts.get("fast,error"), None, "{counts:?}");
    Ok(())
}
