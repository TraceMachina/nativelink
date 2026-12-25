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

//! Zstd wire-compression codecs for REAPI compressed-blobs.
//!
//! Shared by the server-side accept/serve paths (nativelink-service) and the
//! client-side `GrpcStore` transfers (nativelink-store). This is orthogonal
//! to at-rest compression (`CompressionStore` with LZ4).

use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use bytes::Bytes;
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_proto::build::bazel::remote::execution::v2::compressor;
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zstd::zstd_safe::{
    self, CCtx, CParameter, DCtx, DParameter, InBuffer, OutBuffer, ResetDirective,
};

use crate::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use crate::common::DigestInfo;
use crate::digest_hasher::{DigestHasher, DigestHasherFunc};
use crate::store_trait::UploadSizeInfo;

/// Zstd compression level for wire compression.
/// Level 0 in the zstd crate means "use default" (currently 3).
/// We use an explicit level for clarity.
pub const ZSTD_COMPRESSION_LEVEL: i32 = 3;

/// Maximum zstd decoder window log (2^23 = 8 MiB).
///
/// Without an explicit `ZSTD_d_windowLogMax`, libzstd defaults to windowLog 27
/// (128 MiB), allowing a crafted zstd frame header to force a 128 MiB ring-buffer
/// allocation per active decoder regardless of `expected_size`. 8 MiB covers all
/// standard zstd compression levels (levels 1–19) while bounding per-decoder memory.
pub const ZSTD_DECODER_MAX_WINDOW_LOG: u32 = 23;

/// Upper bound on the buffer `decompress` reserves up front for a zstd blob.
/// `expected_size` comes from the client's claimed digest, so it must never be
/// used as an allocation hint directly: a small payload claiming a huge size
/// would otherwise force a large pre-emptive allocation before the real
/// decompressed length is ever known. We reserve `min(expected_size, this)`
/// so common payloads never reallocate while a hostile claim allocates at most
/// this. Sized comfortably above any honest `BatchUpdateBlobs` payload (the
/// only caller of this bulk path; large blobs stream through `ByteStream`).
const ZSTD_DECOMPRESS_PREALLOC_CAP: usize = 1024 * 1024;

/// Configuration for a bounded, recyclable ZSTD encoder/decoder pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZstdPoolConfig {
    /// Maximum concurrent ZSTD encoding operations.
    pub max_encoders: usize,
    /// Maximum concurrent ZSTD decoding operations.
    pub max_decoders: usize,
    /// Maximum `windowLog` accepted by ZSTD decoders (`1 << window_log` bytes).
    pub decoder_max_window_log: u32,
}

impl Default for ZstdPoolConfig {
    fn default() -> Self {
        let cores = thread::available_parallelism().map_or(4, core::num::NonZeroUsize::get);
        let default_concurrency = (cores.saturating_mul(4)).clamp(16, 256);
        let max_encoders = std::env::var("NL_ZSTD_MAX_ENCODERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(default_concurrency);
        let max_decoders = std::env::var("NL_ZSTD_MAX_DECODERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(default_concurrency);
        let decoder_max_window_log = std::env::var("NL_ZSTD_DECODER_MAX_WINDOW_LOG")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&v| (10..=31).contains(&v))
            .unwrap_or(ZSTD_DECODER_MAX_WINDOW_LOG);
        Self {
            max_encoders,
            max_decoders,
            decoder_max_window_log,
        }
    }
}

struct PooledEncoderState {
    cctx: CCtx<'static>,
    out_buf: Vec<u8>,
}

struct PooledDecoderState {
    dctx: DCtx<'static>,
    out_buf: Vec<u8>,
}

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Acquires a permit from a FIFO `tokio::sync::Semaphore` synchronously,
/// joining the exact same wait queue as async callers without requiring a
/// Tokio runtime context.
fn acquire_permit_blocking(
    sem: &Arc<Semaphore>,
    kind: &str,
) -> Result<OwnedSemaphorePermit, Error> {
    if let Ok(permit) = sem.clone().try_acquire_owned() {
        return Ok(permit);
    }
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let fut = sem.clone().acquire_owned();
    tokio::pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(res) => {
                return res
                    .map_err(|e| make_err!(Code::Internal, "Zstd {kind} semaphore closed: {e}"));
            }
            Poll::Pending => thread::park(),
        }
    }
}

