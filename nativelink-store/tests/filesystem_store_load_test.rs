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

//! Adversarial load and stress test suite covering all 10 supported
//! `FilesystemStore` profiles (`local`, `tmpfs`, `lustre`, `nfs`, `cephfs`,
//! `gpfs`, `beegfs`, `weka`, `fuse`, `smb`) plus a head-to-head comparative
//! throughput & tail-latency benchmark across all 10 profiles.
//!
//! Each filesystem type has a dedicated scenario matched to its real-world
//! remote-execution workload and failure modes:
//!
//!  1. `local`  — Tight-budget NVMe/APFS eviction thrash with open streaming
//!     FDs surviving `unref()`-to-temp, coalesced full-durability sync,
//!     duplicate upload races, mutable AC overwrites, and restart recovery.
//!  2. `tmpfs`  — High-IOPS ephemeral worker fast tier: tiny & zero-digest
//!     storm, `lease_digest` + `get_executable_sources` protection under
//!     aggressive eviction, post-release reclamation, and zero flush sentinel.
//!  3. `lustre` — 8-node shared Lustre / `FSx` cluster stampede: hot thundering
//!     herds via all 3 upload APIs, mutable AC (string + digest), tight peer
//!     LRU eviction, executable variants, Robinhood external GC, and rolling
//!     peer restarts.
//!  4. `nfs`    — 4-node shared `NFSv4` / EFS close-to-open visibility +
//!     concurrent `.nfs*` silly-rename storm in both `content_path` and
//!     `temp_path`, peer `remove()` self-healing, and single-node recovery.
//!  5. `cephfs` — Depth-2 (`d2/<ab>/<cd>`, 65,536 buckets) 64-way cold-bucket
//!     lazy `mkdir` stampede across multiple uncreated leaf buckets, eviction
//!     churn, and mixed flat/depth-1/depth-2 generation conflict recovery.
//!  6. `gpfs`   — 4-node shared IBM Storage Scale (`GPFS`) multi-MiB artifact
//!     parallel streaming with `evict_page_cache`, randomized unaligned
//!     byte-range reads straddling the 1 MiB read buffer, and `.snapshots`
//!     preservation.
//!  7. `beegfs` — 4-node shared `BeeGFS` 256-bucket (`00`..`ff`) metadata
//!     fan-out storm, cross-node duplicate upload dedup, isolated `.exec`
//!     materialization, and full 256-bucket cold-boot startup scan.
//!  8. `weka`   — 4-node shared WEKA all-NVMe high-concurrency (48-task)
//!     mixed-IOPS burst + giant 256-key `FindMissingBlobs` (`has_with_results`)
//!     batches and live `check_health()` probes.
//!  9. `fuse`   — 4-node shared FUSE (`gcsfuse`/`s3fs`/`JuiceFS`) tight
//!     `max_concurrent_writes: 4` backpressure + randomized mid-stream
//!     cancellation torture + cross-node `remove()` + resurrection + zero temp
//!     file / FD leaks.
//! 10. `smb`    — 4-node shared SMB / CIFS enterprise share churn: all 3 upload
//!     APIs, mutable AC overwrites, concurrent cross-node `remove()` +
//!     re-upload cycles, and rolling peer restarts.
//! 11. All 10   — Head-to-head standardized mixed-RBE throughput & latency
//!     benchmark across all 10 filesystem profiles with SHA-256 verification on
//!     every read.
//! 12. All 10   — Large-blob (`20 MiB`) sustained streaming benchmark across
//!     all 10 profiles with immediate per-profile directory deletion.
//! 13. All 10   — Small-blob (`4 KiB`) high-IOPS + 256-key `FindMissingBlobs`
//!     benchmark across all 10 profiles with immediate per-profile deletion.
//!
//! Set `NL_LOADTEST_SCALE=<N>` (default `1`, max `100`; e.g. `20` for 20x soak)
//! to multiply workload volume.

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Once};
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use nativelink_config::stores::{EvictionPolicy, FilesystemSpec, FilesystemType};
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_store::filesystem_profile::{ResolvedFilesystemType, ResolvedSyncMode};
use nativelink_store::filesystem_store::{
    DIGEST_FOLDER_SHARED_V2, DIGEST_FOLDER_V2, FileEntryImpl, FilesystemStore, make_temp_key,
};
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::{DigestInfo, fs, make_temp_path};
use nativelink_util::health_utils::{HealthStatus, HealthStatusIndicator};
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

static INIT_NOFILE_LIMIT: Once = Once::new();

/// Ensures the process soft FD limit is raised before parallel loadtests open
/// hundreds of concurrent files (macOS defaults to a 256 soft limit).
fn ensure_open_file_limit() {
    INIT_NOFILE_LIMIT.call_once(|| {
        fs::set_open_file_limit(fs::DEFAULT_OPEN_FILE_LIMIT);
    });
}

fn load_scale() -> usize {
    std::env::var("NL_LOADTEST_SCALE")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .map_or(1, |v| v.clamp(1, 100))
}

fn emit_report_line(line: &str) {
    info!("{line}");
    let target = std::env::var("NL_LOADTEST_REPORT_FILE").ok().or_else(|| {
        std::env::var("TEST_UNDECLARED_OUTPUTS_DIR")
            .ok()
            .map(|dir| format!("{dir}/loadtest_summary.txt"))
    });
    if let Some(path) = target
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        drop(writeln!(file, "{line}"));
    }
}

/// RAII guard that removes a test's content, temp, `.exec`, and `.flush_sentinel`
/// paths on drop so high-scale (`20x`) runs never accumulate gigabytes of
/// temporary directories across scenarios or benchmark profiles.
struct ScopedStoreDirs {
    content_path: String,
    temp_path: String,
}

impl ScopedStoreDirs {
    fn new(prefix: &str) -> Self {
        Self {
            content_path: make_temp_path(&format!("{prefix}_content")),
            temp_path: make_temp_path(&format!("{prefix}_temp")),
        }
    }
}

/// Collects directory entries before unlinking/rmdir'ing children so removal
/// succeeds cleanly on NFSv4.1 / Amazon EFS mounts with >128 shard subdirs,
/// where `std::fs::remove_dir_all` can fail with `ENOTEMPTY` due to READDIR
/// cookie invalidation during in-place deletion.
fn remove_dir_all_nfs_safe(path: &Path) {
    fn remove_collect_first(path: &Path) -> std::io::Result<()> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        if !meta.file_type().is_dir() {
            return match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            };
        }
        let mut children = Vec::new();
        let read_dir = match std::fs::read_dir(path) {
            Ok(rd) => rd,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        for entry in read_dir {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
            children.push((entry.path(), is_dir));
        }
        for (child, is_dir) in children {
            if is_dir {
                remove_collect_first(&child)?;
            } else if let Err(err) = std::fs::remove_file(&child)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(err);
            }
        }
        match std::fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    for _ in 0..8 {
        if remove_collect_first(path).is_ok() || !path.exists() {
            break;
        }
    }
}

