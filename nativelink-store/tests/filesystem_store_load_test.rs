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

//! Adversarial load and stress test suite for `FilesystemStore` across local,
//! `tmpfs`, parallel (Lustre, `CephFS`, `GPFS`, `BeeGFS`, WEKA), and network
//! (NFS, FUSE, SMB) profiles, including multi-node `shared_storage` mode.
//!
//! Set `NL_LOADTEST_SCALE=<N>` (default `1`, max `20`) to multiply workload
//! volume for heavy soak testing.

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use nativelink_config::stores::{EvictionPolicy, FilesystemSpec, FilesystemType};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_store::filesystem_store::{
    DIGEST_FOLDER_SHARED_V2, DIGEST_FOLDER_V2, FileEntryImpl, FilesystemStore, make_temp_key,
};
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::{DigestInfo, fs, make_temp_path};
use nativelink_util::spawn;
use nativelink_util::store_trait::{StoreDriver, StoreKey, StoreLike, UploadSizeInfo};
use parking_lot::{Mutex, RwLock};
use pretty_assertions::assert_eq;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Barrier;
use tokio::task::JoinSet;
use tracing::info;

const AC_PAYLOAD_MAGIC: u32 = 0xAC5A_11DE;

fn load_scale() -> usize {
    std::env::var("NL_LOADTEST_SCALE")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .map_or(1, |v| v.clamp(1, 20))
}

#[derive(Default)]
struct LatencyRecorder {
    samples_us: Mutex<Vec<u64>>,
    bytes: AtomicU64,
    ops: AtomicU64,
}

impl LatencyRecorder {
    fn record(&self, elapsed: Duration, byte_count: u64) {
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.samples_us.lock().push(micros);
        self.bytes.fetch_add(byte_count, Ordering::Relaxed);
        self.ops.fetch_add(1, Ordering::Relaxed);
    }

    fn summary(&self, label: &str, wall: Duration) -> String {
        let mut samples = self.samples_us.lock().clone();
        samples.sort_unstable();
        let at = |pct: usize| -> u64 {
            if samples.is_empty() {
                0
            } else {
                let idx = (samples.len() - 1) * pct / 100;
                samples[idx]
            }
        };
        let ops = self.ops.load(Ordering::Relaxed);
        let bytes = self.bytes.load(Ordering::Relaxed);
        let wall_secs = wall.as_secs_f64().max(1e-6);
        let ops_per_sec = (ops as f64) / wall_secs;
        let mib_per_sec = (bytes as f64) / (1024.0 * 1024.0) / wall_secs;
        format!(
            "{label}: ops={ops} ({ops_per_sec:.0} ops/s) throughput={mib_per_sec:.1} MiB/s p50={}us p95={}us p99={}us max={}us",
            at(50),
            at(95),
            at(99),
            at(100),
        )
    }
}

/// Deterministic blob whose digest is its genuine SHA-256 hash.
fn make_blob(seed: u64, id: u64, len: usize) -> (DigestInfo, Bytes) {
    let mut rng = SmallRng::seed_from_u64(seed ^ id.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut data = vec![0u8; len];
    rng.fill(&mut data[..]);
    let hash: [u8; 32] = Sha256::digest(&data).into();
    let digest = DigestInfo::new(hash, len as u64);
    (digest, Bytes::from(data))
}

fn verify_blob_sha256(digest: &DigestInfo, bytes: &[u8]) {
    assert_eq!(
        bytes.len() as u64,
        digest.size_bytes(),
        "blob length mismatch for {digest}"
    );
    let actual: [u8; 32] = Sha256::digest(bytes).into();
    assert_eq!(
        actual.as_slice(),
        digest.packed_hash().as_slice(),
        "SHA-256 content corruption detected for {digest}"
    );
}

/// Builds a self-verifying mutable Action Cache payload:
/// `[magic: u32][node_id: u32][seq: u64][body_len: u32][body][sha256(header+body): 32B]`.
/// Any torn write or mixed read immediately fails validation.
fn make_ac_payload(node_id: u32, seq: u64, body_len: usize) -> Bytes {
    let mut rng = SmallRng::seed_from_u64(
        u64::from(node_id).wrapping_mul(0x517C_C1B7_2722_0A95) ^ seq.rotate_left(17),
    );
    let mut buf = BytesMut::with_capacity(20 + body_len + 32);
    buf.extend_from_slice(&AC_PAYLOAD_MAGIC.to_le_bytes());
    buf.extend_from_slice(&node_id.to_le_bytes());
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(
        &u32::try_from(body_len)
            .expect("body_len fits in u32")
            .to_le_bytes(),
    );
    let body_start = buf.len();
    buf.resize(body_start + body_len, 0);
    rng.fill(&mut buf[body_start..]);
    let trailer: [u8; 32] = Sha256::digest(&buf).into();
    buf.extend_from_slice(&trailer);
    buf.freeze()
}

fn verify_ac_payload(bytes: &[u8]) {
    assert!(
        bytes.len() >= 52,
        "truncated AC payload: {} bytes",
        bytes.len()
    );
    let magic = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    assert_eq!(magic, AC_PAYLOAD_MAGIC, "corrupt AC magic header");
    let body_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
    assert_eq!(
        bytes.len(),
        20 + body_len + 32,
        "torn AC payload length: got {} expected {}",
        bytes.len(),
        20 + body_len + 32
    );
    let expected_trailer: [u8; 32] = Sha256::digest(&bytes[..20 + body_len]).into();
    assert_eq!(
        &bytes[20 + body_len..],
        &expected_trailer,
        "AC payload SHA-256 trailer mismatch (torn/corrupted read)"
    );
}

async fn upload_streamed(
    store: &Arc<FilesystemStore<FileEntryImpl>>,
    key: StoreKey<'_>,
    data: Bytes,
    chunk_size: usize,
) -> Result<(), Error> {
    let (mut tx, rx) = make_buf_channel_pair();
    let total = data.len() as u64;
    let send_fut = async move {
        let mut offset = 0;
        while offset < data.len() {
            let end = (offset + chunk_size).min(data.len());
            tx.send(data.slice(offset..end)).await?;
            offset = end;
        }
        tx.send_eof()
    };
    let store_ref = store.clone();
    let owned_key = key.into_owned();
    let recv_fut = async move {
        store_ref
            .update(owned_key, rx, UploadSizeInfo::ExactSize(total))
            .await
    };
    let (send_res, recv_res) = tokio::join!(send_fut, recv_fut);
    send_res?;
    let written = recv_res?;
    assert_eq!(written, total);
    Ok(())
}

async fn wait_for_open_files(baseline_open_files: usize) {
    // Yield until background drop tasks finish closing any temporary handles.
    for _ in 0..500 {
        if fs::get_open_files_for_test() <= baseline_open_files {
            return;
        }
        tokio::task::yield_now().await;
    }
}

/// Counts regular files recursively under `dir` (ignoring missing directories).
fn count_files_recursive(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_dir() {
                total += count_files_recursive(&path);
            } else if meta.is_file() {
                total += 1;
            }
        }
    }
    total
}

