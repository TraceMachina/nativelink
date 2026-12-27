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

use core::cmp;
use core::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{self, FuturesOrdered, StreamExt, TryStreamExt};
use futures::try_join;
use nativelink_config::stores::DedupSpec;
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::fastcdc::FastCDC;
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo, blob_presence,
};
use serde::{Deserialize, Serialize};
use tokio_util::codec::FramedRead;
use tokio_util::io::StreamReader;
use tracing::warn;

use crate::cas_utils::is_zero_digest;
use crate::compression_store::WincodeConfig;

// NOTE: If these change update the comments in `stores.rs` to reflect
// the new defaults.
const DEFAULT_MIN_SIZE: u64 = 64 * 1024;
const DEFAULT_NORM_SIZE: u64 = 256 * 1024;
const DEFAULT_MAX_SIZE: u64 = 512 * 1024;
const DEFAULT_MAX_CONCURRENT_FETCH_PER_GET: usize = 10;

#[derive(
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    Debug,
    Default,
    Clone,
    wincode::SchemaRead,
    wincode::SchemaWrite,
)]
pub struct DedupIndex {
    pub entries: Vec<DigestInfo>,
}

#[derive(MetricsComponent)]
pub struct DedupStore {
    #[metric(group = "index_store")]
    index_store: Store,
    #[metric(group = "content_store")]
    content_store: Store,
    fast_cdc_decoder: FastCDC,
    #[metric(help = "Maximum number of concurrent fetches per get")]
    max_concurrent_fetch_per_get: usize,
    wincode_config: WincodeConfig,
}

impl core::fmt::Debug for DedupStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DedupStore")
            .field("index_store", &self.index_store)
            .field("content_store", &self.content_store)
            .field("fast_cdc_decoder", &self.fast_cdc_decoder)
            .field(
                "max_concurrent_fetch_per_get",
                &self.max_concurrent_fetch_per_get,
            )
            .finish_non_exhaustive()
    }
}

impl DedupStore {
    pub fn new(
        spec: &DedupSpec,
        index_store: Store,
        content_store: Store,
    ) -> Result<Arc<Self>, Error> {
        let min_size = if spec.min_size == 0 {
            DEFAULT_MIN_SIZE
        } else {
            u64::from(spec.min_size)
        };
        let normal_size = if spec.normal_size == 0 {
            DEFAULT_NORM_SIZE
        } else {
            u64::from(spec.normal_size)
        };
        let max_size = if spec.max_size == 0 {
            DEFAULT_MAX_SIZE
        } else {
            u64::from(spec.max_size)
        };
        let max_concurrent_fetch_per_get = if spec.max_concurrent_fetch_per_get == 0 {
            DEFAULT_MAX_CONCURRENT_FETCH_PER_GET
        } else {
            spec.max_concurrent_fetch_per_get as usize
        };
        Ok(Arc::new(Self {
            index_store,
            content_store,
            fast_cdc_decoder: FastCDC::new(
                usize::try_from(min_size).err_tip(|| "Could not convert min_size to usize")?,
                usize::try_from(normal_size)
                    .err_tip(|| "Could not convert normal_size to usize")?,
                usize::try_from(max_size).err_tip(|| "Could not convert max_size to usize")?,
            ),
            max_concurrent_fetch_per_get,
            wincode_config: WincodeConfig::new(),
        }))
    }

    async fn has(self: Pin<&Self>, key: StoreKey<'_>) -> Result<Option<u64>, Error> {
        // First we need to load the index that contains where the individual parts actually
        // can be fetched from.
        let index_entries = {
            let maybe_data = self
                .index_store
                .get_part_unchunked(key.borrow(), 0, None)
                .await
                .err_tip(|| "Failed to read index store in dedup store");
            let data = match maybe_data {
                Err(e) => {
                    if e.code == Code::NotFound {
                        return Ok(None);
                    }
                    return Err(e);
                }
                Ok(data) => data,
            };

            match wincode::config::deserialize::<DedupIndex, WincodeConfig>(
                &data,
                self.wincode_config,
            ) {
                Ok(dedup_index) => dedup_index,
                Err(err) => {
                    warn!(?key, ?err, "Failed to deserialize index in dedup store",);
                    // We return the equivalent of NotFound here so the client is happy.
                    return Ok(None);
                }
            }
        };

        let digests: Vec<_> = index_entries
            .entries
            .into_iter()
            .map(StoreKey::Digest)
            .collect();
        let mut sum = 0;
        for size in self.content_store.has_many(&digests).await? {
            let Some(size) = size else {
                // A part is missing so return None meaning not-found.
                // This will abort all in-flight queries related to this request.
                return Ok(None);
            };
            sum += size;
        }
        Ok(Some(sum))
    }
}

