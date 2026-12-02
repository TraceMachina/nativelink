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
use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_util::buf_channel::{
    DropCloserReadHalf, DropCloserWriteHalf, make_buf_channel_pair,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::default_health_status_indicator;
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::health_utils::HealthStatusIndicator;
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo, blob_presence,
};
use tonic::async_trait;

#[derive(Debug, MetricsComponent)]
struct FakeStore {}

#[async_trait]
#[allow(clippy::todo)]
impl StoreDriver for FakeStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _keys: &[StoreKey<'_>],
        _results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        todo!();
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        todo!();
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        todo!();
    }

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Ok(false)
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        todo!();
    }
}

default_health_status_indicator!(FakeStore);

#[nativelink_test]
async fn fast_has_with_results() -> Result<(), Error> {
    let store = Store::new(Arc::new(FakeStore {}));
    let mut results: [Option<u64>; 0] = [];
    store.has_with_results(&[], &mut results).await?;

    Ok(())
}

#[nativelink_test]
async fn fast_has_many() -> Result<(), Error> {
    let store = Store::new(Arc::new(FakeStore {}));
    let res = store.has_many(&[]).await?;
    assert_eq!(res, []);

    Ok(())
}

const HASH: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";

/// What one read of a [`ScriptedStore`] does.
#[derive(Debug, Clone)]
enum Read {
    /// Delivers the asked range of these bytes, then EOF.
    Body(&'static [u8]),
    /// Delivers these bytes whatever range was asked, then EOF.
    Whole(&'static [u8]),
    /// Delivers these bytes, then fails with this code and no EOF.
    Fails(&'static [u8], Code),
    /// Never delivers anything, as a wedged backend.
    Stalls,
}

/// A backend that serves scripted reads in order (the last one repeats) and
/// counts the removals it is asked for.
#[derive(Debug, MetricsComponent)]
struct ScriptedStore {
    reads: parking_lot::Mutex<VecDeque<Read>>,
    chunk: usize,
    reads_served: AtomicUsize,
    remove_cached_calls: AtomicUsize,
    remove_calls: AtomicUsize,
}

impl ScriptedStore {
    fn new(reads: impl IntoIterator<Item = Read>) -> Arc<Self> {
        Arc::new(Self {
            reads: parking_lot::Mutex::new(reads.into_iter().collect()),
            chunk: 3,
            reads_served: AtomicUsize::new(0),
            remove_cached_calls: AtomicUsize::new(0),
            remove_calls: AtomicUsize::new(0),
        })
    }

    fn removals(&self) -> (usize, usize) {
        (
            self.remove_cached_calls.load(Ordering::Relaxed),
            self.remove_calls.load(Ordering::Relaxed),
        )
    }
}

#[async_trait]
impl StoreDriver for ScriptedStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn remove(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        self.remove_calls.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        self.remove_cached_calls.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _keys: &[StoreKey<'_>],
        _results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        reader.drain().await
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        self.reads_served.fetch_add(1, Ordering::Relaxed);
        let read = {
            let mut reads = self.reads.lock();
            if reads.len() > 1 {
                reads.pop_front()
            } else {
                reads.front().cloned()
            }
        }
        .expect("a scripted read");
        let (body, failure) = match read {
            Read::Body(body) => {
                let start = usize::try_from(offset).unwrap().min(body.len());
                let end = length.map_or(body.len(), |length| {
                    start
                        .saturating_add(usize::try_from(length).unwrap())
                        .min(body.len())
                });
                (&body[start..end], None)
            }
            Read::Whole(body) => (body, None),
            Read::Fails(body, code) => (body, Some(code)),
            Read::Stalls => return core::future::pending().await,
        };
        for chunk in body.chunks(self.chunk) {
            writer.send(Bytes::from_static(chunk)).await?;
        }
        if let Some(code) = failure {
            return Err(make_err!(code, "scripted failure"));
        }
        writer.send_eof()
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(ScriptedStore);

/// A wrapper that hands its writer to the store below, as most wrappers do.
#[derive(Debug, MetricsComponent)]
struct PassThroughStore {
    inner: Store,
    remove_cached_calls: AtomicUsize,
}

impl PassThroughStore {
    fn new(inner: Store) -> Arc<Self> {
        Arc::new(Self {
            inner,
            remove_cached_calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl StoreDriver for PassThroughStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        self.inner.as_store_driver_pin().remove(key).await
    }

    async fn remove_cached(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        self.remove_cached_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.as_store_driver_pin().remove_cached(key).await
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.inner.has_with_results(keys, results).await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.inner.update(key, reader, size_info).await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        self.inner.get_part(key, writer, offset, length).await
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(PassThroughStore);

fn digest(size: u64) -> DigestInfo {
    DigestInfo::try_new(HASH, size).unwrap()
}

const WHOLE: &[u8] = b"0123456789";

/// The digest of [`WHOLE`], for reads that are hashed as well as counted.
fn whole_digest() -> DigestInfo {
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(WHOLE);
    hasher.finalize_digest()
}

/// Reads through `store` the way a streaming consumer does and returns the
/// store's result, the bytes the consumer received, and whether its stream
/// ended with a clean EOF.
async fn stream_read(
    store: &Store,
    key: StoreKey<'_>,
    offset: u64,
    length: Option<u64>,
) -> (Result<(), Error>, Vec<u8>, bool) {
    let (mut tx, mut rx) = make_buf_channel_pair();
    let read_fut = async move { store.get_part(key, &mut tx, offset, length).await };
    let consume_fut = async move {
        let mut received = Vec::new();
        loop {
            match rx.recv().await {
                Ok(chunk) if chunk.is_empty() => return (received, true),
                Ok(chunk) => received.extend_from_slice(&chunk),
                Err(_) => return (received, false),
            }
        }
    };
    let (result, (received, clean_eof)) = tokio::join!(read_fut, consume_fut);
    (result, received, clean_eof)
}

#[nativelink_test]
async fn a_short_read_is_data_loss_and_never_a_clean_eof() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"short!")]);
    let store = Store::new(backend.clone());

    let (result, received, clean_eof) = stream_read(&store, digest(10).into(), 0, None).await;

    let err = result.expect_err("six of ten bytes is not the blob");
    assert_eq!(err.code, Code::DataLoss, "{err:?}");
    assert!(err.message_string().contains("4 bytes short"), "{err:?}");
    assert_eq!(received, b"short!");
    assert!(
        !clean_eof,
        "a consumer must not take six bytes for the blob"
    );
    Ok(())
}

#[nativelink_test]
async fn a_long_read_is_data_loss_and_the_excess_is_not_delivered() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"0123456789")]);
    let store = Store::new(backend.clone());

    let (result, received, clean_eof) = stream_read(&store, digest(4).into(), 0, None).await;

    assert_eq!(result.expect_err("ten bytes for four").code, Code::DataLoss);
    assert!(received.len() <= 4, "delivered {} bytes", received.len());
    assert!(!clean_eof);
    Ok(())
}

#[nativelink_test]
async fn ranged_reads_are_held_to_their_range() -> Result<(), Error> {
    let store = Store::new(ScriptedStore::new([Read::Body(b"0123456789")]));
    let key = digest(10);

    assert_eq!(store.get_part_unchunked(key, 2, Some(4)).await?, "2345");
    assert_eq!(store.get_part_unchunked(key, 8, Some(100)).await?, "89");
    assert_eq!(
        store.get_part_unchunked(key, 0, Some(10)).await?,
        "0123456789"
    );
    assert_eq!(store.get_part_unchunked(key, 10, None).await?, "");
    assert_eq!(store.get_part_unchunked(key, 25, Some(5)).await?, "");
    assert_eq!(store.get_part_unchunked(key, 3, Some(0)).await?, "");

    // A backend that ignores the range delivers too much for it.
    let store = Store::new(ScriptedStore::new([Read::Whole(b"0123456789")]));
    let (result, received, clean_eof) = stream_read(&store, key.into(), 2, Some(4)).await;
    assert_eq!(
        result.expect_err("ten bytes for a range of four").code,
        Code::DataLoss
    );
    assert!(received.len() <= 4);
    assert!(!clean_eof);
    Ok(())
}

#[nativelink_test]
async fn an_empty_blob_reads_as_empty() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"")]);
    let store = Store::new(backend.clone());
    assert_eq!(store.get_part_unchunked(digest(0), 0, None).await?, "");
    assert_eq!(backend.removals(), (0, 0));

    // Bytes under the empty digest are as wrong as any other excess.
    let store = Store::new(ScriptedStore::new([Read::Body(b"x")]));
    let err = store.get_part_unchunked(digest(0), 0, None).await;
    assert_eq!(err.expect_err("one byte for none").code, Code::DataLoss);
    Ok(())
}