/// Scenario 1: 8-node shared Lustre stampede with concurrent hot-key thundering
/// herds, mixed CAS + mutable AC (both string and digest keys), aggressive
/// local LRU eviction churn, executable variant hardlinking + leasing,
/// external Robinhood-style GC storms, and rolling peer node restarts.
#[nativelink_test]
async fn loadtest_shared_lustre_cluster_stampede_gc_and_rolling_restarts() -> Result<(), Error> {
    const NODE_COUNT: usize = 8;

    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();

    let content_path = make_temp_path("load_lustre_shared_content");
    let temp_path = make_temp_path("load_lustre_shared_temp");

    let make_node_spec = |aggressive_eviction: bool| FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Lustre,
        shared_storage: true,
        max_concurrent_writes: 32,
        eviction_policy: Some(if aggressive_eviction {
            EvictionPolicy {
                max_count: 8,
                max_bytes: 128 * 1024,
                evict_bytes: 32 * 1024,
                ..Default::default()
            }
        } else {
            EvictionPolicy {
                max_count: 256,
                ..Default::default()
            }
        }),
        ..Default::default()
    };

    let mut node_slots: Vec<Arc<RwLock<Arc<FilesystemStore<FileEntryImpl>>>>> =
        Vec::with_capacity(NODE_COUNT);
    for idx in 0..NODE_COUNT {
        let store = FilesystemStore::<FileEntryImpl>::new(&make_node_spec(idx >= 4)).await?;
        node_slots.push(Arc::new(RwLock::new(store)));
    }
    let nodes = Arc::new(node_slots);

    // Pre-generate test datasets:
    // - 16 hot CAS blobs hammered simultaneously by all writers/readers/execs
    // - 48 * scale persistent unique CAS blobs (64B .. 256 KiB)
    // - 24 * scale GC-eligible CAS blobs that the Robinhood chaos task will unlink
    let hot_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..16u64)
            .map(|i| {
                let len = if i % 4 == 0 {
                    64 * 1024 + (usize::try_from(i).unwrap() * 137)
                } else {
                    1024 + (usize::try_from(i).unwrap() * 511)
                };
                make_blob(0x1111_2222, i, len)
            })
            .collect(),
    );
    let persistent_count = 48 * scale;
    let persistent_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..persistent_count)
            .map(|i| {
                let len = match i % 5 {
                    0 => 17,
                    1 => 4096,
                    2 => 33_333,
                    3 => 131_072,
                    _ => 262_144,
                };
                make_blob(0x3333_4444, i as u64, len)
            })
            .collect(),
    );
    let gc_count = 24 * scale;
    let gc_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..gc_count)
            .map(|i| make_blob(0x5555_6666, i as u64, 4096 + (i * 97)))
            .collect(),
    );
    // Seed GC blobs and initial AC values before launching chaos.
    {
        let seed_node = nodes[0].read().clone();
        for (digest, data) in gc_blobs.iter() {
            seed_node.update_oneshot(*digest, data.clone()).await?;
        }
        for i in 0..4u32 {
            let payload = make_ac_payload(0, u64::from(i), 256);
            seed_node
                .update_oneshot(StoreKey::new_str(&format!("ac-str-{i}")), payload.clone())
                .await?;
            // AC digest whose declared size (999) deliberately differs from the
            // ActionResult payload length to verify shared AC semantics.
            let ac_digest = DigestInfo::new([0xA0 + u8::try_from(i).unwrap(); 32], 999);
            seed_node.update_oneshot(ac_digest, payload).await?;
        }
    }

    // Hold a live in-flight temp file on Node 0 and an executable variant on
    // Node 1 across the entire rolling-restart storm.
    let node0 = nodes[0].read().clone();
    let (pinned_temp_entry, pinned_temp_slot, pinned_temp_path) = node0
        .make_temp_file(make_temp_key(&hot_blobs[0].0.into()))
        .await?;
    node0
        .update_oneshot(hot_blobs[0].0, hot_blobs[0].1.clone())
        .await?;
    let node1 = nodes[1].read().clone();
    node1.lease_digest(&hot_blobs[0].0);
    #[cfg(target_family = "unix")]
    let pinned_exec_source = node1.get_executable_source(&hot_blobs[0].0).await?;

    let write_stats = Arc::new(LatencyRecorder::default());
    let read_stats = Arc::new(LatencyRecorder::default());
    let has_stats = Arc::new(LatencyRecorder::default());
    let gc_deleted_count = Arc::new(AtomicU64::new(0));
    let restarts_completed = Arc::new(AtomicU64::new(0));
    let stop_chaos = Arc::new(AtomicBool::new(false));

    let writer_tasks = 16usize;
    let ac_writer_tasks = 8usize;
    let reader_tasks = 16usize;
    let exec_tasks = 8usize;
    let total_barrier_participants = writer_tasks + ac_writer_tasks + reader_tasks + exec_tasks + 2; // + GC + Restarter
    let start_barrier = Arc::new(Barrier::new(total_barrier_participants));

    let mut workers = JoinSet::new();

    // 1) 16 CAS stampede writers (hot duplicates + unique persistent blobs across all 8 nodes).
    for worker_id in 0..writer_tasks {
        let nodes = nodes.clone();
        let hot_blobs = hot_blobs.clone();
        let persistent_blobs = persistent_blobs.clone();
        let write_stats = write_stats.clone();
        let barrier = start_barrier.clone();
        let whole_file_dir = temp_path.clone();
        workers.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(1000 + worker_id as u64);

            // Thundering herd: every writer uploads all 16 hot blobs via varied APIs.
            for (idx, (digest, data)) in hot_blobs.iter().enumerate() {
                let node = nodes[(worker_id + idx) % NODE_COUNT].read().clone();
                let t0 = Instant::now();
                match (worker_id + idx) % 3 {
                    0 => node.update_oneshot(*digest, data.clone()).await?,
                    1 => upload_streamed(&node, (*digest).into(), data.clone(), 8192).await?,
                    _ => {
                        let tmp = format!(
                            "{whole_file_dir}/wf-{worker_id}-{idx}-{}",
                            uuid::Uuid::new_v4()
                        );
                        let mut f = fs::create_file(&tmp).await?;
                        f.write_all(data).await?;
                        let (written, _) = node
                            .update_with_whole_file(
                                *digest,
                                tmp.into(),
                                f,
                                UploadSizeInfo::ExactSize(data.len() as u64),
                            )
                            .await?;
                        assert_eq!(written, data.len() as u64);
                    }
                }
                write_stats.record(t0.elapsed(), data.len() as u64);
            }

            // Partition persistent blobs across writers; upload each once.
            for (idx, (digest, data)) in persistent_blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % writer_tasks == worker_id)
            {
                let node = nodes[rng.random_range(0..NODE_COUNT)].read().clone();
                let t0 = Instant::now();
                if idx % 2 == 0 {
                    node.update_oneshot(*digest, data.clone()).await?;
                } else {
                    upload_streamed(&node, (*digest).into(), data.clone(), 16 * 1024).await?;
                }
                write_stats.record(t0.elapsed(), data.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    // 2) 8 Mutable AC writers hammering shared string + digest AC keys with variable lengths.
    for worker_id in 0..ac_writer_tasks {
        let nodes = nodes.clone();
        let write_stats = write_stats.clone();
        let barrier = start_barrier.clone();
        let rounds = 20 * scale;
        workers.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(2000 + worker_id as u64);
            for seq in 0..rounds {
                let slot = rng.random_range(0..4u32);
                let body_len = rng.random_range(64..=16_384);
                let payload =
                    make_ac_payload(u32::try_from(worker_id).unwrap(), seq as u64, body_len);
                let node = nodes[rng.random_range(0..NODE_COUNT)].read().clone();
                let t0 = Instant::now();
                if seq % 2 == 0 {
                    node.update_oneshot(
                        StoreKey::new_str(&format!("ac-str-{slot}")),
                        payload.clone(),
                    )
                    .await?;
                } else {
                    let ac_digest = DigestInfo::new([0xA0 + u8::try_from(slot).unwrap(); 32], 999);
                    node.update_oneshot(ac_digest, payload.clone()).await?;
                }
                write_stats.record(t0.elapsed(), payload.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    // 3) 16 Concurrent readers + batched `has_with_results` across all 8 nodes.
    for worker_id in 0..reader_tasks {
        let nodes = nodes.clone();
        let hot_blobs = hot_blobs.clone();
        let persistent_blobs = persistent_blobs.clone();
        let gc_blobs = gc_blobs.clone();
        let read_stats = read_stats.clone();
        let has_stats = has_stats.clone();
        let barrier = start_barrier.clone();
        let rounds = 35 * scale;
        workers.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(3000 + worker_id as u64);
            let missing_digest = DigestInfo::new([0xEE; 32], 1234);

            for round in 0..rounds {
                let node = nodes[rng.random_range(0..NODE_COUNT)].read().clone();

                // Batched `has_with_results` mixing hot, persistent, GC, AC, and absent keys.
                let mut batch_keys: Vec<StoreKey<'static>> = Vec::with_capacity(24);
                for _ in 0..6 {
                    batch_keys.push(hot_blobs[rng.random_range(0..hot_blobs.len())].0.into());
                }
                for _ in 0..6 {
                    batch_keys.push(
                        persistent_blobs[rng.random_range(0..persistent_blobs.len())]
                            .0
                            .into(),
                    );
                }
                for _ in 0..6 {
                    batch_keys.push(gc_blobs[rng.random_range(0..gc_blobs.len())].0.into());
                }
                batch_keys.push(StoreKey::new_str("ac-str-0").into_owned());
                batch_keys.push(DigestInfo::new([0xA0; 32], 999).into());
                batch_keys.push(missing_digest.into());
                let mut results = vec![None; batch_keys.len()];
                let t0 = Instant::now();
                node.has_with_results(&batch_keys, &mut results).await?;
                has_stats.record(t0.elapsed(), 0);
                assert_eq!(
                    results.last().copied().flatten(),
                    None,
                    "never-uploaded digest must report None"
                );

                // Verify a hot blob (full or random range read).
                let (hot_digest, hot_bytes) = &hot_blobs[rng.random_range(0..hot_blobs.len())];
                let t0 = Instant::now();
                if round % 3 == 0 {
                    let offset = rng.random_range(0..hot_bytes.len() / 2);
                    let len = rng.random_range(1..=(hot_bytes.len() - offset));
                    match node
                        .get_part_unchunked(*hot_digest, offset as u64, Some(len as u64))
                        .await
                    {
                        Ok(slice) => {
                            assert_eq!(slice.as_ref(), &hot_bytes[offset..offset + len]);
                            read_stats.record(t0.elapsed(), slice.len() as u64);
                        }
                        // Before writers finish seeding hot_blobs[1..], NotFound is expected.
                        Err(err) if err.code == Code::NotFound => {}
                        Err(err) => return Err(err),
                    }
                } else {
                    match node.get_part_unchunked(*hot_digest, 0, None).await {
                        Ok(got) => {
                            verify_blob_sha256(hot_digest, &got);
                            read_stats.record(t0.elapsed(), got.len() as u64);
                        }
                        Err(err) if err.code == Code::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }

                // Read a GC-eligible blob: must either return exact valid bytes OR clean NotFound.
                let (gc_digest, _) = &gc_blobs[rng.random_range(0..gc_blobs.len())];
                let t0 = Instant::now();
                match node.get_part_unchunked(*gc_digest, 0, None).await {
                    Ok(got) => {
                        verify_blob_sha256(gc_digest, &got);
                        read_stats.record(t0.elapsed(), got.len() as u64);
                    }
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => {
                        return Err(err.append("GC-raced read returned non-NotFound error"));
                    }
                }

                // Read mutable AC keys and verify zero torn/corrupt reads!
                let slot = rng.random_range(0..4u32);
                let ac_str_bytes = node
                    .get_part_unchunked(StoreKey::new_str(&format!("ac-str-{slot}")), 0, None)
                    .await?;
                verify_ac_payload(&ac_str_bytes);
                let ac_dig_bytes = node
                    .get_part_unchunked(
                        DigestInfo::new([0xA0 + u8::try_from(slot).unwrap(); 32], 999),
                        0,
                        None,
                    )
                    .await?;
                verify_ac_payload(&ac_dig_bytes);
            }
            Ok::<_, Error>(())
        });
    }

    // 4) 8 Executable-variant stressors (hardlink/read + lease_digest across nodes).
    for worker_id in 0..exec_tasks {
        let nodes = nodes.clone();
        let hot_blobs = hot_blobs.clone();
        let barrier = start_barrier.clone();
        let rounds = 15 * scale;
        workers.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(4000 + worker_id as u64);
            for _ in 0..rounds {
                let node = nodes[rng.random_range(0..NODE_COUNT)].read().clone();
                let batch_digests = [
                    hot_blobs[0].0,
                    hot_blobs[rng.random_range(0..hot_blobs.len())].0,
                ];
                for d in &batch_digests {
                    node.lease_digest(d);
                }
                let sources = node.get_executable_sources(&batch_digests).await;
                for (digest, res) in batch_digests.iter().zip(sources) {
                    match res {
                        Ok(source) => {
                            let bytes = std::fs::read(source.path())?;
                            verify_blob_sha256(digest, &bytes);
                        }
                        // Non-zero hot blobs may not be uploaded yet on first tick.
                        Err(err) if err.code == Code::NotFound && *digest != hot_blobs[0].0 => {}
                        Err(err) => return Err(err),
                    }
                }
                node.release_digests(&batch_digests).await;
            }
            Ok::<_, Error>(())
        });
    }

    // 5) External Robinhood GC chaos agent deleting GC-eligible blobs directly off disk.
    let gc_handle = {
        let gc_blobs = gc_blobs.clone();
        let content_path = content_path.clone();
        let gc_deleted_count = gc_deleted_count.clone();
        let barrier = start_barrier.clone();
        spawn!("loadtest_robinhood_gc", async move {
            barrier.wait().await;
            for (idx, (digest, _)) in gc_blobs.iter().enumerate() {
                if idx % 2 == 0 {
                    let bucket = format!("{:02x}", digest.packed_hash()[0]);
                    let path =
                        format!("{content_path}/{DIGEST_FOLDER_SHARED_V2}/{bucket}/{digest}");
                    if std::fs::remove_file(&path).is_ok() {
                        gc_deleted_count.fetch_add(1, Ordering::Relaxed);
                    }
                    tokio::task::yield_now().await;
                }
            }
        })
    };

    // 6) Rolling node restarter repeatedly dropping & respawning Nodes 6 and 7.
    let restart_handle = {
        let nodes = nodes.clone();
        let stop_chaos = stop_chaos.clone();
        let restarts_completed = restarts_completed.clone();
        let barrier = start_barrier.clone();
        let content_path = content_path.clone();
        let temp_path = temp_path.clone();
        spawn!("loadtest_rolling_restarter", async move {
            barrier.wait().await;
            let mut round = 0usize;
            while !stop_chaos.load(Ordering::Relaxed) && round < 6 * scale {
                let slot = 6 + (round % 2);
                let fresh = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
                    content_path: content_path.clone(),
                    temp_path: temp_path.clone(),
                    filesystem_type: FilesystemType::Lustre,
                    shared_storage: true,
                    eviction_policy: Some(EvictionPolicy {
                        max_count: 8,
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .await?;
                *nodes[slot].write() = fresh;
                restarts_completed.fetch_add(1, Ordering::Relaxed);
                round += 1;
                tokio::task::yield_now().await;
            }
            Ok::<_, Error>(())
        })
    };

    while let Some(res) = workers.join_next().await {
        res.expect("worker task panicked")?;
    }
    stop_chaos.store(true, Ordering::Relaxed);
    gc_handle.await.expect("gc task panicked");
    restart_handle.await.expect("restart task panicked")?;

    // Verify rolling restarts NEVER touched Node 0's live temp file or Node 1's `.exec` variant!
    assert!(
        Path::new(&pinned_temp_path).exists(),
        "rolling restarts clobbered Node 0's live temp file!"
    );
    #[cfg(target_family = "unix")]
    assert!(
        Path::new(pinned_exec_source.path()).exists(),
        "rolling restarts clobbered Node 1's live executable variant!"
    );
    node1.release_digests(&[hot_blobs[0].0]).await;

    // Verify ZERO false-positive `FindMissingBlobs` across ALL 8 nodes for GC-deleted blobs!
    let deleted_gc_keys: Vec<StoreKey<'static>> = gc_blobs
        .iter()
        .enumerate()
        .filter(|(idx, _)| idx % 2 == 0)
        .map(|(_, (digest, _))| (*digest).into())
        .collect();
    for (node_idx, slot) in nodes.iter().enumerate() {
        let node = slot.read().clone();
        let mut results = vec![None; deleted_gc_keys.len()];
        node.has_with_results(&deleted_gc_keys, &mut results)
            .await?;
        assert!(
            results.iter().all(Option::is_none),
            "Node {node_idx} returned stale positive `has` for externally GC'd blob: {results:?}"
        );
    }

    // Boot a brand-new cold Node 8 and verify 100% of hot + persistent blobs +
    // non-deleted GC blobs survive local LRU eviction on Nodes 4..7 and hash cleanly!
    let verifier_node = FilesystemStore::<FileEntryImpl>::new(&make_node_spec(false)).await?;
    for (digest, _) in hot_blobs.iter().chain(persistent_blobs.iter()) {
        let got = verifier_node.get_part_unchunked(*digest, 0, None).await?;
        verify_blob_sha256(digest, &got);
    }
    for (idx, (digest, _)) in gc_blobs.iter().enumerate() {
        if idx % 2 == 1 {
            let got = verifier_node.get_part_unchunked(*digest, 0, None).await?;
            verify_blob_sha256(digest, &got);
        }
    }

    let wall = wall_start.elapsed();
    info!(
        scale,
        wall_ms = wall.as_millis(),
        gc_deleted = gc_deleted_count.load(Ordering::Relaxed),
        restarts = restarts_completed.load(Ordering::Relaxed),
        writes = %write_stats.summary("writes", wall),
        reads = %read_stats.summary("reads", wall),
        has_batches = %has_stats.summary("has_batches", wall),
        "Scenario 1 (Shared Lustre Cluster Stampede) PASSED"
    );

    drop(pinned_temp_slot);
    drop(pinned_temp_entry);
    drop(verifier_node);
    drop(node0);
    drop(node1);
    drop(nodes);
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 2: Cold-bucket level-2 sharding (`directory_sharding_depth: 2`)
/// stampede where 64 concurrent writers race to create the exact same cold
/// leaf directory `d2/<ab>/<cd>`, plus concurrent eviction churn and mixed
/// flat/depth-1/depth-2 + NFS/Lustre special-entry crash recovery.
#[nativelink_test]
async fn loadtest_depth2_cold_bucket_stampede_eviction_and_mixed_recovery() -> Result<(), Error> {
    let scale = load_scale();
    let content_path = make_temp_path("load_depth2_content");
    let temp_path = make_temp_path("load_depth2_temp");

    let spec = FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::CephFs,
        directory_sharding_depth: Some(2),
        eviction_policy: Some(EvictionPolicy {
            max_bytes: 512 * 1024,
            evict_bytes: 128 * 1024,
            ..Default::default()
        }),
        ..Default::default()
    };
    let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;

    // Engineer 64 * scale distinct digests that ALL hash into the exact same
    // cold level-2 leaf bucket (`0xab/0xcd`) to maximally stress lazy `mkdir` races!
    let hot_bucket_count = 64 * scale;
    let cold_bucket_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..hot_bucket_count)
            .map(|i| {
                let mut hash = [0u8; 32];
                hash[0] = 0xAB;
                hash[1] = 0xCD;
                hash[2..10].copy_from_slice(&(i as u64).to_le_bytes());
                let payload = vec![u8::try_from(i % 251).unwrap(); 2048 + (i % 512)];
                let digest = DigestInfo::new(hash, payload.len() as u64);
                (digest, Bytes::from(payload))
            })
            .collect(),
    );

    // Barrier releases all 64 tasks simultaneously onto the exact same cold leaf dir!
    let barrier = Arc::new(Barrier::new(64));
    let mut set = JoinSet::new();
    for task_id in 0..64usize {
        let store = store.clone();
        let blobs = cold_bucket_blobs.clone();
        let barrier = barrier.clone();
        set.spawn(async move {
            barrier.wait().await;
            for (idx, (digest, data)) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 64 == task_id)
            {
                store.update_oneshot(*digest, data.clone()).await?;
                // Also race string keys into cold depth-2 `s2/` leaf buckets!
                store
                    .update_oneshot(
                        StoreKey::new_str(&format!("cold-str-bucket-{idx}")),
                        data.clone(),
                    )
                    .await?;
            }
            Ok::<_, Error>(())
        });
    }
    while let Some(res) = set.join_next().await {
        res.expect("cold-bucket writer panicked")?;
    }

    // Now drive heavy eviction churn across many distinct level-2 buckets while
    // concurrent readers verify data integrity (tolerating NotFound on eviction).
    let churn_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..128 * scale)
            .map(|i| make_blob(0x7777_8888, i as u64, 16 * 1024))
            .collect(),
    );
    let mut churn_set = JoinSet::new();
    for worker_id in 0..16usize {
        let store = store.clone();
        let churn_blobs = churn_blobs.clone();
        churn_set.spawn(async move {
            for (digest, data) in churn_blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 16 == worker_id)
                .map(|(_, pair)| pair)
            {
                store.update_oneshot(*digest, data.clone()).await?;
                match store.get_part_unchunked(*digest, 0, None).await {
                    Ok(got) => verify_blob_sha256(digest, &got),
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            Ok::<_, Error>(())
        });
    }
    while let Some(res) = churn_set.join_next().await {
        res.expect("churn worker panicked")?;
    }

    drop(store);

    // Plant mixed-depth crash remnants + special filesystem artifacts on disk,
    // then restart with NFS profile at depth 2 and verify exact recovery rules!
    let (mixed_digest, mixed_v3_bytes) = make_blob(0x9999_0001, 42, 4096);
    let b0 = format!("{:02x}", mixed_digest.packed_hash()[0]);
    let b1 = format!("{:02x}", mixed_digest.packed_hash()[1]);
    fs::create_dir_all(format!("{content_path}/{DIGEST_FOLDER_V2}/{b0}/{b1}")).await?;
    fs::create_dir_all(format!("{content_path}/{DIGEST_FOLDER_V2}/ff")).await?;
    fs::create_dir_all(format!("{content_path}/.lustre")).await?;
    fs::create_dir_all(format!("{content_path}/.snapshot")).await?;

    // Generation 1 (flat), Generation 2 (depth-1), Generation 3 (depth-2, newest!):
    std::fs::write(
        format!("{content_path}/{DIGEST_FOLDER_V2}/{mixed_digest}-1"),
        b"stale-gen-1",
    )?;
    std::fs::write(
        format!("{content_path}/{DIGEST_FOLDER_V2}/{b0}/{mixed_digest}-2"),
        b"stale-gen-2",
    )?;
    std::fs::write(
        format!("{content_path}/{DIGEST_FOLDER_V2}/{b0}/{b1}/{mixed_digest}-3"),
        &mixed_v3_bytes,
    )?;

    // Misplaced digest in wrong shard bucket (`ff` instead of `00`) + corrupt file:
    let misplaced_digest = DigestInfo::new([0x00; 32], 12);
    let misplaced_path = format!("{content_path}/{DIGEST_FOLDER_V2}/ff/{misplaced_digest}-99");
    let corrupt_leaf_path = format!("{content_path}/{DIGEST_FOLDER_V2}/{b0}/{b1}/not_valid_blob");
    let nfs_placeholder = format!("{content_path}/{DIGEST_FOLDER_V2}/{b0}/.nfs0000cafe");
    let lustre_fid = format!("{content_path}/.lustre/fid");
    let snap_file = format!("{content_path}/.snapshot/snap0");
    std::fs::write(&misplaced_path, b"wrong-bucket")?;
    std::fs::write(&corrupt_leaf_path, b"corrupt")?;
    std::fs::write(&nfs_placeholder, b"open-nfs-handle")?;
    std::fs::write(&lustre_fid, b"lustre-fid")?;
    std::fs::write(&snap_file, b"snap")?;

    let recovered = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Nfs,
        directory_sharding_depth: Some(2),
        ..Default::default()
    })
    .await?;

    // Newest valid generation (gen 3 at depth 2) must win over gen 1 (flat) and gen 2 (depth 1).
    let got_mixed = recovered.get_part_unchunked(mixed_digest, 0, None).await?;
    verify_blob_sha256(&mixed_digest, &got_mixed);

    // Misplaced shard file and corrupt leaf file must be cleaned up.
    assert!(
        !Path::new(&misplaced_path).exists(),
        "misplaced shard file should have been removed on startup"
    );
    assert!(
        !Path::new(&corrupt_leaf_path).exists(),
        "corrupt depth-2 file should have been removed on startup"
    );
    // Special NFS/Lustre/snapshot entries must survive untouched!
    assert!(Path::new(&nfs_placeholder).exists());
    assert!(Path::new(&lustre_fid).exists());
    assert!(Path::new(&snap_file).exists());

    info!(
        scale,
        cold_bucket_uploads = hot_bucket_count,
        "Scenario 2 (Depth-2 Cold Bucket Stampede & Mixed Recovery) PASSED"
    );
    Ok(())
}