struct ZstdPoolInner {
    config: ZstdPoolConfig,
    encoder_sem: Arc<Semaphore>,
    decoder_sem: Arc<Semaphore>,
    encoders: Mutex<Vec<PooledEncoderState>>,
    decoders: Mutex<Vec<PooledDecoderState>>,
}

impl ZstdPoolInner {
    fn take_encoder(&self, compression_level: i32) -> Result<PooledEncoderState, Error> {
        let mut state = self
            .encoders
            .lock()
            .pop()
            .unwrap_or_else(|| PooledEncoderState {
                cctx: CCtx::create(),
                out_buf: vec![0u8; CCtx::out_size()],
            });
        state
            .cctx
            .reset(ResetDirective::SessionAndParameters)
            .map_err(|code| {
                make_err!(
                    Code::Internal,
                    "Zstd encoder reset failed: {}",
                    zstd_safe::get_error_name(code)
                )
            })?;
        state
            .cctx
            .set_parameter(CParameter::CompressionLevel(compression_level))
            .map_err(|code| {
                make_err!(
                    Code::Internal,
                    "Zstd encoder set compression level failed: {}",
                    zstd_safe::get_error_name(code)
                )
            })?;
        Ok(state)
    }

    fn return_encoder(&self, state: PooledEncoderState) {
        let mut pool = self.encoders.lock();
        if pool.len() < self.config.max_encoders {
            pool.push(state);
        }
    }

    fn take_decoder(&self) -> Result<PooledDecoderState, Error> {
        let mut state = self
            .decoders
            .lock()
            .pop()
            .unwrap_or_else(|| PooledDecoderState {
                dctx: DCtx::create(),
                out_buf: vec![0u8; DCtx::out_size()],
            });
        state
            .dctx
            .reset(ResetDirective::SessionAndParameters)
            .map_err(|code| {
                make_err!(
                    Code::InvalidArgument,
                    "Zstd decoder reset failed: {}",
                    zstd_safe::get_error_name(code)
                )
            })?;
        state
            .dctx
            .set_parameter(DParameter::WindowLogMax(self.config.decoder_max_window_log))
            .map_err(|code| {
                make_err!(
                    Code::Internal,
                    "Zstd decoder set windowLogMax failed: {}",
                    zstd_safe::get_error_name(code)
                )
            })?;
        Ok(state)
    }

    fn return_decoder(&self, state: PooledDecoderState) {
        let mut pool = self.decoders.lock();
        if pool.len() < self.config.max_decoders {
            pool.push(state);
        }
    }
}

/// Bounded pool of reusable ZSTD `CCtx`/`DCtx` instances and scratch output
/// buffers, enforcing a single FIFO concurrency limit across bulk and
/// streaming callers as well as `ZSTD_d_windowLogMax` memory caps.
pub struct ZstdPool {
    inner: Arc<ZstdPoolInner>,
}

impl core::fmt::Debug for ZstdPool {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ZstdPool")
            .field("config", &self.inner.config)
            .field("active_encoders", &self.active_encoders())
            .field("active_decoders", &self.active_decoders())
            .field("idle_encoders", &self.idle_encoders())
            .field("idle_decoders", &self.idle_decoders())
            .finish()
    }
}