#[nativelink_test]
async fn string_keys_are_not_checked() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"any length at all")]);
    // The wrapper stands for one that re-keys a string as a digest.
    let store = Store::new(PassThroughStore::new(Store::new(backend.clone())));
    assert_eq!(
        store.get_part_unchunked("a-string-key", 0, None).await?,
        "any length at all"
    );
    assert_eq!(backend.removals(), (0, 0));
    Ok(())
}

#[nativelink_test]
async fn an_unverified_read_is_not_checked_at_any_depth() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"an action result, say")]);
    let store = Store::new(PassThroughStore::new(Store::new(backend.clone())));

    // Three hops, each of which would check a digest key on its own.
    assert_eq!(
        store
            .get_part_unchunked_unverified(digest(3), 0, None)
            .await?,
        "an action result, say"
    );
    assert_eq!(backend.removals(), (0, 0));

    // The same read without the mark is held to the digest.
    let err = store.get_part_unchunked(digest(3), 0, None).await;
    assert_eq!(err.expect_err("21 bytes for three").code, Code::DataLoss);
    Ok(())
}

#[nativelink_test]
async fn every_provided_read_method_is_checked() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"short!")]);
    let store = Store::new(backend.clone());
    let key = digest(10);

    let (tx, mut rx) = make_buf_channel_pair();
    let (result, drained) = tokio::join!(store.get(key, tx), rx.drain());
    assert_eq!(result.expect_err("get").code, Code::DataLoss);
    assert!(drained.is_err(), "no clean EOF");

    let err = store.get_part_unchunked(key, 0, None).await;
    assert_eq!(err.expect_err("get_part_unchunked").code, Code::DataLoss);

    // The driver's own provided methods, which some callers use directly.
    let driver = store.as_store_driver_pin();
    let err = driver.get_part_unchunked(key.into(), 0, None).await;
    assert_eq!(
        err.expect_err("driver get_part_unchunked").code,
        Code::DataLoss
    );
    let (tx, mut rx) = make_buf_channel_pair();
    let (result, _drained) = tokio::join!(driver.get(key.into(), tx), rx.drain());
    assert_eq!(result.expect_err("driver get").code, Code::DataLoss);
    Ok(())
}

