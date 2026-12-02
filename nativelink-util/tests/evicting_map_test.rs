// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

use core::fmt::Debug;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::sync::Arc;

use bytes::Bytes;
use futures::FutureExt;
use mock_instant::thread_local::MockClock;
use nativelink_config::stores::EvictionPolicy;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_util::common::DigestInfo;
use nativelink_util::evicting_map::{EvictingMap, LenEntry, RemoveItemCallback};
use nativelink_util::instant_wrapper::MockInstantWrapped;
use pretty_assertions::assert_eq;
use tokio::sync::Semaphore;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BytesWrapper(Bytes);

impl LenEntry for BytesWrapper {
    #[inline]
    fn len(&self) -> u64 {
        Bytes::len(&self.0) as u64
    }

    #[inline]
    fn is_empty(&self) -> bool {
        Bytes::is_empty(&self.0)
    }
}

impl From<Bytes> for BytesWrapper {
    #[inline]
    fn from(bytes: Bytes) -> Self {
        Self(bytes)
    }
}

const HASH1: &str = "0123456789abcdef000000000000000000000000000000000123456789abcdef";
const HASH2: &str = "123456789abcdef000000000000000000000000000000000123456789abcdef1";
const HASH3: &str = "23456789abcdef000000000000000000000000000000000123456789abcdef12";
const HASH4: &str = "3456789abcdef000000000000000000000000000000000123456789abcdef012";

#[nativelink_test]
async fn insert_purges_at_max_count() -> Result<(), Error> {
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 3,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    evicting_map
        .insert(DigestInfo::try_new(HASH1, 0)?, Bytes::new().into())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH2, 0)?, Bytes::new().into())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH3, 0)?, Bytes::new().into())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH4, 0)?, Bytes::new().into())
        .await;

    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH1, 0)?)
            .await,
        None,
        "Expected map to not have item 1"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH2, 0)?)
            .await,
        Some(0),
        "Expected map to have item 2"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH3, 0)?)
            .await,
        Some(0),
        "Expected map to have item 3"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH4, 0)?)
            .await,
        Some(0),
        "Expected map to have item 4"
    );

    Ok(())
}

#[nativelink_test]
async fn insert_purges_at_max_bytes() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 0,
            max_bytes: 17,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    evicting_map
        .insert(DigestInfo::try_new(HASH1, 0)?, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH2, 0)?, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH3, 0)?, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH4, 0)?, Bytes::from(DATA).into())
        .await;

    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH1, 0)?)
            .await,
        None,
        "Expected map to not have item 1"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH2, 0)?)
            .await,
        None,
        "Expected map to not have item 2"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH3, 0)?)
            .await,
        Some(DATA.len() as u64),
        "Expected map to have item 3"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH4, 0)?)
            .await,
        Some(DATA.len() as u64),
        "Expected map to have item 4"
    );

    Ok(())
}

#[nativelink_test]
async fn size_queries_report_content_len_while_eviction_charges_len() -> Result<(), Error> {
    #[derive(Clone, Debug)]
    struct BlockEntry {
        content: u64,
        on_disk: u64,
    }
    impl LenEntry for BlockEntry {
        fn len(&self) -> u64 {
            self.on_disk
        }
        fn content_len(&self) -> u64 {
            self.content
        }
        fn is_empty(&self) -> bool {
            self.content == 0
        }
    }
    let block = |content| BlockEntry {
        content,
        on_disk: 4096,
    };

    let evicting_map = EvictingMap::<String, String, BlockEntry, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 0,
            max_bytes: 3 * 4096,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    evicting_map.insert("a".to_string(), block(100)).await;
    evicting_map.insert("b".to_string(), block(200)).await;
    assert_eq!(evicting_map.size_for_key(&"a".to_string()).await, Some(100));
    assert_eq!(evicting_map.size_for_key(&"b".to_string()).await, Some(200));

    // Three blocks reach max_bytes, so the least recently used entry goes;
    // charged by content (600 bytes) nothing would be evicted.
    evicting_map.insert("c".to_string(), block(300)).await;
    let keys = ["a".to_string(), "b".to_string(), "c".to_string()];
    let mut results = [None, None, None];
    evicting_map
        .sizes_for_keys(keys.iter(), &mut results[..], true /* peek */)
        .await;
    assert_eq!(results, [None, Some(200), Some(300)]);
    Ok(())
}

#[nativelink_test]
async fn leased_key_survives_fast_tier_pressure_until_released() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 1,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    let leased_key = DigestInfo::try_new(HASH1, 0)?;
    let other_key = DigestInfo::try_new(HASH2, 0)?;

    // Reserve the key before it is populated. This is the ordering used by an
    // action input lease and is the race the regression test protects.
    evicting_map.lease_key(leased_key);
    evicting_map
        .insert(leased_key, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(other_key, Bytes::from(DATA).into())
        .await;

    assert_eq!(
        evicting_map.size_for_key(&leased_key).await,
        Some(DATA.len() as u64),
        "leased input must remain available while another blob is inserted",
    );
    assert_eq!(
        evicting_map.size_for_key(&other_key).await,
        None,
        "unleased blob should be the eviction candidate",
    );

    evicting_map.release_key(&leased_key).await;
    evicting_map
        .insert(other_key, Bytes::from(DATA).into())
        .await;
    assert_eq!(
        evicting_map.size_for_key(&leased_key).await,
        None,
        "released input may be evicted after its action completes",
    );

    Ok(())
}

#[nativelink_test]
async fn all_leased_entries_can_temporarily_exceed_capacity() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 1,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    let first_key = DigestInfo::try_new(HASH1, 0)?;
    let second_key = DigestInfo::try_new(HASH2, 0)?;

    // With no evictable victim, pressure insertion must not evict active
    // inputs just to satisfy max_count.
    evicting_map.lease_key(first_key);
    evicting_map.lease_key(second_key);
    evicting_map
        .insert(first_key, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(second_key, Bytes::from(DATA).into())
        .await;
    assert_eq!(evicting_map.len_for_test(), 2);
    assert!(logs_contain(
        "Eviction requested, but every resident entry is leased"
    ));

    // Releasing one lease makes the retained entry an ordinary victim again.
    evicting_map.release_key(&first_key).await;
    assert_eq!(
        evicting_map.size_for_key(&first_key).await,
        None,
        "released entry should be trimmed once an unleased victim exists",
    );
    assert_eq!(
        evicting_map.size_for_key(&second_key).await,
        Some(DATA.len() as u64),
        "the still-leased entry must remain available",
    );

    Ok(())
}