impl ZstdPool {
    /// Creates a new bounded ZSTD pool with the given configuration.
    #[must_use]
    pub fn new(config: ZstdPoolConfig) -> Self {
        let max_encoders = config.max_encoders.max(1);
        let max_decoders = config.max_decoders.max(1);
        let config = ZstdPoolConfig {
            max_encoders,
            max_decoders,
            decoder_max_window_log: config.decoder_max_window_log,
        };
        Self {
            inner: Arc::new(ZstdPoolInner {
                config,
                encoder_sem: Arc::new(Semaphore::new(max_encoders)),
                decoder_sem: Arc::new(Semaphore::new(max_decoders)),
                encoders: Mutex::new(Vec::new()),
                decoders: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Returns the pool's active configuration.
    #[must_use]
    pub fn config(&self) -> ZstdPoolConfig {
        self.inner.config
    }

    /// Number of currently active encoders across bulk and streaming callers.
    #[must_use]
    pub fn active_encoders(&self) -> usize {
        self.inner
            .config
            .max_encoders
            .saturating_sub(self.inner.encoder_sem.available_permits())
    }

    /// Number of currently active decoders across bulk and streaming callers.
    #[must_use]
    pub fn active_decoders(&self) -> usize {
        self.inner
            .config
            .max_decoders
            .saturating_sub(self.inner.decoder_sem.available_permits())
    }

    /// Number of currently idle cached encoders in the pool.
    #[must_use]
    pub fn idle_encoders(&self) -> usize {
        self.inner.encoders.lock().len()
    }

    /// Number of currently idle cached decoders in the pool.
    #[must_use]
    pub fn idle_decoders(&self) -> usize {
        self.inner.decoders.lock().len()
    }

    /// Acquires a pooled encoder synchronously, sharing the FIFO `max_encoders`
    /// semaphore with async callers.
    fn acquire_sync_encoder(&self, compression_level: i32) -> Result<PooledEncoder, Error> {
        let permit = acquire_permit_blocking(&self.inner.encoder_sem, "encoder")?;
        let state = self.inner.take_encoder(compression_level)?;
        Ok(PooledEncoder {
            inner: Arc::clone(&self.inner),
            state: Some(state),
            _permit: permit,
        })
    }

    /// Acquires a pooled decoder synchronously, sharing the FIFO `max_decoders`
    /// semaphore with async callers.
    fn acquire_sync_decoder(&self) -> Result<PooledDecoder, Error> {
        let permit = acquire_permit_blocking(&self.inner.decoder_sem, "decoder")?;
        let state = self.inner.take_decoder()?;
        Ok(PooledDecoder {
            inner: Arc::clone(&self.inner),
            state: Some(state),
            _permit: permit,
        })
    }

    /// Attempts to acquire a pooled encoder without waiting. Returns `Ok(None)`
    /// when all `max_encoders` slots are currently in use.
    fn try_acquire_encoder(&self, compression_level: i32) -> Result<Option<PooledEncoder>, Error> {
        let Ok(permit) = self.inner.encoder_sem.clone().try_acquire_owned() else {
            return Ok(None);
        };
        let state = self.inner.take_encoder(compression_level)?;
        Ok(Some(PooledEncoder {
            inner: Arc::clone(&self.inner),
            state: Some(state),
            _permit: permit,
        }))
    }

    /// Acquires a pooled encoder asynchronously on the FIFO `max_encoders`
    /// semaphore without occupying a blocking-pool thread while waiting.
    async fn acquire_async_encoder(&self, compression_level: i32) -> Result<PooledEncoder, Error> {
        let permit = self
            .inner
            .encoder_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| make_err!(Code::Internal, "Zstd encoder semaphore closed: {e}"))?;
        let state = self.inner.take_encoder(compression_level)?;
        Ok(PooledEncoder {
            inner: Arc::clone(&self.inner),
            state: Some(state),
            _permit: permit,
        })
    }

    /// Acquires a pooled decoder asynchronously on the FIFO `max_decoders`
    /// semaphore without occupying a blocking-pool thread while waiting.
    async fn acquire_async_decoder(&self) -> Result<PooledDecoder, Error> {
        let permit = self
            .inner
            .decoder_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| make_err!(Code::Internal, "Zstd decoder semaphore closed: {e}"))?;
        let state = self.inner.take_decoder()?;
        Ok(PooledDecoder {
            inner: Arc::clone(&self.inner),
            state: Some(state),
            _permit: permit,
        })
    }

    /// Compresses a single buffer using a pooled `CCtx` bounded by `max_encoders`.
    pub fn compress(
        &self,
        data: Bytes,
        compressor_value: compressor::Value,
    ) -> Result<Bytes, Error> {
        match compressor_value {
            compressor::Value::Identity => Ok(data),
            compressor::Value::Zstd => {
                let mut pooled = self.acquire_sync_encoder(ZSTD_COMPRESSION_LEVEL)?;
                compress_with_state(pooled.state_mut(), &data)
            }
            _ => Err(make_input_err!(
                "Unsupported wire compressor for compression: {:?}",
                compressor_value
            )),
        }
    }

    /// Compresses a single buffer on the blocking pool if an encoder slot is
    /// immediately available, returning `Ok(None)` when all encoders are busy
    /// so callers (such as `BatchReadBlobs`) can fall back to identity without
    /// stalling behind slow streaming downloads or parking blocking threads.
    pub async fn try_compress_async(
        &self,
        data: Bytes,
        compressor_value: compressor::Value,
    ) -> Result<Option<Bytes>, Error> {
        match compressor_value {
            compressor::Value::Identity => Ok(Some(data)),
            compressor::Value::Zstd => {
                let Some(mut pooled) = self.try_acquire_encoder(ZSTD_COMPRESSION_LEVEL)? else {
                    return Ok(None);
                };
                let compressed = crate::spawn_blocking!("zstd_compress_async", move || {
                    compress_with_state(pooled.state_mut(), &data)
                })
                .await
                .map_err(|e| make_err!(Code::Internal, "Compression task failed: {e}"))??;
                Ok(Some(compressed))
            }
            _ => Err(make_input_err!(
                "Unsupported wire compressor for compression: {:?}",
                compressor_value
            )),
        }
    }

    /// Decompresses a single buffer using a pooled `DCtx` with `ZSTD_d_windowLogMax`
    /// enforced and output size hard-capped at `expected_size`.
    pub fn decompress(
        &self,
        data: &[u8],
        compressor_value: compressor::Value,
        expected_size: usize,
    ) -> Result<Bytes, Error> {
        match compressor_value {
            compressor::Value::Identity => {
                if data.len() != expected_size {
                    return Err(make_err!(
                        Code::InvalidArgument,
                        "Identity data size {} does not match expected size {}",
                        data.len(),
                        expected_size
                    ));
                }
                Ok(Bytes::copy_from_slice(data))
            }
            compressor::Value::Zstd => {
                let mut pooled = self.acquire_sync_decoder()?;
                decompress_with_state(pooled.state_mut(), data, expected_size)
            }
            _ => Err(make_input_err!(
                "Unsupported wire compressor for decompression: {:?}",
                compressor_value
            )),
        }
    }

    /// Decompresses a single buffer asynchronously by awaiting the FIFO decoder
    /// semaphore BEFORE dispatching work onto the blocking pool, so queued
    /// batch requests never park blocking-pool threads.
    pub async fn decompress_async(
        &self,
        data: Bytes,
        compressor_value: compressor::Value,
        expected_size: usize,
    ) -> Result<Bytes, Error> {
        match compressor_value {
            compressor::Value::Identity => {
                if data.len() != expected_size {
                    return Err(make_err!(
                        Code::InvalidArgument,
                        "Identity data size {} does not match expected size {}",
                        data.len(),
                        expected_size
                    ));
                }
                Ok(data)
            }
            compressor::Value::Zstd => {
                let mut pooled = self.acquire_async_decoder().await?;
                crate::spawn_blocking!("zstd_decompress_async", move || {
                    decompress_with_state(pooled.state_mut(), &data, expected_size)
                })
                .await
                .map_err(|e| make_err!(Code::Internal, "Decompression task failed: {e}"))?
            }
            _ => Err(make_input_err!(
                "Unsupported wire compressor for decompression: {:?}",
                compressor_value
            )),
        }
    }

    /// Streaming upload decompression using this pool's concurrency limit and
    /// `decoder_max_window_log`.
    pub async fn stream_decode_compressed_upload(
        &self,
        mut compressed_rx: DropCloserReadHalf,
        wire_compressor: compressor::Value,
        digest: DigestInfo,
        digest_function: DigestHasherFunc,
        mut tx: DropCloserWriteHalf,
    ) -> Result<(), Error> {
        if wire_compressor != compressor::Value::Zstd {
            return Err(make_input_err!(
                "Streaming upload decompression only supports zstd, got {:?}",
                wire_compressor
            ));
        }

        let expected_size = digest.size_bytes();
        let mut hasher = digest_function.hasher();
        let mut decoded_size = 0u64;
        let mut pooled = self.acquire_async_decoder().await?;
        let state = pooled.state_mut();
        // Last input-size hint from the decoder: nonzero at input EOF means the
        // stream ended in the middle of a frame and must be rejected.
        let mut frame_input_hint = 0usize;
        loop {
            let chunk = compressed_rx.recv().await.err_tip(
                || "Failed to receive compressed data in stream_decode_compressed_upload",
            )?;
            if chunk.is_empty() {
                break; // EOF.
            }
            let mut in_buffer = InBuffer::around(&chunk);
            loop {
                let mut out_buffer = OutBuffer::around(state.out_buf.as_mut_slice());
                frame_input_hint = state
                    .dctx
                    .decompress_stream(&mut out_buffer, &mut in_buffer)
                    .map_err(|code| {
                        make_err!(
                            Code::InvalidArgument,
                            "Zstd decompression failed: {}",
                            zstd_safe::get_error_name(code)
                        )
                    })?;
                let produced = Bytes::copy_from_slice(out_buffer.as_slice());
                // A completely full output buffer means the decoder may still
                // have buffered output to flush, even with no input left.
                let output_was_full = produced.len() == state.out_buf.len();
                if !produced.is_empty() {
                    let produced_u64 = u64::try_from(produced.len())
                        .err_tip(|| "Decoded chunk size was not convertible to u64")?;
                    decoded_size = decoded_size.checked_add(produced_u64).ok_or_else(|| {
                        make_err!(
                            Code::InvalidArgument,
                            "Decoded compressed upload size overflow"
                        )
                    })?;
                    if decoded_size > expected_size {
                        return Err(make_err!(
                            Code::InvalidArgument,
                            "Decoded compressed upload size {} bytes exceeds digest size {} bytes",
                            decoded_size,
                            expected_size
                        ));
                    }
                    hasher.update(&produced);
                    tx.send(produced).await?;
                }
                // `hint == 0` means the frame is completely decoded AND fully
                // flushed. It must terminate the loop even when the output
                // buffer was filled exactly: polling the decoder again after
                // frame end would return the input-size hint for a NEW frame
                // header, and the post-EOF `frame_input_hint != 0` check would
                // then misreport a fully-decoded stream as truncated. This is
                // deterministic for blobs whose decompressed size is an exact
                // multiple of the decoder output buffer size.
                if in_buffer.pos() == in_buffer.src.len()
                    && (frame_input_hint == 0 || !output_was_full)
                {
                    break;
                }
            }
        }
        drop(pooled);
        if frame_input_hint != 0 {
            return Err(make_err!(
                Code::InvalidArgument,
                "Compressed upload stream ended in the middle of a zstd frame"
            ));
        }

        if decoded_size != expected_size {
            return Err(make_err!(
                Code::InvalidArgument,
                "Decompressed size {} does not match expected size {}",
                decoded_size,
                expected_size
            ));
        }
        let actual_digest = hasher.finalize_digest();
        if actual_digest != digest {
            return Err(make_err!(
                Code::InvalidArgument,
                "Decompressed digest {} does not match expected digest {}",
                actual_digest,
                digest
            ));
        }

        tx.send_eof()
            .err_tip(|| "Failed to send decompressed upload EOF")?;
        Ok(())
    }

    /// Streaming download/upload compression using this pool's concurrency limit.
    pub async fn stream_encode_from_reader(
        &self,
        raw_rx: &mut DropCloserReadHalf,
        wire_compressor: compressor::Value,
        compression_level: i32,
        mut tx: DropCloserWriteHalf,
        size_info: Option<UploadSizeInfo>,
    ) -> Result<(), Error> {
        if wire_compressor != compressor::Value::Zstd {
            return Err(make_input_err!(
                "Streaming download compression only supports zstd, got {:?}",
                wire_compressor
            ));
        }

        let mut pooled = self.acquire_async_encoder(compression_level).await?;
        let state = pooled.state_mut();
        let mut received = 0;
        loop {
            let chunk = raw_rx
                .recv()
                .await
                .err_tip(|| "Failed to receive raw data in stream_encode_compressed_download")?;
            if chunk.is_empty() {
                break; // EOF.
            }
            received += chunk.len() as u64;
            let mut in_buffer = InBuffer::around(&chunk);
            while in_buffer.pos() < in_buffer.src.len() {
                let mut out_buffer = OutBuffer::around(state.out_buf.as_mut_slice());
                state
                    .cctx
                    .compress_stream2(
                        &mut out_buffer,
                        &mut in_buffer,
                        zstd_safe::zstd_sys::ZSTD_EndDirective::ZSTD_e_continue,
                    )
                    .map_err(|code| {
                        make_err!(
                            Code::Internal,
                            "Zstd compression failed: {}",
                            zstd_safe::get_error_name(code)
                        )
                    })?;
                let produced = out_buffer.as_slice();
                if !produced.is_empty() {
                    tx.send(Bytes::copy_from_slice(produced)).await?;
                }
            }
        }

        if let Some(size_info) = size_info {
            size_info.validate_size(received)?;
        }

        // Finish the frame: flush any internally buffered compressed data plus
        // the frame epilogue. `compress_stream2(ZSTD_e_end)` reports the bytes
        // still pending, so loop until it reports zero.
        let mut empty_in = InBuffer::around(&[]);
        loop {
            let mut out_buffer = OutBuffer::around(state.out_buf.as_mut_slice());
            let remaining = state
                .cctx
                .compress_stream2(
                    &mut out_buffer,
                    &mut empty_in,
                    zstd_safe::zstd_sys::ZSTD_EndDirective::ZSTD_e_end,
                )
                .map_err(|code| {
                    make_err!(
                        Code::Internal,
                        "Zstd compression failed: {}",
                        zstd_safe::get_error_name(code)
                    )
                })?;
            let produced = out_buffer.as_slice();
            if !produced.is_empty() {
                tx.send(Bytes::copy_from_slice(produced)).await?;
            }
            if remaining == 0 {
                break;
            }
        }
        drop(pooled);

        tx.send_eof()
            .err_tip(|| "Failed to send compressed download EOF")?;
        Ok(())
    }
}

struct PooledEncoder {
    inner: Arc<ZstdPoolInner>,
    state: Option<PooledEncoderState>,
    _permit: OwnedSemaphorePermit,
}

impl PooledEncoder {
    const fn state_mut(&mut self) -> &mut PooledEncoderState {
        self.state.as_mut().expect("pooled encoder state present")
    }
}

impl Drop for PooledEncoder {
    fn drop(&mut self) {
        // Return the encoder before `_permit` drops so the next woken FIFO
        // waiter immediately reuses this context instead of allocating one.
        if let Some(state) = self.state.take() {
            self.inner.return_encoder(state);
        }
    }
}

struct PooledDecoder {
    inner: Arc<ZstdPoolInner>,
    state: Option<PooledDecoderState>,
    _permit: OwnedSemaphorePermit,
}

impl PooledDecoder {
    const fn state_mut(&mut self) -> &mut PooledDecoderState {
        self.state.as_mut().expect("pooled decoder state present")
    }
}

impl Drop for PooledDecoder {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            self.inner.return_decoder(state);
        }
    }
}