/// Scenario 3: Write-semaphore backpressure (`max_concurrent_writes: 4`) +
/// aggressive mid-stream upload cancellation torture on a shared Lustre store.
/// Verifies cancelled uploads NEVER publish truncated/corrupt blobs and leave
/// zero leaked temp files or open file permits.
#[nativelink_test]
async fn loadtest_write_backpressure_and_midstream_cancellation_torture() -> Result<(), Error> {
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let content_path = make_temp_path("load_cancel_content");
    let temp_path = make_temp_path("load_cancel_temp");

    let spec = FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Lustre,
        shared_storage: true,
        max_concurrent_writes: 4,
        ..Default::default()
    };
    let writer_node = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    let peer_node = FilesystemStore::<FileEntryImpl>::new(&spec).await?;

    let total_uploads = 48 * scale;
    let mut completed_digests = Vec::new();
    let mut cancelled_digests = Vec::new();

    let mut set = JoinSet::new();
    for idx in 0..total_uploads {
        let (digest, data) = make_blob(0xABCD_EF01, idx as u64, 128 * 1024 + (idx * 1021));
        let should_cancel = idx % 3 == 0;
        if should_cancel {
            cancelled_digests.push(digest);
        } else {
            completed_digests.push(digest);
        }
        let store = writer_node.clone();
        set.spawn(async move {
            if should_cancel {
                let (mut tx, rx) = make_buf_channel_pair();
                let total = data.len() as u64;
                let upload_fut = store.update(digest, rx, UploadSizeInfo::ExactSize(total));
                tokio::pin!(upload_fut);
                // Stream ~32 KiB then abort both upload future and sender mid-flight!
                let send_part = async {
                    drop(tx.send(data.slice(0..16 * 1024)).await);
                    drop(tx.send(data.slice(16 * 1024..32 * 1024)).await);
                };
                tokio::select! {
                    () = send_part => {}
                    _ = &mut upload_fut => {}
                }
                // Drop `upload_fut` and `tx` abruptly without EOF.
                drop(tx);
                Ok::<_, Error>(())
            } else {
                upload_streamed(&store, digest.into(), data, 16 * 1024).await
            }
        });
    }

    while let Some(res) = set.join_next().await {
        res.expect("cancellation torture task panicked")?;
    }

    // Wait for background drop-deletion tasks of cancelled temp files to settle.
    for _ in 0..500 {
        if count_files_recursive(Path::new(&temp_path)) == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }

    // 1) ZERO cancelled blobs may exist on disk or be visible to the peer!
    let cancelled_keys: Vec<StoreKey<'static>> =
        cancelled_digests.iter().copied().map(Into::into).collect();
    let mut cancelled_results = vec![None; cancelled_keys.len()];
    peer_node
        .has_with_results(&cancelled_keys, &mut cancelled_results)
        .await?;
    assert!(
        cancelled_results.iter().all(Option::is_none),
        "cancelled mid-stream upload leaked onto shared disk!"
    );

    // 2) 100% of completed blobs must be readable by peer_node and hash cleanly!
    for digest in &completed_digests {
        let got = peer_node.get_part_unchunked(*digest, 0, None).await?;
        verify_blob_sha256(digest, &got);
    }

    // 3) Explicitly delete half the completed blobs via peer_node and verify
    // writer_node immediately sees them removed.
    let mut removed_set = HashSet::new();
    for digest in completed_digests.iter().step_by(2) {
        assert!(
            StoreDriver::remove(Pin::new(peer_node.as_ref()), (*digest).into()).await?,
            "expected shared remove to return true for {digest}"
        );
        removed_set.insert(*digest);
    }
    for digest in &completed_digests {
        let expected = if removed_set.contains(digest) {
            None
        } else {
            Some(digest.size_bytes())
        };
        assert_eq!(writer_node.has(*digest).await?, expected);
    }

    assert_eq!(
        count_files_recursive(Path::new(&temp_path)),
        0,
        "leaked temp files left behind after mid-stream cancellations"
    );

    drop(writer_node);
    drop(peer_node);
    wait_for_open_files(baseline_fds).await;
    info!(
        scale,
        completed = completed_digests.len(),
        cancelled = cancelled_digests.len(),
        "Scenario 3 (Write Backpressure & Cancellation Torture) PASSED"
    );
    Ok(())
}

