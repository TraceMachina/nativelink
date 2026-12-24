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

use bytes::Bytes;
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::compressor;
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::wire_compression::{
    ZSTD_COMPRESSION_LEVEL, ZSTD_DECODER_MAX_WINDOW_LOG, ZstdPool, ZstdPoolConfig,
    stream_decode_compressed_upload, stream_encode_compressed_download,
};
use pretty_assertions::assert_eq;

fn make_content_with_digest(tag: u8, len: usize) -> (Bytes, DigestInfo) {
    let mut data = vec![0u8; len];
    for (i, b) in data.iter_mut().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let byte = match i % 8 {
            0..=4 => tag,
            5 => (i / 8) as u8,
            _ => (i / 4096) as u8,
        };
        *b = byte;
    }
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(&data);
    let digest = hasher.finalize_digest();
    (Bytes::from(data), digest)
}

async fn decode_chunks(
    frame: Bytes,
    split_at: usize,
    digest: DigestInfo,
) -> (Result<(), Error>, Result<usize, Error>) {
    let (mut compressed_tx, compressed_rx) = make_buf_channel_pair();
    let (decoded_tx, mut decoded_rx) = make_buf_channel_pair();
    let decode_fut = stream_decode_compressed_upload(
        compressed_rx,
        compressor::Value::Zstd,
        digest,
        DigestHasherFunc::Sha256,
        decoded_tx,
    );
    let feed_fut = async move {
        compressed_tx.send(frame.slice(0..split_at)).await?;
        if split_at < frame.len() {
            compressed_tx.send(frame.slice(split_at..)).await?;
        }
        compressed_tx.send_eof()
    };
    let pump_fut = async move {
        let mut total = 0usize;
        loop {
            let chunk = decoded_rx.recv().await?;
            if chunk.is_empty() {
                return Ok(total);
            }
            total += chunk.len();
        }
    };
    let (feed_result, decode_result, pump_result) = tokio::join!(feed_fut, decode_fut, pump_fut);
    feed_result.expect("feed must succeed");
    (decode_result, pump_result)
}

// Regression: a blob whose decompressed size is an exact multiple of the
// decoder output buffer (128KiB) made the final `run` fill the output
// exactly with `hint == 0` (frame done); the loop then polled the finished
// decoder once more, received the new-frame-header hint, and the EOF check
// misreported the complete stream as truncated.
#[nativelink_test]
async fn decode_accepts_exact_output_buffer_multiple() -> Result<(), Error> {
    let (content, digest) = make_content_with_digest(0xB2, 1024 * 1024);
    let frame =
        Bytes::from(zstd::bulk::compress(&content, ZSTD_COMPRESSION_LEVEL).expect("compress"));
    let (decode_result, pump_result) = decode_chunks(frame, 65536, digest).await;
    decode_result.expect("exact-multiple frame must decode");
    assert_eq!(pump_result.expect("pump"), content.len());
    Ok(())
}

// Encode -> decode round trip through the streaming codecs.
#[nativelink_test]
async fn stream_encode_decode_round_trip() -> Result<(), Error> {
    let (content, digest) = make_content_with_digest(0xC4, 300_000);
    let (mut raw_tx, raw_rx) = make_buf_channel_pair();
    let (compressed_tx, mut compressed_rx) = make_buf_channel_pair();
    let encode_fut = stream_encode_compressed_download(
        raw_rx,
        compressor::Value::Zstd,
        ZSTD_COMPRESSION_LEVEL,
        compressed_tx,
    );
    let content_for_send = content.clone();
    let send_fut = async move {
        raw_tx.send(content_for_send).await?;
        raw_tx.send_eof()
    };
    let collect_fut = async move {
        let mut frame = Vec::new();
        loop {
            let chunk = compressed_rx.recv().await?;
            if chunk.is_empty() {
                return Ok::<_, Error>(Bytes::from(frame));
            }
            frame.extend_from_slice(&chunk);
        }
    };
    let (send_result, encode_result, frame) = tokio::join!(send_fut, encode_fut, collect_fut);
    send_result.expect("send");
    encode_result.expect("encode");
    let frame = frame.expect("collect");

    let (decode_result, pump_result) = decode_chunks(frame, 1, digest).await;
    decode_result.expect("decode");
    assert_eq!(pump_result.expect("pump"), content.len());
    Ok(())
}