fn compress_with_state(state: &mut PooledEncoderState, data: &[u8]) -> Result<Bytes, Error> {
    let bound = zstd_safe::compress_bound(data.len());
    let mut output = vec![0u8; bound];
    let written = state.cctx.compress2(&mut output, data).map_err(|code| {
        make_err!(
            Code::Internal,
            "Zstd compression failed: {}",
            zstd_safe::get_error_name(code)
        )
    })?;
    output.truncate(written);
    Ok(Bytes::from(output))
}

fn decompress_with_state(
    state: &mut PooledDecoderState,
    data: &[u8],
    expected_size: usize,
) -> Result<Bytes, Error> {
    // Decode incrementally so `expected_size` (which is attacker
    // controlled — it is the client's claimed digest size) can bound
    // the output without being trusted as an allocation size. We
    // reserve only `min(expected_size, ZSTD_DECOMPRESS_PREALLOC_CAP)`
    // and reject immediately if decoded bytes ever exceed `expected_size`.
    let mut output = Vec::with_capacity(expected_size.min(ZSTD_DECOMPRESS_PREALLOC_CAP));
    let mut in_buffer = InBuffer::around(data);
    let out_buf_len = state.out_buf.len();
    let mut frame_input_hint;
    loop {
        let mut out_buffer = OutBuffer::around(state.out_buf.as_mut_slice());
        frame_input_hint = state
            .dctx
            .decompress_stream(&mut out_buffer, &mut in_buffer)
            .map_err(|code| {
                make_err!(
                    Code::InvalidArgument,
                    "Zstd decompression failed: {}",
                    zstd_safe::get_error_name(code)
                )
            })?;
        let produced = out_buffer.as_slice();
        let output_was_full = produced.len() == out_buf_len;
        if !produced.is_empty() {
            let new_len = output
                .len()
                .checked_add(produced.len())
                .ok_or_else(|| make_err!(Code::InvalidArgument, "Decompressed size overflow"))?;
            if new_len > expected_size {
                return Err(make_err!(
                    Code::InvalidArgument,
                    "Decompressed size {} exceeds expected size {}",
                    new_len,
                    expected_size
                ));
            }
            output.extend_from_slice(produced);
        }
        if in_buffer.pos() == in_buffer.src.len() && (frame_input_hint == 0 || !output_was_full) {
            break;
        }
    }
    if frame_input_hint != 0 {
        return Err(make_err!(
            Code::InvalidArgument,
            "Zstd decompression failed: truncated frame"
        ));
    }
    if output.len() != expected_size {
        return Err(make_err!(
            Code::InvalidArgument,
            "Decompressed size {} does not match expected size {}",
            output.len(),
            expected_size
        ));
    }
    Ok(Bytes::from(output))
}