#[nativelink_test]
async fn removing_leased_key_preserves_lease_until_release() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 1,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    let leased_key = DigestInfo::try_new(HASH1, 0)?;
    let other_key = DigestInfo::try_new(HASH2, 0)?;

    // Explicit removal deletes the resident value but intentionally leaves
    // the lease active so a subsequent population cannot race with eviction.
    evicting_map.lease_key(leased_key);
    evicting_map
        .insert(leased_key, Bytes::from(DATA).into())
        .await;
    assert!(evicting_map.remove(&leased_key).await);
    evicting_map
        .insert(leased_key, Bytes::from(DATA).into())
        .await;
    assert_eq!(
        evicting_map.size_for_key(&leased_key).await,
        Some(DATA.len() as u64),
        "reinserted leased value must remain resident",
    );

    // The final release must clear the lease even when the key was removed
    // and repopulated while the lease was active.
    evicting_map.release_key(&leased_key).await;
    evicting_map
        .insert(other_key, Bytes::from(DATA).into())
        .await;
    assert_eq!(
        evicting_map.size_for_key(&leased_key).await,
        None,
        "reinserted value should become evictable after release",
    );
    assert_eq!(
        evicting_map.size_for_key(&other_key).await,
        Some(DATA.len() as u64),
    );

    Ok(())
}

#[nativelink_test]
async fn evictable_lru_tracks_unleased_access() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 3,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    let first_key = DigestInfo::try_new(HASH1, 0)?;
    let leased_key = DigestInfo::try_new(HASH2, 0)?;
    let third_key = DigestInfo::try_new(HASH3, 0)?;
    let fourth_key = DigestInfo::try_new(HASH4, 0)?;

    evicting_map
        .insert(first_key, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(leased_key, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(third_key, Bytes::from(DATA).into())
        .await;

    // Removing a key from the evictable index must not make the next
    // unleased insertion scan or evict the active input.
    evicting_map.lease_key(leased_key);
    // A normal read promotes both indexes. If only the resident LRU were
    // updated, `first_key` would be selected instead of `third_key`.
    assert_eq!(
        evicting_map.get(&first_key).await,
        Some(Bytes::from(DATA).into())
    );
    evicting_map
        .insert(fourth_key, Bytes::from(DATA).into())
        .await;
    assert_eq!(
        evicting_map.size_for_key(&first_key).await,
        Some(DATA.len() as u64),
        "an unleased read must promote the evictable LRU as well",
    );
    assert_eq!(
        evicting_map.size_for_key(&third_key).await,
        None,
        "the least-recently used unleased entry should be evicted",
    );
    assert_eq!(
        evicting_map.size_for_key(&leased_key).await,
        Some(DATA.len() as u64),
        "leased entries are never eviction candidates",
    );

    Ok(())
}

#[nativelink_test]
async fn remove_if_tracks_unleased_access() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 3,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    let first_key = DigestInfo::try_new(HASH1, 0)?;
    let second_key = DigestInfo::try_new(HASH2, 0)?;
    let third_key = DigestInfo::try_new(HASH3, 0)?;
    let fourth_key = DigestInfo::try_new(HASH4, 0)?;

    for key in [first_key, second_key, third_key] {
        evicting_map.insert(key, Bytes::from(DATA).into()).await;
    }
    assert!(
        !evicting_map.remove_if(&first_key, |_| false).await,
        "the conditional removal should leave the entry resident",
    );
    evicting_map
        .insert(fourth_key, Bytes::from(DATA).into())
        .await;

    assert_eq!(
        evicting_map.size_for_key(&first_key).await,
        Some(DATA.len() as u64),
        "remove_if must promote the evictable LRU with the resident LRU",
    );
    assert_eq!(
        evicting_map.size_for_key(&second_key).await,
        None,
        "the least-recently used unleased entry should be evicted",
    );

    Ok(())
}

#[nativelink_test]
async fn released_lease_reenters_evictable_lru_as_mru() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 2,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    let older_key = DigestInfo::try_new(HASH1, 0)?;
    let leased_key = DigestInfo::try_new(HASH2, 0)?;
    let resident_key = DigestInfo::try_new(HASH3, 0)?;

    evicting_map
        .insert(older_key, Bytes::from(DATA).into())
        .await;
    evicting_map.lease_key(leased_key);
    evicting_map
        .insert(leased_key, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(resident_key, Bytes::from(DATA).into())
        .await;
    assert_eq!(
        evicting_map.size_for_key(&older_key).await,
        None,
        "the ordinary unleased entry should be evicted while the lease is active",
    );

    // Releasing a resident key re-enters the candidate index as MRU. The
    // existing unleased `resident_key` is therefore evicted before the just-released
    // key when another item creates pressure.
    evicting_map.release_key(&leased_key).await;
    evicting_map
        .insert(older_key, Bytes::from(DATA).into())
        .await;
    assert_eq!(
        evicting_map.size_for_key(&leased_key).await,
        Some(DATA.len() as u64),
        "a released key should re-enter as MRU",
    );
    assert_eq!(
        evicting_map.size_for_key(&resident_key).await,
        None,
        "older unleased entries should be evicted before a just-released key",
    );

    Ok(())
}

#[nativelink_test]
async fn leased_key_batch_release_preserves_reference_counts() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 1,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    let leased_key = DigestInfo::try_new(HASH1, 0)?;
    let other_key = DigestInfo::try_new(HASH2, 0)?;

    // Three references let the batch release exercise both duplicate keys and
    // the remaining reference-counted lease.
    evicting_map.lease_key(leased_key);
    evicting_map.lease_key(leased_key);
    evicting_map.lease_key(leased_key);
    evicting_map
        .insert(leased_key, Bytes::from(DATA).into())
        .await;
    evicting_map.release_keys([&leased_key, &leased_key]).await;

    evicting_map
        .insert(other_key, Bytes::from(DATA).into())
        .await;
    assert_eq!(
        evicting_map.size_for_key(&leased_key).await,
        Some(DATA.len() as u64),
        "one remaining lease must keep the input available",
    );
    assert_eq!(
        evicting_map.size_for_key(&other_key).await,
        None,
        "unleased pressure entry should be evicted first",
    );

    evicting_map.release_keys([&leased_key]).await;
    evicting_map
        .insert(other_key, Bytes::from(DATA).into())
        .await;
    assert_eq!(
        evicting_map.size_for_key(&leased_key).await,
        None,
        "the final release must re-enable normal eviction",
    );

    Ok(())
}

#[nativelink_test]
async fn leased_key_survives_ttl_until_released() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 5,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );
    let leased_key = DigestInfo::try_new(HASH1, 0)?;

    evicting_map.lease_key(leased_key);
    evicting_map
        .insert(leased_key, Bytes::from(DATA).into())
        .await;
    MockClock::advance(Duration::from_secs(10));

    let mut result = [None];
    evicting_map
        .sizes_for_keys([&leased_key], &mut result, true)
        .await;
    assert_eq!(
        result[0],
        Some(DATA.len() as u64),
        "TTL expiry must not remove a leased input",
    );

    evicting_map.release_key(&leased_key).await;
    result[0] = None;
    evicting_map
        .sizes_for_keys([&leased_key], &mut result, true)
        .await;
    assert_eq!(
        result[0], None,
        "expired input may be reaped after its lease is released",
    );

    Ok(())
}