#[nativelink_test]
async fn another_error_is_not_a_short_read() -> Result<(), Error> {
    for code in [Code::NotFound, Code::Unavailable] {
        let backend = ScriptedStore::new([Read::Fails(b"abc", code)]);
        let store = Store::new(backend.clone());
        let (result, received, clean_eof) = stream_read(&store, digest(10).into(), 0, None).await;
        assert_eq!(result.expect_err("the scripted failure").code, code);
        assert_eq!(received, b"abc");
        assert!(!clean_eof);
        assert_eq!(
            backend.removals(),
            (0, 0),
            "nothing to repair after {code:?}"
        );
    }
    Ok(())
}

#[nativelink_test]
async fn a_good_remaining_copy_is_kept() -> Result<(), Error> {
    // The cached copy is short; with it dropped the store reads back whole.
    let backend = ScriptedStore::new([Read::Body(b"short!"), Read::Body(WHOLE)]);
    let store = Store::new(backend.clone());

    let err = store.get_part_unchunked(whole_digest(), 0, None).await;
    assert_eq!(err.expect_err("the short copy").code, Code::DataLoss);
    assert_eq!(
        backend.removals(),
        (1, 0),
        "cache copies dropped once; the good copy kept"
    );
    assert_eq!(backend.reads_served.load(Ordering::Relaxed), 2);
    assert_eq!(
        store.get_part_unchunked(whole_digest(), 0, None).await?,
        "0123456789"
    );
    Ok(())
}

#[nativelink_test]
async fn a_bad_remaining_copy_is_removed() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"short!")]);
    let store = Store::new(backend.clone());

    let err = store.get_part_unchunked(digest(10), 0, None).await;
    assert_eq!(err.expect_err("the short copy").code, Code::DataLoss);
    assert_eq!(
        backend.removals(),
        (1, 1),
        "short again without the cache copy: the remaining copy goes too"
    );
    Ok(())
}

#[nativelink_test]
async fn a_failed_reread_removes_nothing() -> Result<(), Error> {
    // The store is gone when the repair reads it back: unchecked, not bad.
    let backend = ScriptedStore::new([Read::Body(b"short!"), Read::Fails(b"", Code::Unavailable)]);
    let store = Store::new(backend.clone());

    let err = store.get_part_unchunked(digest(10), 0, None).await;
    assert_eq!(err.expect_err("the short copy").code, Code::DataLoss);
    assert_eq!(backend.removals(), (1, 0));
    Ok(())
}