static GLOBAL_ZSTD_POOL: LazyLock<ZstdPool> =
    LazyLock::new(|| ZstdPool::new(ZstdPoolConfig::default()));

/// Returns the process-wide bounded ZSTD encoder/decoder pool.
#[must_use]
pub fn global_zstd_pool() -> &'static ZstdPool {
    &GLOBAL_ZSTD_POOL
}

/// Compress data using the specified wire compressor.
///
/// `data` is the raw (uncompressed) bytes from the store.
/// Returns the compressed bytes suitable for sending on the wire.
pub fn compress(data: Bytes, compressor_value: compressor::Value) -> Result<Bytes, Error> {
    global_zstd_pool().compress(data, compressor_value)
}

/// Compress data on the blocking pool if an encoder slot is immediately
/// available, returning `Ok(None)` when all encoders are busy so callers can
/// fall back to identity without stalling or parking blocking threads.
pub async fn try_compress_async(
    data: Bytes,
    compressor_value: compressor::Value,
) -> Result<Option<Bytes>, Error> {
    global_zstd_pool()
        .try_compress_async(data, compressor_value)
        .await
}

/// Decompress data using the specified wire compressor.
///
/// `data` is the compressed bytes received from the wire.
/// `expected_size` is the uncompressed size (from the client's digest). It is
/// the hard cap on the decompressed output, but never a direct allocation
/// hint: the buffer grows with the real decoded bytes so a small payload
/// claiming a huge size cannot force a large up-front allocation.
/// Returns the decompressed bytes suitable for storing.
pub fn decompress(
    data: &[u8],
    compressor_value: compressor::Value,
    expected_size: usize,
) -> Result<Bytes, Error> {
    global_zstd_pool().decompress(data, compressor_value, expected_size)
}

