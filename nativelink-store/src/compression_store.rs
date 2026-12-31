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
use core::ops::Bound;
use core::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use byteorder::{ByteOrder, LittleEndian};
use bytes::{Buf, BufMut, BytesMut};
use futures::future::FutureExt;
use futures::stream::{self, StreamExt};
use lz4_flex::block::{compress_into, decompress_into, get_maximum_output_size};
use nativelink_config::stores::CompressionSpec;
use nativelink_error::{Code, Error, ResultExt, error_if, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_util::buf_channel::{
    DropCloserReadHalf, DropCloserWriteHalf, make_buf_channel_pair,
};
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::spawn;
use nativelink_util::store_trait::{
    RemoveCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};
use serde::{Deserialize, Serialize};
use tracing::warn;
use wincode::{SchemaRead, SchemaWrite};

use crate::cas_utils::is_zero_digest;

// In the event the bytestream format changes this number should be incremented to prevent
// backwards compatibility issues.
pub const CURRENT_STREAM_FORMAT_VERSION: u8 = 1;

// Default block size that will be used to slice stream into.
pub const DEFAULT_BLOCK_SIZE: u32 = 64 * 1024;

const U32_SZ: u64 = size_of::<u8>() as u64;

// We use a custom frame format here because I wanted the ability in the future to:
// * Read a random part of the data without needing to parse entire file.
// * Compress the data on the fly without needing to know the exact input size.
//
// The frame format that LZ4 uses does not contain an index of where the different
// blocks are located. This would mean in the event we only wanted the last byte of
// a file, we'd need to seek to the header of each block to find where the next block
// offset is until we got to the last block then decompress it.
//
// By using this custom frame format we keep the ability to have each block reference
// the next block (for efficiency), but also after all blocks we have a footer frame
// which contains an index of each block in the stream. This means that we can read a
// fixed number of bytes of the file, which always contain the size of the index, then
// with that size we know the exact size of the footer frame, which contains the entire
// index. Once this footer frame is loaded, we could then do some math to figure out
// which block each byte is in and the offset of each block within the compressed file.
//
// The frame format is as follows:
// |----------------------------------HEADER-----------------------------------------|
// |  version(u8) |  block_size (u32) |  upload_size_type (u32) |  upload_size (u32) |
// |----------------------------------BLOCK------------------------------------------|
// |  frame_type(u8) 0x00 |  compressed_data_size (u32) |        ...DATA...          |
// |                                ...DATA...                                       |
// | [Possibly repeat block]                                                         |
// |----------------------------------FOOTER-----------------------------------------|
// |  frame_type(u8) 0x01 |    footer_size (u32) |           index_count1 (u64)      |
// |      ...[pos_from_prev_index (u32) - repeat for count {index_count*}]...        |
// |  index_count2 (u32) |    uncompressed_data_sz (u64) |    block_size (u32)       |
// | version (u8) |------------------------------------------------------------------|
// |---------------------------------------------------------------------------------|
//
// version              - A constant number used to define what version of this format is being
//                        used. Version in header and footer must match.
// block_size           - Size of each block uncompressed except for last block. This means that
//                        every block uncompressed will be a constant size except last block may
//                        be variable size. Block size in header and footer must match.
// upload_size_type     - Value of 0 = UploadSizeInfo::ExactSize, 1 = UploadSizeInfo::MaxSize.
//                        This is for debug reasons only.
// upload_size          - The size of the data. WARNING: Do not rely on this being the uncompressed
//                        payload size. It is a debug field and a "best guess" on how large the data
//                        is. The header does not contain the upload data size. This value is the
//                        value counter part to what the `upload_size_type` field.
// frame_type           - Type of each frame. 0 = BLOCK frame, 1 = FOOTER frame. Header frame will
//                        always start with the first byte of the stream, so no magic number for it.
// compressed_data_size - The size of this block. The bytes after this field should be read
//                        in sequence to get all of the block's data in this block.
// footer_size          - Size of the footer for bytes after this field.
// index_count1         - Number of items in the index. ({index_count1} * 4) represents the number
//                        of bytes that should be read after this field in order to get all index
//                        data.
// pos_from_prev_index  - Index of an individual block in the stream relative to the previous
//                        block. This field may repeat {index_count} times.
// index_count2         - Same as {index_count1} and should always be equal. This field might be
//                        useful if you want to read a random byte from this stream, have random
//                        access to it and know the size of the stream during reading, because
//                        this field is always in the exact same place in the stream relative to
//                        the last byte.
// uncompressed_data_sz - Size of the original uncompressed data.
//
// Note: All fields fields little-endian.

/// Number representing a chunk.
pub const CHUNK_FRAME_TYPE: u8 = 0;

/// Number representing the footer.
pub const FOOTER_FRAME_TYPE: u8 = 1;

/// Bytes from the last byte of a framed object back through
/// `uncompressed_data_sz`. That field sits at a fixed offset from EOF:
/// version (u8), `block_size` (u32), then `uncompressed_data_sz` (u64).
const FOOTER_UNCOMPRESSED_SIZE_TAIL_LEN: u64 = 1 + 4 + 8;

/// Upper bound on footer reads `has_with_results` keeps in flight at once.
const MAX_CONCURRENT_FOOTER_READS: usize = 64;

/// This is a partial mirror of `nativelink_config::stores::Lz4Config`.
/// We cannot use that natively here because it could cause our
/// serialized format to change if we added more configs.
#[derive(
    Serialize, Deserialize, PartialEq, Eq, Debug, Default, Copy, Clone, SchemaWrite, SchemaRead,
)]
pub struct Lz4Config {
    pub block_size: u32,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Copy, SchemaWrite, SchemaRead)]