#[nativelink_test]
async fn insert_purges_to_low_watermark_at_max_bytes() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 0,
            max_bytes: 17,
            evict_bytes: 9,
        },
        MockInstantWrapped::default(),
    );
    evicting_map
        .insert(DigestInfo::try_new(HASH1, 0)?, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH2, 0)?, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH3, 0)?, Bytes::from(DATA).into())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH4, 0)?, Bytes::from(DATA).into())
        .await;

    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH1, 0)?)
            .await,
        None,
        "Expected map to not have item 1"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH2, 0)?)
            .await,
        None,
        "Expected map to not have item 2"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH3, 0)?)
            .await,
        None,
        "Expected map to not have item 3"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH4, 0)?)
            .await,
        Some(DATA.len() as u64),
        "Expected map to have item 4"
    );

    Ok(())
}

#[nativelink_test]
async fn insert_purges_at_max_seconds() -> Result<(), Error> {
    const DATA: &str = "12345678";

    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 5,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    evicting_map
        .insert(DigestInfo::try_new(HASH1, 0)?, Bytes::from(DATA).into())
        .await;
    MockClock::advance(Duration::from_secs(2));
    evicting_map
        .insert(DigestInfo::try_new(HASH2, 0)?, Bytes::from(DATA).into())
        .await;
    MockClock::advance(Duration::from_secs(2));
    evicting_map
        .insert(DigestInfo::try_new(HASH3, 0)?, Bytes::from(DATA).into())
        .await;
    MockClock::advance(Duration::from_secs(2));
    evicting_map
        .insert(DigestInfo::try_new(HASH4, 0)?, Bytes::from(DATA).into())
        .await;

    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH1, 0)?)
            .await,
        None,
        "Expected map to not have item 1"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH2, 0)?)
            .await,
        Some(DATA.len() as u64),
        "Expected map to have item 2"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH3, 0)?)
            .await,
        Some(DATA.len() as u64),
        "Expected map to have item 3"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH4, 0)?)
            .await,
        Some(DATA.len() as u64),
        "Expected map to have item 4"
    );

    Ok(())
}

#[nativelink_test]
async fn get_refreshes_time() -> Result<(), Error> {
    const DATA: &str = "12345678";

    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 3,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    evicting_map
        .insert(DigestInfo::try_new(HASH1, 0)?, Bytes::from(DATA).into())
        .await;
    MockClock::advance(Duration::from_secs(2));
    evicting_map
        .insert(DigestInfo::try_new(HASH2, 0)?, Bytes::from(DATA).into())
        .await;
    MockClock::advance(Duration::from_secs(2));
    evicting_map.get(&DigestInfo::try_new(HASH1, 0)?).await; // HASH1 should now be last to be evicted.
    MockClock::advance(Duration::from_secs(2));
    evicting_map
        .insert(DigestInfo::try_new(HASH3, 0)?, Bytes::from(DATA).into())
        .await; // This will trigger an eviction.

    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH1, 0)?)
            .await,
        None,
        "Expected map to not have item 1"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH2, 0)?)
            .await,
        None,
        "Expected map to not have item 2"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH3, 0)?)
            .await,
        Some(DATA.len() as u64),
        "Expected map to have item 3"
    );

    Ok(())
}

#[nativelink_test]
async fn unref_called_on_replace() -> Result<(), Error> {
    #[derive(Debug)]
    struct MockEntry {
        data: Bytes,
        unref_called: AtomicBool,
    }

    impl LenEntry for MockEntry {
        fn len(&self) -> u64 {
            // Note: We are not testing this functionality.
            0
        }

        fn is_empty(&self) -> bool {
            unreachable!("We are not testing this functionality");
        }

        async fn unref(&self) {
            self.unref_called.store(true, Ordering::Relaxed);
        }
    }

    const DATA1: &str = "12345678";
    const DATA2: &str = "87654321";

    let evicting_map =
        EvictingMap::<DigestInfo, DigestInfo, Arc<MockEntry>, MockInstantWrapped>::new(
            &EvictionPolicy {
                max_count: 1,
                max_seconds: 0,
                max_bytes: 0,
                evict_bytes: 0,
            },
            MockInstantWrapped::default(),
        );

    let (entry1, entry2) = {
        let entry1 = Arc::new(MockEntry {
            data: Bytes::from(DATA1),
            unref_called: AtomicBool::new(false),
        });
        evicting_map
            .insert(DigestInfo::try_new(HASH1, 0)?, entry1.clone())
            .await;

        let entry2 = Arc::new(MockEntry {
            data: Bytes::from(DATA2),
            unref_called: AtomicBool::new(false),
        });
        evicting_map
            .insert(DigestInfo::try_new(HASH1, 0)?, entry2.clone())
            .await;
        (entry1, entry2)
    };

    let existing_entry = evicting_map
        .get(&DigestInfo::try_new(HASH1, 0)?)
        .await
        .unwrap();
    assert_eq!(existing_entry.data, DATA2);

    assert!(entry1.unref_called.load(Ordering::Relaxed));
    assert!(!entry2.unref_called.load(Ordering::Relaxed));

    Ok(())
}

#[nativelink_test]
async fn contains_key_refreshes_time() -> Result<(), Error> {
    const DATA: &str = "12345678";

    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 3,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    evicting_map
        .insert(DigestInfo::try_new(HASH1, 0)?, Bytes::from(DATA).into())
        .await;
    MockClock::advance(Duration::from_secs(2));
    evicting_map
        .insert(DigestInfo::try_new(HASH2, 0)?, Bytes::from(DATA).into())
        .await;
    MockClock::advance(Duration::from_secs(2));
    evicting_map
        .size_for_key(&DigestInfo::try_new(HASH1, 0)?)
        .await; // HASH1 should now be last to be evicted.
    MockClock::advance(Duration::from_secs(2));
    evicting_map
        .insert(DigestInfo::try_new(HASH3, 0)?, Bytes::from(DATA).into())
        .await; // This will trigger an eviction.

    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH1, 0)?)
            .await,
        None,
        "Expected map to not have item 1"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH2, 0)?)
            .await,
        None,
        "Expected map to not have item 2"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH3, 0)?)
            .await,
        Some(8),
        "Expected map to have item 3"
    );

    Ok(())
}

#[nativelink_test]
async fn hashes_equal_sizes_different_doesnt_override() -> Result<(), Error> {
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    let value1 = BytesWrapper(Bytes::from_static(b"12345678"));
    let value2 = BytesWrapper(Bytes::from_static(b"87654321"));
    evicting_map
        .insert(DigestInfo::try_new(HASH1, 0)?, value1.clone())
        .await;
    evicting_map
        .insert(DigestInfo::try_new(HASH1, 1)?, value2.clone())
        .await;
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH1, 0)?)
            .await,
        Some(value1.len()),
        "HASH1/0 should exist"
    );
    assert_eq!(
        evicting_map
            .size_for_key(&DigestInfo::try_new(HASH1, 1)?)
            .await,
        Some(value2.len()),
        "HASH1/1 should exist"
    );

    assert_eq!(
        evicting_map
            .get(&DigestInfo::try_new(HASH1, 0)?)
            .await
            .unwrap(),
        value1
    );
    assert_eq!(
        evicting_map
            .get(&DigestInfo::try_new(HASH1, 1)?)
            .await
            .unwrap(),
        value2
    );

    Ok(())
}