/// Decompress data asynchronously by acquiring a FIFO decoder permit before
/// dispatching to the blocking pool, preventing blocking-pool exhaustion under
/// heavy concurrent batch traffic.
pub async fn decompress_async(
    data: Bytes,
    compressor_value: compressor::Value,
    expected_size: usize,
) -> Result<Bytes, Error> {
    global_zstd_pool()
        .decompress_async(data, compressor_value, expected_size)
        .await
}

/// Decode a client's zstd wire stream into raw bytes on `tx`, asynchronously.
///
/// Like [`stream_encode_compressed_download`], this must not occupy a tokio
/// blocking-pool thread for the stream's lifetime: the input arrives at the
/// client's upload pace and `tx` drains at the store's write pace, so a
/// blocking implementation parks a pool thread on whichever side is slower
/// for as long as the upload lasts. The zstd frame is consumed incrementally
/// with the raw streaming API instead; per-chunk decode cost is bounded by
/// the channel chunk size, so it runs inline on the async runtime with
/// channel-native backpressure on both sides.
///
/// Validation semantics match the REAPI compressed-blobs contract: the
/// decoded byte count may never exceed the digest size (checked per chunk so
/// a decompression bomb is rejected as soon as it overshoots), the final
/// count must equal it exactly, and the decoded bytes must hash to `digest`.
pub async fn stream_decode_compressed_upload(
    compressed_rx: DropCloserReadHalf,
    wire_compressor: compressor::Value,
    digest: DigestInfo,
    digest_function: DigestHasherFunc,
    tx: DropCloserWriteHalf,
) -> Result<(), Error> {
    global_zstd_pool()
        .stream_decode_compressed_upload(
            compressed_rx,
            wire_compressor,
            digest,
            digest_function,
            tx,
        )
        .await
}