pub struct Header {
    pub version: u8,
    pub config: Lz4Config,
    pub upload_size: UploadSizeInfo,
}

#[derive(
    Serialize, Deserialize, PartialEq, Eq, Debug, Default, Clone, Copy, SchemaWrite, SchemaRead,
)]
pub struct SliceIndex {
    pub position_from_prev_index: u32,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Default, SchemaWrite, SchemaRead)]
pub struct Footer {
    pub indexes: Vec<SliceIndex>,
    pub index_count: u32,
    pub uncompressed_data_size: u64,
    pub config: Lz4Config,
    pub version: u8,
}

/// `lz4_flex::block::get_maximum_output_size()` way over estimates, so we use the
/// one provided here: <https://github.com/torvalds/linux/blob/master/include/linux/lz4.h#L61>
/// Local testing shows this gives quite accurate worst case given random input.
const fn lz4_compress_bound(input_size: u64) -> u64 {
    input_size + (input_size / 255) + 16
}

fn serialized_size<C, V>(value: &V, config: C) -> Result<u64, Error>
where
    C: wincode::config::Config,
    V: SchemaWrite<C, Src = V>,
{
    wincode::config::serialized_size(value, config).map_err(|e| {
        make_err!(
            Code::Internal,
            "Failed to calculate serialized size: {:?}",
            e
        )
    })
}

struct UploadState {
    header: Header,
    footer: Footer,
    max_output_size: u64,
    input_max_size: u64,
    /// The most blocks this upload may write.
    max_index_count: u64,
}