impl Drop for ScopedStoreDirs {
    fn drop(&mut self) {
        remove_dir_all_nfs_safe(Path::new(&self.content_path));
        remove_dir_all_nfs_safe(Path::new(&self.temp_path));
        remove_dir_all_nfs_safe(Path::new(&format!("{}.exec", self.content_path)));
        drop(std::fs::remove_file(format!(
            "{}.flush_sentinel",
            self.content_path
        )));
    }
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

/// Deterministic blob whose digest's first byte is forced to `bucket` (`0x00..=0xff`)
/// while carrying an embedded checksum payload (used to guarantee 100% coverage of
/// all 256 level-1 hex shard buckets).
fn make_bucketed_blob(bucket: u8, id: u64, len: usize) -> (DigestInfo, Bytes) {
    let mut rng =
        SmallRng::seed_from_u64((u64::from(bucket) << 40) ^ id.wrapping_mul(0xBF58_476D_1CE4_E5B9));
    let mut data = vec![0u8; len.max(32)];
    rng.fill(&mut data[..]);
    let mut hash: [u8; 32] = Sha256::digest(&data).into();
    hash[0] = bucket;
    let digest = DigestInfo::new(hash, data.len() as u64);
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

fn verify_bucketed_blob(digest: &DigestInfo, expected: &Bytes, actual: &[u8]) {
    assert_eq!(
        actual.len() as u64,
        digest.size_bytes(),
        "bucketed blob length mismatch for {digest}"
    );
    assert_eq!(
        actual,
        expected.as_ref(),
        "bucketed blob mismatch for {digest}"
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

async fn upload_whole_file(
    store: &Arc<FilesystemStore<FileEntryImpl>>,
    staging_dir: &str,
    digest: DigestInfo,
    data: &Bytes,
) -> Result<(), Error> {
    let tmp = format!("{staging_dir}/wf-{}", uuid::Uuid::new_v4());
    let mut f = fs::create_file(&tmp).await?;
    f.write_all(data).await?;
    let (written, _) = store
        .update_with_whole_file(
            digest,
            tmp.into(),
            f,
            UploadSizeInfo::ExactSize(data.len() as u64),
        )
        .await?;
    assert_eq!(written, data.len() as u64);
    Ok(())
}

async fn assert_healthy(store: &Arc<FilesystemStore<FileEntryImpl>>) {
    let status =
        HealthStatusIndicator::check_health(store.as_ref(), Cow::Borrowed("loadtest")).await;
    assert!(
        matches!(status, HealthStatus::Ok { .. }),
        "expected healthy store, got {status:?}"
    );
}

fn assert_profile(
    store: &Arc<FilesystemStore<FileEntryImpl>>,
    expected_type: ResolvedFilesystemType,
    expected_sync: ResolvedSyncMode,
    expected_depth: u8,
    expected_read_buf: usize,
    expected_shared: bool,
) {
    let p = store.profile();
    assert_eq!(p.effective_type, expected_type);
    assert_eq!(p.sync_mode, expected_sync);
    assert_eq!(p.directory_sharding_depth, expected_depth);
    assert_eq!(p.read_buffer_size, expected_read_buf);
    assert_eq!(p.shared_storage, expected_shared);
}

async fn wait_for_open_files(baseline_open_files: usize) {
    for _ in 0..1000 {
        if fs::get_open_files_for_test() <= baseline_open_files {
            return;
        }
        tokio::task::yield_now().await;
    }
}

async fn wait_for_empty_dir(dir: &Path) {
    for _ in 0..1000 {
        if count_files_recursive(dir) == 0 {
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

/// Scenario 1 (`local`): Single-node NVMe/APFS eviction thrash with paused
/// streaming readers holding open FDs directly across eviction (`unref()` to
/// `temp_path`), coalesced full-durability sync, all 3 upload APIs, duplicate
/// upload races, mutable AC overwrites, health probes, and restart recovery.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_01_local_nvme_eviction_thrash_and_open_fd_survival() -> Result<(), Error> {
    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_01_local");
    let staging_dir = make_temp_path("load_01_local_staging");
    fs::create_dir_all(&staging_dir).await?;

    let spec = FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
        filesystem_type: FilesystemType::Local,
        eviction_policy: Some(EvictionPolicy {
            max_bytes: 512 * 1024,
            evict_bytes: 128 * 1024,
            ..Default::default()
        }),
        ..Default::default()
    };
    let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    assert_profile(
        &store,
        ResolvedFilesystemType::Local,
        ResolvedSyncMode::Full,
        0,
        32 * 1024,
        false,
    );
    assert_healthy(&store).await;

    // Phase A: Deterministic open-FD survival across eviction!
    // Open `4 * scale` streaming readers on 256 KiB blobs (8 x 32 KiB chunks),
    // consume the first chunk so the backing FileSlot is open and blocked in
    // `get_part`, then blast enough blobs to evict every pinned digest before
    // resuming the readers.
    let paused_count = 4 * scale.min(8);
    let mut paused_streams = Vec::with_capacity(paused_count);
    for i in 0..paused_count {
        let (digest, data) = make_blob(0x0101_0001, i as u64, 256 * 1024);
        store.update_oneshot(digest, data).await?;
        let (mut tx, mut rx) = make_buf_channel_pair();
        let store_ref = store.clone();
        let reader_handle = spawn!("local_open_fd_stream", async move {
            StoreDriver::get_part(
                Pin::new(store_ref.as_ref()),
                digest.into(),
                &mut tx,
                0,
                None,
            )
            .await
        });
        let first_chunk = rx.recv().await?;
        assert!(
            !first_chunk.is_empty(),
            "expected first 32 KiB chunk before pausing stream"
        );
        paused_streams.push((digest, first_chunk, rx, reader_handle));
    }

    // Force complete eviction of every paused blob while their FDs remain open.
    for i in 0..32u64 {
        let (evictor, data) = make_blob(0x0101_0002, i, 48 * 1024);
        store.update_oneshot(evictor, data).await?;
    }

    // Resume all paused streams and verify 100% SHA-256 integrity after eviction!
    let mut evicted_while_open = 0usize;
    for (digest, first_chunk, mut rx, handle) in paused_streams {
        if store.has(digest).await?.is_none() {
            evicted_while_open += 1;
        }
        let mut assembled = BytesMut::with_capacity(usize::try_from(digest.size_bytes()).unwrap());
        assembled.extend_from_slice(&first_chunk);
        loop {
            let chunk = rx.recv().await?;
            if chunk.is_empty() {
                break;
            }
            assembled.extend_from_slice(&chunk);
        }
        handle.await.expect("stream task panicked")?;
        verify_blob_sha256(&digest, &assembled);
    }
    assert!(
        evicted_while_open > 0,
        "expected paused streaming blobs to be evicted while FDs were open"
    );

    // Phase B: High-concurrency eviction thrash + duplicate uploads + AC overwrites.
    let cas_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..80 * scale)
            .map(|i| {
                let len = 16 * 1024 + (i % 4) * 8 * 1024;
                make_blob(0x0101_0003, i as u64, len)
            })
            .collect(),
    );
    let write_rec = Arc::new(LatencyRecorder::default());
    let read_rec = Arc::new(LatencyRecorder::default());
    let latest_written_idx = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(24));
    let mut set = JoinSet::new();

    for worker_id in 0..12usize {
        let store = store.clone();
        let blobs = cas_blobs.clone();
        let write_rec = write_rec.clone();
        let latest_written_idx = latest_written_idx.clone();
        let barrier = barrier.clone();
        let staging_dir = staging_dir.clone();
        set.spawn(async move {
            barrier.wait().await;
            for (idx, (digest, data)) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 12 == worker_id)
            {
                let t0 = Instant::now();
                match idx % 3 {
                    0 => store.update_oneshot(*digest, data.clone()).await?,
                    1 => upload_streamed(&store, (*digest).into(), data.clone(), 8192).await?,
                    _ => upload_whole_file(&store, &staging_dir, *digest, data).await?,
                }
                write_rec.record(t0.elapsed(), data.len() as u64);
                latest_written_idx.store(idx, Ordering::Relaxed);
                // Re-upload every 5th blob immediately to stress `check_duplicate_files`
                // racing live eviction.
                if idx % 5 == 0 {
                    let t1 = Instant::now();
                    store.update_oneshot(*digest, data.clone()).await?;
                    write_rec.record(t1.elapsed(), data.len() as u64);
                }
            }
            Ok::<_, Error>(())
        });
    }

    for worker_id in 0..4usize {
        let store = store.clone();
        let write_rec = write_rec.clone();
        let barrier = barrier.clone();
        let rounds = 10 * scale;
        set.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0x100 + worker_id as u64);
            for seq in 0..rounds {
                let key = format!("local-ac-{}", rng.random_range(0..4u32));
                let payload = make_ac_payload(
                    u32::try_from(worker_id).unwrap(),
                    seq as u64,
                    rng.random_range(64..=4096),
                );
                let t0 = Instant::now();
                store
                    .update_oneshot(StoreKey::new_str(&key), payload.clone())
                    .await?;
                write_rec.record(t0.elapsed(), payload.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    for worker_id in 0..8usize {
        let store = store.clone();
        let blobs = cas_blobs.clone();
        let read_rec = read_rec.clone();
        let latest_written_idx = latest_written_idx.clone();
        let barrier = barrier.clone();
        let rounds = 30 * scale;
        set.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0x200 + worker_id as u64);
            for round in 0..rounds {
                // Chase the live eviction frontier 75% of the time so readers
                // actively race `unref()` eviction on resident blobs.
                let pick_idx = if round % 4 != 0 {
                    let head = latest_written_idx.load(Ordering::Relaxed);
                    let window_start = head.saturating_sub(16);
                    rng.random_range(window_start..=head.min(blobs.len() - 1))
                } else {
                    rng.random_range(0..blobs.len())
                };
                let (digest, _) = &blobs[pick_idx];
                let t0 = Instant::now();
                match store.get_part_unchunked(*digest, 0, None).await {
                    Ok(got) => {
                        verify_blob_sha256(digest, &got);
                        read_rec.record(t0.elapsed(), got.len() as u64);
                    }
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => return Err(err),
                }
                let key = format!("local-ac-{}", rng.random_range(0..4u32));
                let t1 = Instant::now();
                match store
                    .get_part_unchunked(StoreKey::new_str(&key), 0, None)
                    .await
                {
                    Ok(got) => {
                        verify_ac_payload(&got);
                        read_rec.record(t1.elapsed(), got.len() as u64);
                    }
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            Ok::<_, Error>(())
        });
    }

    while let Some(res) = set.join_next().await {
        res.expect("local worker panicked")?;
    }

    // Record which digests are still resident before restart, then reboot the store
    // and verify 100% of surviving blobs recover intact and temp_path is empty.
    let mut expected_present = Vec::new();
    for (digest, _) in cas_blobs.iter() {
        if store.has(*digest).await?.is_some() {
            expected_present.push(*digest);
        }
    }
    assert!(
        !expected_present.is_empty() && expected_present.len() < cas_blobs.len(),
        "expected eviction to retain a bounded subset, got {}/{}",
        expected_present.len(),
        cas_blobs.len()
    );

    #[cfg(target_os = "macos")]
    assert!(
        Path::new(&format!("{}.flush_sentinel", dirs.content_path)).exists(),
        "local Full sync mode on macOS should initialize coalesced flush sentinel"
    );

    drop(store);
    wait_for_empty_dir(Path::new(&dirs.temp_path)).await;
    assert_eq!(
        count_files_recursive(Path::new(&dirs.temp_path)),
        0,
        "local store left orphaned temp files after eviction thrash"
    );

    let recovered = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    assert_healthy(&recovered).await;
    for digest in &expected_present {
        let got = recovered.get_part_unchunked(*digest, 0, None).await?;
        verify_blob_sha256(digest, &got);
    }

    let wall = wall_start.elapsed();
    emit_report_line(&format!(
        "Scenario 1 [local] scale={scale} wall_ms={} evicted_while_open={evicted_while_open} survived_restart={} | {} | {}",
        wall.as_millis(),
        expected_present.len(),
        write_rec.summary("writes", wall),
        read_rec.summary("reads", wall),
    ));

    drop(recovered);
    drop(std::fs::remove_dir_all(&staging_dir));
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 2 (`tmpfs`): High-IOPS ephemeral worker fast tier — tiny & zero
/// digest storm, `lease_digest` + `get_executable_sources` pinned against
/// aggressive eviction, post-release reclamation, and zero `.flush_sentinel`.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_02_tmpfs_ephemeral_high_iops_exec_lease_storm() -> Result<(), Error> {
    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_02_tmpfs");

    let spec = FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
        filesystem_type: FilesystemType::Tmpfs,
        eviction_policy: Some(EvictionPolicy {
            max_count: 64,
            max_bytes: 256 * 1024,
            evict_bytes: 64 * 1024,
            ..Default::default()
        }),
        ..Default::default()
    };
    let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    assert_profile(
        &store,
        ResolvedFilesystemType::Tmpfs,
        ResolvedSyncMode::None,
        0,
        32 * 1024,
        false,
    );
    assert_healthy(&store).await;
    assert!(
        !Path::new(&format!("{}.flush_sentinel", dirs.content_path)).exists(),
        "tmpfs sync=None must never create a flush sentinel"
    );

    // Zero-digest implicit semantics.
    let zero_digest = DigestInfo::new(Sha256::digest(b"").into(), 0);
    store.update_oneshot(zero_digest, Bytes::new()).await?;
    assert_eq!(store.has(zero_digest).await?, Some(0));
    assert!(
        store
            .get_part_unchunked(zero_digest, 0, None)
            .await?
            .is_empty()
    );
    let zero_entry_err = store
        .get_file_entry_for_digest(&zero_digest)
        .await
        .expect_err("zero digest must not return a backing FileEntry");
    assert_eq!(zero_entry_err.code, Code::NotFound);

    // Seed and lease 16 toolchain executables so they MUST survive the entire
    // eviction storm untouched.
    let toolchain_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..16u64)
            .map(|i| make_blob(0x0202_0001, i, 2048 + (usize::try_from(i).unwrap() * 257)))
            .collect(),
    );
    let leased_digests: Vec<DigestInfo> = toolchain_blobs.iter().map(|(d, _)| *d).collect();
    for (digest, data) in toolchain_blobs.iter() {
        store.lease_digest(digest);
        store.update_oneshot(*digest, data.clone()).await?;
    }
    let initial_sources = store.get_executable_sources(&leased_digests).await;
    for ((digest, _), res) in toolchain_blobs.iter().zip(initial_sources) {
        let source = res?;
        let bytes = std::fs::read(source.path())?;
        verify_blob_sha256(digest, &bytes);
    }

    // Blast `160 * scale` tiny/small blobs across 32 concurrent tasks while
    // simultaneously reading & re-fetching executable variants of leased blobs!
    let storm_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..160 * scale)
            .map(|i| {
                let len = match i % 5 {
                    0 => 1,
                    1 => 128,
                    2 => 1024,
                    3 => 4096,
                    _ => 16 * 1024,
                };
                make_blob(0x0202_0002, i as u64, len)
            })
            .collect(),
    );

    let write_rec = Arc::new(LatencyRecorder::default());
    let read_rec = Arc::new(LatencyRecorder::default());
    let barrier = Arc::new(Barrier::new(32));
    let mut set = JoinSet::new();

    for worker_id in 0..16usize {
        let store = store.clone();
        let blobs = storm_blobs.clone();
        let write_rec = write_rec.clone();
        let barrier = barrier.clone();
        set.spawn(async move {
            barrier.wait().await;
            for (idx, (digest, data)) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 16 == worker_id)
            {
                let t0 = Instant::now();
                store.update_oneshot(*digest, data.clone()).await?;
                write_rec.record(t0.elapsed(), data.len() as u64);
                // Duplicate upload race on every 4th blob.
                if idx % 4 == 0 {
                    let t1 = Instant::now();
                    store.update_oneshot(*digest, data.clone()).await?;
                    write_rec.record(t1.elapsed(), data.len() as u64);
                }
            }
            Ok::<_, Error>(())
        });
    }

    for worker_id in 0..16usize {
        let store = store.clone();
        let toolchain = toolchain_blobs.clone();
        let storm = storm_blobs.clone();
        let read_rec = read_rec.clone();
        let barrier = barrier.clone();
        let rounds = 20 * scale;
        set.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0x2000 + worker_id as u64);
            for _ in 0..rounds {
                // Verify leased toolchain executables ALWAYS resolve cleanly!
                let pick = [
                    toolchain[rng.random_range(0..toolchain.len())].0,
                    toolchain[rng.random_range(0..toolchain.len())].0,
                ];
                let t0 = Instant::now();
                let sources = store.get_executable_sources(&pick).await;
                for (digest, res) in pick.iter().zip(sources) {
                    let src = res?;
                    let bytes = std::fs::read(src.path())?;
                    verify_blob_sha256(digest, &bytes);
                    read_rec.record(t0.elapsed(), bytes.len() as u64);
                }
                // Probe ephemeral storm blobs (may already be evicted).
                let (ephemeral, _) = &storm[rng.random_range(0..storm.len())];
                match store.get_part_unchunked(*ephemeral, 0, None).await {
                    Ok(got) => {
                        verify_blob_sha256(ephemeral, &got);
                        read_rec.record(t0.elapsed(), got.len() as u64);
                    }
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            Ok::<_, Error>(())
        });
    }

    while let Some(res) = set.join_next().await {
        res.expect("tmpfs worker panicked")?;
    }

    // Every leased toolchain blob MUST still be present after the eviction storm!
    for (digest, _) in toolchain_blobs.iter() {
        let got = store.get_part_unchunked(*digest, 0, None).await?;
        verify_blob_sha256(digest, &got);
    }

    // Release leases and push fresh blobs; confirm previously leased entries now evict.
    store.release_digests(&leased_digests).await;
    for i in 0..96u64 {
        let (digest, data) = make_blob(0x0202_0003, i, 8192);
        store.update_oneshot(digest, data).await?;
    }
    let mut evicted_after_release = 0usize;
    for digest in &leased_digests {
        if store.has(*digest).await?.is_none() {
            evicted_after_release += 1;
        }
    }
    assert!(
        evicted_after_release > 0,
        "releasing leases should allow eviction of former toolchain blobs"
    );

    let wall = wall_start.elapsed();
    emit_report_line(&format!(
        "Scenario 2 [tmpfs] scale={scale} wall_ms={} evicted_after_release={evicted_after_release} | {} | {}",
        wall.as_millis(),
        write_rec.summary("writes", wall),
        read_rec.summary("reads", wall),
    ));

    drop(store);
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 3 (`lustre`): 8-node shared Lustre / `FSx` cluster stampede with
/// hot-key thundering herds via all 3 upload APIs, mixed CAS + mutable AC
/// (string and digest keys), aggressive local LRU eviction on half the nodes,
/// executable variant hardlinking + leasing, external Robinhood-style GC
/// storms, and rolling peer node restarts.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_03_lustre_8node_cluster_stampede_gc_and_rolling_restarts() -> Result<(), Error> {
    const NODE_COUNT: usize = 8;

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_03_lustre");

    let make_node_spec = |aggressive_eviction: bool| FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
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
        assert_profile(
            &store,
            ResolvedFilesystemType::Lustre,
            ResolvedSyncMode::Data,
            1,
            1024 * 1024,
            true,
        );
        node_slots.push(Arc::new(RwLock::new(store)));
    }
    let nodes = Arc::new(node_slots);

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
    let persistent_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..48 * scale)
            .map(|i| {
                let len = match i % 5 {
                    0 => 17,
                    1 => 4096,
                    2 => 33_333,
                    3 => 131_072,
                    _ => 524_288,
                };
                make_blob(0x3333_4444, i as u64, len)
            })
            .collect(),
    );
    let gc_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..24 * scale)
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
            let ac_digest = DigestInfo::new([0xA0 + u8::try_from(i).unwrap(); 32], 999);
            seed_node.update_oneshot(ac_digest, payload).await?;
        }
    }

    // Hold a live in-flight temp file on Node 0 and a leased executable variant
    // on Node 1 across the entire rolling-restart storm.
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

    let writer_tasks = 20usize;
    let ac_writer_tasks = 10usize;
    let reader_tasks = 20usize;
    let exec_tasks = 10usize;
    let total_barrier_participants = writer_tasks + ac_writer_tasks + reader_tasks + exec_tasks + 2;
    let start_barrier = Arc::new(Barrier::new(total_barrier_participants));
    let mut workers = JoinSet::new();

    // 1) 20 CAS stampede writers across all 8 nodes.
    for worker_id in 0..writer_tasks {
        let nodes = nodes.clone();
        let hot_blobs = hot_blobs.clone();
        let persistent_blobs = persistent_blobs.clone();
        let write_stats = write_stats.clone();
        let barrier = start_barrier.clone();
        let whole_file_dir = dirs.temp_path.clone();
        workers.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(1000 + worker_id as u64);

            for (idx, (digest, data)) in hot_blobs.iter().enumerate() {
                let node = nodes[(worker_id + idx) % NODE_COUNT].read().clone();
                let t0 = Instant::now();
                match (worker_id + idx) % 3 {
                    0 => node.update_oneshot(*digest, data.clone()).await?,
                    1 => upload_streamed(&node, (*digest).into(), data.clone(), 8192).await?,
                    _ => upload_whole_file(&node, &whole_file_dir, *digest, data).await?,
                }
                write_stats.record(t0.elapsed(), data.len() as u64);
            }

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
                    upload_streamed(&node, (*digest).into(), data.clone(), 32 * 1024).await?;
                }
                write_stats.record(t0.elapsed(), data.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    // 2) 10 Mutable AC writers hammering shared string + digest AC keys.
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

    // 3) 20 Concurrent readers + batched `has_with_results` across all 8 nodes.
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

    // 4) 10 Executable-variant stressors across all 8 nodes (including
    // unleased GC-raced probes that must return Ok or clean NotFound, never Internal).
    for worker_id in 0..exec_tasks {
        let nodes = nodes.clone();
        let hot_blobs = hot_blobs.clone();
        let gc_blobs = gc_blobs.clone();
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
                        Err(err) if err.code == Code::NotFound && *digest != hot_blobs[0].0 => {}
                        Err(err) => return Err(err),
                    }
                }
                node.release_digests(&batch_digests).await;

                // Probe a GC-raced digest without a lease: must either return valid
                // executable bytes or clean `Code::NotFound`, NEVER `Code::Internal`.
                let (gc_digest, _) = &gc_blobs[rng.random_range(0..gc_blobs.len())];
                match node.get_executable_source(gc_digest).await {
                    Ok(source) => match std::fs::read(source.path()) {
                        Ok(bytes) => verify_blob_sha256(gc_digest, &bytes),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err.into()),
                    },
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => {
                        return Err(
                            err.append("GC-raced executable variant returned non-NotFound error")
                        );
                    }
                }
            }
            Ok::<_, Error>(())
        });
    }

    // 5) External Robinhood GC chaos agent unlinking directly from shared disk.
    let gc_handle = {
        let gc_blobs = gc_blobs.clone();
        let content_path = dirs.content_path.clone();
        let gc_deleted_count = gc_deleted_count.clone();
        let barrier = start_barrier.clone();
        spawn!("loadtest_lustre_robinhood_gc", async move {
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

    // 6) Rolling peer restarter repeatedly replacing Nodes 6 & 7 mid-stampede.
    let restart_handle = {
        let nodes = nodes.clone();
        let stop_chaos = stop_chaos.clone();
        let restarts_completed = restarts_completed.clone();
        let barrier = start_barrier.clone();
        let content_path = dirs.content_path.clone();
        let temp_path = dirs.temp_path.clone();
        let max_restarts = (3 * scale).min(48);
        spawn!("loadtest_lustre_rolling_restarter", async move {
            barrier.wait().await;
            let mut round = 0usize;
            while !stop_chaos.load(Ordering::Relaxed) && round < max_restarts {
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
        res.expect("lustre worker task panicked")?;
    }
    stop_chaos.store(true, Ordering::Relaxed);
    gc_handle.await.expect("gc task panicked");
    restart_handle.await.expect("restart task panicked")?;

    assert!(
        Path::new(&pinned_temp_path).exists(),
        "rolling restarts clobbered Node 0's live temp file"
    );
    #[cfg(target_family = "unix")]
    assert!(
        Path::new(pinned_exec_source.path()).exists(),
        "rolling restarts clobbered Node 1's live executable variant"
    );
    node1.release_digests(&[hot_blobs[0].0]).await;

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
            "Node {node_idx} returned stale positive `has` for externally GC'd blob"
        );
    }

    let verifier_node = FilesystemStore::<FileEntryImpl>::new(&make_node_spec(false)).await?;
    assert_healthy(&verifier_node).await;
    // Verify deterministic same-size AC digest overwrite propagates across peers!
    let same_size_ac_digest = DigestInfo::new([0xA9; 32], 999);
    let ac_v1 = make_ac_payload(1, 1, 256);
    let ac_v2 = make_ac_payload(2, 2, 256);
    assert_eq!(ac_v1.len(), ac_v2.len());
    node0
        .update_oneshot(same_size_ac_digest, ac_v1.clone())
        .await?;
    assert_eq!(
        verifier_node
            .get_part_unchunked(same_size_ac_digest, 0, None)
            .await?,
        ac_v1
    );
    node1
        .update_oneshot(same_size_ac_digest, ac_v2.clone())
        .await?;
    assert_eq!(
        verifier_node
            .get_part_unchunked(same_size_ac_digest, 0, None)
            .await?,
        ac_v2,
        "Lustre shared same-size AC digest overwrite must propagate across peers"
    );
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
    emit_report_line(&format!(
        "Scenario 3 [lustre] scale={scale} wall_ms={} gc_deleted={} restarts={} | {} | {} | {}",
        wall.as_millis(),
        gc_deleted_count.load(Ordering::Relaxed),
        restarts_completed.load(Ordering::Relaxed),
        write_stats.summary("writes", wall),
        read_stats.summary("reads", wall),
        has_stats.summary("has_batches", wall),
    ));

    drop(pinned_temp_slot);
    drop(pinned_temp_entry);
    drop(verifier_node);
    drop(node0);
    drop(node1);
    drop(nodes);
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 4 (`nfs`): 4-node shared `NFSv4` / EFS close-to-open cross-node
/// visibility + `.nfs*` silly-rename storm in both `content_path` and
/// `temp_path`, peer `remove()` invalidation, and single-node NFS startup
/// recovery preserving `.nfs*` & `.snapshot` while pruning real temp junk.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_04_nfs_shared_close_to_open_and_silly_rename_storm() -> Result<(), Error> {
    const NODE_COUNT: usize = 4;

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_04_nfs");

    let shared_spec = FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
        filesystem_type: FilesystemType::Nfs,
        shared_storage: true,
        ..Default::default()
    };
    let mut nodes = Vec::with_capacity(NODE_COUNT);
    for _ in 0..NODE_COUNT {
        let store = FilesystemStore::<FileEntryImpl>::new(&shared_spec).await?;
        assert_profile(
            &store,
            ResolvedFilesystemType::Nfs,
            ResolvedSyncMode::None,
            1,
            1024 * 1024,
            true,
        );
        assert!(store.profile().ignore_nfs_silly_renames);
        assert!(store.profile().tolerant_chmod);
        nodes.push(store);
    }
    let nodes = Arc::new(nodes);
    assert!(
        !Path::new(&format!("{}.flush_sentinel", dirs.content_path)).exists(),
        "NFS sync=None must never create a flush sentinel"
    );

    let cas_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..64 * scale)
            .map(|i| make_blob(0x0404_0001, i as u64, 4096 + (i % 8) * 16 * 1024))
            .collect(),
    );
    let removable_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..16 * scale)
            .map(|i| make_blob(0x0404_0002, i as u64, 8192 + (i % 4) * 4096))
            .collect(),
    );

    for (digest, data) in removable_blobs.iter() {
        nodes[0].update_oneshot(*digest, data.clone()).await?;
    }
    for i in 0..4u32 {
        nodes[0]
            .update_oneshot(
                StoreKey::new_str(&format!("nfs-ac-{i}")),
                make_ac_payload(0, u64::from(i), 512),
            )
            .await?;
    }

    let write_rec = Arc::new(LatencyRecorder::default());
    let read_rec = Arc::new(LatencyRecorder::default());
    let silly_planted = Arc::new(AtomicU64::new(0));
    let barrier = Arc::new(Barrier::new(18));
    let mut set = JoinSet::new();

    // 8 CAS writers spread across 4 NFS nodes.
    for worker_id in 0..8usize {
        let nodes = nodes.clone();
        let blobs = cas_blobs.clone();
        let write_rec = write_rec.clone();
        let read_rec = read_rec.clone();
        let barrier = barrier.clone();
        set.spawn(async move {
            barrier.wait().await;
            for (idx, (digest, data)) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 8 == worker_id)
            {
                let writer = &nodes[idx % NODE_COUNT];
                let t0 = Instant::now();
                if idx % 2 == 0 {
                    writer.update_oneshot(*digest, data.clone()).await?;
                } else {
                    upload_streamed(writer, (*digest).into(), data.clone(), 32 * 1024).await?;
                }
                write_rec.record(t0.elapsed(), data.len() as u64);

                // Close-to-open visibility check: a DIFFERENT node must read it immediately!
                let peer = &nodes[(idx + 1) % NODE_COUNT];
                let t1 = Instant::now();
                let got = peer.get_part_unchunked(*digest, 0, None).await?;
                verify_blob_sha256(digest, &got);
                read_rec.record(t1.elapsed(), got.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    // 4 Mutable AC writers + readers across peers.
    for worker_id in 0..4usize {
        let nodes = nodes.clone();
        let write_rec = write_rec.clone();
        let read_rec = read_rec.clone();
        let barrier = barrier.clone();
        let rounds = 8 * scale;
        set.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0x400 + worker_id as u64);
            for seq in 0..rounds {
                let slot = rng.random_range(0..4u32);
                let key = format!("nfs-ac-{slot}");
                let payload = make_ac_payload(
                    u32::try_from(worker_id).unwrap(),
                    seq as u64,
                    rng.random_range(64..=8192),
                );
                let t0 = Instant::now();
                nodes[worker_id % NODE_COUNT]
                    .update_oneshot(StoreKey::new_str(&key), payload.clone())
                    .await?;
                write_rec.record(t0.elapsed(), payload.len() as u64);

                let t1 = Instant::now();
                let got = nodes[(worker_id + 2) % NODE_COUNT]
                    .get_part_unchunked(StoreKey::new_str(&key), 0, None)
                    .await?;
                verify_ac_payload(&got);
                read_rec.record(t1.elapsed(), got.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    // 4 Peer readers racing explicit `remove()` on removable_blobs.
    for worker_id in 0..4usize {
        let nodes = nodes.clone();
        let removable = removable_blobs.clone();
        let read_rec = read_rec.clone();
        let barrier = barrier.clone();
        let rounds = 16 * scale;
        set.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0x440 + worker_id as u64);
            for _ in 0..rounds {
                let (digest, _) = &removable[rng.random_range(0..removable.len())];
                let peer = &nodes[rng.random_range(0..NODE_COUNT)];
                let t0 = Instant::now();
                match peer.get_part_unchunked(*digest, 0, None).await {
                    Ok(got) => {
                        verify_blob_sha256(digest, &got);
                        read_rec.record(t0.elapsed(), got.len() as u64);
                    }
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            Ok::<_, Error>(())
        });
    }

    // 1 Remover task explicitly removing removable_blobs from Node 1.
    {
        let remover_node = nodes[1].clone();
        let removable = removable_blobs.clone();
        let barrier = barrier.clone();
        set.spawn(async move {
            barrier.wait().await;
            for (digest, _) in removable.iter() {
                assert!(
                    StoreDriver::remove(Pin::new(remover_node.as_ref()), (*digest).into()).await?
                );
                tokio::task::yield_now().await;
            }
            Ok::<_, Error>(())
        });
    }

    // 1 NFS silly-rename chaos task planting `.nfs*` placeholders into sharded
    // `sd2/` buckets while traffic runs.
    {
        let content_path = dirs.content_path.clone();
        let silly_planted = silly_planted.clone();
        let barrier = barrier.clone();
        let count = 32 * scale;
        set.spawn(async move {
            barrier.wait().await;
            for i in 0..count {
                let bucket = format!("{:02x}", i % 256);
                let path = format!("{content_path}/{DIGEST_FOLDER_SHARED_V2}/{bucket}/.nfs{i:08x}");
                std::fs::write(&path, b"open-unlinked-nfs-handle")?;
                silly_planted.fetch_add(1, Ordering::Relaxed);
                if i % 16 == 0 {
                    tokio::task::yield_now().await;
                }
            }
            Ok::<_, Error>(())
        });
    }

    while let Some(res) = set.join_next().await {
        res.expect("nfs worker panicked")?;
    }

    // Verify ALL 4 nodes immediately report None for every removed blob!
    let removed_keys: Vec<StoreKey<'static>> =
        removable_blobs.iter().map(|(d, _)| (*d).into()).collect();
    for (idx, node) in nodes.iter().enumerate() {
        let mut results = vec![None; removed_keys.len()];
        node.has_with_results(&removed_keys, &mut results).await?;
        assert!(
            results.iter().all(Option::is_none),
            "NFS node {idx} reported stale positive `has` after peer remove"
        );
    }

    drop(nodes);

    // Phase B: Single-node NFS startup recovery with `.nfs*` in BOTH content_path
    // AND temp_path + `.snapshot` + genuine stale temp garbage.
    let recovery_dirs = ScopedStoreDirs::new("load_04_nfs_recovery");
    let recovery_spec = FilesystemSpec {
        content_path: recovery_dirs.content_path.clone(),
        temp_path: recovery_dirs.temp_path.clone(),
        filesystem_type: FilesystemType::Nfs,
        shared_storage: false,
        ..Default::default()
    };
    let seeded = FilesystemStore::<FileEntryImpl>::new(&recovery_spec).await?;
    for (digest, data) in cas_blobs.iter().take(64) {
        seeded.update_oneshot(*digest, data.clone()).await?;
    }
    drop(seeded);

    let mut preserved_paths = Vec::new();
    let mut pruned_paths = Vec::new();
    fs::create_dir_all(format!("{}/.snapshot", recovery_dirs.content_path)).await?;
    let snap = format!("{}/.snapshot/hourly-0", recovery_dirs.content_path);
    std::fs::write(&snap, b"snapshot-meta")?;
    preserved_paths.push(snap);

    for i in 0..32usize {
        let bucket = format!("{:02x}", i * 7 % 256);
        let content_nfs = format!(
            "{}/{DIGEST_FOLDER_V2}/{bucket}/.nfs0000c{i:04x}",
            recovery_dirs.content_path
        );
        let temp_nfs = format!(
            "{}/{DIGEST_FOLDER_V2}/{bucket}/.nfs0000t{i:04x}",
            recovery_dirs.temp_path
        );
        let temp_junk = format!(
            "{}/{DIGEST_FOLDER_V2}/{bucket}/abandoned-upload-{i}",
            recovery_dirs.temp_path
        );
        std::fs::write(&content_nfs, b"open-content-handle")?;
        std::fs::write(&temp_nfs, b"open-temp-handle")?;
        std::fs::write(&temp_junk, b"stale-temp")?;
        preserved_paths.push(content_nfs);
        preserved_paths.push(temp_nfs);
        pruned_paths.push(temp_junk);
    }

    let recovered = FilesystemStore::<FileEntryImpl>::new(&recovery_spec).await?;
    assert_healthy(&recovered).await;
    for path in &preserved_paths {
        assert!(
            Path::new(path).exists(),
            "NFS recovery must preserve special/silly-rename entry {path}"
        );
    }
    for path in &pruned_paths {
        assert!(
            !Path::new(path).exists(),
            "NFS recovery must prune abandoned non-.nfs temp file {path}"
        );
    }
    for (digest, _) in cas_blobs.iter().take(64) {
        let got = recovered.get_part_unchunked(*digest, 0, None).await?;
        verify_blob_sha256(digest, &got);
    }

    let wall = wall_start.elapsed();
    emit_report_line(&format!(
        "Scenario 4 [nfs] scale={scale} wall_ms={} silly_planted={} removed={} | {} | {}",
        wall.as_millis(),
        silly_planted.load(Ordering::Relaxed),
        removable_blobs.len(),
        write_rec.summary("writes", wall),
        read_rec.summary("reads", wall),
    ));

    drop(recovered);
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 5 (`cephfs`): Depth-2 (`d2/<ab>/<cd>`, 65,536 buckets) 64-way
/// cold-bucket lazy `mkdir` stampede across 4 uncreated leaf buckets for both
/// digest and string keys, plus eviction churn and mixed flat/depth-1/depth-2
/// generation conflict & special-entry crash recovery.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_05_cephfs_depth2_cold_bucket_stampede_and_mixed_recovery() -> Result<(), Error> {
    const COLD_LEAVES: [(u8, u8); 4] = [(0xAB, 0xCD), (0xDE, 0xAD), (0xBE, 0xEF), (0xCA, 0xFE)];

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_05_cephfs");

    let spec = FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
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
    assert_profile(
        &store,
        ResolvedFilesystemType::CephFs,
        ResolvedSyncMode::Data,
        2,
        1024 * 1024,
        false,
    );
    assert_healthy(&store).await;

    // Engineer `64 * scale` distinct digests landing in 4 uncreated depth-2
    // leaf buckets (`ab/cd`, `de/ad`, `be/ef`, `ca/fe`) so 64 tasks hammer the
    // exact same cold leaf directories simultaneously!
    let hot_bucket_count = 64 * scale;
    let cold_bucket_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..hot_bucket_count)
            .map(|i| {
                let (b0, b1) = COLD_LEAVES[i % COLD_LEAVES.len()];
                let mut hash = [0u8; 32];
                hash[0] = b0;
                hash[1] = b1;
                hash[2..10].copy_from_slice(&(i as u64).to_le_bytes());
                let payload = vec![u8::try_from(i % 251).unwrap(); 2048 + (i % 512)];
                let digest = DigestInfo::new(hash, payload.len() as u64);
                (digest, Bytes::from(payload))
            })
            .collect(),
    );

    let write_rec = Arc::new(LatencyRecorder::default());
    let read_rec = Arc::new(LatencyRecorder::default());

    let barrier = Arc::new(Barrier::new(64));
    let mut set = JoinSet::new();
    for task_id in 0..64usize {
        let store = store.clone();
        let blobs = cold_bucket_blobs.clone();
        let write_rec = write_rec.clone();
        let barrier = barrier.clone();
        set.spawn(async move {
            barrier.wait().await;
            for (idx, (digest, data)) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 64 == task_id)
            {
                let t0 = Instant::now();
                store.update_oneshot(*digest, data.clone()).await?;
                write_rec.record(t0.elapsed(), data.len() as u64);
                let t1 = Instant::now();
                store
                    .update_oneshot(
                        StoreKey::new_str(&format!("ceph-cold-str-{idx}")),
                        data.clone(),
                    )
                    .await?;
                write_rec.record(t1.elapsed(), data.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }
    while let Some(res) = set.join_next().await {
        res.expect("cephfs cold-bucket writer panicked")?;
    }

    // Drive heavy eviction churn across `128 * scale` level-2 buckets while
    // concurrent readers verify integrity.
    let churn_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..128 * scale)
            .map(|i| make_blob(0x7777_8888, i as u64, 16 * 1024))
            .collect(),
    );
    let mut churn_set = JoinSet::new();
    for worker_id in 0..16usize {
        let store = store.clone();
        let churn_blobs = churn_blobs.clone();
        let write_rec = write_rec.clone();
        let read_rec = read_rec.clone();
        churn_set.spawn(async move {
            for (digest, data) in churn_blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 16 == worker_id)
                .map(|(_, pair)| pair)
            {
                let t0 = Instant::now();
                store.update_oneshot(*digest, data.clone()).await?;
                write_rec.record(t0.elapsed(), data.len() as u64);
                let t1 = Instant::now();
                match store.get_part_unchunked(*digest, 0, None).await {
                    Ok(got) => {
                        verify_blob_sha256(digest, &got);
                        read_rec.record(t1.elapsed(), got.len() as u64);
                    }
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            Ok::<_, Error>(())
        });
    }
    while let Some(res) = churn_set.join_next().await {
        res.expect("cephfs churn worker panicked")?;
    }

    drop(store);

    // Plant mixed-depth generation conflicts + misplaced shard + corrupt file +
    // special filesystem artifacts, then restart at depth 2 and verify recovery.
    let (mixed_digest, mixed_v3_bytes) = make_blob(0x9999_0001, 42, 4096);
    let b0 = format!("{:02x}", mixed_digest.packed_hash()[0]);
    let b1 = format!("{:02x}", mixed_digest.packed_hash()[1]);
    fs::create_dir_all(format!(
        "{}/{DIGEST_FOLDER_V2}/{b0}/{b1}",
        dirs.content_path
    ))
    .await?;
    fs::create_dir_all(format!("{}/{DIGEST_FOLDER_V2}/ff", dirs.content_path)).await?;
    fs::create_dir_all(format!("{}/.lustre", dirs.content_path)).await?;
    fs::create_dir_all(format!("{}/.snapshot", dirs.content_path)).await?;
    fs::create_dir_all(format!("{}/.zfs", dirs.content_path)).await?;

    std::fs::write(
        format!("{}/{DIGEST_FOLDER_V2}/{mixed_digest}-1", dirs.content_path),
        b"stale-gen-1",
    )?;
    std::fs::write(
        format!(
            "{}/{DIGEST_FOLDER_V2}/{b0}/{mixed_digest}-2",
            dirs.content_path
        ),
        b"stale-gen-2",
    )?;
    std::fs::write(
        format!(
            "{}/{DIGEST_FOLDER_V2}/{b0}/{b1}/{mixed_digest}-3",
            dirs.content_path
        ),
        &mixed_v3_bytes,
    )?;

    let misplaced_digest = DigestInfo::new([0x00; 32], 12);
    let misplaced_path = format!(
        "{}/{DIGEST_FOLDER_V2}/ff/{misplaced_digest}-99",
        dirs.content_path
    );
    let corrupt_leaf_path = format!(
        "{}/{DIGEST_FOLDER_V2}/{b0}/{b1}/not_valid_blob",
        dirs.content_path
    );
    let lustre_fid = format!("{}/.lustre/fid", dirs.content_path);
    let snap_file = format!("{}/.snapshot/snap0", dirs.content_path);
    let zfs_file = format!("{}/.zfs/snap1", dirs.content_path);
    std::fs::write(&misplaced_path, b"wrong-bucket")?;
    std::fs::write(&corrupt_leaf_path, b"corrupt")?;
    std::fs::write(&lustre_fid, b"lustre-fid")?;
    std::fs::write(&snap_file, b"snap")?;
    std::fs::write(&zfs_file, b"zfs")?;

    let recovered = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
        filesystem_type: FilesystemType::CephFs,
        directory_sharding_depth: Some(2),
        ..Default::default()
    })
    .await?;

    let got_mixed = recovered.get_part_unchunked(mixed_digest, 0, None).await?;
    verify_blob_sha256(&mixed_digest, &got_mixed);
    assert!(!Path::new(&misplaced_path).exists());
    assert!(!Path::new(&corrupt_leaf_path).exists());
    assert!(Path::new(&lustre_fid).exists());
    assert!(Path::new(&snap_file).exists());
    assert!(Path::new(&zfs_file).exists());

    let wall = wall_start.elapsed();
    emit_report_line(&format!(
        "Scenario 5 [cephfs] scale={scale} wall_ms={} cold_bucket_uploads={} | {} | {}",
        wall.as_millis(),
        hot_bucket_count * 2,
        write_rec.summary("writes", wall),
        read_rec.summary("reads", wall),
    ));

    drop(recovered);
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 6 (`gpfs`): 4-node shared IBM Storage Scale (`GPFS`) large-artifact
/// parallel streaming (1 MiB – 4 MiB blobs with `evict_page_cache: true`) +
/// 16-way randomized byte-range reads straddling the 1 MiB read-buffer boundary
/// + `.snapshots` directory preservation.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_06_gpfs_large_artifact_parallel_streaming_and_range_reads() -> Result<(), Error> {
    const NODE_COUNT: usize = 4;

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_06_gpfs");
    let staging_dir = make_temp_path("load_06_gpfs_staging");
    fs::create_dir_all(&staging_dir).await?;

    // Plant IBM Storage Scale `.snapshots` tree before boot.
    fs::create_dir_all(format!("{}/.snapshots/daily-0", dirs.content_path)).await?;
    let snapshot_sentinel = format!("{}/.snapshots/daily-0/manifest", dirs.content_path);
    std::fs::write(&snapshot_sentinel, b"gpfs-immutable-snapshot")?;

    let spec = FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
        filesystem_type: FilesystemType::Gpfs,
        shared_storage: true,
        evict_page_cache: true,
        ..Default::default()
    };
    let mut nodes = Vec::with_capacity(NODE_COUNT);
    for _ in 0..NODE_COUNT {
        let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
        assert_profile(
            &store,
            ResolvedFilesystemType::Gpfs,
            ResolvedSyncMode::Data,
            1,
            1024 * 1024,
            true,
        );
        nodes.push(store);
    }
    let nodes = Arc::new(nodes);

    // Build `8 * scale` large blobs (1 MiB, 1.5 MiB, 2.5 MiB, 4 MiB -> ~18 MiB at 1x, ~360 MiB at 20x).
    let large_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..8 * scale)
            .map(|i| {
                let len = match i % 4 {
                    0 => 1024 * 1024 + 13,
                    1 => 1536 * 1024 + 777,
                    2 => 2560 * 1024 + 4093,
                    _ => 4 * 1024 * 1024,
                };
                make_blob(0x0606_0001, i as u64, len)
            })
            .collect(),
    );

    let write_rec = Arc::new(LatencyRecorder::default());
    let read_rec = Arc::new(LatencyRecorder::default());

    // Phase A: 8 parallel writers streaming multi-MiB blobs via all 3 upload APIs.
    let mut wset = JoinSet::new();
    for worker_id in 0..8usize {
        let nodes = nodes.clone();
        let blobs = large_blobs.clone();
        let write_rec = write_rec.clone();
        let staging_dir = staging_dir.clone();
        wset.spawn(async move {
            for (idx, (digest, data)) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 8 == worker_id)
            {
                let node = &nodes[idx % NODE_COUNT];
                let t0 = Instant::now();
                match idx % 3 {
                    0 => upload_streamed(node, (*digest).into(), data.clone(), 256 * 1024).await?,
                    1 => upload_whole_file(node, &staging_dir, *digest, data).await?,
                    _ => node.update_oneshot(*digest, data.clone()).await?,
                }
                write_rec.record(t0.elapsed(), data.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }
    while let Some(res) = wset.join_next().await {
        res.expect("gpfs writer panicked")?;
    }

    // Verify cross-node `has_with_results` reports exact multi-MiB sizes.
    let all_keys: Vec<StoreKey<'static>> = large_blobs.iter().map(|(d, _)| (*d).into()).collect();
    let mut has_results = vec![None; all_keys.len()];
    nodes[3]
        .has_with_results(&all_keys, &mut has_results)
        .await?;
    for ((digest, _), res) in large_blobs.iter().zip(has_results) {
        assert_eq!(res, Some(digest.size_bytes()));
    }

    // Phase B: 16 concurrent peer readers hammering randomized unaligned ranges
    // straddling the 1 MiB read-buffer boundary + full-blob SHA-256 verification!
    let mut rset = JoinSet::new();
    for worker_id in 0..16usize {
        let nodes = nodes.clone();
        let blobs = large_blobs.clone();
        let read_rec = read_rec.clone();
        let rounds = 8 * scale;
        rset.spawn(async move {
            let mut rng = SmallRng::seed_from_u64(0x6000 + worker_id as u64);
            for round in 0..rounds {
                let idx = rng.random_range(0..blobs.len());
                let (digest, expected) = &blobs[idx];
                // Always read from a different node than the writer.
                let peer = &nodes[(idx + 1 + (worker_id % 3)) % NODE_COUNT];
                let t0 = Instant::now();
                match round % 4 {
                    // Straddle the 1 MiB read-buffer boundary (`1 MiB - 73 .. 1 MiB + 128 KiB`).
                    0 => {
                        let offset = 1024 * 1024 - 73;
                        let len = (128 * 1024 + 199).min(expected.len() - offset);
                        let got = peer
                            .get_part_unchunked(*digest, offset as u64, Some(len as u64))
                            .await?;
                        assert_eq!(got.as_ref(), &expected[offset..offset + len]);
                        read_rec.record(t0.elapsed(), got.len() as u64);
                    }
                    // 1-byte tail slice.
                    1 => {
                        let offset = expected.len() - 1;
                        let got = peer
                            .get_part_unchunked(*digest, offset as u64, Some(1))
                            .await?;
                        assert_eq!(got.as_ref(), &expected[offset..]);
                        read_rec.record(t0.elapsed(), 1);
                    }
                    // Random unaligned slice up to 512 KiB.
                    2 => {
                        let offset = rng.random_range(0..expected.len() - 1);
                        let max_len = (expected.len() - offset).min(512 * 1024);
                        let len = rng.random_range(1..=max_len);
                        let got = peer
                            .get_part_unchunked(*digest, offset as u64, Some(len as u64))
                            .await?;
                        assert_eq!(got.as_ref(), &expected[offset..offset + len]);
                        read_rec.record(t0.elapsed(), got.len() as u64);
                    }
                    // Full multi-MiB read + SHA-256 verification.
                    _ => {
                        let got = peer.get_part_unchunked(*digest, 0, None).await?;
                        verify_blob_sha256(digest, &got);
                        read_rec.record(t0.elapsed(), got.len() as u64);
                    }
                }
            }
            Ok::<_, Error>(())
        });
    }
    while let Some(res) = rset.join_next().await {
        res.expect("gpfs reader panicked")?;
    }

    assert!(
        Path::new(&snapshot_sentinel).exists(),
        "GPFS `.snapshots` entry must remain untouched"
    );
    assert_healthy(&nodes[0]).await;

    let wall = wall_start.elapsed();
    emit_report_line(&format!(
        "Scenario 6 [gpfs] scale={scale} wall_ms={} large_blobs={} | {} | {}",
        wall.as_millis(),
        large_blobs.len(),
        write_rec.summary("writes", wall),
        read_rec.summary("reads", wall),
    ));

    drop(nodes);
    drop(std::fs::remove_dir_all(&staging_dir));
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 7 (`beegfs`): 4-node shared `BeeGFS` striped-metadata 256-bucket
/// (`00`..`ff`) fan-out storm + simultaneous cross-node duplicate upload dedup
/// + per-node isolated `.exec` materialization + full 256-bucket cold-boot
/// startup scan.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_07_beegfs_256_bucket_metadata_fanout_and_cross_node_dedup() -> Result<(), Error> {
    const NODE_COUNT: usize = 4;

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_07_beegfs");

    let shared_spec = FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
        filesystem_type: FilesystemType::BeeGfs,
        shared_storage: true,
        ..Default::default()
    };
    let mut nodes = Vec::with_capacity(NODE_COUNT);
    for _ in 0..NODE_COUNT {
        let store = FilesystemStore::<FileEntryImpl>::new(&shared_spec).await?;
        assert_profile(
            &store,
            ResolvedFilesystemType::BeeGfs,
            ResolvedSyncMode::Data,
            1,
            1024 * 1024,
            true,
        );
        nodes.push(store);
    }
    let nodes = Arc::new(nodes);

    // Engineer `256 * scale` blobs guaranteeing EVERY SINGLE hex shard bucket
    // `00`..`ff` is populated `scale` times!
    let fanout_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..256 * scale)
            .map(|i| {
                let bucket = u8::try_from(i % 256).unwrap();
                let len = 512 + (i % 7) * 512;
                make_bucketed_blob(bucket, i as u64, len)
            })
            .collect(),
    );

    let write_rec = Arc::new(LatencyRecorder::default());
    let read_rec = Arc::new(LatencyRecorder::default());

    // Phase A: 16 concurrent writers fan out across all 256 buckets, while a
    // second wave races duplicate uploads of the first 256 bucket heads across
    // different nodes + materializes executable variants on every node!
    let barrier = Arc::new(Barrier::new(20));
    let mut set = JoinSet::new();
    for worker_id in 0..16usize {
        let nodes = nodes.clone();
        let blobs = fanout_blobs.clone();
        let write_rec = write_rec.clone();
        let barrier = barrier.clone();
        set.spawn(async move {
            barrier.wait().await;
            for (idx, (digest, data)) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 16 == worker_id)
            {
                let node = &nodes[idx % NODE_COUNT];
                let t0 = Instant::now();
                node.update_oneshot(*digest, data.clone()).await?;
                write_rec.record(t0.elapsed(), data.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    // 4 Cross-node duplicate upload + exec-variant racers hammering the first 64 buckets.
    for node_idx in 0..NODE_COUNT {
        let node = nodes[node_idx].clone();
        let blobs = fanout_blobs.clone();
        let write_rec = write_rec.clone();
        let read_rec = read_rec.clone();
        let barrier = barrier.clone();
        set.spawn(async move {
            barrier.wait().await;
            for (digest, expected) in blobs.iter().take(64) {
                let t0 = Instant::now();
                node.update_oneshot(*digest, expected.clone()).await?;
                write_rec.record(t0.elapsed(), expected.len() as u64);
                node.lease_digest(digest);
                let t1 = Instant::now();
                let source = node.get_executable_source(digest).await?;
                let bytes = std::fs::read(source.path())?;
                verify_bucketed_blob(digest, expected, &bytes);
                read_rec.record(t1.elapsed(), bytes.len() as u64);
                node.release_digests(&[*digest]).await;
            }
            Ok::<_, Error>(())
        });
    }

    while let Some(res) = set.join_next().await {
        res.expect("beegfs worker panicked")?;
    }

    // Confirm ALL 256 buckets on disk contain at least `scale` files and every
    // single blob is readable from a peer node!
    for bucket in 0u8..=u8::MAX {
        let bucket_dir = format!(
            "{}/{DIGEST_FOLDER_SHARED_V2}/{bucket:02x}",
            dirs.content_path
        );
        let count = count_files_recursive(Path::new(&bucket_dir));
        assert!(
            count >= scale,
            "BeeGFS bucket {bucket:02x} expected >= {scale} files, found {count}"
        );
    }
    let all_keys: Vec<StoreKey<'static>> = fanout_blobs.iter().map(|(d, _)| (*d).into()).collect();
    let mut results = vec![None; all_keys.len()];
    nodes[3].has_with_results(&all_keys, &mut results).await?;
    assert!(results.iter().all(Option::is_some));

    drop(nodes);

    // Phase B: Single-node `BeeGFS` cold-boot metadata scan over ALL 256
    // populated buckets (`256 * scale` files scanned with `scan_conc=64`).
    let scan_dirs = ScopedStoreDirs::new("load_07_beegfs_scan");
    let scan_spec = FilesystemSpec {
        content_path: scan_dirs.content_path.clone(),
        temp_path: scan_dirs.temp_path.clone(),
        filesystem_type: FilesystemType::BeeGfs,
        shared_storage: false,
        ..Default::default()
    };
    let prefill = FilesystemStore::<FileEntryImpl>::new(&scan_spec).await?;
    let mut prefill_set = JoinSet::new();
    for worker_id in 0..8usize {
        let store = prefill.clone();
        let blobs = fanout_blobs.clone();
        prefill_set.spawn(async move {
            for (digest, data) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 8 == worker_id)
                .map(|(_, pair)| pair)
            {
                store.update_oneshot(*digest, data.clone()).await?;
            }
            Ok::<_, Error>(())
        });
    }
    while let Some(res) = prefill_set.join_next().await {
        res.expect("beegfs prefill panicked")?;
    }
    drop(prefill);

    let scan_start = Instant::now();
    let rebooted = FilesystemStore::<FileEntryImpl>::new(&scan_spec).await?;
    let scan_ms = scan_start.elapsed().as_millis();
    assert_healthy(&rebooted).await;

    let mut scan_results = vec![None; all_keys.len()];
    rebooted
        .has_with_results(&all_keys, &mut scan_results)
        .await?;
    assert!(
        scan_results.iter().all(Option::is_some),
        "BeeGFS cold-boot scan missed entries across the 256 buckets"
    );

    let wall = wall_start.elapsed();
    emit_report_line(&format!(
        "Scenario 7 [beegfs] scale={scale} wall_ms={} cold_scan_files={} cold_scan_ms={scan_ms} | {} | {}",
        wall.as_millis(),
        fanout_blobs.len(),
        write_rec.summary("writes", wall),
        read_rec.summary("reads", wall),
    ));

    drop(rebooted);
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 8 (`weka`): 4-node shared WEKA all-NVMe high-concurrency (48-task)
/// mixed-IOPS burst with giant 256-key `FindMissingBlobs` (`has_with_results`)
/// batches, range & full reads, executable variants, and continuous health checks.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_08_weka_high_concurrency_mixed_iops_and_giant_find_missing() -> Result<(), Error>
{
    const NODE_COUNT: usize = 4;

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_08_weka");

    let spec = FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
        filesystem_type: FilesystemType::Weka,
        shared_storage: true,
        ..Default::default()
    };
    let mut nodes = Vec::with_capacity(NODE_COUNT);
    for _ in 0..NODE_COUNT {
        let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
        assert_profile(
            &store,
            ResolvedFilesystemType::Weka,
            ResolvedSyncMode::Data,
            1,
            512 * 1024,
            true,
        );
        assert_eq!(store.profile().metadata_scan_concurrency, 128);
        nodes.push(store);
    }
    let nodes = Arc::new(nodes);

    let blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..128 * scale)
            .map(|i| {
                let len = match i % 5 {
                    0 => 256,
                    1 => 2048,
                    2 => 16 * 1024,
                    3 => 64 * 1024,
                    _ => 128 * 1024,
                };
                make_blob(0x0808_0001, i as u64, len)
            })
            .collect(),
    );
    // Pre-seed first 32 blobs for immediate exec/read bursts.
    for (digest, data) in blobs.iter().take(32) {
        nodes[0].update_oneshot(*digest, data.clone()).await?;
    }

    let write_rec = Arc::new(LatencyRecorder::default());
    let read_rec = Arc::new(LatencyRecorder::default());
    let has_rec = Arc::new(LatencyRecorder::default());
    let total_stat_lookups = Arc::new(AtomicU64::new(0));
    let health_checks = Arc::new(AtomicU64::new(0));

    // 48 concurrent tasks: 16 writers + 16 giant-batch FindMissingBlobs +
    // 12 mixed readers + 4 exec & health probers.
    let barrier = Arc::new(Barrier::new(48));
    let mut set = JoinSet::new();

    for worker_id in 0..16usize {
        let nodes = nodes.clone();
        let blobs = blobs.clone();
        let write_rec = write_rec.clone();
        let barrier = barrier.clone();
        set.spawn(async move {
            barrier.wait().await;
            for (idx, (digest, data)) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 16 == worker_id)
            {
                let node = &nodes[idx % NODE_COUNT];
                let t0 = Instant::now();
                if idx % 3 == 0 {
                    upload_streamed(node, (*digest).into(), data.clone(), 16 * 1024).await?;
                } else {
                    node.update_oneshot(*digest, data.clone()).await?;
                }
                write_rec.record(t0.elapsed(), data.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    for worker_id in 0..16usize {
        let nodes = nodes.clone();
        let blobs = blobs.clone();
        let has_rec = has_rec.clone();
        let total_stat_lookups = total_stat_lookups.clone();
        let barrier = barrier.clone();
        let rounds = 10 * scale;
        set.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0x8100 + worker_id as u64);
            let absent_digest = DigestInfo::new([0xFE; 32], 42);
            for _ in 0..rounds {
                let node = &nodes[rng.random_range(0..NODE_COUNT)];
                let mut batch: Vec<StoreKey<'static>> = Vec::with_capacity(256);
                for _ in 0..240 {
                    batch.push(blobs[rng.random_range(0..blobs.len())].0.into());
                }
                for _ in 0..16 {
                    batch.push(absent_digest.into());
                }
                let mut results = vec![None; batch.len()];
                let t0 = Instant::now();
                node.has_with_results(&batch, &mut results).await?;
                has_rec.record(t0.elapsed(), 0);
                total_stat_lookups.fetch_add(batch.len() as u64, Ordering::Relaxed);
                assert!(
                    results[240..].iter().all(Option::is_none),
                    "WEKA giant FindMissingBlobs returned positive for absent key"
                );
            }
            Ok::<_, Error>(())
        });
    }

    for worker_id in 0..12usize {
        let nodes = nodes.clone();
        let blobs = blobs.clone();
        let read_rec = read_rec.clone();
        let barrier = barrier.clone();
        let rounds = 25 * scale;
        set.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0x8200 + worker_id as u64);
            for round in 0..rounds {
                let (digest, expected) = &blobs[rng.random_range(0..blobs.len())];
                let node = &nodes[rng.random_range(0..NODE_COUNT)];
                let t0 = Instant::now();
                if round % 2 == 0 {
                    match node.get_part_unchunked(*digest, 0, None).await {
                        Ok(got) => {
                            verify_blob_sha256(digest, &got);
                            read_rec.record(t0.elapsed(), got.len() as u64);
                        }
                        Err(err) if err.code == Code::NotFound => {}
                        Err(err) => return Err(err),
                    }
                } else {
                    let offset = rng.random_range(0..expected.len() / 2);
                    let len = rng.random_range(1..=(expected.len() - offset));
                    match node
                        .get_part_unchunked(*digest, offset as u64, Some(len as u64))
                        .await
                    {
                        Ok(slice) => {
                            assert_eq!(slice.as_ref(), &expected[offset..offset + len]);
                            read_rec.record(t0.elapsed(), slice.len() as u64);
                        }
                        Err(err) if err.code == Code::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }
            }
            Ok::<_, Error>(())
        });
    }

    for worker_id in 0..4usize {
        let nodes = nodes.clone();
        let blobs = blobs.clone();
        let health_checks = health_checks.clone();
        let barrier = barrier.clone();
        let rounds = 10 * scale;
        set.spawn(async move {
            barrier.wait().await;
            let node = &nodes[worker_id % NODE_COUNT];
            let exec_digests: Vec<DigestInfo> = blobs.iter().take(8).map(|(d, _)| *d).collect();
            for _ in 0..rounds {
                assert_healthy(node).await;
                health_checks.fetch_add(1, Ordering::Relaxed);
                for d in &exec_digests {
                    node.lease_digest(d);
                }
                let sources = node.get_executable_sources(&exec_digests).await;
                for (digest, res) in exec_digests.iter().zip(sources) {
                    let src = res?;
                    let bytes = std::fs::read(src.path())?;
                    verify_blob_sha256(digest, &bytes);
                }
                node.release_digests(&exec_digests).await;
            }
            Ok::<_, Error>(())
        });
    }

    while let Some(res) = set.join_next().await {
        res.expect("weka worker panicked")?;
    }

    // Post-storm: 100% of blobs must be visible in a full batch across a peer node.
    let all_keys: Vec<StoreKey<'static>> = blobs.iter().map(|(d, _)| (*d).into()).collect();
    let mut all_res = vec![None; all_keys.len()];
    nodes[3].has_with_results(&all_keys, &mut all_res).await?;
    assert!(all_res.iter().all(Option::is_some));

    let wall = wall_start.elapsed();
    emit_report_line(&format!(
        "Scenario 8 [weka] scale={scale} wall_ms={} stat_lookups={} health_checks={} | {} | {} | {}",
        wall.as_millis(),
        total_stat_lookups.load(Ordering::Relaxed),
        health_checks.load(Ordering::Relaxed),
        write_rec.summary("writes", wall),
        read_rec.summary("reads", wall),
        has_rec.summary("has_batches", wall),
    ));

    drop(nodes);
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 9 (`fuse`): 4-node shared FUSE mount (`gcsfuse`/`s3fs`/`JuiceFS`)
/// with strict write-semaphore backpressure (`max_concurrent_writes: 4`),
/// randomized mid-stream cancellation torture, concurrent peer polling,
/// cross-node `remove()`, blob resurrection after delete, and zero temp/FD leaks.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_09_fuse_write_backpressure_cancellation_and_remove_torture() -> Result<(), Error>
{
    const NODE_COUNT: usize = 4;

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_09_fuse");

    let spec = FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
        filesystem_type: FilesystemType::Fuse,
        shared_storage: true,
        max_concurrent_writes: 4,
        ..Default::default()
    };
    let mut nodes = Vec::with_capacity(NODE_COUNT);
    for _ in 0..NODE_COUNT {
        let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
        assert_profile(
            &store,
            ResolvedFilesystemType::Fuse,
            ResolvedSyncMode::Data,
            1,
            512 * 1024,
            true,
        );
        assert!(store.profile().tolerant_chmod);
        nodes.push(store);
    }
    let nodes = Arc::new(nodes);

    let total_uploads = 60 * scale;
    let mut completed_blobs = Vec::new();
    let mut cancelled_digests = Vec::new();
    let mut all_upload_specs = Vec::with_capacity(total_uploads);

    for idx in 0..total_uploads {
        let len = 128 * 1024 + (idx % 16) * 16 * 1024 + (idx * 37 % 1024);
        let (digest, data) = make_blob(0xABCD_EF01, idx as u64, len);
        let should_cancel = idx % 3 == 0;
        if should_cancel {
            cancelled_digests.push(digest);
        } else {
            completed_blobs.push((digest, data.clone()));
        }
        all_upload_specs.push((idx, digest, data, should_cancel));
    }

    let cancelled_shared = Arc::new(cancelled_digests);
    let stop_poller = Arc::new(AtomicBool::new(false));
    let write_rec = Arc::new(LatencyRecorder::default());

    // Background peer poller checking that cancelled uploads NEVER appear as
    // truncated/corrupt blobs even mid-flight!
    let poller = {
        let peer = nodes[3].clone();
        let cancelled = cancelled_shared.clone();
        let stop = stop_poller.clone();
        spawn!("fuse_cancel_peer_poller", async move {
            let mut rng = SmallRng::seed_from_u64(0x9001);
            while !stop.load(Ordering::Relaxed) {
                let digest = cancelled[rng.random_range(0..cancelled.len())];
                assert_eq!(
                    peer.has(digest).await?,
                    None,
                    "cancelled FUSE upload became visible mid-flight for {digest}"
                );
                tokio::task::yield_now().await;
            }
            Ok::<_, Error>(())
        })
    };

    let mut set = JoinSet::new();
    for (idx, digest, data, should_cancel) in all_upload_specs {
        let store = nodes[idx % NODE_COUNT].clone();
        let write_rec = write_rec.clone();
        set.spawn(async move {
            if should_cancel {
                let (mut tx, rx) = make_buf_channel_pair();
                let total = data.len() as u64;
                let upload_fut = store.update(digest, rx, UploadSizeInfo::ExactSize(total));
                tokio::pin!(upload_fut);
                // Cancel at randomized chunk depth: 0, 1, 2, or 6 chunks (16 KiB each).
                let chunks_before_abort = match idx % 4 {
                    0 => 0usize,
                    1 => 1,
                    2 => 2,
                    _ => 6,
                };
                let send_part = async {
                    for c in 0..chunks_before_abort {
                        let start = c * 16 * 1024;
                        let end = (start + 16 * 1024).min(data.len());
                        drop(tx.send(data.slice(start..end)).await);
                    }
                };
                tokio::select! {
                    () = send_part => {}
                    _ = &mut upload_fut => {}
                }
                drop(tx);
                Ok::<_, Error>(())
            } else {
                let t0 = Instant::now();
                upload_streamed(&store, digest.into(), data.clone(), 16 * 1024).await?;
                write_rec.record(t0.elapsed(), data.len() as u64);
                Ok::<_, Error>(())
            }
        });
    }

    while let Some(res) = set.join_next().await {
        res.expect("fuse cancellation torture task panicked")?;
    }
    stop_poller.store(true, Ordering::Relaxed);
    poller.await.expect("poller panicked")?;

    wait_for_empty_dir(Path::new(&dirs.temp_path)).await;

    // 1) ZERO cancelled blobs may exist on shared disk.
    let cancelled_keys: Vec<StoreKey<'static>> =
        cancelled_shared.iter().copied().map(Into::into).collect();
    let mut cancelled_results = vec![None; cancelled_keys.len()];
    nodes[2]
        .has_with_results(&cancelled_keys, &mut cancelled_results)
        .await?;
    assert!(
        cancelled_results.iter().all(Option::is_none),
        "cancelled mid-stream upload leaked onto shared FUSE mount"
    );

    // 2) 100% of completed blobs must be readable by peers and hash cleanly.
    for (idx, (digest, _)) in completed_blobs.iter().enumerate() {
        let peer = &nodes[(idx + 1) % NODE_COUNT];
        let got = peer.get_part_unchunked(*digest, 0, None).await?;
        verify_blob_sha256(digest, &got);
    }

    // 3) Explicitly delete half the completed blobs via Node 2, verify Node 0
    // immediately sees them removed, then resurrect a quarter of them!
    let mut removed_set = HashSet::new();
    let mut to_resurrect = Vec::new();
    for (idx, (digest, data)) in completed_blobs.iter().enumerate().step_by(2) {
        assert!(
            StoreDriver::remove(Pin::new(nodes[2].as_ref()), (*digest).into()).await?,
            "expected shared FUSE remove to return true for {digest}"
        );
        removed_set.insert(*digest);
        if idx % 4 == 0 {
            to_resurrect.push((*digest, data.clone()));
        }
    }
    for (digest, _) in &completed_blobs {
        let expected = if removed_set.contains(digest) {
            None
        } else {
            Some(digest.size_bytes())
        };
        assert_eq!(nodes[0].has(*digest).await?, expected);
    }
    for (digest, data) in &to_resurrect {
        nodes[1].update_oneshot(*digest, data.clone()).await?;
        let got = nodes[3].get_part_unchunked(*digest, 0, None).await?;
        verify_blob_sha256(digest, &got);
    }

    wait_for_empty_dir(Path::new(&dirs.temp_path)).await;
    assert_eq!(
        count_files_recursive(Path::new(&dirs.temp_path)),
        0,
        "FUSE scenario leaked temp files after cancellations/removes"
    );
    assert_healthy(&nodes[0]).await;

    let wall = wall_start.elapsed();
    emit_report_line(&format!(
        "Scenario 9 [fuse] scale={scale} wall_ms={} completed={} cancelled={} removed={} resurrected={} | {}",
        wall.as_millis(),
        completed_blobs.len(),
        cancelled_shared.len(),
        removed_set.len(),
        to_resurrect.len(),
        write_rec.summary("writes", wall),
    ));

    drop(nodes);
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 10 (`smb`): 4-node shared SMB / CIFS enterprise share churn —
/// mixed CAS across all 3 upload APIs, mutable AC overwrites (string + digest),
/// concurrent cross-node `remove()` + re-upload cycles, peer readers, and
/// rolling restarts of Nodes 2 & 3 mid-traffic.
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_10_smb_shared_multinode_ac_cas_remove_and_restart_churn() -> Result<(), Error> {
    const NODE_COUNT: usize = 4;

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let wall_start = Instant::now();
    let dirs = ScopedStoreDirs::new("load_10_smb");
    let staging_dir = make_temp_path("load_10_smb_staging");
    fs::create_dir_all(&staging_dir).await?;

    let make_spec = || FilesystemSpec {
        content_path: dirs.content_path.clone(),
        temp_path: dirs.temp_path.clone(),
        filesystem_type: FilesystemType::Smb,
        shared_storage: true,
        ..Default::default()
    };

    let mut node_slots: Vec<Arc<RwLock<Arc<FilesystemStore<FileEntryImpl>>>>> =
        Vec::with_capacity(NODE_COUNT);
    for _ in 0..NODE_COUNT {
        let store = FilesystemStore::<FileEntryImpl>::new(&make_spec()).await?;
        assert_profile(
            &store,
            ResolvedFilesystemType::Smb,
            ResolvedSyncMode::Data,
            1,
            256 * 1024,
            true,
        );
        assert!(store.profile().tolerant_chmod);
        node_slots.push(Arc::new(RwLock::new(store)));
    }
    let nodes = Arc::new(node_slots);
    assert!(
        !Path::new(&format!("{}.flush_sentinel", dirs.content_path)).exists(),
        "SMB sync=Data must never create a flush sentinel"
    );

    let cas_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..64 * scale)
            .map(|i| make_blob(0x1010_0001, i as u64, 4096 + (i % 6) * 16 * 1024))
            .collect(),
    );
    let churn_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..16u64)
            .map(|i| {
                make_blob(
                    0x1010_0002,
                    i,
                    12 * 1024 + (usize::try_from(i).unwrap() * 313),
                )
            })
            .collect(),
    );

    // Seed AC keys and churn blobs.
    {
        let seed = nodes[0].read().clone();
        for i in 0..4u32 {
            let p = make_ac_payload(0, u64::from(i), 512);
            seed.update_oneshot(StoreKey::new_str(&format!("smb-ac-{i}")), p.clone())
                .await?;
            seed.update_oneshot(
                DigestInfo::new([0xB0 + u8::try_from(i).unwrap(); 32], 777),
                p,
            )
            .await?;
        }
        for (digest, data) in churn_blobs.iter() {
            seed.update_oneshot(*digest, data.clone()).await?;
        }
    }

    // Hold a live in-flight temp file on Node 0 across rolling restarts.
    let node0 = nodes[0].read().clone();
    let (pinned_temp_entry, pinned_temp_slot, pinned_temp_path) = node0
        .make_temp_file(make_temp_key(&churn_blobs[0].0.into()))
        .await?;

    let write_rec = Arc::new(LatencyRecorder::default());
    let read_rec = Arc::new(LatencyRecorder::default());
    let churn_removes = Arc::new(AtomicU64::new(0));
    let restarts = Arc::new(AtomicU64::new(0));
    let stop_chaos = Arc::new(AtomicBool::new(false));

    let barrier = Arc::new(Barrier::new(21)); // 8 CAS + 4 AC + 4 churn + 4 readers + 1 restarter
    let mut workers = JoinSet::new();

    // 8 CAS writers using all 3 upload paths.
    for worker_id in 0..8usize {
        let nodes = nodes.clone();
        let blobs = cas_blobs.clone();
        let write_rec = write_rec.clone();
        let staging_dir = staging_dir.clone();
        let barrier = barrier.clone();
        workers.spawn(async move {
            barrier.wait().await;
            for (idx, (digest, data)) in blobs
                .iter()
                .enumerate()
                .filter(|(idx, _)| idx % 8 == worker_id)
            {
                let node = nodes[idx % NODE_COUNT].read().clone();
                let t0 = Instant::now();
                match idx % 3 {
                    0 => node.update_oneshot(*digest, data.clone()).await?,
                    1 => upload_streamed(&node, (*digest).into(), data.clone(), 16 * 1024).await?,
                    _ => upload_whole_file(&node, &staging_dir, *digest, data).await?,
                }
                write_rec.record(t0.elapsed(), data.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    // 4 Mutable AC writers (both string + digest keys).
    for worker_id in 0..4usize {
        let nodes = nodes.clone();
        let write_rec = write_rec.clone();
        let barrier = barrier.clone();
        let rounds = 12 * scale;
        workers.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0xA100 + worker_id as u64);
            for seq in 0..rounds {
                let slot = rng.random_range(0..4u32);
                let payload = make_ac_payload(
                    u32::try_from(worker_id).unwrap(),
                    seq as u64,
                    rng.random_range(64..=8192),
                );
                let node = nodes[rng.random_range(0..NODE_COUNT)].read().clone();
                let t0 = Instant::now();
                if seq % 2 == 0 {
                    node.update_oneshot(
                        StoreKey::new_str(&format!("smb-ac-{slot}")),
                        payload.clone(),
                    )
                    .await?;
                } else {
                    node.update_oneshot(
                        DigestInfo::new([0xB0 + u8::try_from(slot).unwrap(); 32], 777),
                        payload.clone(),
                    )
                    .await?;
                }
                write_rec.record(t0.elapsed(), payload.len() as u64);
            }
            Ok::<_, Error>(())
        });
    }

    // 4 Remove + re-upload churners racing readers on churn_blobs.
    for worker_id in 0..4usize {
        let nodes = nodes.clone();
        let churn = churn_blobs.clone();
        let churn_removes = churn_removes.clone();
        let barrier = barrier.clone();
        let rounds = 8 * scale;
        workers.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0xA200 + worker_id as u64);
            for _ in 0..rounds {
                let (digest, data) = &churn[rng.random_range(0..churn.len())];
                let remover = nodes[rng.random_range(0..NODE_COUNT)].read().clone();
                if StoreDriver::remove(Pin::new(remover.as_ref()), (*digest).into()).await? {
                    churn_removes.fetch_add(1, Ordering::Relaxed);
                }
                let reuploader = nodes[rng.random_range(0..NODE_COUNT)].read().clone();
                reuploader.update_oneshot(*digest, data.clone()).await?;
            }
            Ok::<_, Error>(())
        });
    }

    // 4 Peer readers verifying AC integrity + churn_blobs (exact bytes or clean NotFound).
    for worker_id in 0..4usize {
        let nodes = nodes.clone();
        let churn = churn_blobs.clone();
        let read_rec = read_rec.clone();
        let barrier = barrier.clone();
        let rounds = 20 * scale;
        workers.spawn(async move {
            barrier.wait().await;
            let mut rng = SmallRng::seed_from_u64(0xA300 + worker_id as u64);
            for _ in 0..rounds {
                let node = nodes[rng.random_range(0..NODE_COUNT)].read().clone();
                let slot = rng.random_range(0..4u32);
                let t0 = Instant::now();
                let s = node
                    .get_part_unchunked(StoreKey::new_str(&format!("smb-ac-{slot}")), 0, None)
                    .await?;
                verify_ac_payload(&s);
                read_rec.record(t0.elapsed(), s.len() as u64);

                let d = node
                    .get_part_unchunked(
                        DigestInfo::new([0xB0 + u8::try_from(slot).unwrap(); 32], 777),
                        0,
                        None,
                    )
                    .await?;
                verify_ac_payload(&d);

                let (digest, _) = &churn[rng.random_range(0..churn.len())];
                let t1 = Instant::now();
                match node.get_part_unchunked(*digest, 0, None).await {
                    Ok(got) => {
                        verify_blob_sha256(digest, &got);
                        read_rec.record(t1.elapsed(), got.len() as u64);
                    }
                    Err(err) if err.code == Code::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            Ok::<_, Error>(())
        });
    }

    let restart_handle = {
        let nodes = nodes.clone();
        let stop_chaos = stop_chaos.clone();
        let restarts = restarts.clone();
        let barrier = barrier.clone();
        let content_path = dirs.content_path.clone();
        let temp_path = dirs.temp_path.clone();
        let max_restarts = (2 * scale).min(32);
        spawn!("loadtest_smb_rolling_restarter", async move {
            barrier.wait().await;
            let mut round = 0usize;
            while !stop_chaos.load(Ordering::Relaxed) && round < max_restarts {
                let slot = 2 + (round % 2);
                let fresh = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
                    content_path: content_path.clone(),
                    temp_path: temp_path.clone(),
                    filesystem_type: FilesystemType::Smb,
                    shared_storage: true,
                    ..Default::default()
                })
                .await?;
                *nodes[slot].write() = fresh;
                restarts.fetch_add(1, Ordering::Relaxed);
                round += 1;
                tokio::task::yield_now().await;
            }
            Ok::<_, Error>(())
        })
    };

    while let Some(res) = workers.join_next().await {
        res.expect("smb worker panicked")?;
    }
    stop_chaos.store(true, Ordering::Relaxed);
    restart_handle.await.expect("smb restarter panicked")?;

    assert!(
        Path::new(&pinned_temp_path).exists(),
        "SMB rolling restarts clobbered Node 0's live temp file"
    );

    // Cold peer verifier checks 100% of persistent CAS blobs and same-size AC digest overwrite.
    let verifier = FilesystemStore::<FileEntryImpl>::new(&make_spec()).await?;
    assert_healthy(&verifier).await;
    let smb_ac_digest = DigestInfo::new([0xB9; 32], 777);
    let smb_v1 = make_ac_payload(1, 10, 256);
    let smb_v2 = make_ac_payload(2, 20, 256);
    node0.update_oneshot(smb_ac_digest, smb_v1.clone()).await?;
    assert_eq!(
        verifier.get_part_unchunked(smb_ac_digest, 0, None).await?,
        smb_v1
    );
    let node1 = nodes[1].read().clone();
    node1.update_oneshot(smb_ac_digest, smb_v2.clone()).await?;
    assert_eq!(
        verifier.get_part_unchunked(smb_ac_digest, 0, None).await?,
        smb_v2,
        "SMB shared same-size AC digest overwrite must propagate across peers"
    );
    for (digest, _) in cas_blobs.iter() {
        let got = verifier.get_part_unchunked(*digest, 0, None).await?;
        verify_blob_sha256(digest, &got);
    }

    let wall = wall_start.elapsed();
    emit_report_line(&format!(
        "Scenario 10 [smb] scale={scale} wall_ms={} churn_removes={} restarts={} | {} | {}",
        wall.as_millis(),
        churn_removes.load(Ordering::Relaxed),
        restarts.load(Ordering::Relaxed),
        write_rec.summary("writes", wall),
        read_rec.summary("reads", wall),
    ));

    drop(pinned_temp_slot);
    drop(pinned_temp_entry);
    drop(verifier);
    drop(node0);
    drop(nodes);
    drop(std::fs::remove_dir_all(&staging_dir));
    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Fast deterministic generator for multi-MiB blobs: seeds a 64 KiB block with
