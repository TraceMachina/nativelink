// Times the input tree fetch of many concurrent actions on one worker whose
// filesystem store already holds the inputs, as a busy worker's does. Each
// action has its own root over one large shared tree (a C++ compile's
// toolchain, sysroot and headers), so only its root and one file miss.
//
//   cargo test -p nativelink-worker --release --test input_fetch_bench_test \
//     -- --ignored --nocapture

use core::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use nativelink_config::stores::{
    FastSlowSpec, FilesystemSpec, MemorySpec, StoreDirection, StoreSpec,
};
use nativelink_error::Error;
use nativelink_proto::build::bazel::remote::execution::v2::{Directory, DirectoryNode, FileNode};
use nativelink_store::ac_utils::serialize_and_upload_message;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::filesystem_store::FilesystemStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_util::common::{DigestInfo, fs, make_temp_path};
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::store_trait::{Store, StoreLike};
use nativelink_worker::running_actions_manager::download_to_directory_bounded;
use tokio::sync::Semaphore;

const FANOUT: [usize; 3] = [10, 10, 9];
const FILES_PER_LEAF: usize = 6;
const ACTIONS: usize = 14;
const ROUNDS: usize = 6;

async fn upload_file(slow: &MemoryStore, body: String) -> Result<DigestInfo, Error> {
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(body.as_bytes());
    let digest = hasher.finalize_digest();
    slow.update_oneshot(digest, body.into()).await?;
    Ok(digest)
}

/// A directory tree of `FANOUT` levels with `FILES_PER_LEAF` files in each leaf.
async fn shared_tree(slow: &MemoryStore, prefix: &str, level: usize) -> Result<DigestInfo, Error> {
    let mut dir = Directory::default();
    if level == FANOUT.len() {
        for i in 0..FILES_PER_LEAF {
            let digest =
                upload_file(slow, format!("{prefix}/f{i}:{}", "x".repeat(512 + i * 97))).await?;
            dir.files.push(FileNode {
                name: format!("f{i}.h"),
                digest: Some(digest.into()),
                ..Default::default()
            });
        }
    } else {
        for i in 0..FANOUT[level] {
            let child = Box::pin(shared_tree(slow, &format!("{prefix}/d{i}"), level + 1)).await?;
            dir.directories.push(DirectoryNode {
                name: format!("d{i}"),
                digest: Some(child.into()),
            });
        }
    }
    serialize_and_upload_message(&dir, Pin::new(slow), &mut DigestHasherFunc::Sha256.hasher()).await
}

async fn action_root(
    slow: &MemoryStore,
    shared: DigestInfo,
    n: usize,
) -> Result<DigestInfo, Error> {
    let source = upload_file(slow, format!("int unique_{n}() {{ return {n}; }}")).await?;
    let dir = Directory {
        files: vec![FileNode {
            name: "unit.cc".to_string(),
            digest: Some(source.into()),
            ..Default::default()
        }],
        directories: vec![DirectoryNode {
            name: "src".to_string(),
            digest: Some(shared.into()),
        }],
        ..Default::default()
    };
    serialize_and_upload_message(&dir, Pin::new(slow), &mut DigestHasherFunc::Sha256.hasher()).await
}

async fn round(
    cas: &Arc<FastSlowStore>,
    fs_store: &Arc<FilesystemStore>,
    slow: &MemoryStore,
    shared: DigestInfo,
    first: usize,
    pool: &Semaphore,
) -> Result<Vec<f64>, Error> {
    let mut roots = Vec::new();
    for n in first..first + ACTIONS {
        roots.push((
            action_root(slow, shared, n).await?,
            make_temp_path(&format!("bench-{n}")),
        ));
    }
    for (_, dir) in &roots {
        fs::create_dir_all(dir).await?;
    }
    let times = futures::future::try_join_all(roots.iter().map(|(root, dir)| async move {
        let start = Instant::now();
        download_to_directory_bounded(cas, Pin::new(fs_store.as_ref()), root, dir, pool).await?;
        Ok::<_, Error>(start.elapsed().as_secs_f64())
    }))
    .await?;
    for (_, dir) in &roots {
        fs::remove_dir_all(dir).await?;
    }
    Ok(times)
}

fn report(label: &str, mut times: Vec<f64>) -> f64 {
    times.sort_by(f64::total_cmp);
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    eprintln!(
        "{label}: {} actions, mean {:.3} s, p50 {:.3} s, p90 {:.3} s, max {:.3} s",
        times.len(),
        mean,
        times[times.len() / 2],
        times[times.len() * 9 / 10],
        times[times.len() - 1]
    );
    mean
}

#[ignore = "benchmark"]
#[expect(
    clippy::disallowed_methods,
    reason = "`tokio::test` uses `tokio::runtime::Runtime::block_on`"
)]
// Not `nativelink_test`: its trace capture would be most of what this times.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn input_fetch_of_concurrent_actions_over_a_warm_store() -> Result<(), Error> {
    let fast_spec = FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        ..Default::default()
    };
    let fs_store = FilesystemStore::new(&fast_spec).await?;
    let slow = MemoryStore::new(&MemorySpec::default());
    let cas = FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Filesystem(fast_spec),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(fs_store.clone()),
        Store::new(slow.clone()),
    );
    let shared = shared_tree(&slow, "src", 0).await?;
    // A missing input's fill; held inline, it would be paid per input file.
    eprintln!(
        "populate_fast_store future: {} bytes",
        size_of_val(&cas.populate_fast_store(shared.into()))
    );
    let dirs: usize = FANOUT
        .iter()
        .scan(1, |n, f| {
            *n *= f;
            Some(*n)
        })
        .sum();
    eprintln!(
        "tree: {dirs} directories, {} files, {ACTIONS} actions at once",
        FANOUT.iter().product::<usize>() * FILES_PER_LEAF
    );

    // Warm the worker's filesystem store, as a worker mid-build has it.
    let warm = Semaphore::new(Semaphore::MAX_PERMITS);
    round(&cas, &fs_store, &slow, shared, 0, &warm).await?;

    // Rounds alternate between the pools, so the store's growth over the run
    // lands on both alike.
    let pools = [
        ("unbounded pool", Semaphore::new(Semaphore::MAX_PERMITS)),
        ("pool of 64", Semaphore::new(64)),
    ];
    let mut times = vec![Vec::new(); pools.len()];
    for r in 0..ROUNDS {
        for (i, (_, pool)) in pools.iter().enumerate() {
            times[i].extend(
                round(
                    &cas,
                    &fs_store,
                    &slow,
                    shared,
                    (r * pools.len() + i + 1) * 1000,
                    pool,
                )
                .await?,
            );
        }
    }
    for ((label, _), t) in pools.iter().zip(times) {
        report(label, t);
    }
    Ok(())
}