impl UploadState {
    pub(crate) fn new(
        store: &CompressionStore,
        upload_size: UploadSizeInfo,
    ) -> Result<Self, Error> {
        let input_max_size = match upload_size {
            UploadSizeInfo::MaxSize(sz) | UploadSizeInfo::ExactSize(sz) => sz,
        };

        let max_index_count = (input_max_size / u64::from(store.config.block_size)) + 1;
        // The footer counts blocks in a u32, so no stream holds more. An exact
        // size past that is refused; an upper bound past it (a caller that
        // does not know the size announces u64::MAX) only bounds the loop.
        let max_index_count = match upload_size {
            UploadSizeInfo::ExactSize(_) => u64::from(
                u32::try_from(max_index_count)
                    .err_tip(|| "Could not convert max_index_count to u32")?,
            ),
            UploadSizeInfo::MaxSize(_) => max_index_count.min(u64::from(u32::MAX)),
        };

        let header = Header {
            version: CURRENT_STREAM_FORMAT_VERSION,
            config: Lz4Config {
                block_size: store.config.block_size,
            },
            upload_size,
        };
        // The index grows as blocks are written. Sizing it up front from the
        // announced size allocated one entry per possible block before any
        // data arrived, which for an unknown size (u64::MAX) asked the
        // allocator for a petabyte and aborted the process.
        let footer = Footer {
            indexes: Vec::new(),
            index_count: 0,            // Updated later.
            uncompressed_data_size: 0, // Updated later.
            config: header.config,
            version: CURRENT_STREAM_FORMAT_VERSION,
        };

        // This is more accurate of an estimate than what get_maximum_output_size calculates.
        let max_block_size = lz4_compress_bound(u64::from(store.config.block_size)) + U32_SZ + 1;

        // Saturating: an unknown size makes the bound u64::MAX, which the
        // inner store reads as "no useful bound".
        let max_output_size = {
            // Room for the longest encoding of the index count (a u64, ten
            // bytes as a varint).
            const MAX_COUNT_SZ: u64 = 10;
            let header_size = serialized_size(&header, store.wincode_config)?;
            let max_content_size = max_block_size.saturating_mul(max_index_count);
            let empty_footer_size = serialized_size(&footer, store.wincode_config)?;
            let max_index_entry_size = serialized_size(
                &SliceIndex {
                    position_from_prev_index: u32::MAX,
                },
                store.wincode_config,
            )?;
            let max_footer_size = (U32_SZ + 1 + empty_footer_size + MAX_COUNT_SZ)
                .saturating_add(max_index_entry_size.saturating_mul(max_index_count));
            header_size
                .saturating_add(max_content_size)
                .saturating_add(max_footer_size)
        };

        Ok(Self {
            header,
            footer,
            max_output_size,
            input_max_size,
            max_index_count,
        })
    }
}

// Based off of an older Bincode config
pub type WincodeConfig = wincode::config::Configuration<
    true,
    { wincode::config::PREALLOCATION_SIZE_LIMIT_DISABLED },
    wincode::len::BincodeLen,
    wincode::int_encoding::LittleEndian,
    wincode::int_encoding::FixInt,
    u32,
>;

/// This store will compress data before sending it on to the inner store.
/// Note: Currently using `get_part()` and trying to read part of the data will
/// result in the entire contents being read from the inner store but will
/// only send the contents requested.
#[derive(MetricsComponent)]
pub struct CompressionStore {
    #[metric(group = "inner_store")]
    inner_store: Store,
    config: nativelink_config::stores::Lz4Config,
    wincode_config: WincodeConfig,
}