/// `SmallRng` and stamps each 64 KiB page with `(id, page_idx)` before hashing.
fn make_large_blob(seed: u64, id: u64, len: usize) -> (DigestInfo, Bytes) {
    const PAGE: usize = 64 * 1024;
    let mut rng = SmallRng::seed_from_u64(seed ^ id.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut template = vec![0u8; PAGE];
    rng.fill(&mut template[..]);
    let mut data = vec![0u8; len];
    for (page_idx, chunk) in data.chunks_mut(PAGE).enumerate() {
        chunk.copy_from_slice(&template[..chunk.len()]);
        if chunk.len() >= 16 {
            chunk[0..8].copy_from_slice(&id.to_le_bytes());
            chunk[8..16].copy_from_slice(&(page_idx as u64).to_le_bytes());
        }
    }
    let hash: [u8; 32] = Sha256::digest(&data).into();
    let digest = DigestInfo::new(hash, len as u64);
    (digest, Bytes::from(data))
}

struct ProfileCase {
    label: &'static str,
    fs_type: FilesystemType,
    expected_type: ResolvedFilesystemType,
    expected_sync: ResolvedSyncMode,
    shard_depth: Option<u8>,
    expected_depth: u8,
    expected_read_buf: usize,
    shared_storage: bool,
    node_count: usize,
}

const ALL_10_PROFILES: [ProfileCase; 10] = [
    ProfileCase {
        label: "local",
        fs_type: FilesystemType::Local,
        expected_type: ResolvedFilesystemType::Local,
        expected_sync: ResolvedSyncMode::Full,
        shard_depth: None,
        expected_depth: 0,
        expected_read_buf: 32 * 1024,
        shared_storage: false,
        node_count: 1,
    },
    ProfileCase {
        label: "tmpfs",
        fs_type: FilesystemType::Tmpfs,
        expected_type: ResolvedFilesystemType::Tmpfs,
        expected_sync: ResolvedSyncMode::None,
        shard_depth: None,
        expected_depth: 0,
        expected_read_buf: 32 * 1024,
        shared_storage: false,
        node_count: 1,
    },
    ProfileCase {
        label: "lustre",
        fs_type: FilesystemType::Lustre,
        expected_type: ResolvedFilesystemType::Lustre,
        expected_sync: ResolvedSyncMode::Data,
        shard_depth: None,
        expected_depth: 1,
        expected_read_buf: 1024 * 1024,
        shared_storage: true,
        node_count: 4,
    },
    ProfileCase {
        label: "nfs",
        fs_type: FilesystemType::Nfs,
        expected_type: ResolvedFilesystemType::Nfs,
        expected_sync: ResolvedSyncMode::None,
        shard_depth: None,
        expected_depth: 1,
        expected_read_buf: 1024 * 1024,
        shared_storage: true,
        node_count: 4,
    },
    ProfileCase {
        label: "cephfs",
        fs_type: FilesystemType::CephFs,
        expected_type: ResolvedFilesystemType::CephFs,
        expected_sync: ResolvedSyncMode::Data,
        shard_depth: Some(2),
        expected_depth: 2,
        expected_read_buf: 1024 * 1024,
        shared_storage: true,
        node_count: 4,
    },
    ProfileCase {
        label: "gpfs",
        fs_type: FilesystemType::Gpfs,
        expected_type: ResolvedFilesystemType::Gpfs,
        expected_sync: ResolvedSyncMode::Data,
        shard_depth: None,
        expected_depth: 1,
        expected_read_buf: 1024 * 1024,
        shared_storage: true,
        node_count: 4,
    },
    ProfileCase {
        label: "beegfs",
        fs_type: FilesystemType::BeeGfs,
        expected_type: ResolvedFilesystemType::BeeGfs,
        expected_sync: ResolvedSyncMode::Data,
        shard_depth: None,
        expected_depth: 1,
        expected_read_buf: 1024 * 1024,
        shared_storage: true,
        node_count: 4,
    },
    ProfileCase {
        label: "weka",
        fs_type: FilesystemType::Weka,
        expected_type: ResolvedFilesystemType::Weka,
        expected_sync: ResolvedSyncMode::Data,
        shard_depth: None,
        expected_depth: 1,
        expected_read_buf: 512 * 1024,
        shared_storage: true,
        node_count: 4,
    },
    ProfileCase {
        label: "fuse",
        fs_type: FilesystemType::Fuse,
        expected_type: ResolvedFilesystemType::Fuse,
        expected_sync: ResolvedSyncMode::Data,
        shard_depth: None,
        expected_depth: 1,
        expected_read_buf: 512 * 1024,
        shared_storage: true,
        node_count: 4,
    },
    ProfileCase {
        label: "smb",
        fs_type: FilesystemType::Smb,
        expected_type: ResolvedFilesystemType::Smb,
        expected_sync: ResolvedSyncMode::Data,
        shard_depth: None,
        expected_depth: 1,
        expected_read_buf: 256 * 1024,
        shared_storage: true,
        node_count: 4,
    },
];

/// Scenario 11 (All 10 profiles head-to-head): Runs the exact same mixed RBE
/// workload (small 4 KiB + medium 64 KiB + large 1 MiB blobs + cross-node
/// `has_with_results` + SHA-256 verified reads + `check_health()`) sequentially
/// across ALL 10 supported filesystem profiles (`local`, `tmpfs`, `lustre`,
/// `nfs`, `cephfs`, `gpfs`, `beegfs`, `weka`, `fuse`, `smb`).
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_11_comparative_all_10_filesystem_profiles() -> Result<(), Error> {
    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();

    let small_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..64 * scale)
            .map(|i| make_blob(0xCAFE_0001, i as u64, 4096))
            .collect(),
    );
    let medium_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..16 * scale)
            .map(|i| make_blob(0xCAFE_0002, i as u64, 64 * 1024))
            .collect(),
    );
    let large_blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..4 * scale)
            .map(|i| make_blob(0xCAFE_0003, i as u64, 1024 * 1024))
            .collect(),
    );

    let all_keys: Arc<Vec<StoreKey<'static>>> = Arc::new(
        small_blobs
            .iter()
            .chain(medium_blobs.iter())
            .chain(large_blobs.iter())
            .map(|(digest, _)| (*digest).into())
            .collect(),
    );

    for case in &ALL_10_PROFILES {
        // ScopedStoreDirs drops and cleans up disk immediately at the end of
        // every iteration so 20x across all 10 profiles never fills disk!
        let dirs = ScopedStoreDirs::new(&format!("bench_{}", case.label));
        let spec = FilesystemSpec {
            content_path: dirs.content_path.clone(),
            temp_path: dirs.temp_path.clone(),
            filesystem_type: case.fs_type,
            directory_sharding_depth: case.shard_depth,
            shared_storage: case.shared_storage,
            ..Default::default()
        };

        let mut stores = Vec::with_capacity(case.node_count);
        for _ in 0..case.node_count {
            let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
            assert_profile(
                &store,
                case.expected_type,
                case.expected_sync,
                case.expected_depth,
                case.expected_read_buf,
                case.shared_storage,
            );
            stores.push(store);
        }
        assert_healthy(&stores[0]).await;
        let stores = Arc::new(stores);

        let write_rec = Arc::new(LatencyRecorder::default());
        let read_rec = Arc::new(LatencyRecorder::default());
        let has_rec = Arc::new(LatencyRecorder::default());

        let phase_start = Instant::now();

        // Phase A: Concurrent writes of small + medium + 1 MiB blobs across nodes.
        let mut wset = JoinSet::new();
        for worker in 0..12usize {
            let stores = stores.clone();
            let small_blobs = small_blobs.clone();
            let medium_blobs = medium_blobs.clone();
            let large_blobs = large_blobs.clone();
            let write_rec = write_rec.clone();
            wset.spawn(async move {
                for (idx, (digest, data)) in small_blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % 12 == worker)
                {
                    let node = &stores[idx % stores.len()];
                    let t0 = Instant::now();
                    node.update_oneshot(*digest, data.clone()).await?;
                    write_rec.record(t0.elapsed(), data.len() as u64);
                }
                for (idx, (digest, data)) in medium_blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % 12 == worker)
                {
                    let node = &stores[idx % stores.len()];
                    let t0 = Instant::now();
                    upload_streamed(node, (*digest).into(), data.clone(), 16 * 1024).await?;
                    write_rec.record(t0.elapsed(), data.len() as u64);
                }
                for (idx, (digest, data)) in large_blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % 12 == worker)
                {
                    let node = &stores[idx % stores.len()];
                    let t0 = Instant::now();
                    upload_streamed(node, (*digest).into(), data.clone(), 128 * 1024).await?;
                    write_rec.record(t0.elapsed(), data.len() as u64);
                }
                Ok::<_, Error>(())
            });
        }
        while let Some(res) = wset.join_next().await {
            res.expect("bench write worker panicked")?;
        }

        // Phase B: Cross-node batched `has_with_results` + concurrent SHA-256 verified reads.
        let mut rset = JoinSet::new();
        for worker in 0..12usize {
            let stores = stores.clone();
            let small_blobs = small_blobs.clone();
            let medium_blobs = medium_blobs.clone();
            let large_blobs = large_blobs.clone();
            let all_keys = all_keys.clone();
            let has_rec = has_rec.clone();
            let read_rec = read_rec.clone();
            let label = case.label;
            rset.spawn(async move {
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
                    .chain(medium_blobs.iter())
                    .chain(large_blobs.iter())
                    .enumerate()
                    .filter(|(idx, _)| idx % 12 == worker)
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
        while let Some(res) = rset.join_next().await {
            res.expect("bench read worker panicked")?;
        }

        let total_wall = phase_start.elapsed();
        emit_report_line(&format!(
            "Scenario 11 [{}] scale={scale} sync={} depth={} nodes={} shared={} wall_ms={} | {} | {} | {}",
            case.label,
            case.expected_sync.as_str(),
            case.expected_depth,
            case.node_count,
            case.shared_storage,
            total_wall.as_millis(),
            write_rec.summary("writes", total_wall),
            read_rec.summary("reads", total_wall),
            has_rec.summary("has", total_wall),
        ));

        drop(stores);
        drop(dirs);
    }

    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 12 (Large 20 MiB blobs across all 10 profiles): Stresses sustained
/// streaming write & read bandwidth (read buffer sizing: 32 KiB vs 256 KiB vs
/// 512 KiB vs 1 MiB) using 20 MiB blobs (linked binaries, fat JARs, `.a`
/// archives, ML/sim assets). Deletes every profile's directory immediately
/// after verifying it so peak disk footprint stays bounded to a single profile.
///
/// Control blob count with `NL_LARGE_BLOB_COUNT` (default `1` at `scale=1`,
/// or `scale.min(12)` at higher scales, e.g. `12 x 20 MiB = 240 MiB` at 20x).
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_12_large_20mib_all_10_profiles() -> Result<(), Error> {
    const BLOB_SIZE: usize = 20 * 1024 * 1024;
    const WORKERS: usize = 4;

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let blob_count = std::env::var("NL_LARGE_BLOB_COUNT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map_or_else(
            || if scale == 1 { 1 } else { scale.min(12) },
            |v| v.clamp(1, 64),
        );

    let blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..blob_count)
            .map(|i| make_large_blob(0x2020_0001, i as u64, BLOB_SIZE))
            .collect(),
    );
    let all_keys: Arc<Vec<StoreKey<'static>>> =
        Arc::new(blobs.iter().map(|(d, _)| (*d).into()).collect());

    for case in &ALL_10_PROFILES {
        let dirs = ScopedStoreDirs::new(&format!("large20m_{}", case.label));
        let content_path = dirs.content_path.clone();
        let temp_path = dirs.temp_path.clone();
        let spec = FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            filesystem_type: case.fs_type,
            directory_sharding_depth: case.shard_depth,
            shared_storage: case.shared_storage,
            ..Default::default()
        };

        let mut stores = Vec::with_capacity(case.node_count);
        for _ in 0..case.node_count {
            let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
            assert_profile(
                &store,
                case.expected_type,
                case.expected_sync,
                case.expected_depth,
                case.expected_read_buf,
                case.shared_storage,
            );
            stores.push(store);
        }
        let stores = Arc::new(stores);

        let write_rec = Arc::new(LatencyRecorder::default());
        let read_rec = Arc::new(LatencyRecorder::default());
        let has_rec = Arc::new(LatencyRecorder::default());

        // Phase A: Concurrent 1 MiB-chunked streaming writes of 20 MiB blobs.
        let write_start = Instant::now();
        let mut wset = JoinSet::new();
        for worker in 0..WORKERS {
            let stores = stores.clone();
            let blobs = blobs.clone();
            let write_rec = write_rec.clone();
            wset.spawn(async move {
                for (idx, (digest, data)) in blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % WORKERS == worker)
                {
                    let node = &stores[idx % stores.len()];
                    let t0 = Instant::now();
                    upload_streamed(node, (*digest).into(), data.clone(), 1024 * 1024).await?;
                    write_rec.record(t0.elapsed(), data.len() as u64);
                }
                Ok::<_, Error>(())
            });
        }
        while let Some(res) = wset.join_next().await {
            res.expect("large20m write worker panicked")?;
        }
        let write_wall = write_start.elapsed();

        // Phase B: Cross-node `has_with_results` check.
        let has_start = Instant::now();
        let mut has_results = vec![None; all_keys.len()];
        stores[stores.len() - 1]
            .has_with_results(&all_keys, &mut has_results)
            .await?;
        has_rec.record(has_start.elapsed(), 0);
        for ((digest, _), res) in blobs.iter().zip(has_results) {
            assert_eq!(res, Some(digest.size_bytes()));
        }

        // Phase C: Concurrent peer reads (pure I/O latency recorded before SHA-256 verify).
        let read_start = Instant::now();
        let mut rset = JoinSet::new();
        for worker in 0..WORKERS {
            let stores = stores.clone();
            let blobs = blobs.clone();
            let read_rec = read_rec.clone();
            rset.spawn(async move {
                let mut fetched = Vec::new();
                for (idx, (digest, _)) in blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % WORKERS == worker)
                {
                    let reader = &stores[(idx + 1) % stores.len()];
                    let t0 = Instant::now();
                    let got = reader.get_part_unchunked(*digest, 0, None).await?;
                    read_rec.record(t0.elapsed(), got.len() as u64);
                    fetched.push((*digest, got));
                }
                Ok::<_, Error>(fetched)
            });
        }
        let mut to_verify = Vec::with_capacity(blob_count);
        while let Some(res) = rset.join_next().await {
            to_verify.extend(res.expect("large20m read worker panicked")?);
        }
        let read_wall = read_start.elapsed();

        // Verify 100% SHA-256 integrity after timing the pure I/O read phase.
        for (digest, got) in &to_verify {
            verify_blob_sha256(digest, got);
        }
        drop(to_verify);

        emit_report_line(&format!(
            "Scenario 12 [20MiB:{}] count={blob_count} sync={} buf_kib={} depth={} shared={} write_ms={} read_ms={} | {} | {} | {}",
            case.label,
            case.expected_sync.as_str(),
            case.expected_read_buf / 1024,
            case.expected_depth,
            case.shared_storage,
            write_wall.as_millis(),
            read_wall.as_millis(),
            write_rec.summary("writes", write_wall),
            read_rec.summary("reads", read_wall),
            has_rec.summary("has", has_start.elapsed()),
        ));

        // Immediately drop stores and delete all 20 MiB blobs before the next profile!
        drop(stores);
        drop(dirs);
        assert!(
            !Path::new(&content_path).exists() && !Path::new(&temp_path).exists(),
            "20 MiB test directories for {} were not immediately deleted",
            case.label
        );
    }

    wait_for_open_files(baseline_fds).await;
    Ok(())
}