// A crafted zstd frame declaring a window larger than `decoder_max_window_log`
// must be rejected on both bulk and streaming decode paths so hostile headers
// cannot trigger 128 MiB per-decoder allocations.
#[nativelink_test]
async fn zstd_pool_recycles_and_rejects_oversized_window_log() -> Result<(), Error> {
    let pool = ZstdPool::new(ZstdPoolConfig {
        max_encoders: 2,
        max_decoders: 2,
        decoder_max_window_log: 16, // 64 KiB cap for deterministic test.
    });
    assert_eq!(pool.idle_encoders(), 0);
    assert_eq!(pool.idle_decoders(), 0);

    // Normal small payload succeeds and returns contexts to the pool.
    let small = Bytes::from_static(b"hello pooled zstd world");
    let compressed = pool.compress(small.clone(), compressor::Value::Zstd)?;
    assert_eq!(pool.idle_encoders(), 1);
    let decompressed = pool.decompress(&compressed, compressor::Value::Zstd, small.len())?;
    assert_eq!(decompressed, small);
    assert_eq!(pool.idle_decoders(), 1);

    // Build a frame with an explicit windowLog of 20 (1 MiB > 64 KiB cap) and a
    // payload large enough that libzstd writes windowLog=20 into the frame header.
    let (large_content, large_digest) = make_content_with_digest(0x7A, 256 * 1024);
    let mut cctx = zstd::zstd_safe::CCtx::create();
    cctx.set_parameter(zstd::zstd_safe::CParameter::WindowLog(20))
        .expect("set WindowLog");
    let mut oversized_frame = vec![0u8; zstd::zstd_safe::compress_bound(large_content.len())];
    let n = cctx
        .compress2(&mut oversized_frame, &large_content)
        .expect("compress oversized window frame");
    oversized_frame.truncate(n);

    // Bulk decode must reject with InvalidArgument.
    let bulk_err = pool
        .decompress(
            &oversized_frame,
            compressor::Value::Zstd,
            large_content.len(),
        )
        .expect_err("oversized windowLog must be rejected on bulk decode");
    assert_eq!(bulk_err.code, Code::InvalidArgument);

    // Streaming decode must also reject with InvalidArgument.
    let (mut compressed_tx, compressed_rx) = make_buf_channel_pair();
    let (decoded_tx, mut decoded_rx) = make_buf_channel_pair();
    let frame_bytes = Bytes::from(oversized_frame);
    let decode_fut = pool.stream_decode_compressed_upload(
        compressed_rx,
        compressor::Value::Zstd,
        large_digest,
        DigestHasherFunc::Sha256,
        decoded_tx,
    );
    let feed_fut = async move {
        drop(compressed_tx.send(frame_bytes).await);
        drop(compressed_tx.send_eof());
    };
    let drain_fut = async move {
        while let Ok(chunk) = decoded_rx.recv().await {
            if chunk.is_empty() {
                break;
            }
        }
    };
    let ((), decode_res, ()) = tokio::join!(feed_fut, decode_fut, drain_fut);
    let stream_err = decode_res.expect_err("oversized windowLog must be rejected on stream decode");
    assert_eq!(stream_err.code, Code::InvalidArgument);

    // Default cap is 23 (8 MiB), so a 20-bit window frame succeeds under default cap.
    assert_eq!(ZSTD_DECODER_MAX_WINDOW_LOG, 23);
    Ok(())
}