/// Scenario 4: Comparative throughput & tail-latency benchmark across every
/// major filesystem profile (local, tmpfs, Lustre single-node, Lustre 4-node
/// shared, NFS 4-node shared, `CephFS` depth-2 4-node shared) with full SHA-256
/// integrity checking on every read.
#[nativelink_test]
async fn loadtest_comparative_filesystem_profiles_throughput() -> Result<(), Error> {
    let scale = load_scale();
    let small_count = 64 * scale;
    let large_count = 6 * scale;

    let small_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..small_count)
            .map(|i| make_blob(0xCAFE_0001, i as u64, 4096))
            .collect(),
    );
    let large_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..large_count)
            .map(|i| make_blob(0xCAFE_0002, i as u64, 1024 * 1024))
            .collect(),
    );

    let profiles: [(&str, FilesystemType, Option<u8>, bool, usize); 6] = [
        ("local-flat-full", FilesystemType::Local, Some(0), false, 1),
        ("tmpfs-flat-none", FilesystemType::Tmpfs, Some(0), false, 1),
        ("lustre-1node-d1", FilesystemType::Lustre, Some(1), false, 1),
        (
            "lustre-4node-shared-d1",
            FilesystemType::Lustre,
            Some(1),
            true,
            4,
        ),
        ("nfs-4node-shared-d1", FilesystemType::Nfs, Some(1), true, 4),
        (
            "cephfs-4node-shared-d2",
            FilesystemType::CephFs,
            Some(2),
            true,
            4,
        ),
    ];

    for (label, fs_type, shard_depth, shared_storage, node_count) in profiles {
        let content_path = make_temp_path(&format!("bench_{label}_content"));
        let temp_path = make_temp_path(&format!("bench_{label}_temp"));
        let spec = FilesystemSpec {
            content_path,
            temp_path,
            filesystem_type: fs_type,
            directory_sharding_depth: shard_depth,
            shared_storage,
            ..Default::default()
        };

        let mut stores = Vec::with_capacity(node_count);
        for _ in 0..node_count {
            stores.push(FilesystemStore::<FileEntryImpl>::new(&spec).await?);
        }
        let stores = Arc::new(stores);

        let write_rec = Arc::new(LatencyRecorder::default());
        let read_rec = Arc::new(LatencyRecorder::default());
        let has_rec = Arc::new(LatencyRecorder::default());

        let phase_start = Instant::now();

        // Phase A: Concurrent writes of small + 1 MiB blobs across nodes.
        let mut set = JoinSet::new();
        for worker in 0..8usize {
            let stores = stores.clone();
            let small_blobs = small_blobs.clone();
            let large_blobs = large_blobs.clone();
            let write_rec = write_rec.clone();
            set.spawn(async move {
                for (idx, (digest, data)) in small_blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % 8 == worker)
                {
                    let node = &stores[idx % stores.len()];
                    let t0 = Instant::now();
                    node.update_oneshot(*digest, data.clone()).await?;
                    write_rec.record(t0.elapsed(), data.len() as u64);
                }
                for (idx, (digest, data)) in large_blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % 8 == worker)
                {
                    let node = &stores[idx % stores.len()];
                    let t0 = Instant::now();
                    upload_streamed(node, (*digest).into(), data.clone(), 128 * 1024).await?;
                    write_rec.record(t0.elapsed(), data.len() as u64);
                }
                Ok::<_, Error>(())
            });
        }
        while let Some(res) = set.join_next().await {
            res.expect("bench write worker panicked")?;
        }

        // Phase B: Cross-node batched `has_with_results` + concurrent verified reads.
        let all_keys: Arc<Vec<StoreKey<'static>>> = Arc::new(
            small_blobs
                .iter()
                .chain(large_blobs.iter())
                .map(|(digest, _)| (*digest).into())
                .collect(),
        );
        let mut read_set = JoinSet::new();
        for worker in 0..8usize {
            let stores = stores.clone();
            let small_blobs = small_blobs.clone();
            let large_blobs = large_blobs.clone();
            let all_keys = all_keys.clone();
            let has_rec = has_rec.clone();
            let read_rec = read_rec.clone();
            read_set.spawn(async move {
                // Read from a different node than the writer whenever node_count > 1!
                let reader_node = &stores[(worker + 1) % stores.len()];
                let mut has_results = vec![None; all_keys.len()];
                let t0 = Instant::now();
                reader_node
                    .has_with_results(&all_keys, &mut has_results)
                    .await?;
                has_rec.record(t0.elapsed(), 0);
                assert!(
                    has_results.iter().all(Option::is_some),
                    "profile {label}: missing key in cross-node has_with_results"
                );

                for (digest, _) in small_blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % 8 == worker)
                    .map(|(_, pair)| pair)
                {
                    let t0 = Instant::now();
                    let got = reader_node.get_part_unchunked(*digest, 0, None).await?;
                    verify_blob_sha256(digest, &got);
                    read_rec.record(t0.elapsed(), got.len() as u64);
                }
                for (digest, _) in large_blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % 8 == worker)
                    .map(|(_, pair)| pair)
                {
                    let t0 = Instant::now();
                    let got = reader_node.get_part_unchunked(*digest, 0, None).await?;
                    verify_blob_sha256(digest, &got);
                    read_rec.record(t0.elapsed(), got.len() as u64);
                }
                Ok::<_, Error>(())
            });
        }
        while let Some(res) = read_set.join_next().await {
            res.expect("bench read worker panicked")?;
        }

        let total_wall = phase_start.elapsed();
        info!(
            profile = label,
            wall_ms = total_wall.as_millis(),
            writes = %write_rec.summary("writes", total_wall),
            reads = %read_rec.summary("reads", total_wall),
            has = %has_rec.summary("has", total_wall),
            "Comparative profile loadtest PASSED"
        );
    }

    Ok(())
}