impl core::fmt::Debug for CompressionStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CompressionStore")
            .field("inner_store", &self.inner_store)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl CompressionStore {
    pub fn new(spec: &CompressionSpec, inner_store: Store) -> Result<Arc<Self>, Error> {
        let lz4_config = match spec.compression_algorithm {
            nativelink_config::stores::CompressionAlgorithm::Lz4(mut lz4_config) => {
                if lz4_config.block_size == 0 {
                    lz4_config.block_size = DEFAULT_BLOCK_SIZE;
                }
                if lz4_config.max_decode_block_size == 0 {
                    lz4_config.max_decode_block_size = lz4_config.block_size;
                }
                lz4_config
            }
        };
        Ok(Arc::new(Self {
            inner_store,
            config: lz4_config,
            wincode_config: WincodeConfig::new(),
        }))
    }

    async fn inner_has_with_results(
        self: Pin<&Self>,
        digests: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        if !digests.iter().any(|digest| is_zero_digest(digest.borrow())) {
            return self.inner_store.has_with_results(digests, results).await;
        }

        for (digest, result) in digests.iter().zip(results.iter_mut()) {
            if is_zero_digest(digest.borrow()) {
                *result = Some(0);
            }
        }

        let nonzero_digests = digests
            .iter()
            .filter(|digest| !is_zero_digest(digest.borrow()))
            .map(StoreKey::borrow)
            .collect::<Vec<_>>();
        if nonzero_digests.is_empty() {
            return Ok(());
        }

        let mut nonzero_results = vec![None; nonzero_digests.len()];
        self.inner_store
            .has_with_results(&nonzero_digests, &mut nonzero_results)
            .await?;
        for (result, inner_result) in digests
            .iter()
            .zip(results.iter_mut())
            .filter_map(|(digest, result)| (!is_zero_digest(digest.borrow())).then_some(result))
            .zip(nonzero_results)
        {
            *result = inner_result;
        }
        Ok(())
    }

    /// Reads `Footer.uncompressed_data_size` from its fixed place relative
    /// to the last byte of the framed object. A truncated or unreadable
    /// footer is an error, matching `get_part`; we do not fall back to
    /// `digest.size_bytes()`, which is the Action size for an AC entry.
    /// `has_with_results` turns that error into `None` for the one key.
    async fn uncompressed_payload_size(
        &self,
        key: StoreKey<'_>,
        framed_size: u64,
    ) -> Result<u64, Error> {
        if framed_size < FOOTER_UNCOMPRESSED_SIZE_TAIL_LEN {
            return Err(make_err!(
                Code::Internal,
                "Compressed object {} is too small to hold a frame footer ({} < {})",
                key.as_str(),
                framed_size,
                FOOTER_UNCOMPRESSED_SIZE_TAIL_LEN
            ));
        }
        let tail = self
            .inner_store
            .get_part_unchunked(
                key.borrow(),
                framed_size - FOOTER_UNCOMPRESSED_SIZE_TAIL_LEN,
                Some(FOOTER_UNCOMPRESSED_SIZE_TAIL_LEN),
            )
            .await
            .err_tip(|| {
                format!(
                    "Failed to read compression frame footer for {}",
                    key.as_str()
                )
            })?;
        let tail_len = u64::try_from(tail.len()).unwrap_or(u64::MAX);
        if tail_len != FOOTER_UNCOMPRESSED_SIZE_TAIL_LEN {
            return Err(make_err!(
                Code::Internal,
                "Expected {} footer tail bytes for {}, got {}",
                FOOTER_UNCOMPRESSED_SIZE_TAIL_LEN,
                key.as_str(),
                tail_len
            ));
        }
        let version = tail[tail.len() - 1];
        if version != CURRENT_STREAM_FORMAT_VERSION {
            return Err(make_err!(
                Code::Internal,
                "Expected footer version {} for {}, got {}",
                CURRENT_STREAM_FORMAT_VERSION,
                key.as_str(),
                version
            ));
        }
        Ok(LittleEndian::read_u64(&tail[..8]))
    }
}