#[nativelink_test]
async fn a_failed_ranged_read_drops_the_cached_copy_without_a_whole_read() -> Result<(), Error> {
    // Two of the four bytes asked for.
    let backend = ScriptedStore::new([Read::Body(b"0123")]);
    let store = Store::new(backend.clone());

    let err = store.get_part_unchunked(digest(10), 2, Some(4)).await;
    assert_eq!(err.expect_err("the short range").code, Code::DataLoss);
    assert_eq!(backend.removals(), (1, 0));
    assert_eq!(backend.reads_served.load(Ordering::Relaxed), 1);
    Ok(())
}

#[nativelink_test(start_paused = true)]
async fn a_repair_whose_second_read_stalls_gives_up_and_removes_nothing() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"short!"), Read::Stalls]);
    let store = Store::new(backend.clone());

    let err = tokio::time::timeout(
        core::time::Duration::from_mins(1),
        store.get_part_unchunked(digest(10), 0, None),
    )
    .await
    .expect("the repair held the failed read");
    assert_eq!(err.expect_err("the short copy").code, Code::DataLoss);
    assert_eq!(backend.removals(), (1, 0));
    Ok(())
}

#[nativelink_test]
async fn nested_hops_repair_once() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"short!"), Read::Body(WHOLE)]);
    let middle = PassThroughStore::new(Store::new(backend.clone()));
    let top = PassThroughStore::new(Store::new(middle.clone()));
    let store = Store::new(top.clone());

    let err = store.get_part_unchunked(whole_digest(), 0, None).await;
    assert_eq!(err.expect_err("the short copy").code, Code::DataLoss);

    // Three hops saw the same writer; only the one that set the check
    // repairs, and its request travels down through every wrapper once.
    assert_eq!(top.remove_cached_calls.load(Ordering::Relaxed), 1);
    assert_eq!(middle.remove_cached_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.removals(), (1, 0));
    Ok(())
}

#[nativelink_test]
async fn a_read_asked_to_be_hashed_fails_on_wrong_bytes_of_the_right_length() -> Result<(), Error> {
    let backend = ScriptedStore::new([Read::Body(b"0123456780")]);
    let store = Store::new(backend.clone());

    // Not asked: the length holds, so the read passes.
    let (result, received, clean_eof) = stream_read(&store, whole_digest().into(), 0, None).await;
    assert_eq!(result, Ok(()));
    assert_eq!(received, b"0123456780");
    assert!(clean_eof);

    // Asked, as a cache fill asks.
    let (mut tx, mut rx) = make_buf_channel_pair();
    tx.request_hash_check();
    let (result, drained) = tokio::join!(
        async { store.get_part(whole_digest(), &mut tx, 0, None).await },
        rx.drain()
    );
    let err = result.expect_err("the last byte differs");
    assert_eq!(err.code, Code::DataLoss, "{err:?}");
    assert!(
        err.message_string().contains("does not hash to it"),
        "{err:?}"
    );
    assert!(drained.is_err(), "no clean EOF");
    assert_eq!(
        backend.removals(),
        (1, 1),
        "hashed again without the cache copy and still wrong: the remaining copy goes too"
    );

    // A range has no digest of its own, so only its length is held.
    let (mut tx, mut rx) = make_buf_channel_pair();
    tx.request_hash_check();
    let (result, drained) = tokio::join!(
        async { store.get_part(whole_digest(), &mut tx, 2, Some(4)).await },
        rx.drain()
    );
    assert_eq!(result, Ok(()));
    assert_eq!(drained, Ok(4));
    Ok(())
}

#[nativelink_test]
async fn a_hashed_read_hashes_under_its_request_digest_function() -> Result<(), Error> {
    use opentelemetry::Context;
    use opentelemetry::context::FutureExt;

    // `whole_digest()` is the SHA-256 digest of these bytes.
    let store = Store::new(ScriptedStore::new([Read::Body(WHOLE)]));
    for (function, passes) in [
        (None, true),
        (Some(DigestHasherFunc::Sha256), true),
        (Some(DigestHasherFunc::Blake3), false),
    ] {
        let context = function.map_or_else(Context::current, Context::current_with_value);
        let (mut tx, mut rx) = make_buf_channel_pair();
        tx.request_hash_check();
        let read = async { store.get_part(whole_digest(), &mut tx, 0, None).await };
        let (result, _drained) = tokio::join!(read.with_context(context), rx.drain());
        assert_eq!(result.is_ok(), passes, "{function:?}: {result:?}");
    }
    Ok(())
}