#[nativelink_test]
async fn get_evicts_on_time() -> Result<(), Error> {
    const DATA: &str = "12345678";

    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 5,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    let digest_info1: DigestInfo = DigestInfo::try_new(HASH1, 0)?;
    evicting_map
        .insert(digest_info1, Bytes::from(DATA).into())
        .await;

    // Getting from map before time has expired should return the value.
    assert_eq!(
        evicting_map.get(&digest_info1).await,
        Some(Bytes::from(DATA).into())
    );

    MockClock::advance(Duration::from_secs(10));

    // Getting from map after time has expired should return None.
    assert_eq!(evicting_map.get(&digest_info1).await, None);

    Ok(())
}

#[nativelink_test]
async fn remove_evicts_on_time() -> Result<(), Error> {
    const DATA: &str = "12345678";

    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 5,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    let digest_info1: DigestInfo = DigestInfo::try_new(HASH1, 0)?;
    evicting_map
        .insert(digest_info1, Bytes::from(DATA).into())
        .await;

    let digest_info2: DigestInfo = DigestInfo::try_new(HASH2, 0)?;
    evicting_map
        .insert(digest_info2, Bytes::from(DATA).into())
        .await;

    // Removing digest before time has expired should return true.
    assert!(evicting_map.remove(&digest_info2).await);

    MockClock::advance(Duration::from_secs(10));

    // Removing digest after time has expired should return false.
    assert!(!evicting_map.remove(&digest_info1).await);

    Ok(())
}

#[nativelink_test]
async fn range_multiple_items_test() -> Result<(), Error> {
    async fn get_map_range(
        evicting_map: &EvictingMap<String, String, BytesWrapper, MockInstantWrapped>,
        range: impl core::ops::RangeBounds<String> + Send,
    ) -> Vec<(String, Bytes)> {
        let mut found_values = Vec::new();
        evicting_map.range(range, |k, v: &BytesWrapper| {
            found_values.push((k.clone(), v.0.clone()));
            true
        });
        found_values
    }

    const KEY1: &str = "key-123";
    const DATA1: &str = "123";

    const KEY2: &str = "key-234";
    const DATA2: &str = "234";

    const KEY3: &str = "key-345";
    const DATA3: &str = "345";

    let evicting_map = EvictingMap::<String, String, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 0,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    evicting_map
        .insert(KEY1.into(), Bytes::from(DATA1).into())
        .await;

    evicting_map
        .insert(KEY2.into(), Bytes::from(DATA2).into())
        .await;

    evicting_map
        .insert(KEY3.into(), Bytes::from(DATA3).into())
        .await;

    {
        // Ensure all range works.
        let expected_values = vec![
            (KEY1.to_string(), Bytes::from(DATA1)),
            (KEY2.to_string(), Bytes::from(DATA2)),
            (KEY3.to_string(), Bytes::from(DATA3)),
        ];
        let found_values = get_map_range(&evicting_map, ..).await;
        assert_eq!(expected_values, found_values);
    }
    {
        // Ensure prefix but everything range works.
        let expected_values = vec![
            (KEY1.to_string(), Bytes::from(DATA1)),
            (KEY2.to_string(), Bytes::from(DATA2)),
            (KEY3.to_string(), Bytes::from(DATA3)),
        ];
        let found_values = get_map_range(&evicting_map, "key-".to_string()..).await;
        assert_eq!(expected_values, found_values);
    }
    {
        // Ensure prefix range with everything after "key-2" works.
        let expected_values = vec![
            (KEY2.to_string(), Bytes::from(DATA2)),
            (KEY3.to_string(), Bytes::from(DATA3)),
        ];
        let found_values = get_map_range(&evicting_map, "key-2".to_string()..).await;
        assert_eq!(expected_values, found_values);
    }
    {
        // Ensure prefix range with only KEY2.
        let expected_values = vec![(KEY2.to_string(), Bytes::from(DATA2))];
        let found_values = get_map_range(&evicting_map, KEY2.to_string()..KEY3.to_string()).await;
        assert_eq!(expected_values, found_values);
    }

    Ok(())
}

#[nativelink_test]
async fn replacing_entry_keeps_filter_index_consistent() -> Result<(), Error> {
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy::default(),
        MockInstantWrapped::default(),
    );
    let key = DigestInfo::try_new(HASH1, 0)?;
    let first_value = BytesWrapper(Bytes::from_static(b"first"));
    let second_value = BytesWrapper(Bytes::from_static(b"second"));

    evicting_map.enable_filtering();
    evicting_map.insert(key, first_value).await;
    evicting_map.insert(key, second_value.clone()).await;

    let mut values = Vec::new();
    evicting_map.range(.., |_, value| {
        values.push(value.clone());
        true
    });
    assert_eq!(values, vec![second_value]);

    Ok(())
}

// `LenEntry` impl that records every `unref()` invocation so tests can
// observe whether reads or writes call into eviction paths.
#[derive(Clone, Debug)]
struct CountedUnref {
    size: u64,
    unref_count: Arc<AtomicU64>,
}

impl LenEntry for CountedUnref {
    #[inline]
    fn len(&self) -> u64 {
        self.size
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.size == 0
    }

    async fn unref(&self) {
        self.unref_count.fetch_add(1, Ordering::SeqCst);
    }
}

#[nativelink_test]
async fn conditional_insert_preserves_resident_and_cleans_up_replaced_entry() -> Result<(), Error> {
    let map = EvictingMap::<DigestInfo, DigestInfo, CountedUnref, MockInstantWrapped>::new(
        &EvictionPolicy::default(),
        MockInstantWrapped::default(),
    );
    let key = DigestInfo::try_new(HASH1, 0)?;
    let unrefs = Arc::new(AtomicU64::new(0));
    let entry = |size| CountedUnref {
        size,
        unref_count: unrefs.clone(),
    };
    let (inserted, _) = map
        .insert_if(key, entry(2), |old, new| old.size < new.size)
        .await;
    assert!(inserted);
    let (inserted, _) = map
        .insert_if(key, entry(1), |old, new| old.size < new.size)
        .await;
    assert!(!inserted);
    assert_eq!(map.size_for_key(&key).await, Some(2));
    assert_eq!(unrefs.load(Ordering::SeqCst), 0);

    let (inserted, replaced) = map
        .insert_if(key, entry(3), |old, new| old.size < new.size)
        .await;
    assert!(inserted);
    assert_eq!(replaced.unwrap().size, 2);
    assert_eq!(map.size_for_key(&key).await, Some(3));
    assert_eq!(unrefs.load(Ordering::SeqCst), 1);
    assert!(map.remove(&key).await);
    assert_eq!(unrefs.load(Ordering::SeqCst), 2);
    Ok(())
}