#[async_trait]
impl StoreDriver for CompressionStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        self.inner_store.clone().into_inner().post_init().await?;
        Ok(())
    }

    async fn shutdown(self: Pin<&Self>) -> Result<(), Error> {
        self.inner_store.as_store_driver_pin().shutdown().await
    }

    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        self.inner_store.as_store_driver_pin().remove(key).await
    }

    async fn remove_cached(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        self.inner_store
            .as_store_driver_pin()
            .remove_cached(key)
            .await
    }

    async fn list(
        self: Pin<&Self>,
        range: (Bound<StoreKey<'_>>, Bound<StoreKey<'_>>),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        self.inner_store
            .as_store_driver_pin()
            .list(range, handler)
            .await
    }

    async fn list_with_age(
        self: Pin<&Self>,
        range: (Bound<StoreKey<'_>>, Bound<StoreKey<'_>>),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey, Option<u64>) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        self.inner_store
            .as_store_driver_pin()
            .list_with_age(range, handler)
            .await
    }

    async fn has_with_results(
        self: Pin<&Self>,
        digests: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.inner_has_with_results(digests, results).await?;
        // The inner store holds the framed, compressed bytes, so the sizes it
        // reports are the compressed ones. Callers size fast-tier writes and
        // buffers from this answer, so for a present digest key report the
        // stored uncompressed payload length from the frame footer. That is
        // what a read of this store delivers. For a CAS blob it equals
        // `digest.size_bytes()`; for an action-cache entry the digest is the
        // Action size and the footer is the ActionResult length. A string
        // key declares no uncompressed length and keeps the stored size.
        // Missing keys stay `None`. Zero-digest keys stay size 0.
        //
        // The footer reads run concurrently. A key whose footer cannot be
        // read or is invalid reports `None` for that key only: a read of it
        // would fail too, so it is treated as absent and gets rewritten,
        // and the rest of the batch keeps its answers.
        let lookups: Vec<(usize, u64)> = digests
            .iter()
            .zip(results.iter())
            .enumerate()
            .filter_map(|(index, (key, result))| {
                let framed_size = (*result)?;
                (matches!(key.borrow(), StoreKey::Digest(_)) && !is_zero_digest(key.borrow()))
                    .then_some((index, framed_size))
            })
            .collect();
        let sizes: Vec<(usize, Option<u64>)> = stream::iter(lookups)
            .map(|(index, framed_size)| async move {
                let key = digests[index].borrow();
                match self.uncompressed_payload_size(key.borrow(), framed_size).await {
                    Ok(size) => (index, Some(size)),
                    Err(err) => {
                        warn!(
                            key = %key.as_str(),
                            ?err,
                            "CompressionStore::has_with_results: unreadable frame footer, reporting key as missing"
                        );
                        (index, None)
                    }
                }
            })
            .buffer_unordered(MAX_CONCURRENT_FOOTER_READS)
            .collect()
            .await;
        for (index, size) in sizes {
            results[index] = size;
        }
        Ok(())
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        upload_size: UploadSizeInfo,
    ) -> Result<u64, Error> {
        if is_zero_digest(key.borrow()) {
            return reader.recv().await.and_then(|should_be_empty| {
                if should_be_empty.is_empty() {
                    Ok(0)
                } else {
                    Err(make_err!(Code::Internal, "Zero byte hash not empty"))
                }
            });
        }

        let mut output_state = UploadState::new(&self, upload_size)?;

        let (mut tx, rx) = make_buf_channel_pair();

        let inner_store = self.inner_store.clone();
        let key = key.into_owned();
        let update_fut = spawn!("compression_store_update_spawn", async move {
            inner_store
                .update(
                    key,
                    rx,
                    UploadSizeInfo::MaxSize(output_state.max_output_size),
                )
                .await
                .err_tip(|| "Inner store update in compression store failed")
        })
        .map(
            |result| match result.err_tip(|| "Failed to run compression update spawn") {
                Ok(inner_result) => {
                    inner_result.err_tip(|| "Compression underlying store update failed")
                }
                Err(e) => Err(e),
            },
        );

        let write_fut = async move {
            {
                // Write Header.
                let serialized_header =
                    wincode::config::serialize(&output_state.header, self.wincode_config).map_err(
                        |e| make_err!(Code::Internal, "Failed to serialize header : {:?}", e),
                    )?;
                tx.send(serialized_header.into())
                    .await
                    .err_tip(|| "Failed to write compression header on upload")?;
            }

            let mut received_amt = 0;
            let mut index_count: u32 = 0;
            while u64::from(index_count) < output_state.max_index_count {
                let chunk = reader
                    .consume(Some(self.config.block_size as usize))
                    .await
                    .err_tip(|| "Failed to read take in update in compression store")?;
                if chunk.is_empty() {
                    break; // EOF.
                }

                received_amt += u64::try_from(chunk.len())
                    .err_tip(|| "Could not convert chunk.len() to u64")?;
                error_if!(
                    received_amt > output_state.input_max_size,
                    "Got more data than stated in compression store upload request"
                );

                let max_output_size = get_maximum_output_size(self.config.block_size as usize);
                let mut compressed_data_buf = BytesMut::with_capacity(max_output_size);
                compressed_data_buf.put_u8(CHUNK_FRAME_TYPE);
                compressed_data_buf.put_u32_le(0); // Filled later.

                // For efficiency reasons we do some raw slice manipulation so we can write directly
                // into our buffer instead of having to do another allocation.
                let raw_compressed_data = unsafe {
                    core::slice::from_raw_parts_mut(
                        compressed_data_buf.chunk_mut().as_mut_ptr(),
                        max_output_size,
                    )
                };

                let compressed_data_sz = compress_into(&chunk, raw_compressed_data)
                    .map_err(|e| make_err!(Code::Internal, "Compression error {:?}", e))?;
                unsafe {
                    compressed_data_buf.advance_mut(compressed_data_sz);
                }

                // Now fill the size in our slice.
                LittleEndian::write_u32(
                    &mut compressed_data_buf[1..5],
                    u32::try_from(compressed_data_sz).unwrap_or(u32::MAX),
                );

                // Now send our chunk.
                tx.send(compressed_data_buf.freeze())
                    .await
                    .err_tip(|| "Failed to write chunk to inner store in compression store")?;

                output_state.footer.indexes.push(SliceIndex {
                    position_from_prev_index: u32::try_from(compressed_data_sz).unwrap_or(u32::MAX),
                });

                index_count += 1;
            }
            upload_size.validate_size(received_amt)?;
            if !reader.recv().await?.is_empty() {
                return Err(make_err!(
                    Code::InvalidArgument,
                    "Data after the declared compression input size"
                ));
            }
            // Index 0 is actually a pointer to the second chunk. This is because we don't need
            // an index for the first item, since it starts at position `{header_len}`.
            // The code above causes us to create 1 more index than we actually need, so we
            // remove the last index from our vector here, because at this point we are always
            // one index too many.
            // Note: We need to be careful that if we don't have any data (zero bytes) it
            // doesn't go to -1.
            index_count = index_count.saturating_sub(1);
            output_state
                .footer
                .indexes
                .resize(index_count as usize, SliceIndex::default());
            output_state.footer.index_count =
                u32::try_from(output_state.footer.indexes.len()).unwrap_or(u32::MAX);
            output_state.footer.uncompressed_data_size = received_amt;
            {
                // Write Footer.
                let serialized_footer =
                    wincode::config::serialize(&output_state.footer, self.wincode_config).map_err(
                        |e| make_err!(Code::Internal, "Failed to serialize header : {:?}", e),
                    )?;

                let mut footer = BytesMut::with_capacity(1 + 4 + serialized_footer.len());
                footer.put_u8(FOOTER_FRAME_TYPE);
                footer.put_u32_le(u32::try_from(serialized_footer.len()).unwrap_or(u32::MAX));
                footer.extend_from_slice(&serialized_footer);

                tx.send(footer.freeze())
                    .await
                    .err_tip(|| "Failed to write footer to inner store in compression store")?;
                tx.send_eof()
                    .err_tip(|| "Failed writing EOF in compression store update")?;
            }

            Result::<u64, Error>::Ok(received_amt)
        };
        let (write_result, update_result) = tokio::join!(write_fut, update_fut);
        match (write_result, update_result) {
            (Ok(size), Ok(_)) => Ok(size),
            (Err(e), _) | (_, Err(e)) => Err(e),
        }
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
                .err_tip(|| "Failed to send zero EOF in filesystem store get_part")?;
            return Ok(());
        }

        let (tx, mut rx) = make_buf_channel_pair();

        let inner_store = self.inner_store.clone();
        let key = key.into_owned();
        let get_part_fut = spawn!("compression_store_get_part_spawn", async move {
            inner_store
                .get_part(key, tx, 0, None)
                .await
                .err_tip(|| "Inner store get in compression store failed")
        })
        .map(
            |result| match result.err_tip(|| "Failed to run compression get spawn") {
                Ok(inner_result) => {
                    inner_result.err_tip(|| "Compression underlying store get failed")
                }
                Err(e) => Err(e),
            },
        );
        let read_fut = async move {
            let header = {
                // Read header.
                const EMPTY_HEADER: Header = Header {
                    version: CURRENT_STREAM_FORMAT_VERSION,
                    config: Lz4Config { block_size: 0 },
                    upload_size: UploadSizeInfo::ExactSize(0),
                };
                let header_size = serialized_size(&EMPTY_HEADER, self.wincode_config)?;
                let chunk = rx
                    .consume(Some(usize::try_from(header_size).unwrap_or(usize::MAX)))
                    .await
                    .err_tip(|| "Failed to read header in get_part compression store")?;
                error_if!(
                    chunk.len() as u64 != header_size,
                    "Expected inner store to return the proper amount of data in compression store {} != {}",
                    chunk.len(),
                    header_size,
                );

                wincode::config::deserialize::<Header, WincodeConfig>(
                    &chunk,
                    self.wincode_config,
                )
                .map_err(|e| make_err!(Code::Internal, "Failed to deserialize header : {:?}", e))?
            };

            error_if!(
                header.version != CURRENT_STREAM_FORMAT_VERSION,
                "Expected header version to match in get compression, got {}, want {}",
                header.version,
                CURRENT_STREAM_FORMAT_VERSION
            );
            error_if!(
                header.config.block_size > self.config.max_decode_block_size,
                "Block size is too large in compression, got {} > {}",
                header.config.block_size,
                self.config.max_decode_block_size
            );

            let mut chunk = rx
                .consume(Some(1 + 4))
                .await
                .err_tip(|| "Failed to read init frame info in compression store")?;
            error_if!(
                chunk.len() < 1 + 4,
                "Received EOF too early while reading init frame info in compression store"
            );

            let mut frame_type = chunk.get_u8();
            let mut frame_sz = chunk.get_u32_le();

            let mut uncompressed_data_sz: u64 = 0;
            let mut remaining_bytes_to_send: u64 = length.unwrap_or(u64::MAX);
            let mut chunks_count: u32 = 0;
            while frame_type != FOOTER_FRAME_TYPE {
                error_if!(
                    frame_type != CHUNK_FRAME_TYPE,
                    "Expected frame to be BODY in compression store, got {} at {}",
                    frame_type,
                    chunks_count
                );

                let chunk = rx
                    .consume(Some(frame_sz as usize))
                    .await
                    .err_tip(|| "Failed to read chunk in get_part compression store")?;
                if chunk.len() < frame_sz as usize {
                    return Err(make_err!(
                        Code::Internal,
                        "Got EOF earlier than expected. Maybe the data is not compressed or different format?"
                    ));
                }
                {
                    let max_output_size =
                        get_maximum_output_size(header.config.block_size as usize);
                    let mut uncompressed_data = BytesMut::with_capacity(max_output_size);

                    // For efficiency reasons we do some raw slice manipulation so we can write directly
                    // into our buffer instead of having to do another allocation.
                    let raw_decompressed_data = unsafe {
                        core::slice::from_raw_parts_mut(
                            uncompressed_data.chunk_mut().as_mut_ptr(),
                            max_output_size,
                        )
                    };

                    let uncompressed_chunk_sz = decompress_into(&chunk, raw_decompressed_data)
                        .map_err(|e| make_err!(Code::Internal, "Decompression error {:?}", e))?;
                    unsafe { uncompressed_data.advance_mut(uncompressed_chunk_sz) };
                    let new_uncompressed_data_sz =
                        uncompressed_data_sz + uncompressed_chunk_sz as u64;
                    if new_uncompressed_data_sz >= offset && remaining_bytes_to_send > 0 {
                        let start_pos =
                            usize::try_from(offset.saturating_sub(uncompressed_data_sz))
                                .unwrap_or(usize::MAX);
                        let end_pos = cmp::min(
                            start_pos.saturating_add(
                                usize::try_from(remaining_bytes_to_send).unwrap_or(usize::MAX),
                            ),
                            uncompressed_chunk_sz,
                        );
                        if end_pos != start_pos {
                            // Make sure we don't send an EOF by accident.
                            writer
                                .send(uncompressed_data.freeze().slice(start_pos..end_pos))
                                .await
                                .err_tip(|| "Failed sending chunk in compression store")?;
                        }
                        remaining_bytes_to_send -= (end_pos - start_pos) as u64;
                    }
                    uncompressed_data_sz = new_uncompressed_data_sz;
                }
                chunks_count += 1;

                let mut chunk = rx
                    .consume(Some(1 + 4))
                    .await
                    .err_tip(|| "Failed to read frame info in compression store")?;
                error_if!(
                    chunk.len() < 1 + 4,
                    "Received EOF too early while reading frame info in compression store"
                );

                frame_type = chunk.get_u8();
                frame_sz = chunk.get_u32_le();
            }
            // Index count will always be +1 (unless it is zero bytes long).
            chunks_count = chunks_count.saturating_sub(1);
            {
                // Read and validate footer.
                let chunk = rx
                    .consume(Some(frame_sz as usize))
                    .await
                    .err_tip(|| "Failed to read chunk in get_part compression store")?;
                error_if!(
                    chunk.len() < frame_sz as usize,
                    "Unexpected EOF when reading footer in compression store get_part"
                );

                let footer = wincode::config::deserialize::<Footer, WincodeConfig>(
                    &chunk,
                    self.wincode_config,
                )
                .map_err(|e| make_err!(Code::Internal, "Failed to deserialize footer : {:?}", e))?;

                error_if!(
                    header.version != footer.version,
                    "Expected header and footer versions to match compression store get_part, {} != {}",
                    header.version,
                    footer.version
                );
                error_if!(
                    footer.indexes.len() != footer.index_count as usize,
                    "Expected index counts to match in compression store footer in get_part, {} != {}",
                    footer.indexes.len(),
                    footer.index_count
                );
                error_if!(
                    footer.index_count != chunks_count,
                    concat!(
                        "Expected index counts to match received chunks count ",
                        "in compression store footer in get_part, {} != {}"
                    ),
                    footer.index_count,
                    chunks_count
                );
                error_if!(
                    footer.uncompressed_data_size != uncompressed_data_sz,
                    "Expected uncompressed data sizes to match in compression store footer in get_part, {} != {}",
                    footer.uncompressed_data_size,
                    uncompressed_data_sz
                );
            }

            writer
                .send_eof()
                .err_tip(|| "Failed to send eof in compression store write")?;
            Ok(())
        };

        let (read_result, get_part_fut_result) = tokio::join!(read_fut, get_part_fut);
        if let Err(mut e) = read_result {
            // We may need to propagate the error from reading the data through first.
            if let Err(err) = get_part_fut_result {
                e = err.merge(e);
            }
            return Err(e);
        }
        Ok(())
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

    fn register_remove_callback(self: Arc<Self>, callback: RemoveCallback) -> Result<(), Error> {
        self.inner_store.register_remove_callback(callback)
    }
}

default_health_status_indicator!(CompressionStore);