#[nativelink_test]
async fn one_read_in_sixteen_is_hashed() -> Result<(), Error> {
    // The right length and the wrong bytes: only a hash can tell.
    let backend = ScriptedStore::new([Read::Body(b"0123456780")]);
    let key = whole_digest();

    let sampling = Store::new(backend.clone()).with_read_sampling();
    // A clone counts on the same handle.
    let clone = sampling.clone();
    let mut failed_reads = Vec::new();
    for read in 0..64 {
        // A range has no digest of its own and takes no turn.
        assert_eq!(sampling.get_part_unchunked(key, 2, Some(4)).await?, "2345");
        let store = if read % 2 == 0 { &sampling } else { &clone };
        match store.get_part_unchunked(key, 0, None).await {
            Ok(bytes) => assert_eq!(bytes, "0123456780"),
            Err(err) => {
                assert_eq!(err.code, Code::DataLoss, "{err:?}");
                assert!(
                    err.message_string().contains("does not hash to it"),
                    "{err:?}"
                );
                failed_reads.push(read);
            }
        }
    }
    assert_eq!(failed_reads, [15, 31, 47, 63]);

    // A handle that was not asked to sample never hashes.
    let plain = Store::new(backend);
    for _ in 0..64 {
        assert_eq!(plain.get_part_unchunked(key, 0, None).await?, "0123456780");
    }
    Ok(())
}

/// A leaf that serves one blob in chunks, the way a filesystem or object
/// store read loop does.
#[derive(Debug, MetricsComponent)]
struct ChunkedLeaf {
    data: Bytes,
    chunk: usize,
}

#[async_trait]
impl StoreDriver for ChunkedLeaf {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Ok(false)
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _keys: &[StoreKey<'_>],
        _results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        _size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        reader.drain().await
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        let mut sent = 0;
        while sent < self.data.len() {
            let end = (sent + self.chunk).min(self.data.len());
            writer.send(self.data.slice(sent..end)).await?;
            sent = end;
        }
        writer.send_eof()
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, _callback: RemoveCallback) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(ChunkedLeaf);

/// What the read check costs on the path every read takes, against the bare
/// driver and against forwarding through a second channel (how a wrapper
/// would have to do it). Prints nanoseconds per read; asserts nothing, since
/// a timing is not a pass or fail. Run it in a release build:
/// `cargo test --release -p nativelink-util --test store_trait_test -- --ignored --nocapture read_check_cost`
#[nativelink_test]
#[ignore = "a measurement, not a check"]
#[expect(clippy::print_stdout, reason = "the timings are the output")]
async fn read_check_cost() -> Result<(), Error> {
    #[derive(Clone, Copy)]
    enum How {
        Driver,
        Length,
        /// No digest function in the task's context: both are computed.
        LengthAndHash,
        /// The request's digest function in the task's context.
        LengthAndHashUnder(DigestHasherFunc),
        SecondChannel,
    }

    impl How {
        const fn label(self) -> &'static str {
            match self {
                Self::Driver => "bare driver",
                Self::Length => "length",
                Self::LengthAndHash => "length and hash, function unknown",
                Self::LengthAndHashUnder(DigestHasherFunc::Sha256) => {
                    "length and hash, request says sha256"
                }
                Self::LengthAndHashUnder(DigestHasherFunc::Blake3) => {
                    "length and hash, request says blake3"
                }
                Self::SecondChannel => "second channel",
            }
        }
    }

