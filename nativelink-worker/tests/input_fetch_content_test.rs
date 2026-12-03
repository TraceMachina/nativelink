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

// A compile burst on one worker: many actions stage their input trees at
// once over shared headers and a shared toolchain, through one download
// pool, while the slow store streams each fill in small pieces. Every byte of
// every file is checked as soon as the action's fetch returns, when the
// action would start reading it.

use core::pin::Pin;
use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use nativelink_config::stores::{
    FastSlowSpec, FilesystemSpec, MemorySpec, StoreDirection, StoreSpec,
};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_metric::{
    MetricFieldData, MetricKind, MetricPublishKnownKindData, MetricsComponent,
};
use nativelink_proto::build::bazel::remote::execution::v2::{Directory, DirectoryNode, FileNode};
use nativelink_store::ac_utils::serialize_and_upload_message;
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::filesystem_store::FilesystemStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::{DigestInfo, fs, make_temp_path};
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::store_trait::{
    RemoveItemCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};
use nativelink_worker::running_actions_manager::download_to_directory_bounded;
use tokio::sync::Semaphore;

const ACTIONS: usize = 14;
const WAVES: usize = 3;
const HEADERS: usize = 240;
const HEADERS_PER_ACTION: usize = 90;
const CHUNK: usize = 4096;

/// A slow store that answers after a short wait and streams each blob in
/// small pieces, so fills overlap and take a while, as over the network.
#[derive(Debug)]
struct StreamingStore {
    inner: Store,
}

impl MetricsComponent for StreamingStore {
    fn publish(
        &self,
        _kind: MetricKind,
        _field_metadata: MetricFieldData,
    ) -> Result<MetricPublishKnownKindData, nativelink_metric::Error> {
        Ok(MetricPublishKnownKindData::Component)
    }
}

#[async_trait]
impl StoreDriver for StreamingStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        self.inner
            .as_store_driver_pin()
            .has_with_results(keys, results)
            .await
    }

    async fn update(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        reader: DropCloserReadHalf,
        size_info: UploadSizeInfo,
    ) -> Result<u64, Error> {
        self.inner
            .as_store_driver_pin()
            .update(key, reader, size_info)
            .await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        let wait_ms = match &key {
            StoreKey::Digest(digest) => u64::from(digest.packed_hash()[0] % 4),
            StoreKey::Str(_) => 0,
        };
        tokio::time::sleep(Duration::from_millis(1 + wait_ms)).await;
        let data = self.inner.get_part_unchunked(key, offset, length).await?;
        for piece in data.chunks(CHUNK) {
            writer.send(data.slice_ref(piece)).await?;
            tokio::task::yield_now().await;
        }
        writer.send_eof()
    }

    async fn remove_cached(self: Pin<&Self>, _key: StoreKey<'_>) -> Result<bool, Error> {
        Ok(false)
    }

    fn inner_store(&self, _key: Option<StoreKey>) -> &dyn StoreDriver {
        self
    }

    fn as_any<'a>(&'a self) -> &'a (dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(
        self: Arc<Self>,
        _callback: Arc<dyn RemoveItemCallback>,
    ) -> Result<(), Error> {
        Ok(())
    }
}

default_health_status_indicator!(StreamingStore);

/// Path in the tree to (content, executable).
type Expected = BTreeMap<String, (Bytes, bool)>;

async fn upload_file(slow: &MemoryStore, content: &Bytes) -> Result<DigestInfo, Error> {
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(content);
    let digest = hasher.finalize_digest();
    slow.update_oneshot(digest, content.clone()).await?;
    Ok(digest)
}

/// A directory of `files`, each (path, content, executable), one level per
/// `/` in the path.
fn add_dir<'a>(
    slow: &'a MemoryStore,
    files: &'a [(String, Bytes, bool)],
) -> futures::future::BoxFuture<'a, Result<DigestInfo, Error>> {
    Box::pin(async move {
        let mut dir = Directory::default();
        let mut subdirs: BTreeMap<String, Vec<(String, Bytes, bool)>> = BTreeMap::new();
        for (name, content, executable) in files {
            if let Some((sub, rest)) = name.split_once('/') {
                subdirs.entry(sub.to_string()).or_default().push((
                    rest.to_string(),
                    content.clone(),
                    *executable,
                ));
            } else {
                dir.files.push(FileNode {
                    name: name.clone(),
                    digest: Some(upload_file(slow, content).await?.into()),
                    is_executable: *executable,
                    node_properties: None,
                });
            }
        }
        dir.files.sort_by(|a, b| a.name.cmp(&b.name));
        for (name, files) in subdirs {
            dir.directories.push(DirectoryNode {
                name,
                digest: Some(add_dir(slow, &files).await?.into()),
            });
        }
        serialize_and_upload_message(&dir, Pin::new(slow), &mut DigestHasherFunc::Sha256.hasher())
            .await
    })
}