#[async_trait]
impl StoreDriver for DedupStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        try_join!(
            self.index_store.clone().into_inner().post_init(),
            self.content_store.clone().into_inner().post_init(),
        )?;
        Ok(())
    }

    async fn shutdown(self: Pin<&Self>) -> Result<(), Error> {
        try_join!(
            self.index_store.as_store_driver_pin().shutdown(),
            self.content_store.as_store_driver_pin().shutdown(),
        )?;
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        digests: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        digests
            .iter()
            .zip(results.iter_mut())
            .map(|(key, result)| async move {
                if is_zero_digest(key.borrow()) {
                    *result = Some(0);
                    return Ok(());
                }

                match self.has(key.borrow()).await {
                    Ok(maybe_size) => {
                        *result = maybe_size;
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            })
            .collect::<FuturesOrdered<_>>()
            .try_collect()
            .await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        if is_zero_digest(key.borrow()) {
            let size = reader.drain().await?;
            UploadSizeInfo::ExactSize(0).validate_size(size)?;
            size_info.validate_size(size)?;
            return Ok(0);
        }
        let mut bytes_reader = StreamReader::new(reader);
        let frame_reader = FramedRead::new(&mut bytes_reader, self.fast_cdc_decoder.clone());
        let index_entries: Vec<_> = frame_reader
            .map(|r| r.err_tip(|| "Failed to decode frame from fast_cdc"))
            .map_ok(|frame| async move {
                let hash = blake3::hash(&frame[..]).into();
                let index_entry = DigestInfo::new(hash, frame.len() as u64);
                let held = self
                    .content_store
                    .has(index_entry)
                    .await
                    .err_tip(|| "Failed to call .has() in DedupStore::update()")?;
                // A chunk of another length is not the chunk, so it is
                // uploaded over.
                if blob_presence(&index_entry, held).is_some() {
                    return Result::<_, Error>::Ok(index_entry);
                }
                self.content_store
                    .update_oneshot(index_entry, frame)
                    .await
                    .err_tip(|| "Failed to update content store in dedup_store")?;
                Ok(index_entry)
            })
            .try_buffered(self.max_concurrent_fetch_per_get)
            .try_collect()
            .await?;

        let total_size = index_entries.iter().map(DigestInfo::size_bytes).sum();
        size_info.validate_size(total_size)?;

        let serialized_index = wincode::config::serialize(
            &DedupIndex {
                entries: index_entries,
            },
            self.wincode_config,
        )
        .map_err(|e| {
            make_err!(
                Code::Internal,
                "Failed to serialize index in dedup_store : {:?}",
                e
            )
        })?;

        self.index_store
            .update_oneshot(key, serialized_index.into())
            .await
            .err_tip(|| "Failed to insert our index entry to index_store in dedup_store")?;

        Ok(total_size)
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        if is_zero_digest(key.borrow()) {
            writer
                .send_eof()
                .err_tip(|| "Failed to send zero EOF in dedup store get_part")?;
            return Ok(());
        }
        // Special case for if a client tries to read zero bytes.
        if length == Some(0) {
            writer
                .send_eof()
                .err_tip(|| "Failed to write EOF out from get_part dedup")?;
            return Ok(());
        }
        // First we need to download the index that contains where the individual parts actually
        // can be fetched from.
        let index_entries = {
            let data = self
                .index_store
                .get_part_unchunked(key, 0, None)
                .await
                .err_tip(|| "Failed to read index store in dedup store")?;
            wincode::config::deserialize::<DedupIndex, WincodeConfig>(&data, self.wincode_config)
                .map_err(|e| {
                    make_err!(
                        Code::Internal,
                        "Failed to deserialize index in dedup_store::get_part : {:?}",
                        e
                    )
                })?
        };

        let mut start_byte_in_stream: u64 = 0;
        let entries = {
            if offset == 0 && length.is_none() {
                index_entries.entries
            } else {
                let mut current_entries_sum = 0;
                let mut entries = Vec::with_capacity(index_entries.entries.len());
                for entry in index_entries.entries {
                    let first_byte = current_entries_sum;
                    let entry_size = entry.size_bytes();
                    current_entries_sum += entry_size;
                    // Filter any items who's end byte is before the first requested byte.
                    if current_entries_sum <= offset {
                        start_byte_in_stream = current_entries_sum;
                        continue;
                    }
                    // If we are not going to read any bytes past the length we are done.
                    if let Some(length) = length
                        && first_byte >= offset + length
                    {
                        break;
                    }
                    entries.push(entry);
                }
                entries
            }
        };

        // Second we we create a stream of futures for each chunk, but buffer/limit them so only
        // `max_concurrent_fetch_per_get` will be executed at a time.
        // The results will be streamed out in the same order they are in the entries table.
        // The results will execute in a "window-like" fashion, meaning that if we limit to
        // 5 requests at a time, and request 3 is stalled, request 1 & 2 can be output and
        // request 4 & 5 can be executing (or finished) while waiting for 3 to finish.
        // Note: We will buffer our data here up to:
        // `spec.max_size * spec.max_concurrent_fetch_per_get` per `get_part()` request.
        let mut entries_stream = stream::iter(entries)
            .map(move |index_entry| async move {
                let data = self
                    .content_store
                    .get_part_unchunked(index_entry, 0, None)
                    .await
                    .err_tip(|| "Failed to get_part in content_store in dedup_store")?;

                // Content chunks are content-addressed and whole: a chunk must
                // contain exactly the number of bytes its index entry declares.
                // If the content store returns a chunk of any other size (a
                // torn or partial read, or an index/content size disagreement)
                // the streaming loop below would either panic on the
                // `bytes_to_skip` assert or silently under-deliver and send EOF
                // as success. Reject the mismatch here so it surfaces as an
                // error instead.
                let declared = index_entry.size_bytes();
                let actual = data.len() as u64;
                if actual != declared {
                    // Every blob that references this chunk is unreadable while
                    // it stays, and nothing else would notice: `has()` sums the
                    // sizes the content store reports, and `update()` skips any
                    // chunk the content store already has, so a re-upload would
                    // keep the bad copy. Drop it, as `VerifyStore` drops a copy
                    // that fails verification, so `has()` reports those blobs
                    // missing and the next upload writes the chunk again. This
                    // is best effort: a content store that does not support
                    // `remove` keeps the chunk.
                    match self
                        .content_store
                        .as_store_driver_pin()
                        .remove(index_entry.into())
                        .await
                    {
                        Ok(removed) => warn!(
                            %index_entry,
                            actual,
                            declared,
                            removed,
                            "Dropped a dedup content chunk whose size does not match its digest"
                        ),
                        Err(err) => warn!(
                            %index_entry,
                            ?err,
                            "Could not drop a dedup content chunk whose size does not match its digest"
                        ),
                    }
                    // NotFound rather than the DataLoss `VerifyStore` returns: a
                    // `FastSlowStore` above falls back to its slow tier only on
                    // NotFound, and the slow tier may hold a good copy.
                    return Err(make_err!(
                        Code::NotFound,
                        "DedupStore content chunk {} is {actual} bytes but its index entry declares {declared}; refusing to serve a torn read as success",
                        index_entry,
                    ));
                }

                Result::<_, Error>::Ok(data)
            })
            .buffered(self.max_concurrent_fetch_per_get);

        // Stream out the buffered data one at a time and write the data to our writer stream.
        // In the event any of these error, we will abort early and abandon all the rest of the
        // streamed data.
        // Note: Need to take special care to ensure we send the proper slice of data requested.
        let mut bytes_to_skip = usize::try_from(offset - start_byte_in_stream)
            .err_tip(|| "Could not convert (offset - start_byte_in_stream) to usize")?;
        let mut bytes_to_send = usize::try_from(length.unwrap_or(u64::MAX - offset))
            .err_tip(|| "Could not convert length to usize")?;
        while let Some(result) = entries_stream.next().await {
            let mut data = result.err_tip(|| "Inner store iterator closed early in DedupStore")?;
            assert!(
                bytes_to_skip <= data.len(),
                "Formula above must be wrong, {} > {}",
                bytes_to_skip,
                data.len()
            );
            let end_pos = cmp::min(data.len(), bytes_to_send + bytes_to_skip);
            if bytes_to_skip != 0 || data.len() > bytes_to_send {
                data = data.slice(bytes_to_skip..end_pos);
            }
            writer
                .send(data)
                .await
                .err_tip(|| "Failed to write data to get_part dedup")?;
            bytes_to_send -= end_pos - bytes_to_skip;
            bytes_to_skip = 0;
        }

        // Finish our stream by writing our EOF and shutdown the stream.
        writer
            .send_eof()
            .err_tip(|| "Failed to write EOF out from get_part dedup")?;
        Ok(())
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any<'a>(&'a self) -> &'a (dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(self: Arc<Self>, callback: RemoveCallback) -> Result<(), Error> {
        self.index_store
            .register_remove_callback(callback.clone())?;
        self.content_store.register_remove_callback(callback)?;
        Ok(())
    }
}

default_health_status_indicator!(DedupStore);