    async fn one_read(leaf: &Arc<ChunkedLeaf>, store: &Store, key: DigestInfo, how: How) {
        let (mut tx, mut rx) = make_buf_channel_pair();
        let read_fut = async move {
            match how {
                How::Driver => {
                    Pin::new(leaf.as_ref())
                        .get_part(key.into(), &mut tx, 0, None)
                        .await
                }
                How::Length => store.get_part(key, &mut tx, 0, None).await,
                How::LengthAndHash => {
                    tx.request_hash_check();
                    store.get_part(key, &mut tx, 0, None).await
                }
                How::LengthAndHashUnder(function) => {
                    use opentelemetry::context::FutureExt;
                    tx.request_hash_check();
                    store
                        .get_part(key, &mut tx, 0, None)
                        .with_context(opentelemetry::Context::current_with_value(function))
                        .await
                }
                How::SecondChannel => {
                    let (mut inner_tx, mut inner_rx) = make_buf_channel_pair();
                    let inner_fut = async move {
                        Pin::new(leaf.as_ref())
                            .get_part(key.into(), &mut inner_tx, 0, None)
                            .await
                    };
                    let forward_fut = async {
                        let mut count = 0;
                        loop {
                            let chunk = inner_rx.recv().await?;
                            if chunk.is_empty() {
                                assert_eq!(count, key.size_bytes());
                                return tx.send_eof();
                            }
                            count += chunk.len() as u64;
                            tx.send(chunk).await?;
                        }
                    };
                    let (inner, forwarded) = tokio::join!(inner_fut, forward_fut);
                    inner.and(forwarded)
                }
            }
        };
        let (read, drained) = tokio::join!(read_fut, rx.drain());
        read.unwrap();
        assert_eq!(drained.unwrap(), key.size_bytes());
    }

    println!("size, reads, how, ns per read, ns per byte");
    for (size, reads) in [
        (4 * 1024, 20_000),
        (1024 * 1024, 2_000),
        (64 * 1024 * 1024, 20),
    ] {
        let data = Bytes::from(
            (0..size)
                .map(|i: usize| i.wrapping_mul(31).to_le_bytes()[1])
                .collect::<Vec<u8>>(),
        );
        let [sha256_key, blake3_key] =
            [DigestHasherFunc::Sha256, DigestHasherFunc::Blake3].map(|function| {
                let mut hasher = function.hasher();
                hasher.update(&data);
                hasher.finalize_digest()
            });
        let leaf = Arc::new(ChunkedLeaf {
            data,
            chunk: 64 * 1024,
        });
        let store = Store::new(leaf.clone());
        for how in [
            How::Driver,
            How::Length,
            How::LengthAndHash,
            How::LengthAndHashUnder(DigestHasherFunc::Sha256),
            How::LengthAndHashUnder(DigestHasherFunc::Blake3),
            How::SecondChannel,
        ] {
            let key = match how {
                How::LengthAndHashUnder(DigestHasherFunc::Blake3) => blake3_key,
                _ => sha256_key,
            };
            let mut runs = Vec::new();
            for _ in 0..5 {
                let start = std::time::Instant::now();
                for _ in 0..reads {
                    one_read(&leaf, &store, key, how).await;
                }
                runs.push(start.elapsed().as_nanos() / reads);
            }
            runs.sort_unstable();
            let per_read = runs[runs.len() / 2];
            println!(
                "{size}, {reads}, {}, {per_read}, {:.3}",
                how.label(),
                per_read as f64 / size as f64
            );
        }
    }

    // What each digest function costs on its own, for the share of the hash.
    let data = vec![0x5a_u8; 64 * 1024 * 1024];
    for function in [DigestHasherFunc::Sha256, DigestHasherFunc::Blake3] {
        let mut runs = Vec::new();
        for _ in 0..5 {
            let start = std::time::Instant::now();
            let mut hasher = function.hasher();
            for chunk in data.chunks(64 * 1024) {
                hasher.update(chunk);
            }
            core::hint::black_box(hasher.finalize_digest());
            runs.push(start.elapsed().as_nanos());
        }
        runs.sort_unstable();
        println!(
            "{function} alone, ns per byte, {:.3}",
            runs[runs.len() / 2] as f64 / data.len() as f64
        );
    }
    Ok(())
}

/// A `has` answer names the blob only when it is the digest's size: an
/// empty copy left by a failed upload, a truncated one and an over-long one
/// are all missing, so a client uploads the blob over them.
#[test]
fn blob_presence_counts_a_copy_of_another_length_missing() {
    let blob = digest(42);
    assert_eq!(blob_presence(&blob, Some(42)), Some(42));
    assert_eq!(blob_presence(&blob, None), None);
    assert_eq!(blob_presence(&blob, Some(0)), None);
    assert_eq!(blob_presence(&blob, Some(41)), None);
    assert_eq!(blob_presence(&blob, Some(43)), None);
    assert_eq!(blob_presence(&digest(0), Some(0)), Some(0));
    assert_eq!(blob_presence(&blob, Some(u64::MAX)), None);
}