// Regression test: sync (`compress`/`decompress`) and async (`stream_*`)
// callers must share the same concurrency limit so combined active codecs
// never exceed `max_encoders` or `max_decoders`.
#[nativelink_test]
async fn zstd_pool_enforces_unified_sync_and_async_concurrency_limit() -> Result<(), Error> {
    use core::sync::atomic::{AtomicBool, Ordering};
    use core::time::Duration;
    use std::sync::Arc;

    let pool = Arc::new(ZstdPool::new(ZstdPoolConfig {
        max_encoders: 1,
        max_decoders: 1,
        decoder_max_window_log: ZSTD_DECODER_MAX_WINDOW_LOG,
    }));

    // --- Decoders: async stream holds the sole slot; sync decompress must wait ---
    let (content, digest) = make_content_with_digest(0x55, 16 * 1024);
    let frame = pool.compress(content.clone(), compressor::Value::Zstd)?;

    let (mut compressed_tx, compressed_rx) = make_buf_channel_pair();
    let (decoded_tx, mut decoded_rx) = make_buf_channel_pair();
    let pool_for_async = Arc::clone(&pool);
    let decode_task = tokio::spawn(async move {
        pool_for_async
            .stream_decode_compressed_upload(
                compressed_rx,
                compressor::Value::Zstd,
                digest,
                DigestHasherFunc::Sha256,
                decoded_tx,
            )
            .await
    });
    let drain_task = tokio::spawn(async move {
        while let Ok(chunk) = decoded_rx.recv().await {
            if chunk.is_empty() {
                break;
            }
        }
    });

    // Wait until the async decoder has acquired the single decoder slot.
    while pool.active_decoders() < 1 {
        tokio::task::yield_now().await;
    }
    assert_eq!(pool.active_decoders(), 1);

    let sync_started = Arc::new(AtomicBool::new(false));
    let sync_finished = Arc::new(AtomicBool::new(false));
    let pool_for_sync = Arc::clone(&pool);
    let frame_for_sync = frame.clone();
    let expected_len = content.len();
    let started_clone = Arc::clone(&sync_started);
    let finished_clone = Arc::clone(&sync_finished);
    let sync_thread = std::thread::spawn(move || {
        started_clone.store(true, Ordering::SeqCst);
        let res = pool_for_sync.decompress(&frame_for_sync, compressor::Value::Zstd, expected_len);
        finished_clone.store(true, Ordering::SeqCst);
        res
    });

    while !sync_started.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        !sync_finished.load(Ordering::SeqCst),
        "sync decompress bypassed async decoder concurrency limit"
    );
    assert_eq!(pool.active_decoders(), 1);

    // Release the async decoder by completing its stream.
    compressed_tx.send(frame).await?;
    compressed_tx.send_eof()?;
    decode_task.await.expect("decode task join")?;
    drain_task.await.expect("drain task join");

    let sync_decoded = sync_thread.join().expect("sync decoder thread join")?;
    assert_eq!(sync_decoded, content);
    assert_eq!(pool.active_decoders(), 0);
    assert_eq!(pool.idle_decoders(), 1);

    // --- Encoders: async stream holds the sole slot; sync compress must wait ---
    let (mut raw_tx, mut raw_rx) = make_buf_channel_pair();
    let (enc_tx, mut enc_rx) = make_buf_channel_pair();
    let pool_for_enc = Arc::clone(&pool);
    let encode_task = tokio::spawn(async move {
        pool_for_enc
            .stream_encode_from_reader(
                &mut raw_rx,
                compressor::Value::Zstd,
                ZSTD_COMPRESSION_LEVEL,
                enc_tx,
                None,
            )
            .await
    });
    let enc_drain = tokio::spawn(async move {
        while let Ok(chunk) = enc_rx.recv().await {
            if chunk.is_empty() {
                break;
            }
        }
    });

    while pool.active_encoders() < 1 {
        tokio::task::yield_now().await;
    }
    assert_eq!(pool.active_encoders(), 1);

    let enc_started = Arc::new(AtomicBool::new(false));
    let enc_finished = Arc::new(AtomicBool::new(false));
    let pool_for_sync_enc = Arc::clone(&pool);
    let content_for_sync_enc = content.clone();
    let enc_started_clone = Arc::clone(&enc_started);
    let enc_finished_clone = Arc::clone(&enc_finished);
    let sync_enc_thread = std::thread::spawn(move || {
        enc_started_clone.store(true, Ordering::SeqCst);
        let res = pool_for_sync_enc.compress(content_for_sync_enc, compressor::Value::Zstd);
        enc_finished_clone.store(true, Ordering::SeqCst);
        res
    });

    while !enc_started.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        !enc_finished.load(Ordering::SeqCst),
        "sync compress bypassed async encoder concurrency limit"
    );
    assert_eq!(pool.active_encoders(), 1);

    raw_tx.send(content).await?;
    raw_tx.send_eof()?;
    encode_task.await.expect("encode task join")?;
    enc_drain.await.expect("encode drain join");

    let sync_encoded = sync_enc_thread.join().expect("sync encoder thread join")?;
    assert!(!sync_encoded.is_empty());
    assert_eq!(pool.active_encoders(), 0);
    assert_eq!(pool.idle_encoders(), 1);
    Ok(())
}
