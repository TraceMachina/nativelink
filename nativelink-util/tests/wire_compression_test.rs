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

// Covers the async-waiter side of the semaphore:
// 1. A streaming decoder waits while the sole slot is held by another stream.
// 2. Dropping/aborting a queued waiting stream while another stream is queued
//    behind it does not lose the wakeup; the remaining waiter acquires the slot
//    once the holder finishes.
#[nativelink_test]
async fn zstd_pool_stream_waits_for_held_slot_and_recovers_after_cancelled_waiter()
-> Result<(), Error> {
    use core::time::Duration;
    use std::sync::Arc;

    let pool = Arc::new(ZstdPool::new(ZstdPoolConfig {
        max_encoders: 1,
        max_decoders: 1,
        decoder_max_window_log: ZSTD_DECODER_MAX_WINDOW_LOG,
    }));
    let (content, digest) = make_content_with_digest(0x66, 16 * 1024);
    let frame = pool.compress(content, compressor::Value::Zstd)?;

    // Stream A holds the single decoder slot.
    let (mut tx_a, rx_a) = make_buf_channel_pair();
    let (out_tx_a, mut out_rx_a) = make_buf_channel_pair();
    let pool_a = Arc::clone(&pool);
    let task_a = tokio::spawn(async move {
        pool_a
            .stream_decode_compressed_upload(
                rx_a,
                compressor::Value::Zstd,
                digest,
                DigestHasherFunc::Sha256,
                out_tx_a,
            )
            .await
    });
    let drain_a = tokio::spawn(async move {
        while let Ok(chunk) = out_rx_a.recv().await {
            if chunk.is_empty() {
                break;
            }
        }
    });
    while pool.active_decoders() < 1 {
        tokio::task::yield_now().await;
    }

    // Stream B queues behind A, then Stream C queues behind B.
    let (mut tx_b, rx_b) = make_buf_channel_pair();
    let (out_tx_b, out_rx_b) = make_buf_channel_pair();
    let pool_b = Arc::clone(&pool);
    let task_b = tokio::spawn(async move {
        pool_b
            .stream_decode_compressed_upload(
                rx_b,
                compressor::Value::Zstd,
                digest,
                DigestHasherFunc::Sha256,
                out_tx_b,
            )
            .await
    });
    // Yield so B registers in the semaphore queue before C.
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!task_b.is_finished());

    let (mut tx_c, rx_c) = make_buf_channel_pair();
    let (out_tx_c, mut out_rx_c) = make_buf_channel_pair();
    let pool_c = Arc::clone(&pool);
    let task_c = tokio::spawn(async move {
        pool_c
            .stream_decode_compressed_upload(
                rx_c,
                compressor::Value::Zstd,
                digest,
                DigestHasherFunc::Sha256,
                out_tx_c,
            )
            .await
    });
    let drain_c = tokio::spawn(async move {
        while let Ok(chunk) = out_rx_c.recv().await {
            if chunk.is_empty() {
                break;
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!task_c.is_finished());
    assert_eq!(pool.active_decoders(), 1);

    // Abort the middle waiting stream (B) while A still holds the slot.
    task_b.abort();
    drop(task_b.await);
    drop(tx_b.send_eof());
    drop(out_rx_b);

    // Feed C's input now so once it acquires the slot it completes immediately.
    tx_c.send(frame.clone()).await?;
    tx_c.send_eof()?;
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(
        !task_c.is_finished(),
        "stream C must still wait while stream A holds the sole decoder slot"
    );

    // Finish A; C must be woken cleanly even though B ahead of it was dropped.
    tx_a.send(frame).await?;
    tx_a.send_eof()?;
    task_a.await.expect("task A join")?;
    drain_a.await.expect("drain A join");

    tokio::time::timeout(Duration::from_secs(2), task_c)
        .await
        .expect("stream C must wake after cancelled waiter B and holder A")
        .expect("task C join")?;
    drain_c.await.expect("drain C join");
    assert_eq!(pool.active_decoders(), 0);
    assert_eq!(pool.idle_decoders(), 1);
    Ok(())
}

// Regression test for blocking-pool deadlock: when all codec slots are held by
// streaming RPCs and far more batch requests than blocking-pool threads are
// queued, `decompress_async` must wait on the async semaphore BEFORE entering
// `spawn_blocking` (leaving blocking threads free for FilesystemStore I/O),
// and `try_compress_async` must return `Ok(None)` immediately so BatchReadBlobs
// can fall back to identity without stalling.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "needs a dedicated runtime with a small blocking pool to test starvation deterministically"
)]
fn zstd_pool_async_batch_does_not_starve_blocking_pool_and_falls_back_on_read() {
    use core::time::Duration;
    use std::sync::Arc;

    const MAX_BLOCKING_THREADS: usize = 4;
    const QUEUED_BATCH_ITEMS: usize = 32;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(MAX_BLOCKING_THREADS)
        .enable_all()
        .build()
        .expect("build runtime");

    runtime.block_on(async {
        let pool = Arc::new(ZstdPool::new(ZstdPoolConfig {
            max_encoders: 2,
            max_decoders: 2,
            decoder_max_window_log: ZSTD_DECODER_MAX_WINDOW_LOG,
        }));
        let (content, digest) = make_content_with_digest(0x77, 16 * 1024);
        let frame = pool
            .compress(content.clone(), compressor::Value::Zstd)
            .expect("compress fixture");

        // Hold both encoder slots and both decoder slots with streaming tasks.
        let mut enc_holders = Vec::new();
        let mut dec_holders = Vec::new();
        for _ in 0..2 {
            let (raw_tx, mut raw_rx) = make_buf_channel_pair();
            let (comp_tx, mut comp_rx) = make_buf_channel_pair();
            let p = Arc::clone(&pool);
            let t = tokio::spawn(async move {
                p.stream_encode_from_reader(
                    &mut raw_rx,
                    compressor::Value::Zstd,
                    ZSTD_COMPRESSION_LEVEL,
                    comp_tx,
                    None,
                )
                .await
            });
            let d = tokio::spawn(async move {
                while let Ok(chunk) = comp_rx.recv().await {
                    if chunk.is_empty() {
                        break;
                    }
                }
            });
            enc_holders.push((raw_tx, t, d));

            let (in_tx, in_rx) = make_buf_channel_pair();
            let (out_tx, mut out_rx) = make_buf_channel_pair();
            let p = Arc::clone(&pool);
            let t = tokio::spawn(async move {
                p.stream_decode_compressed_upload(
                    in_rx,
                    compressor::Value::Zstd,
                    digest,
                    DigestHasherFunc::Sha256,
                    out_tx,
                )
                .await
            });
            let d = tokio::spawn(async move {
                while let Ok(chunk) = out_rx.recv().await {
                    if chunk.is_empty() {
                        break;
                    }
                }
            });
            dec_holders.push((in_tx, t, d));
        }

        while pool.active_encoders() < 2 || pool.active_decoders() < 2 {
            tokio::task::yield_now().await;
        }

        // With both encoders held, `try_compress_async` must immediately
        // report busy (`Ok(None)`) so BatchReadBlobs falls back to identity.
        let busy_compress = tokio::time::timeout(
            Duration::from_secs(1),
            pool.try_compress_async(content.clone(), compressor::Value::Zstd),
        )
        .await
        .expect("try_compress_async must not stall when encoders are busy")
        .expect("try_compress_async result");
        assert_eq!(busy_compress, None);

        // Queue 8x more `decompress_async` calls than blocking-pool threads.
        let mut batch_tasks = Vec::with_capacity(QUEUED_BATCH_ITEMS);
        for _ in 0..QUEUED_BATCH_ITEMS {
            let p = Arc::clone(&pool);
            let f = frame.clone();
            let expected_len = content.len();
            batch_tasks.push(tokio::spawn(async move {
                p.decompress_async(f, compressor::Value::Zstd, expected_len)
                    .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;

        // A `spawn_blocking` sentinel (representing FilesystemStore reading the
        // next chunk for the active streams) must execute immediately instead
        // of deadlocking behind the 32 queued batch decompress tasks.
        let sentinel = tokio::time::timeout(
            Duration::from_secs(2),
            nativelink_util::spawn_blocking!("blocking_pool_sentinel", || 42usize),
        )
        .await
        .expect("blocking pool must not be starved by queued decompress_async tasks")
        .expect("sentinel join");
        assert_eq!(sentinel, 42);

        // Release all held streams and verify every queued batch task completes.
        for (mut raw_tx, t, d) in enc_holders {
            raw_tx.send(content.clone()).await.expect("send raw");
            raw_tx.send_eof().expect("eof raw");
            t.await.expect("enc join").expect("enc ok");
            d.await.expect("enc drain");
        }
        for (mut in_tx, t, d) in dec_holders {
            in_tx.send(frame.clone()).await.expect("send frame");
            in_tx.send_eof().expect("eof frame");
            t.await.expect("dec join").expect("dec ok");
            d.await.expect("dec drain");
        }

        for task in batch_tasks {
            let out = tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("queued decompress_async must finish once slots free")
                .expect("batch join")
                .expect("batch decompress ok");
            assert_eq!(out, content);
        }

        // Now that encoders are free, `try_compress_async` compresses normally.
        let free_compress = pool
            .try_compress_async(content.clone(), compressor::Value::Zstd)
            .await
            .expect("try_compress_async ok");
        assert!(free_compress.is_some());
        assert_eq!(pool.active_encoders(), 0);
        assert_eq!(pool.active_decoders(), 0);
    });
}