/// Scenario 13 (Small 4 KiB blobs across all 10 profiles): Stresses metadata
/// IOPS, sync overhead (`full` vs `data` vs `none`), sharding (`d0`/`d1`/`d2`),
/// and 256-key `FindMissingBlobs` batches using 4 KiB blobs (source headers,
/// Bazel `Action`/`ActionResult`/`Directory` protos, tiny `.o`/`.d` files).
/// Deletes every profile's directory immediately after verifying it.
///
/// Control blob count with `NL_SMALL_BLOB_COUNT` (default `64` at `scale=1`,
/// or `(200 * scale).min(4000)` at higher scales, e.g. `4,000 x 4 KiB = 16 MiB`).
#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn loadtest_13_small_4kib_all_10_profiles() -> Result<(), Error> {
    const BLOB_SIZE: usize = 4 * 1024;
    const WORKERS: usize = 16;
    const HAS_BATCH_SIZE: usize = 256;

    ensure_open_file_limit();
    let scale = load_scale();
    let baseline_fds = fs::get_open_files_for_test();
    let blob_count = std::env::var("NL_SMALL_BLOB_COUNT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map_or_else(
            || {
                if scale == 1 {
                    64
                } else {
                    (200 * scale).min(4000)
                }
            },
            |v| v.clamp(16, 50_000),
        );

    let blobs: Arc<Vec<(DigestInfo, Bytes)>> = Arc::new(
        (0..blob_count)
            .map(|i| make_blob(0x0400_0001, i as u64, BLOB_SIZE))
            .collect(),
    );
    let all_keys: Arc<Vec<StoreKey<'static>>> =
        Arc::new(blobs.iter().map(|(d, _)| (*d).into()).collect());

    for case in &ALL_10_PROFILES {
        let dirs = ScopedStoreDirs::new(&format!("small4k_{}", case.label));
        let content_path = dirs.content_path.clone();
        let temp_path = dirs.temp_path.clone();
        let spec = FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            filesystem_type: case.fs_type,
            directory_sharding_depth: case.shard_depth,
            shared_storage: case.shared_storage,
            ..Default::default()
        };

        let mut stores = Vec::with_capacity(case.node_count);
        for _ in 0..case.node_count {
            let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
            assert_profile(
                &store,
                case.expected_type,
                case.expected_sync,
                case.expected_depth,
                case.expected_read_buf,
                case.shared_storage,
            );
            stores.push(store);
        }
        let stores = Arc::new(stores);

        let write_rec = Arc::new(LatencyRecorder::default());
        let read_rec = Arc::new(LatencyRecorder::default());
        let has_rec = Arc::new(LatencyRecorder::default());

        // Phase A: Concurrent `update_oneshot` writes of 4 KiB blobs.
        let write_start = Instant::now();
        let mut wset = JoinSet::new();
        for worker in 0..WORKERS {
            let stores = stores.clone();
            let blobs = blobs.clone();
            let write_rec = write_rec.clone();
            wset.spawn(async move {
                for (idx, (digest, data)) in blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % WORKERS == worker)
                {
                    let node = &stores[idx % stores.len()];
                    let t0 = Instant::now();
                    node.update_oneshot(*digest, data.clone()).await?;
                    write_rec.record(t0.elapsed(), data.len() as u64);
                }
                Ok::<_, Error>(())
            });
        }
        while let Some(res) = wset.join_next().await {
            res.expect("small4k write worker panicked")?;
        }
        let write_wall = write_start.elapsed();

        // Phase B: Realistic 256-key `FindMissingBlobs` (`has_with_results`) batches across peers.
        let has_start = Instant::now();
        let mut hset = JoinSet::new();
        let chunks: Vec<Vec<StoreKey<'static>>> = all_keys
            .chunks(HAS_BATCH_SIZE)
            .map(<[StoreKey<'static>]>::to_vec)
            .collect();
        for (chunk_idx, batch) in chunks.into_iter().enumerate() {
            let reader = stores[(chunk_idx + 1) % stores.len()].clone();
            let has_rec = has_rec.clone();
            let label = case.label;
            hset.spawn(async move {
                let mut res = vec![None; batch.len()];
                let t0 = Instant::now();
                reader.has_with_results(&batch, &mut res).await?;
                has_rec.record(t0.elapsed(), 0);
                assert!(
                    res.iter().all(|s| *s == Some(BLOB_SIZE as u64)),
                    "profile {label}: missing or wrong-size 4 KiB blob in has_with_results"
                );
                Ok::<_, Error>(())
            });
        }
        while let Some(res) = hset.join_next().await {
            res.expect("small4k has worker panicked")?;
        }
        let has_wall = has_start.elapsed();

        // Phase C: Concurrent peer reads (pure I/O latency recorded before SHA-256 verify).
        let read_start = Instant::now();
        let mut rset = JoinSet::new();
        for worker in 0..WORKERS {
            let stores = stores.clone();
            let blobs = blobs.clone();
            let read_rec = read_rec.clone();
            rset.spawn(async move {
                let mut fetched = Vec::new();
                for (idx, (digest, _)) in blobs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| idx % WORKERS == worker)
                {
                    let reader = &stores[(idx + 1) % stores.len()];
                    let t0 = Instant::now();
                    let got = reader.get_part_unchunked(*digest, 0, None).await?;
                    read_rec.record(t0.elapsed(), got.len() as u64);
                    fetched.push((*digest, got));
                }
                Ok::<_, Error>(fetched)
            });
        }
        let mut to_verify = Vec::with_capacity(blob_count);
        while let Some(res) = rset.join_next().await {
            to_verify.extend(res.expect("small4k read worker panicked")?);
        }
        let read_wall = read_start.elapsed();

        for (digest, got) in &to_verify {
            verify_blob_sha256(digest, got);
        }
        drop(to_verify);

        emit_report_line(&format!(
            "Scenario 13 [4KiB:{}] count={blob_count} sync={} buf_kib={} depth={} shared={} write_ms={} has_ms={} read_ms={} | {} | {} | {}",
            case.label,
            case.expected_sync.as_str(),
            case.expected_read_buf / 1024,
            case.expected_depth,
            case.shared_storage,
            write_wall.as_millis(),
            has_wall.as_millis(),
            read_wall.as_millis(),
            write_rec.summary("writes", write_wall),
            read_rec.summary("reads", read_wall),
            has_rec.summary("has_256", has_wall),
        ));

        // Immediately drop stores and delete all 4 KiB files before the next profile!
        drop(stores);
        drop(dirs);
        assert!(
            !Path::new(&content_path).exists() && !Path::new(&temp_path).exists(),
            "4 KiB test directories for {} were not immediately deleted",
            case.label
        );
    }

    wait_for_open_files(baseline_fds).await;
    Ok(())
}