// Contract: a read of a fresh, present key must not call `unref()` on
// any other entry. Regression guard against an earlier implementation
// that ran the full eviction loop inside `get()` when `should_evict`
// fired at read time, cascading through expired LRU neighbors and
// billing the reader for their cleanup.
#[nativelink_test]
async fn get_does_not_cascade_evict_expired_neighbors() -> Result<(), Error> {
    let unref_count = Arc::new(AtomicU64::new(0));
    let entry = || CountedUnref {
        size: 1,
        unref_count: unref_count.clone(),
    };

    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, CountedUnref, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 10,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    let key_fresh = DigestInfo::try_new(HASH1, 0)?;
    let key_old1 = DigestInfo::try_new(HASH2, 0)?;
    let key_old2 = DigestInfo::try_new(HASH3, 0)?;
    let key_old3 = DigestInfo::try_new(HASH4, 0)?;

    // T=0: insert K_fresh first so it's the LRU position, then three more.
    evicting_map.insert(key_fresh, entry()).await;
    evicting_map.insert(key_old1, entry()).await;
    evicting_map.insert(key_old2, entry()).await;
    evicting_map.insert(key_old3, entry()).await;

    // T=5: touch K_fresh — its atime becomes 5 and it moves to MRU.
    // K_old1..K_old3 stay at atime=0 and shift to the LRU side.
    MockClock::advance(Duration::from_secs(5));
    assert!(evicting_map.get(&key_fresh).await.is_some());

    // T=15: evict_older_than = 15 - 10 = 5.
    //   K_old*.atime = 0 < 5 → expired-eligible.
    //   K_fresh.atime = 5; 5 < 5 is false → NOT expired-eligible.
    MockClock::advance(Duration::from_secs(10));

    let unrefs_before = unref_count.load(Ordering::SeqCst);
    let result = evicting_map.get(&key_fresh).await;
    let unrefs_after = unref_count.load(Ordering::SeqCst);

    assert!(result.is_some(), "K_fresh should still be present");
    assert_eq!(
        unrefs_after - unrefs_before,
        0,
        "get(K_fresh) should not call unref() on any item; got {} unrefs \
         (cascading eviction of expired neighbors during a read)",
        unrefs_after - unrefs_before,
    );

    Ok(())
}

// Contract: a read of a TTL-expired key reaps exactly that one entry
// and returns None — no neighbors are touched, even if they are also
// expired. Pairs with `get_does_not_cascade_evict_expired_neighbors`.
#[nativelink_test]
async fn get_of_expired_key_reaps_only_that_key() -> Result<(), Error> {
    let unref_count = Arc::new(AtomicU64::new(0));
    let entry = || CountedUnref {
        size: 1,
        unref_count: unref_count.clone(),
    };

    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, CountedUnref, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 10,
            max_bytes: 0,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    let key_target = DigestInfo::try_new(HASH1, 0)?;
    let key_neighbor1 = DigestInfo::try_new(HASH2, 0)?;
    let key_neighbor2 = DigestInfo::try_new(HASH3, 0)?;

    // T=0: insert all three. atime=0 for each.
    evicting_map.insert(key_target, entry()).await;
    evicting_map.insert(key_neighbor1, entry()).await;
    evicting_map.insert(key_neighbor2, entry()).await;

    // T=5: refresh both neighbors so K_target is the only one expired at T=15.
    MockClock::advance(Duration::from_secs(5));
    assert!(evicting_map.get(&key_neighbor1).await.is_some());
    assert!(evicting_map.get(&key_neighbor2).await.is_some());

    // T=15: evict_older_than = 5. K_target.atime=0 < 5 → expired.
    //       K_neighbor*.atime=5; 5 < 5 is false → fresh.
    MockClock::advance(Duration::from_secs(10));

    let unrefs_before = unref_count.load(Ordering::SeqCst);
    let result = evicting_map.get(&key_target).await;
    let unrefs_after = unref_count.load(Ordering::SeqCst);

    assert!(result.is_none(), "K_target should be reaped as expired");
    assert_eq!(
        unrefs_after - unrefs_before,
        1,
        "get of an expired key should reap exactly that one entry; got {} unrefs",
        unrefs_after - unrefs_before,
    );

    // The fresh neighbors must still be present.
    assert!(evicting_map.get(&key_neighbor1).await.is_some());
    assert!(evicting_map.get(&key_neighbor2).await.is_some());

    Ok(())
}

#[nativelink_test]
async fn snapshot_display_empty() -> Result<(), Error> {
    let policies = vec![
        (
            EvictionPolicy {
                max_count: 3,
                max_seconds: 0,
                max_bytes: 0,
                evict_bytes: 0,
            },
            "Bytes: 0 of unlimited; Items: 0 of 3 (0.000%); Timeout: unlimited",
        ),
        (
            EvictionPolicy {
                max_count: 0,
                max_seconds: 0,
                max_bytes: 100,
                evict_bytes: 0,
            },
            "Bytes: 0 of 100 (0.000%); Items: 0 of unlimited; Timeout: unlimited",
        ),
        (
            EvictionPolicy {
                max_count: 0,
                max_seconds: 20,
                max_bytes: 0,
                evict_bytes: 0,
            },
            "Bytes: 0 of unlimited; Items: 0 of unlimited; Timeout: 20s",
        ),
    ];
    for (policy, display) in policies {
        let evicting_map =
            EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
                &policy,
                MockInstantWrapped::default(),
            );
        let snapshot = evicting_map.get_snapshot();
        assert_eq!(format!("{snapshot}"), display);
    }
    Ok(())
}

#[nativelink_test]
async fn snapshot_display_info() -> Result<(), Error> {
    const KEY1: &str = "key-123";
    const DATA1: &str = "123";

    let evicting_map = EvictingMap::<String, String, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 6,
            max_seconds: 0,
            max_bytes: 11,
            evict_bytes: 0,
        },
        MockInstantWrapped::default(),
    );

    evicting_map
        .insert(KEY1.into(), Bytes::from(DATA1).into())
        .await;

    let snapshot = evicting_map.get_snapshot();
    assert_eq!(
        format!("{snapshot}"),
        "Bytes: 3 of 11 (27.273%); Items: 1 of 6 (16.667%); Timeout: unlimited"
    );
    Ok(())
}

#[nativelink_test]
async fn insert_returns_the_replaced_entry_and_never_a_victim() -> Result<(), Error> {
    let map = EvictingMap::<DigestInfo, DigestInfo, CountedUnref, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_bytes: 10,
            ..Default::default()
        },
        MockInstantWrapped::default(),
    );
    let unrefs = Arc::new(AtomicU64::new(0));
    let entry = |size| CountedUnref {
        size,
        unref_count: unrefs.clone(),
    };
    let key1 = DigestInfo::try_new(HASH1, 0)?;
    let key2 = DigestInfo::try_new(HASH2, 0)?;
    let key3 = DigestInfo::try_new(HASH3, 0)?;

    assert!(map.insert(key1, entry(5)).await.is_none());
    assert!(map.insert(key2, entry(4)).await.is_none());
    // Evicts key1 and replaces nothing.
    assert!(
        map.insert(key3, entry(5)).await.is_none(),
        "an insert that only evicts must not hand back its victim"
    );
    assert_eq!(map.size_for_key(&key1).await, None);
    assert_eq!(unrefs.load(Ordering::SeqCst), 1);

    // Replaces key2 (4 bytes) and evicts key3.
    let replaced = map.insert(key2, entry(6)).await;
    assert_eq!(replaced.map(|entry| entry.size), Some(4));
    assert_eq!(map.size_for_key(&key3).await, None);
    assert_eq!(unrefs.load(Ordering::SeqCst), 3);
    Ok(())
}