fn header(i: usize) -> Bytes {
    let line = format!("/* header {i} */ typedef long h{i}_t;\n");
    Bytes::from(line.repeat(1 + (i * 37) % 900))
}

/// One action's tree: its own source, a subset of the shared headers that
/// differs per action, and a toolchain every action shares whole.
async fn action_tree(
    slow: &MemoryStore,
    wave: usize,
    action: usize,
) -> Result<(DigestInfo, Expected), Error> {
    let mut files = vec![
        (
            format!("unit_{wave}_{action}.cc"),
            Bytes::from(format!(
                "int unit_{wave}_{action}() {{ return {action}; }}\n"
            )),
            false,
        ),
        (
            "toolchain/bin/clang".to_string(),
            Bytes::from(b"\x7fELF clang ".repeat(200_000)),
            true,
        ),
        (
            "toolchain/bin/lld".to_string(),
            Bytes::from(b"\x7fELF lld ".repeat(50_000)),
            true,
        ),
        (
            "toolchain/lib/clang/include/stddef.h".to_string(),
            Bytes::from("typedef unsigned long size_t;\n".repeat(40)),
            false,
        ),
    ];
    let mut seed = (wave * 7919 + action * 104_729) | 1;
    let mut picked = vec![false; HEADERS];
    let mut count = 0;
    while count < HEADERS_PER_ACTION {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let i = seed % HEADERS;
        if !picked[i] {
            picked[i] = true;
            count += 1;
        }
    }
    for (i, _) in picked.iter().enumerate().filter(|(_, p)| **p) {
        files.push((
            format!("sysroot/usr/include/d{}/h{i}.h", i % 6),
            header(i),
            false,
        ));
    }
    let root = add_dir(slow, &files).await?;
    let expected = files
        .into_iter()
        .map(|(name, content, executable)| (name, (content, executable)))
        .collect();
    Ok((root, expected))
}

/// Every expected file's content and executable bit, as the action would
/// read them.
async fn check_tree(dir: &str, expected: &Expected) -> Vec<String> {
    let mut wrong = Vec::new();
    for (name, (content, executable)) in expected {
        let path = format!("{dir}/{name}");
        match tokio::fs::read(&path).await {
            Ok(data) if data == content.as_ref() => {}
            Ok(data) => wrong.push(format!(
                "{path}: {} bytes, expected {}",
                data.len(),
                content.len()
            )),
            Err(err) => wrong.push(format!("{path}: {err}")),
        }
        #[cfg(unix)]
        if *executable {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).map_or(0, |m| m.permissions().mode());
            if mode & 0o111 == 0 {
                wrong.push(format!("{path}: mode {mode:o} is not executable"));
            }
        }
    }
    wrong
}

#[nativelink_test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_actions_stage_shared_inputs_whole() -> Result<(), Error> {
    let fast_spec = FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        ..Default::default()
    };
    let fs_store = FilesystemStore::new(&fast_spec).await?;
    let slow = MemoryStore::new(&MemorySpec::default());
    let cas = FastSlowStore::new_verifying_fills(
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
        Store::new(Arc::new(StreamingStore {
            inner: Store::new(slow.clone()),
        })),
    );
    // The worker's pool, at its default size.
    let pool = Semaphore::new(64);

    for wave in 0..WAVES {
        let mut actions = Vec::new();
        for action in 0..ACTIONS {
            let (root, expected) = action_tree(&slow, wave, action).await?;
            let dir = make_temp_path(&format!("action_{wave}_{action}"));
            fs::create_dir_all(&dir).await?;
            actions.push((root, dir, expected));
        }
        let wrong: Vec<String> =
            futures::future::try_join_all(actions.iter().map(|(root, dir, expected)| {
                let (cas, fs_store, pool) = (&cas, &fs_store, &pool);
                async move {
                    download_to_directory_bounded(
                        cas,
                        Pin::new(fs_store.as_ref()),
                        root,
                        dir,
                        pool,
                    )
                    .await?;
                    Ok::<_, Error>(check_tree(dir, expected).await)
                }
            }))
            .await?
            .into_iter()
            .flatten()
            .collect();
        assert!(
            wrong.is_empty(),
            "wave {wave}: {} input files are wrong, first: {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(8)]
        );
    }
    Ok(())
}