/// Encode a raw byte stream into a single zstd frame on `tx`, asynchronously.
///
/// This runs entirely on the async runtime and must never occupy a tokio
/// blocking-pool thread for the stream's lifetime: `tx` drains at the gRPC
/// client's pace, so a blocking implementation (blocking reads from `raw_rx`
/// plus `blocking_send` into `tx`) parks one pool thread per concurrent
/// compressed download until the client finishes. Enough concurrent downloads
/// with slow consumers then exhaust the blocking pool and starve every other
/// `spawn_blocking` user (filesystem store I/O, upload decode, credential
/// resolution). The zstd frame is instead produced incrementally with the raw
/// streaming API: the CPU cost per iteration is bounded by the channel chunk
/// size (small — micro/milliseconds), so it is acceptable inline on a worker
/// thread, and `tx.send(...).await` gives backpressure without a parked
/// thread.
///
/// The output is one well-formed zstd frame, identical in wire format to what
/// `zstd::stream::read::Encoder` produces (both drive `ZSTD_compressStream`
/// on a fresh `CCtx`).
pub async fn stream_encode_compressed_download(
    mut raw_rx: DropCloserReadHalf,
    wire_compressor: compressor::Value,
    compression_level: i32,
    tx: DropCloserWriteHalf,
) -> Result<(), Error> {
    stream_encode_compressed_download_from_reader(
        &mut raw_rx,
        wire_compressor,
        compression_level,
        tx,
    )
    .await
}

/// Encode a raw byte stream into a single zstd frame, borrowing the input
/// reader so a caller can continue draining it if the downstream consumer
/// finishes before the encoder does.
pub async fn stream_encode_compressed_download_from_reader(
    raw_rx: &mut DropCloserReadHalf,
    wire_compressor: compressor::Value,
    compression_level: i32,
    tx: DropCloserWriteHalf,
) -> Result<(), Error> {
    global_zstd_pool()
        .stream_encode_from_reader(raw_rx, wire_compressor, compression_level, tx, None)
        .await
}

/// Encode an upload without finishing the compressed frame or committing EOF
/// unless the uncompressed input satisfies its declared transfer size.
pub async fn stream_encode_compressed_upload_from_reader(
    raw_rx: &mut DropCloserReadHalf,
    wire_compressor: compressor::Value,
    compression_level: i32,
    tx: DropCloserWriteHalf,
    size_info: UploadSizeInfo,
) -> Result<(), Error> {
    global_zstd_pool()
        .stream_encode_from_reader(
            raw_rx,
            wire_compressor,
            compression_level,
            tx,
            Some(size_info),
        )
        .await
}