#[nativelink_test]
async fn evict_bytes_at_max_bytes_still_bounds_the_map() -> Result<(), Error> {
    for evict_bytes in [10, 25] {
        let map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
            &EvictionPolicy {
                max_bytes: 10,
                evict_bytes,
                ..Default::default()
            },
            MockInstantWrapped::default(),
        );
        for hash in [HASH1, HASH2, HASH3, HASH4] {
            map.insert(
                DigestInfo::try_new(hash, 0)?,
                Bytes::from_static(b"12345").into(),
            )
            .await;
        }
        assert_eq!(
            map.len_for_test(),
            1,
            "evict_bytes {evict_bytes} must not turn size eviction off"
        );
        assert_eq!(
            map.size_for_key(&DigestInfo::try_new(HASH4, 0)?).await,
            Some(5)
        );
    }
    Ok(())
}

/// An entry whose `unref` waits on a gate, counting how many run at once.
#[derive(Clone, Debug)]
struct GatedUnref {
    size: u64,
    gate: Arc<Semaphore>,
    in_flight: Arc<AtomicU64>,
    max_in_flight: Arc<AtomicU64>,
    done: Arc<AtomicU64>,
}

impl LenEntry for GatedUnref {
    fn len(&self) -> u64 {
        self.size
    }

    fn is_empty(&self) -> bool {
        self.size == 0
    }

    async fn unref(&self) {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        self.gate.acquire().await.unwrap().forget();
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.done.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
struct CountedCallback(Arc<AtomicU64>);

impl RemoveItemCallback<DigestInfo> for CountedCallback {
    fn callback(&self, _key: &DigestInfo) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let count = self.0.clone();
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
        })
    }
}

type GatedMap =
    EvictingMap<DigestInfo, DigestInfo, GatedUnref, MockInstantWrapped, CountedCallback>;

struct Gated {
    map: Arc<GatedMap>,
    gate: Arc<Semaphore>,
    in_flight: Arc<AtomicU64>,
    max_in_flight: Arc<AtomicU64>,
    done: Arc<AtomicU64>,
    callbacks: Arc<AtomicU64>,
}

impl Gated {
    fn new(policy: EvictionPolicy) -> Self {
        let map = Arc::new(GatedMap::new(&policy, MockInstantWrapped::default()));
        map.defer_unref();
        let callbacks = Arc::new(AtomicU64::new(0));
        map.add_remove_callback(CountedCallback(callbacks.clone()));
        Self {
            map,
            gate: Arc::new(Semaphore::new(0)),
            in_flight: Arc::new(AtomicU64::new(0)),
            max_in_flight: Arc::new(AtomicU64::new(0)),
            done: Arc::new(AtomicU64::new(0)),
            callbacks,
        }
    }

    fn entry(&self, size: u64) -> GatedUnref {
        GatedUnref {
            size,
            gate: self.gate.clone(),
            in_flight: self.in_flight.clone(),
            max_in_flight: self.max_in_flight.clone(),
            done: self.done.clone(),
        }
    }
}

fn digest(n: u64) -> DigestInfo {
    let mut hash = [0u8; 32];
    hash[..8].copy_from_slice(&n.to_le_bytes());
    DigestInfo::new(hash, n)
}

#[nativelink_test]
async fn an_insert_returns_before_its_victims_are_cleaned_up() -> Result<(), Error> {
    let gated = Gated::new(EvictionPolicy {
        max_bytes: 10,
        ..Default::default()
    });
    gated.map.insert(digest(1), gated.entry(6)).await;
    // Evicts digest 1, whose cleanup cannot finish until the gate opens.
    assert!(
        gated
            .map
            .insert(digest(2), gated.entry(6))
            .now_or_never()
            .is_some(),
        "the insert must not wait for its victim's unref"
    );
    assert_eq!(
        gated.callbacks.load(Ordering::SeqCst),
        1,
        "remove callbacks run on the caller"
    );
    assert_eq!(gated.map.size_for_key(&digest(1)).await, None);
    let snapshot = gated.map.get_snapshot();
    assert_eq!(snapshot.cleanup_bytes(), 6);
    assert_eq!(
        snapshot.current_bytes(),
        12,
        "the victim's bytes count until its cleanup finishes"
    );

    gated.gate.add_permits(1);
    gated.map.settled().await;
    assert_eq!(gated.done.load(Ordering::SeqCst), 1);
    assert_eq!(gated.map.get_snapshot().current_bytes(), 6);
    assert_eq!(gated.map.get_snapshot().cleanup_bytes(), 0);
    Ok(())
}

#[nativelink_test]
async fn the_evictor_cleans_at_most_eight_at_once() -> Result<(), Error> {
    let gated = Gated::new(EvictionPolicy {
        max_count: 1,
        ..Default::default()
    });
    for n in 0..21 {
        gated.map.insert(digest(n), gated.entry(1)).await;
    }
    for _ in 0..1000 {
        if gated.in_flight.load(Ordering::SeqCst) == 8 {
            break;
        }
        tokio::task::yield_now().await;
    }
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(gated.in_flight.load(Ordering::SeqCst), 8);

    gated.gate.add_permits(20);
    gated.map.settled().await;
    assert_eq!(gated.done.load(Ordering::SeqCst), 20);
    assert_eq!(gated.max_in_flight.load(Ordering::SeqCst), 8);
    Ok(())
}

#[nativelink_test]
async fn a_dropped_map_finishes_its_queue() -> Result<(), Error> {
    let gated = Gated::new(EvictionPolicy {
        max_count: 1,
        ..Default::default()
    });
    for n in 0..4 {
        gated.map.insert(digest(n), gated.entry(1)).await;
    }
    drop(gated.map);
    gated.gate.add_permits(3);
    for _ in 0..10_000 {
        if gated.done.load(Ordering::SeqCst) == 3 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(gated.done.load(Ordering::SeqCst), 3);
    Ok(())
}

#[nativelink_test]
async fn wait_for_room_waits_only_on_cleanup_at_the_budget() -> Result<(), Error> {
    let gated = Gated::new(EvictionPolicy {
        max_bytes: 10,
        ..Default::default()
    });
    // Leased entries over the budget: nothing is being cleaned up, so no wait.
    gated.map.lease_key(digest(1));
    gated.map.lease_key(digest(2));
    gated.map.insert(digest(1), gated.entry(6)).await;
    gated.map.insert(digest(2), gated.entry(6)).await;
    assert!(
        gated
            .map
            .wait_for_room(Duration::from_secs(30))
            .now_or_never()
            .is_some(),
        "a lease is not a reason to wait"
    );

    // Releasing evicts digest 1 to the gated evictor: 12 bytes still count.
    gated.map.release_key(&digest(1)).await;
    gated.map.release_key(&digest(2)).await;
    assert_eq!(gated.map.get_snapshot().cleanup_bytes(), 6);
    assert!(
        gated
            .map
            .wait_for_room(Duration::from_secs(30))
            .now_or_never()
            .is_none(),
        "cleanup holding the map at max_bytes is waited for"
    );

    gated.gate.add_permits(1);
    gated.map.wait_for_room(Duration::from_secs(30)).await;
    assert_eq!(gated.map.get_snapshot().cleanup_bytes(), 0);
    Ok(())
}

/// A remove callback that waits on a gate.
#[derive(Clone, Debug)]
struct HeldCallback(Arc<Semaphore>);

impl RemoveItemCallback<DigestInfo> for HeldCallback {
    fn callback(&self, _key: &DigestInfo) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let gate = self.0.clone();
        Box::pin(async move {
            gate.acquire().await.unwrap().forget();
        })
    }
}

#[nativelink_test]
async fn a_reap_cancelled_during_its_callbacks_still_hands_over_its_victim() -> Result<(), Error> {
    let gated = Gated::new(EvictionPolicy::default());
    gated.gate.add_permits(10);
    let map = Arc::new(EvictingMap::<
        DigestInfo,
        DigestInfo,
        GatedUnref,
        MockInstantWrapped,
        HeldCallback,
    >::new(
        &EvictionPolicy {
            max_seconds: 10,
            ..Default::default()
        },
        MockInstantWrapped::default(),
    ));
    map.defer_unref();
    map.add_remove_callback(HeldCallback(Arc::new(Semaphore::new(0))));
    map.insert(digest(1), gated.entry(6)).await;
    MockClock::advance(Duration::from_secs(20));

    // The read reaps the expired entry and is dropped while its callback waits.
    assert!(map.get(&digest(1)).now_or_never().is_none());
    yield_until(|| gated.done.load(Ordering::SeqCst) == 1).await;
    assert_eq!(
        gated.done.load(Ordering::SeqCst),
        1,
        "the victim was cleaned up"
    );
    map.settled().await;
    assert_eq!(map.get_snapshot().cleanup_bytes(), 0);
    assert_eq!(map.get_snapshot().current_bytes(), 0);
    Ok(())
}

#[derive(Clone, Debug)]
struct PanicsOnUnref {
    panics: bool,
    done: Arc<AtomicU64>,
}

impl LenEntry for PanicsOnUnref {
    fn len(&self) -> u64 {
        1
    }

    fn is_empty(&self) -> bool {
        false
    }

    async fn unref(&self) {
        assert!(!self.panics, "an unref that panics");
        self.done.fetch_add(1, Ordering::SeqCst);
    }
}

#[nativelink_test]
async fn a_panicking_unref_does_not_stop_the_evictor() -> Result<(), Error> {
    let done = Arc::new(AtomicU64::new(0));
    let entry = |panics| PanicsOnUnref {
        panics,
        done: done.clone(),
    };
    let map = Arc::new(EvictingMap::<
        DigestInfo,
        DigestInfo,
        PanicsOnUnref,
        MockInstantWrapped,
    >::new(
        &EvictionPolicy {
            max_count: 1,
            ..Default::default()
        },
        MockInstantWrapped::default(),
    ));
    map.defer_unref();
    map.insert(digest(1), entry(true)).await;
    // Evicts digest 1, whose unref panics on the evictor.
    map.insert(digest(2), entry(false)).await;
    yield_until(|| map.get_snapshot().cleanup_bytes() == 0).await;
    assert_eq!(map.get_snapshot().cleanup_bytes(), 0);

    // Evicts digest 2, which a new evictor cleans up.
    map.insert(digest(3), entry(false)).await;
    yield_until(|| done.load(Ordering::SeqCst) == 1).await;
    assert_eq!(done.load(Ordering::SeqCst), 1);
    map.settled().await;
    assert_eq!(map.get_snapshot().current_bytes(), 1);
    Ok(())
}

async fn yield_until(mut done: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if done() {
            return;
        }
        tokio::task::yield_now().await;
    }
}

#[nativelink_test]
async fn the_evictor_sweeps_to_the_low_watermark_in_batches() -> Result<(), Error> {
    let gated = Gated::new(EvictionPolicy {
        max_bytes: 1000,
        evict_bytes: 600,
        ..Default::default()
    });
    for n in 0..1000 {
        gated.map.insert(digest(n), gated.entry(1)).await;
    }
    // Reaching max_bytes popped one entry, not the 600 down to the low watermark.
    assert_eq!(gated.map.len_for_test(), 999);

    yield_until(|| gated.in_flight.load(Ordering::SeqCst) == 1).await;
    gated.gate.add_permits(1);
    // The evictor's first sweep batch is popped and held at the gate.
    yield_until(|| gated.in_flight.load(Ordering::SeqCst) == 8).await;
    assert_eq!(gated.in_flight.load(Ordering::SeqCst), 8);
    assert_eq!(gated.map.len_for_test(), 999 - 256);

    gated.gate.add_permits(10_000);
    gated.map.settled().await;
    assert_eq!(gated.map.len_for_test(), 399);
    assert_eq!(gated.map.get_snapshot().current_bytes(), 399);
    Ok(())
}

#[nativelink_test]
async fn expired_entries_beyond_a_batch_are_swept_by_the_evictor() -> Result<(), Error> {
    let gated = Gated::new(EvictionPolicy {
        max_seconds: 10,
        ..Default::default()
    });
    gated.gate.add_permits(10_000);
    for n in 0..600 {
        gated.map.insert(digest(n), gated.entry(1)).await;
    }
    MockClock::advance(Duration::from_secs(20));
    gated.map.insert(digest(600), gated.entry(1)).await;
    assert_eq!(gated.map.len_for_test(), 601 - 256);
    gated.map.settled().await;
    assert_eq!(gated.map.len_for_test(), 1);
    Ok(())
}

#[nativelink_test]
async fn evict_to_stops_at_the_target_keeps_leased_entries_and_waits_for_cleanup()
-> Result<(), Error> {
    let gated = Gated::new(EvictionPolicy::default());
    gated.map.lease_key(digest(0));
    for n in 0..10 {
        gated.map.insert(digest(n), gated.entry(1)).await;
    }
    let mut evict = core::pin::pin!(gated.map.evict_to(3));
    assert!(
        futures::poll!(evict.as_mut()).is_pending(),
        "evict_to returns once its victims are cleaned up"
    );
    assert_eq!(gated.map.len_for_test(), 3);
    gated.gate.add_permits(100);
    assert_eq!(evict.await, 7);
    assert_eq!(gated.done.load(Ordering::SeqCst), 7);
    assert_eq!(gated.map.size_for_key(&digest(0)).await, Some(1));
    assert_eq!(gated.map.get_snapshot().current_bytes(), 3);
    Ok(())
}

#[nativelink_test]
async fn a_sharded_map_keeps_one_budget_and_evicts_across_shards() -> Result<(), Error> {
    let map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::with_shards(
        &EvictionPolicy {
            max_bytes: 100,
            ..Default::default()
        },
        MockInstantWrapped::default(),
        4,
    );
    for n in 0..20 {
        map.insert(digest(n), Bytes::from_static(b"0123456789").into())
            .await;
        assert!(map.get_snapshot().current_bytes() < 100);
    }
    // Larger than a quarter of the budget: one budget keeps it, where a
    // budget per shard could not.
    map.insert(digest(100), Bytes::from(vec![0u8; 60]).into())
        .await;
    assert_eq!(map.size_for_key(&digest(100)).await, Some(60));
    assert!(map.get_snapshot().current_bytes() < 100);
    Ok(())
}

#[nativelink_test]
async fn a_sharded_batch_keeps_its_order() -> Result<(), Error> {
    let map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::with_shards(
        &EvictionPolicy::default(),
        MockInstantWrapped::default(),
        4,
    );
    for n in 1..=16u8 {
        map.insert(
            digest(u64::from(n)),
            Bytes::from(vec![0u8; usize::from(n)]).into(),
        )
        .await;
    }
    let keys: Vec<_> = [9, 3, 100, 16, 1, 12].into_iter().map(digest).collect();
    let mut results = vec![None; keys.len()];
    map.sizes_for_keys(keys.iter(), &mut results, false).await;
    assert_eq!(
        results,
        vec![Some(9), Some(3), None, Some(16), Some(1), Some(12)]
    );
    Ok(())
}

#[nativelink_test]
async fn a_sharded_range_is_in_key_order() -> Result<(), Error> {
    let map = EvictingMap::<String, String, BytesWrapper, MockInstantWrapped>::with_shards(
        &EvictionPolicy::default(),
        MockInstantWrapped::default(),
        4,
    );
    for key in ["d", "a", "c", "e", "b"] {
        map.insert(key.to_string(), Bytes::from_static(b"x").into())
            .await;
    }
    let mut seen = Vec::new();
    map.range("b".to_string().."e".to_string(), |key, _| {
        seen.push(key.clone());
        true
    });
    assert_eq!(seen, vec!["b", "c", "d"]);
    Ok(())
}

#[derive(Clone, Debug)]
struct Blob(u64);

impl LenEntry for Blob {
    fn len(&self) -> u64 {
        self.0
    }

    fn is_empty(&self) -> bool {
        self.0 == 0
    }
}

/// Which of `digest(0)` to `digest(below - 1)` the map holds, without
/// touching their recency.
async fn resident<T: LenEntry + Debug + Clone + Send + Sync>(
    map: &EvictingMap<DigestInfo, DigestInfo, T, MockInstantWrapped>,
    below: u64,
) -> Vec<u64> {
    let keys: Vec<_> = (0..below).map(digest).collect();
    let mut sizes = vec![None; keys.len()];
    map.sizes_for_keys(keys.iter(), &mut sizes, true).await;
    (0..below)
        .zip(sizes)
        .filter(|(_, size)| size.is_some())
        .map(|(n, _)| n)
        .collect()
}

#[nativelink_test]
async fn a_map_with_only_a_byte_budget_keeps_one_lru() -> Result<(), Error> {
    // 1 GiB blobs in 16 GiB, all used in the same second: a budget that alone
    // does not split the map, so eviction is exactly least recently used.
    let map = EvictingMap::<DigestInfo, DigestInfo, Blob, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_bytes: 16 << 30,
            ..Default::default()
        },
        MockInstantWrapped::default(),
    );
    for n in 0..40 {
        map.insert(digest(n), Blob(1 << 30)).await;
        assert_eq!(
            resident(&map, 40).await,
            (n.saturating_sub(14)..=n).collect::<Vec<_>>()
        );
    }
    Ok(())
}

#[nativelink_test]
async fn a_sharded_map_evicts_the_older_of_two_shards_entries() -> Result<(), Error> {
    let map = EvictingMap::<DigestInfo, DigestInfo, Blob, MockInstantWrapped>::with_shards(
        &EvictionPolicy {
            max_count: 8,
            ..Default::default()
        },
        MockInstantWrapped::default(),
        2,
    );
    for n in 0..40 {
        map.insert(digest(n), Blob(1)).await;
        MockClock::advance(Duration::from_secs(1));
        // Of two shards the older is the oldest of all, and never the entry
        // just inserted.
        assert_eq!(
            resident(&map, 40).await,
            (n.saturating_sub(7)..=n).collect::<Vec<_>>()
        );
    }
    Ok(())
}

/// Asked to hold at most a target, the map evicts exactly that far, not on
/// to the insert watermark `evict_bytes` sets, skips leased entries, and
/// says how much it evicted. A lowered budget is what the next insert
/// evicts against.
#[nativelink_test]
async fn evict_to_stops_at_the_target_and_keeps_leased_entries() -> Result<(), Error> {
    const DATA: &str = "12345678";
    let evicting_map = EvictingMap::<DigestInfo, DigestInfo, BytesWrapper, MockInstantWrapped>::new(
        &EvictionPolicy {
            max_count: 0,
            max_seconds: 0,
            max_bytes: 100,
            evict_bytes: 50,
        },
        MockInstantWrapped::default(),
    );
    let keys: Vec<DigestInfo> = (0..5u8).map(|i| DigestInfo::new([i; 32], 0)).collect();
    evicting_map.lease_key(keys[0]);
    for key in &keys {
        evicting_map.insert(*key, Bytes::from(DATA).into()).await;
    }
    assert_eq!(evicting_map.evictable_bytes(), 32);

    // 40 held, down to 30: one entry of 8 goes and then a second, not the
    // three a 50-byte watermark below the budget would take.
    assert_eq!(evicting_map.evict_to(30).await, 16);
    assert_eq!(evicting_map.get_snapshot().current_bytes(), 24);
    assert_eq!(
        evicting_map.size_for_key(&keys[1]).await,
        None,
        "oldest first"
    );
    assert!(evicting_map.size_for_key(&keys[3]).await.is_some());

    // Everything but the lease.
    assert_eq!(evicting_map.evict_to(0).await, 16);
    assert_eq!(evicting_map.size_for_key(&keys[0]).await, Some(8));
    assert_eq!(evicting_map.evictable_bytes(), 0);

    evicting_map.release_key(&keys[0]).await;
    evicting_map.set_max_bytes(16);
    for key in &keys[1..4] {
        evicting_map.insert(*key, Bytes::from(DATA).into()).await;
    }
    // 32 bytes without eviction. A 16-byte budget is below the 50-byte
    // watermark; it keeps the configured proportion rather than reading 0,
    // which would be no limit at all.
    assert!(
        evicting_map.get_snapshot().current_bytes() <= 16,
        "inserts evict against the lowered budget: {}",
        evicting_map.get_snapshot().current_bytes()
    );
    Ok(())
}
