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

use core::fmt::{Debug, Formatter};
use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::time::Duration;
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;

use async_lock::RwLock;
use bytes::Bytes;
use futures::executor::block_on;
use futures::task::Poll;
use futures::{Future, FutureExt, poll};
use nativelink_config::stores::{
    EvictionPolicy, FilesystemSpec, FilesystemSyncMode, FilesystemType,
};
use nativelink_error::{Code, Error, ErrorContext, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_store::filesystem_profile::{ResolvedFilesystemType, ResolvedSyncMode};
#[cfg(target_family = "unix")]
use nativelink_store::filesystem_store::ExecutableSource;
use nativelink_store::filesystem_store::{
    DIGEST_FOLDER_SHARED_V2, DIGEST_FOLDER_V1, DIGEST_FOLDER_V2, EncodedFilePath, FileEntry,
    FileEntryImpl, FileType, FilesystemStore, Generation, STR_FOLDER_SHARED_V2, STR_FOLDER_V1,
    STR_FOLDER_V2, check_duplicate_files, key_and_generation_from_file_v2, make_temp_key,
};
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::{DigestInfo, fs, make_temp_path};
use nativelink_util::evicting_map::LenEntry;
use nativelink_util::health_utils::{HealthStatus, HealthStatusIndicator};
use nativelink_util::store_trait::{Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo};
use nativelink_util::{background_spawn, spawn};
use opentelemetry::context::{Context, FutureExt as OtelFutureExt};
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, Take};
use tokio::sync::{Barrier, Semaphore};
use tokio::time::sleep;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReadDirStream;
use tracing::{Instrument, debug, info};

const VALID_HASH: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";

fn make_random_data(sz: usize) -> Vec<u8> {
    let mut value = vec![0u8; sz];
    let mut rng = SmallRng::seed_from_u64(1);
    rng.fill(&mut value[..]);
    value
}

trait FileEntryHooks {
    fn on_make_and_open(
        _encoded_file_path: &EncodedFilePath,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        core::future::ready(Ok(()))
    }
    fn on_unref<Fe: FileEntry>(_entry: &Fe) {}
    fn on_unref_async<Fe: FileEntry>(_entry: &Fe) -> impl Future<Output = ()> + Send {
        core::future::ready(())
    }
    fn on_read_error() -> impl Future<Output = ()> + Send {
        core::future::ready(())
    }
    fn on_drop<Fe: FileEntry>(_entry: &Fe) {}
}

struct TestFileEntry<Hooks: FileEntryHooks + 'static + Sync + Send> {
    inner: Option<FileEntryImpl>,
    _phantom: PhantomData<Hooks>,
}

impl<Hooks: FileEntryHooks + 'static + Sync + Send> Debug for TestFileEntry<Hooks> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), core::fmt::Error> {
        f.debug_struct("TestFileEntry")
            .field("inner", &self.inner)
            .finish()
    }
}

impl<Hooks: FileEntryHooks + 'static + Sync + Send> FileEntry for TestFileEntry<Hooks> {
    fn create(
        data_size: u64,
        block_size: u64,
        generation: Generation,
        encoded_file_path: RwLock<EncodedFilePath>,
    ) -> Self {
        Self {
            inner: Some(FileEntryImpl::create(
                data_size,
                block_size,
                generation,
                encoded_file_path,
            )),
            _phantom: PhantomData,
        }
    }

    async fn make_and_open_file(
        block_size: u64,
        generation: Generation,
        encoded_file_path: EncodedFilePath,
    ) -> Result<(Self, fs::FileSlot, OsString), Error> {
        Hooks::on_make_and_open(&encoded_file_path).await?;
        let (inner, file_slot, path) =
            FileEntryImpl::make_and_open_file(block_size, generation, encoded_file_path).await?;
        Ok((
            Self {
                inner: Some(inner),
                _phantom: PhantomData,
            },
            file_slot,
            path,
        ))
    }

    fn data_size(&self) -> u64 {
        self.inner.as_ref().unwrap().data_size()
    }

    fn data_size_mut(&mut self) -> &mut u64 {
        self.inner.as_mut().unwrap().data_size_mut()
    }

    fn size_on_disk(&self) -> u64 {
        self.inner.as_ref().unwrap().size_on_disk()
    }

    fn get_encoded_file_path(&self) -> &RwLock<EncodedFilePath> {
        self.inner.as_ref().unwrap().get_encoded_file_path()
    }

    fn generation(&self) -> Generation {
        self.inner.as_ref().unwrap().generation()
    }

    async fn read_file_part(&self, offset: u64, length: u64) -> Result<Take<fs::FileSlot>, Error> {
        let result = self
            .inner
            .as_ref()
            .unwrap()
            .read_file_part(offset, length)
            .await;
        if result.is_err() {
            Hooks::on_read_error().await;
        }
        result
    }

    async fn get_file_path_locked<
        T,
        Fut: Future<Output = Result<T, Error>> + Send,
        F: FnOnce(OsString) -> Fut + Send,
    >(
        &self,
        handler: F,
    ) -> Result<T, Error> {
        self.inner
            .as_ref()
            .unwrap()
            .get_file_path_locked(handler)
            .await
    }
}

impl<Hooks: FileEntryHooks + 'static + Sync + Send> LenEntry for TestFileEntry<Hooks> {
    fn len(&self) -> u64 {
        self.inner.as_ref().unwrap().len()
    }

    fn content_len(&self) -> u64 {
        self.inner.as_ref().unwrap().content_len()
    }

    fn is_empty(&self) -> bool {
        self.inner.as_ref().unwrap().is_empty()
    }

    async fn unref(&self) {
        Hooks::on_unref(self);
        Hooks::on_unref_async(self).await;
        self.inner.as_ref().unwrap().unref().await;
    }
}

impl<Hooks: FileEntryHooks + 'static + Sync + Send> Drop for TestFileEntry<Hooks> {
    fn drop(&mut self) {
        let mut inner = self.inner.take().unwrap();
        let shared_context = inner.get_shared_context_for_test();
        let current_context = Context::current();

        // We do this complicated bit here because tokio does not give a way to run a
        // command that will wait for all tasks and sub spawns to complete.
        // Sadly we need to rely on `active_drop_spawns` to hit zero to ensure that
        // all tasks have completed.
        let fut = async move {
            // Drop the FileEntryImpl in a controlled setting then wait for the
            // `active_drop_spawns` to hit zero.
            drop(inner);
            while shared_context.active_drop_spawns.load(Ordering::Acquire) > 0 {
                tokio::task::yield_now().await;
            }
        }
        .instrument(tracing::error_span!("test_file_entry_drop"))
        .with_context(current_context);

        #[expect(clippy::disallowed_methods, reason = "testing implementation")]
        let thread_handle = {
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                rt.block_on(fut);
            })
        };
        thread_handle.join().unwrap();
        // At this point we can guarantee our file drop spawn has completed.
        Hooks::on_drop(self);
    }
}

async fn read_file_contents(file_name: &OsStr) -> Result<Vec<u8>, Error> {
    let mut file = fs::open_file(file_name, 0, u64::MAX)
        .await
        .err_tip(|| format!("Failed to open file: {}", file_name.display()))?;
    let mut data = vec![];
    file.read_to_end(&mut data)
        .await
        .err_tip(|| "Error reading file to end")?;
    Ok(data)
}

async fn wait_for_no_open_files() -> Result<(), Error> {
    let mut counter = 0;
    while fs::get_open_files_for_test() != 0 {
        sleep(Duration::from_millis(1)).await;
        counter += 1;
        if counter > 10_000 {
            return Err(make_err!(
                Code::Internal,
                "Timed out waiting all files to close"
            ));
        }
    }
    Ok(())
}

/// Find a file backing `key` in the content directory.
async fn find_content_file(
    content_path: &str,
    key: &StoreKey<'_>,
) -> Result<Option<OsString>, Error> {
    let (folder, prefix) = match key {
        StoreKey::Digest(digest) => (DIGEST_FOLDER_V2, format!("{digest}-")),
        StoreKey::Str(name) => (STR_FOLDER_V2, format!("{name}-")),
    };
    let (_permit, dir_handle) = fs::read_dir(format!("{content_path}/{folder}"))
        .await
        .err_tip(|| "Failed opening content directory")?
        .into_inner();
    let mut read_dir_stream = ReadDirStream::new(dir_handle);
    while let Some(dir_entry) = read_dir_stream.next().await {
        let dir_entry = dir_entry?;
        if dir_entry.file_name().to_string_lossy().starts_with(&prefix) {
            return Ok(Some(dir_entry.path().into_os_string()));
        }
    }
    Ok(None)
}

/// As [`find_content_file`], erroring when nothing backs `key`.
async fn content_file_path(content_path: &str, key: &StoreKey<'_>) -> Result<OsString, Error> {
    find_content_file(content_path, key)
        .await?
        .err_tip(|| format!("No content file for {key:?} under {content_path}"))
}

/// Whether the content directory holds a file for `key`.
async fn content_file_exists(content_path: &str, key: &StoreKey<'_>) -> Result<bool, Error> {
    Ok(find_content_file(content_path, key).await?.is_some())
}

/// Helper function to ensure there are no temporary or content files left.
async fn check_storage_dir_empty(storage_path: &str) -> Result<(), Error> {
    let (_permit, temp_dir_handle) = fs::read_dir(format!("{storage_path}/{DIGEST_FOLDER_V2}"))
        .await
        .err_tip(|| "Failed opening temp directory")?
        .into_inner();

    let mut read_dir_stream = ReadDirStream::new(temp_dir_handle);

    if let Some(temp_dir_entry) = read_dir_stream.next().await {
        let path = temp_dir_entry?.path();
        panic!(
            "No files should exist in temp directory, found: {}",
            path.display()
        );
    }

    let (_permit, temp_dir_handle) = fs::read_dir(format!("{storage_path}/{STR_FOLDER_V2}"))
        .await
        .err_tip(|| "Failed opening temp directory")?
        .into_inner();

    let mut read_dir_stream = ReadDirStream::new(temp_dir_handle);

    if let Some(temp_dir_entry) = read_dir_stream.next().await {
        let path = temp_dir_entry?.path();
        panic!(
            "No files should exist in temp directory, found: {}",
            path.display()
        );
    }
    Ok(())
}

async fn list_file_names(dir: &str) -> Result<Vec<String>, Error> {
    let (_permit, dir_handle) = fs::read_dir(dir)
        .await
        .err_tip(|| format!("Failed opening {dir}"))?
        .into_inner();
    let mut names = Vec::new();
    let mut read_dir_stream = ReadDirStream::new(dir_handle);
    while let Some(dir_entry) = read_dir_stream.next().await {
        names.push(dir_entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

async fn assert_entries_readable(store: &FilesystemStore) -> Result<(), Error> {
    for (key, value) in LEGACY_STR_ENTRIES {
        let store_key = StoreKey::new_str(key);
        assert_eq!(
            store.has(store_key.borrow()).await?,
            Some(value.len() as u64),
            "string key {key} should be resident"
        );
        assert_eq!(
            store.get_part_unchunked(store_key, 0, None).await?,
            Bytes::from(value),
            "string key {key} should map to its own contents"
        );
    }
    Ok(())
}

const HASH1: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";
const HASH2: &str = "0123456789abcdef000000000000000000020000000000000123456789abcdef";
const VALUE1: &str = "0123456789";
const VALUE2: &str = "9876543210";
const STRING_NAME: &str = "String_Filename";

#[nativelink_test]
async fn evict_page_cache_defaults_off_and_round_trips_when_on() -> Result<(), Error> {
    assert!(
        !FilesystemSpec::default().evict_page_cache,
        "evict_page_cache should default to off"
    );

    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let store = Store::new(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: make_temp_path("content_path"),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: None,
            block_size: 1,
            evict_page_cache: true,
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest, VALUE1.into()).await?;
    let content = store
        .get_part_unchunked(StoreKey::Digest(digest), 0, None)
        .await?;
    assert_eq!(content, VALUE1.as_bytes());
    Ok(())
}

#[nativelink_test]
async fn valid_results_after_shutdown_test() -> Result<(), Error> {
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    {
        let store = Store::new(
            FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
                content_path: content_path.clone(),
                temp_path: temp_path.clone(),
                eviction_policy: None,
                block_size: 1,
                ..Default::default()
            })
            .await?,
        );
        // Insert dummy value into store.
        store.update_oneshot(digest, VALUE1.into()).await?;

        assert_eq!(
            store.has(digest).await,
            Ok(Some(VALUE1.len() as u64)),
            "Expected filesystem store to have hash: {}",
            HASH1
        );
    }
    {
        // With a new store ensure content is still readable (ie: restores from shutdown).
        let store = Box::pin(
            FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
                content_path,
                temp_path,
                eviction_policy: None,
                ..Default::default()
            })
            .await?,
        );

        let key = StoreKey::Digest(digest);

        let content = store.get_part_unchunked(key, 0, None).await?;
        assert_eq!(content, VALUE1.as_bytes());
    }

    Ok(())
}

#[nativelink_test]
async fn temp_files_get_deleted_on_replace_test() -> Result<(), Error> {
    static DELETES_FINISHED: AtomicU32 = AtomicU32::new(0);
    struct LocalHooks {}
    impl FileEntryHooks for LocalHooks {
        fn on_drop<Fe: FileEntry>(_file_entry: &Fe) {
            DELETES_FINISHED.fetch_add(1, Ordering::Relaxed);
        }
    }

    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Box::pin(
        FilesystemStore::<TestFileEntry<LocalHooks>>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            eviction_policy: Some(EvictionPolicy {
                max_count: 3,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?,
    );

    store.update_oneshot(digest1, VALUE1.into()).await?;

    {
        // Check to ensure our file exists where it should and content matches.
        let content_file = content_file_path(&content_path, &StoreKey::Digest(digest1)).await?;
        let data = read_file_contents(&content_file).await?;
        assert_eq!(
            &data[..],
            VALUE1.as_bytes(),
            "Expected file content to match"
        );
    }

    // Replace content.
    store.update_oneshot(digest1, VALUE2.into()).await?;

    {
        // Replacing the content publishes a new generation, so re-discover it.
        let content_file = content_file_path(&content_path, &StoreKey::Digest(digest1)).await?;
        let data = read_file_contents(&content_file).await?;
        assert_eq!(
            &data[..],
            VALUE2.as_bytes(),
            "Expected file content to match"
        );
    }

    loop {
        if DELETES_FINISHED.load(Ordering::Relaxed) == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }

    assert!(logs_contain(
        "Spawned a filesystem_delete_file current_active_drop_spawns=1"
    ));
    assert!(logs_contain(
        "Dropped a filesystem_delete_file current_active_drop_spawns=0"
    ));

    check_storage_dir_empty(&temp_path).await
}

// This test ensures that if a file is overridden and an open stream to the file already
// exists, the open stream will continue to work properly and when the stream is done the
// temporary file (of the object that was deleted) is cleaned up.
#[nativelink_test]
async fn file_continues_to_stream_on_content_replace_test() -> Result<(), Error> {
    static DELETES_FINISHED: AtomicU32 = AtomicU32::new(0);
    struct LocalHooks {}
    impl FileEntryHooks for LocalHooks {
        fn on_drop<Fe: FileEntry>(_file_entry: &Fe) {
            DELETES_FINISHED.fetch_add(1, Ordering::Relaxed);
        }
    }

    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Arc::new(
        FilesystemStore::<TestFileEntry<LocalHooks>>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            eviction_policy: Some(EvictionPolicy {
                max_count: 3,
                ..Default::default()
            }),
            block_size: 1,
            read_buffer_size: 1,
            ..Default::default()
        })
        .await?,
    );

    // Insert data into store.
    store.update_oneshot(digest1, VALUE1.into()).await?;

    let (writer, mut reader) = make_buf_channel_pair();
    let store_clone = store.clone();
    let digest1_clone = digest1;
    background_spawn!(
        "file_continues_to_stream_on_content_replace_test_store_get",
        async move { store_clone.get(digest1_clone, writer).await.unwrap() },
    );

    {
        // Check to ensure our first byte has been received. The future should be stalled here.
        let first_byte = reader
            .consume(Some(1))
            .await
            .err_tip(|| "Error reading first byte")?;
        assert_eq!(
            first_byte[0],
            VALUE1.as_bytes()[0],
            "Expected first byte to match"
        );
    }

    // Replace content.
    store.update_oneshot(digest1, VALUE2.into()).await?;

    // Ensure we let any background tasks finish.
    tokio::task::yield_now().await;

    {
        // Now ensure we only have 1 file in our temp path - we know it is a digest.
        let (_permit, temp_dir_handle) = fs::read_dir(format!("{temp_path}/{DIGEST_FOLDER_V2}"))
            .await
            .err_tip(|| "Failed opening temp directory")?
            .into_inner();
        let mut read_dir_stream = ReadDirStream::new(temp_dir_handle);
        let mut num_files = 0;
        while let Some(temp_dir_entry) = read_dir_stream.next().await {
            num_files += 1;
            let path = temp_dir_entry?.path();
            let data = read_file_contents(path.as_os_str()).await?;
            assert_eq!(
                &data[..],
                VALUE1.as_bytes(),
                "Expected file content to match"
            );
        }
        assert_eq!(
            num_files, 1,
            "There should only be one file in the temp directory"
        );
    }

    let remaining_file_data = reader
        .consume(Some(1024))
        .await
        .err_tip(|| "Error reading remaining bytes")?;

    assert_eq!(
        &remaining_file_data,
        &VALUE1.as_bytes()[1..],
        "Expected file content to match"
    );

    loop {
        if DELETES_FINISHED.load(Ordering::Relaxed) == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }

    // Now ensure our temp file was cleaned up.
    check_storage_dir_empty(&temp_path).await
}

// Eviction has a different code path than a file replacement, so we check that if a
// file is evicted and has an open stream on it, it will stay alive and eventually
// get deleted.
#[nativelink_test]
async fn file_gets_cleans_up_on_cache_eviction() -> Result<(), Error> {
    static DELETES_FINISHED: AtomicU32 = AtomicU32::new(0);
    struct LocalHooks {}
    impl FileEntryHooks for LocalHooks {
        fn on_drop<Fe: FileEntry>(_file_entry: &Fe) {
            DELETES_FINISHED.fetch_add(1, Ordering::Relaxed);
        }
    }

    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let digest2 = DigestInfo::try_new(HASH2, VALUE2.len())?;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Arc::new(
        FilesystemStore::<TestFileEntry<LocalHooks>>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            eviction_policy: Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }),
            block_size: 1,
            read_buffer_size: 1,
            ..Default::default()
        })
        .await?,
    );

    // Insert data into store.
    store.update_oneshot(digest1, VALUE1.into()).await.unwrap();

    let mut reader = {
        let (writer, reader) = make_buf_channel_pair();
        let store_clone = store.clone();
        background_spawn!(
            "file_gets_cleans_up_on_cache_eviction_store_get",
            async move { store_clone.get(digest1, writer).await.unwrap() },
        );
        reader
    };
    // Ensure we have received 1 byte in our buffer. This will ensure we have a reference to
    // our file open.
    assert!(reader.peek().await.is_ok(), "Could not peek into reader");

    // Insert new content. This will evict the old item.
    store.update_oneshot(digest2, VALUE2.into()).await?;

    // Ensure we let any background tasks finish.
    tokio::task::yield_now().await;

    {
        // Now ensure we only have 1 file in our temp path - we know it is a digest.
        let (_permit, temp_dir_handle) = fs::read_dir(format!("{temp_path}/{DIGEST_FOLDER_V2}"))
            .await
            .err_tip(|| "Failed opening temp directory")?
            .into_inner();
        let mut read_dir_stream = ReadDirStream::new(temp_dir_handle);
        let mut num_files = 0;
        while let Some(temp_dir_entry) = read_dir_stream.next().await {
            num_files += 1;
            let path = temp_dir_entry?.path();
            let data = read_file_contents(path.as_os_str()).await?;
            assert_eq!(
                &data[..],
                VALUE1.as_bytes(),
                "Expected file content to match"
            );
        }
        assert_eq!(
            num_files, 1,
            "There should only be one file in the temp directory"
        );
    }

    let reader_data = reader
        .consume(Some(1024))
        .await
        .err_tip(|| "Error reading remaining bytes")?;

    assert_eq!(&reader_data, VALUE1, "Expected file content to match");

    loop {
        if DELETES_FINISHED.load(Ordering::Relaxed) == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }

    // Now ensure our temp file was cleaned up.
    check_storage_dir_empty(&temp_path).await
}

// Test to ensure that if we are holding a reference to `FileEntry` and the contents are
// replaced, the `FileEntry` continues to use the old data.
// `FileEntry` file contents should be immutable for the lifetime of the object.
#[nativelink_test]
async fn digest_contents_replaced_continues_using_old_data() -> Result<(), Error> {
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;

    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: make_temp_path("content_path"),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: None,
            ..Default::default()
        })
        .await?,
    );
    // Insert data into store.
    store.update_oneshot(digest, VALUE1.into()).await?;
    let file_entry = store.get_file_entry_for_digest(&digest).await?;
    {
        // The file contents should equal our initial data.
        let mut reader = file_entry.read_file_part(0, u64::MAX).await?;
        let mut file_contents = String::new();
        reader.read_to_string(&mut file_contents).await?;
        assert_eq!(file_contents, VALUE1);
    }

    // Now replace the data.
    store.update_oneshot(digest, VALUE2.into()).await?;

    {
        // The file contents still equal our old data.
        let mut reader = file_entry.read_file_part(0, u64::MAX).await?;
        let mut file_contents = String::new();
        reader.read_to_string(&mut file_contents).await?;
        assert_eq!(file_contents, VALUE1);
    }

    Ok(())
}

#[nativelink_test]
async fn eviction_on_insert_calls_unref_once() -> Result<(), Error> {
    const SMALL_VALUE: &str = "01";
    const BIG_VALUE: &str = "0123";

    static UNREFED_DIGESTS: LazyLock<Mutex<Vec<StoreKey<'static>>>> =
        LazyLock::new(|| Mutex::new(Vec::new()));
    struct LocalHooks {}
    impl FileEntryHooks for LocalHooks {
        fn on_unref<Fe: FileEntry>(file_entry: &Fe) {
            block_on(file_entry.get_file_path_locked(move |path_str| async move {
                let path = Path::new(&path_str);
                let (digest, _generation) = key_and_generation_from_file_v2(
                    path.file_name().unwrap().to_str().unwrap(),
                    FileType::Digest,
                )
                .unwrap();
                UNREFED_DIGESTS.lock().push(digest.borrow().into_owned());
                Ok(())
            }))
            .unwrap();
        }
    }

    let small_digest = StoreKey::Digest(DigestInfo::try_new(HASH1, SMALL_VALUE.len())?);
    let big_digest = DigestInfo::try_new(HASH1, BIG_VALUE.len())?;

    let store = Box::pin(
        FilesystemStore::<TestFileEntry<LocalHooks>>::new(&FilesystemSpec {
            content_path: make_temp_path("content_path"),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: Some(EvictionPolicy {
                max_bytes: 5,
                ..Default::default()
            }),
            block_size: 1,
            ..Default::default()
        })
        .await?,
    );
    // Insert data into store.
    store
        .update_oneshot(small_digest.borrow(), SMALL_VALUE.into())
        .await?;
    store.update_oneshot(big_digest, BIG_VALUE.into()).await?;

    {
        // Our first digest should have been unrefed exactly once.
        let unrefed_digests = UNREFED_DIGESTS.lock();
        assert_eq!(
            unrefed_digests.len(),
            1,
            "Expected exactly 1 unrefed digest"
        );
        assert_eq!(unrefed_digests[0], small_digest, "Expected digest to match");
    }

    Ok(())
}

#[nativelink_test]
async fn rename_on_insert_fails_due_to_filesystem_error_proper_cleanup_happens() -> Result<(), Error>
{
    const INITIAL_CONTENT: &str = "hello";

    async fn wait_for_temp_file<Fut: Future<Output = Result<(), Error>>, F: Fn() -> Fut>(
        temp_path: &str,
        yield_fn: F,
    ) -> Result<fs::DirEntry, Error> {
        loop {
            yield_fn().await?;
            // Now ensure we only have 1 file in our temp path - we know it is a digest.
            let (_permit, dir_handle) = fs::read_dir(format!("{temp_path}/{DIGEST_FOLDER_V2}"))
                .await?
                .into_inner();
            let mut read_dir_stream = ReadDirStream::new(dir_handle);
            if let Some(dir_entry) = read_dir_stream.next().await {
                assert!(
                    read_dir_stream.next().await.is_none(),
                    "There should only be one file in temp directory"
                );
                let dir_entry = dir_entry?;
                {
                    // Some filesystems won't sync automatically, so force it.
                    let file_handle = fs::open_file(dir_entry.path().into_os_string(), 0, u64::MAX)
                        .await
                        .err_tip(|| "Failed to open temp file")?;
                    // We don't care if it fails, this is only best attempt.
                    drop(file_handle.get_ref().as_ref().sync_all().await);
                }
                // Ensure we have written to the file too. This ensures we have an open file handle.
                // Failing to do this may result in the file existing, but the `update_fut` not actually
                // sending data to it yet.
                if dir_entry.metadata().await?.len() >= INITIAL_CONTENT.len() as u64 {
                    return Ok(dir_entry);
                }
            }
        }
        // Unreachable.
    }

    static FILE_DELETED_BARRIER: LazyLock<Arc<Barrier>> =
        LazyLock::new(|| Arc::new(Barrier::new(2)));

    struct LocalHooks {}
    impl FileEntryHooks for LocalHooks {
        fn on_drop<Fe: FileEntry>(_file_entry: &Fe) {
            background_spawn!(
                "rename_on_insert_fails_due_to_filesystem_error_proper_cleanup_happens_local_hooks_on_drop",
                FILE_DELETED_BARRIER.wait()
            );
        }
    }

    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;

    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Box::pin(
        FilesystemStore::<TestFileEntry<LocalHooks>>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            eviction_policy: None,
            ..Default::default()
        })
        .await?,
    );

    let (mut tx, rx) = make_buf_channel_pair();
    let update_fut = Arc::new(async_lock::Mutex::new(store.update(
        digest,
        rx,
        UploadSizeInfo::MaxSize(100),
    )));
    // This will process as much of the future as it can before it needs to pause.
    // Our temp file will be created and opened and ready to have contents streamed
    // to it.
    assert_eq!(poll!(&mut *update_fut.lock().await)?, Poll::Pending);
    tx.send(INITIAL_CONTENT.into()).await?;

    // Now we extract that temp file that is generated.
    wait_for_temp_file(&temp_path, || {
        let update_fut_clone = update_fut.clone();
        async move {
            // This will ensure we yield to our future and other potential spawns.
            tokio::task::yield_now().await;
            assert_eq!(poll!(&mut *update_fut_clone.lock().await)?, Poll::Pending);
            Ok(())
        }
    })
    .await?;

    // Now make it impossible for the file to be moved into the final path.
    // This will trigger an error on `rename()`.
    fs::remove_dir_all(&content_path).await?;

    // Because send_eof() waits for shutdown of the rx side, we cannot just await in this thread.
    background_spawn!(
        "rename_on_insert_fails_due_to_filesystem_error_proper_cleanup_happens_send_eof",
        async move {
            tx.send_eof().unwrap();
        },
    );

    // Now finish waiting on update(). This should result in an error because we deleted our dest
    // folder.
    let update_result = &mut *update_fut.lock().await;
    assert!(
        update_result.await.is_err(),
        "Expected update to fail due to temp file being deleted before rename"
    );

    // Delete may happen on another thread, so wait for it.
    FILE_DELETED_BARRIER.wait().await;

    // Now it should have cleaned up its temp files.
    {
        check_storage_dir_empty(&temp_path).await?;
    }

    // Finally ensure that our entry is not in the store.
    assert_eq!(
        store.has(digest).await?,
        None,
        "Entry should not be in store"
    );
    Ok(())
}

#[nativelink_test]
async fn get_part_timeout_test() -> Result<(), Error> {
    let large_value = "x".repeat(1024);
    let digest = DigestInfo::try_new(HASH1, large_value.len())?;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Arc::new(
        FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
            &FilesystemSpec {
                content_path: content_path.clone(),
                temp_path: temp_path.clone(),
                read_buffer_size: 1,
                ..Default::default()
            },
            |from, to| std::fs::rename(from, to),
        )
        .await?,
    );

    store
        .update_oneshot(digest, large_value.clone().into())
        .await?;

    let (writer, mut reader) = make_buf_channel_pair();
    let store_clone = store.clone();
    let digest_clone = digest;

    let _drop_guard = spawn!("get_part_timeout_test_get", async move {
        store_clone.get(digest_clone, writer).await
    });

    let file_data = reader
        .consume(Some(1024))
        .await
        .err_tip(|| "Error reading bytes")?;

    assert_eq!(
        &file_data,
        large_value.as_bytes(),
        "Expected file content to match"
    );

    Ok(())
}

#[nativelink_test]
async fn get_part_is_zero_digest() -> Result<(), Error> {
    let digest = DigestInfo::new(Sha256::new().finalize().into(), 0);
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Arc::new(
        FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
            &FilesystemSpec {
                content_path: content_path.clone(),
                temp_path: temp_path.clone(),
                read_buffer_size: 1,
                ..Default::default()
            },
            |from, to| std::fs::rename(from, to),
        )
        .await?,
    );

    let store_clone = store.clone();
    let (mut writer, mut reader) = make_buf_channel_pair();

    let _drop_guard = spawn!("get_part_is_zero_digest_get_part", async move {
        drop(
            store_clone
                .get_part(digest, &mut writer, 0, None)
                .await
                .err_tip(|| "Failed to get_part"),
        );
    });

    let file_data = reader
        .consume(Some(1024))
        .await
        .err_tip(|| "Error reading bytes")?;

    let empty_bytes = Bytes::new();
    assert_eq!(&file_data, &empty_bytes, "Expected file content to match");

    Ok(())
}

#[nativelink_test]
async fn has_with_results_on_zero_digests() -> Result<(), Error> {
    let digest = DigestInfo::new(Sha256::new().finalize().into(), 0);
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Arc::new(
        FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
            &FilesystemSpec {
                content_path: content_path.clone(),
                temp_path: temp_path.clone(),
                read_buffer_size: 1,
                ..Default::default()
            },
            |from, to| std::fs::rename(from, to),
        )
        .await?,
    );

    let keys = vec![digest.into()];
    let mut results = vec![None];
    drop(
        store
            .has_with_results(&keys, &mut results)
            .await
            .err_tip(|| "Failed to get_part"),
    );
    assert_eq!(results, vec![Some(0)]);

    check_storage_dir_empty(&content_path).await?;

    Ok(())
}

async fn wrap_update_zero_digest<F>(updater: F) -> Result<(), Error>
where
    F: AsyncFnOnce(DigestInfo, Arc<FilesystemStore>) -> Result<(), Error>,
{
    let digest = DigestInfo::new(Sha256::new().finalize().into(), 0);
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
        &FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            read_buffer_size: 1,
            ..Default::default()
        },
        |from, to| std::fs::rename(from, to),
    )
    .await?;
    updater(digest, store).await?;
    check_storage_dir_empty(&content_path).await?;
    check_storage_dir_empty(&temp_path).await?;
    Ok(())
}

#[nativelink_test]
async fn update_whole_file_with_zero_digest() -> Result<(), Error> {
    wrap_update_zero_digest(async |digest, store| {
        let temp_file_dir = make_temp_path("update_with_zero_digest");
        std::fs::create_dir_all(&temp_file_dir)?;
        let temp_file_path = Path::new(&temp_file_dir).join("zero-length-file");
        std::fs::write(&temp_file_path, b"")
            .err_tip(|| format!("Writing to {temp_file_path:?}"))?;
        let file_slot = fs::open_file(&temp_file_path, 0, 0).await?.into_inner();
        store
            .update_with_whole_file(
                digest,
                temp_file_path.into(),
                file_slot,
                UploadSizeInfo::ExactSize(0),
            )
            .await?;
        Ok(())
    })
    .await
}

#[nativelink_test]
async fn update_oneshot_with_zero_digest() -> Result<(), Error> {
    wrap_update_zero_digest(async |digest, store| store.update_oneshot(digest, Bytes::new()).await)
        .await
}

#[nativelink_test]
async fn update_with_zero_digest() -> Result<(), Error> {
    wrap_update_zero_digest(async |digest, store| {
        let (mut writer, reader) = make_buf_channel_pair();
        writer.send_eof()?;
        store
            .update(digest, reader, UploadSizeInfo::ExactSize(0))
            .await
            .map(|_| ())
    })
    .await
}

#[nativelink_test]
async fn get_file_entry_for_zero_digest_returns_not_found() -> Result<(), Error> {
    // Regression test for: zero-digest blobs have no backing file on disk,
    // so `get_file_entry_for_digest` previously handed back a synthetic
    // FileEntry whose content_path did not exist. Downstream callers (the
    // worker output-materialisation path) would then try to hard_link from
    // that non-existent source, silently producing missing or empty output
    // files in worker exec dirs.
    //
    // After the fix, `get_file_entry_for_digest` returns NotFound for
    // zero digests so callers are forced to materialise empty files
    // directly (e.g. via `fs::create_file`). This complements the
    // DirectoryCache zero-byte short-circuit (input-fetch path); this
    // test covers the FilesystemStore API used by the output-upload /
    // hardlink path.
    let digest = DigestInfo::new(Sha256::new().finalize().into(), 0);
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
        &FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            read_buffer_size: 1,
            ..Default::default()
        },
        |from, to| std::fs::rename(from, to),
    )
    .await?;

    let err = store
        .get_file_entry_for_digest(&digest)
        .await
        .expect_err("zero digest must not return a synthetic FileEntry");
    assert_eq!(err.code, Code::NotFound, "expected NotFound, got: {err:?}");
    Ok(())
}

/// Regression test for: <https://github.com/TraceMachina/nativelink/issues/495>.
#[nativelink_test(flavor = "multi_thread")]
async fn update_file_future_drops_before_rename() -> Result<(), Error> {
    // Mutex can be used to signal to the rename function to pause execution.
    static RENAME_REQUEST_PAUSE_MUX: async_lock::Mutex<()> = async_lock::Mutex::new(());
    // Boolean used to know if the rename function is currently paused.
    static RENAME_IS_PAUSED: AtomicBool = AtomicBool::new(false);

    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;

    let content_path = make_temp_path("content_path");
    let store = Arc::pin(
        FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
            &FilesystemSpec {
                content_path: content_path.clone(),
                temp_path: make_temp_path("temp_path"),
                eviction_policy: None,
                ..Default::default()
            },
            |from, to| {
                // If someone locked our mutex, it means we need to pause, so we
                // simply request a lock on the same mutex.
                if RENAME_REQUEST_PAUSE_MUX.try_lock().is_none() {
                    RENAME_IS_PAUSED.store(true, Ordering::Release);
                    while RENAME_REQUEST_PAUSE_MUX.try_lock().is_none() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    RENAME_IS_PAUSED.store(false, Ordering::Release);
                }
                std::fs::rename(from, to)
            },
        )
        .await?,
    );

    // Populate our first store entry.
    let first_file_entry = {
        store.update_oneshot(digest, VALUE1.into()).await?;
        store.get_file_entry_for_digest(&digest).await?
    };

    // 1. Request the next rename function to block.
    // 2. Request to replace our data.
    // 3. When we are certain that our rename function is paused, drop
    //    the replace/update future.
    // 4. Then drop the lock.
    {
        let rename_pause_request_lock = RENAME_REQUEST_PAUSE_MUX.lock().await;
        let mut update_fut = store.update_oneshot(digest, VALUE2.into()).boxed();

        loop {
            // Try to advance our update future.
            assert_eq!(poll!(&mut update_fut), Poll::Pending);

            // Once we are sure the rename function is paused break.
            if RENAME_IS_PAUSED.load(Ordering::Acquire) {
                break;
            }
            // Give a little time for background/kernel threads to run.
            sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            store.get_part_unchunked(digest, 0, None).await?,
            VALUE1.as_bytes(),
            "the old generation must remain readable until the rename completes",
        );
        // Writing these out explicitly so users know this is what we are testing.
        // Note: The order they are dropped matters.
        drop(update_fut);
        drop(rename_pause_request_lock);
    }
    // Cancellation must not stop the background publish. The index changes
    // only once the rename has completed.
    let new_file_entry = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let entry = store.get_file_entry_for_digest(&digest).await?;
            if !Arc::ptr_eq(&first_file_entry, &entry) {
                return Ok::<_, Error>(entry);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled upload did not finish publishing")?;
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?,
        VALUE2.as_bytes()
    );

    // Ensure the entry we inserted was properly flagged as moved (from temp -> content dir).
    new_file_entry
        .get_file_path_locked(move |file_path| async move {
            let expected_prefix = format!("{content_path}/{DIGEST_FOLDER_V2}/{digest}-");
            assert!(
                file_path.to_string_lossy().starts_with(&expected_prefix),
                "expected {file_path:?} to be a content file for {digest}"
            );
            Ok(())
        })
        .await?;

    Ok(())
}

#[nativelink_test]
async fn deleted_file_removed_from_store() -> Result<(), Error> {
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
            &FilesystemSpec {
                content_path: content_path.clone(),
                temp_path: temp_path.clone(),
                read_buffer_size: 1,
                ..Default::default()
            },
            |from, to| std::fs::rename(from, to),
        )
        .await?,
    );

    store.update_oneshot(digest, VALUE1.into()).await?;

    let stored_file_path = content_file_path(&content_path, &StoreKey::Digest(digest)).await?;
    std::fs::remove_file(stored_file_path)?;

    let get_part_res = store.get_part_unchunked(digest, 0, None).await;
    assert_eq!(get_part_res.unwrap_err().code, Code::NotFound);

    // Repeat with a string typed key.

    let string_key = StoreKey::new_str(STRING_NAME);

    store
        .update_oneshot(string_key.borrow(), VALUE2.into())
        .await
        .unwrap();

    let stored_file_path =
        content_file_path(&content_path, &StoreKey::new_str(STRING_NAME)).await?;
    std::fs::remove_file(stored_file_path)?;

    let string_digest_get_part_res = store.get_part_unchunked(string_key, 0, None).await;
    assert_eq!(string_digest_get_part_res.unwrap_err().code, Code::NotFound);

    Ok(())
}

// Ensure that get_file_size() returns the correct number
// ceil(content length / block_size) * block_size
// assume block size 4K
// 1B data size = 4K size on disk
// 5K data size = 8K size on disk
#[nativelink_test]
async fn get_file_size_uses_block_size() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let value_1kb: String = "x".repeat(1024);
    let value_5kb: String = "xabcd".repeat(1024);

    let digest_1kb = DigestInfo::try_new(HASH1, value_1kb.len())?;
    let digest_5kb = DigestInfo::try_new(HASH2, value_5kb.len())?;

    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
            &FilesystemSpec {
                content_path: content_path.clone(),
                temp_path: temp_path.clone(),
                read_buffer_size: 1,
                ..Default::default()
            },
            |from, to| std::fs::rename(from, to),
        )
        .await?,
    );

    store.update_oneshot(digest_1kb, value_1kb.into()).await?;
    let short_entry = store.get_file_entry_for_digest(&digest_1kb).await?;
    assert_eq!(short_entry.size_on_disk(), 4 * 1024);

    store.update_oneshot(digest_5kb, value_5kb.into()).await?;
    let long_entry = store.get_file_entry_for_digest(&digest_5kb).await?;
    assert_eq!(long_entry.size_on_disk(), 8 * 1024);
    Ok(())
}

#[nativelink_test]
async fn has_reports_content_length_while_eviction_counts_size_on_disk() -> Result<(), Error> {
    const BLOCK_SIZE: u64 = 4 * 1024;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        ..Default::default()
    })
    .await?;
    let value_5kb: String = "xabcd".repeat(1024);
    let digest_5kb = DigestInfo::try_new(HASH2, value_5kb.len())?;
    store.update_oneshot(digest_5kb, value_5kb.into()).await?;
    store
        .update_oneshot(StoreKey::new_str("action_result"), "x".repeat(538).into())
        .await?;
    assert_eq!(
        store
            .get_file_entry_for_digest(&digest_5kb)
            .await?
            .size_on_disk(),
        2 * BLOCK_SIZE
    );
    assert_eq!(
        store.has(digest_5kb).await?,
        Some(5 * 1024),
        "has() must report the content length, not the size on disk"
    );
    assert_eq!(
        store.has(StoreKey::new_str("action_result")).await?,
        Some(538)
    );
    assert_eq!(store.has(StoreKey::new_str("missing")).await?, None);

    // Room for two one-block entries: the third pushes the total to max_bytes
    // and evicts the oldest. Counted by content length (1 + 2 + 3 bytes) all
    // three would stay.
    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        eviction_policy: Some(EvictionPolicy {
            max_bytes: usize::try_from(3 * BLOCK_SIZE).unwrap(),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await?;
    let digests = [1, 2, 3].map(|size| DigestInfo::try_new(HASH1, size).unwrap());
    for digest in digests {
        let data = make_random_data(usize::try_from(digest.size_bytes()).unwrap());
        store.update_oneshot(digest, data.into()).await?;
    }
    assert_eq!(
        store.has(digests[0]).await?,
        None,
        "each entry counts as a full block for eviction, so the oldest was evicted"
    );
    assert_eq!(store.has(digests[1]).await?, Some(2));
    assert_eq!(store.has(digests[2]).await?, Some(3));
    Ok(())
}

#[nativelink_test]
async fn update_with_whole_file_closes_file() -> Result<(), Error> {
    #[expect(clippy::collection_is_never_read)] // TODO(jhpratt) investigate
    let mut permits = vec![];
    // Grab all permits to ensure only 2 permits are available.
    {
        // We need two so the duplicate file work works!
        wait_for_no_open_files().await?;
        while fs::OPEN_FILE_SEMAPHORE.available_permits() > 2 {
            permits.push(fs::get_permit().await);
        }
        assert_eq!(
            fs::OPEN_FILE_SEMAPHORE.available_permits(),
            2,
            "Expected 2 permits to be available"
        );
    }
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let value = "x".repeat(1024);

    let digest = DigestInfo::try_new(HASH1, value.len())?;

    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            read_buffer_size: 1,
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest, value.clone().into()).await?;

    let file_path = OsString::from(format!("{temp_path}/dummy_file"));
    let mut file = fs::create_file(&file_path).await?;
    {
        file.write_all(value.as_bytes()).await?;
        file.as_mut().sync_all().await?;
        file.seek(tokio::io::SeekFrom::Start(0)).await?;
    }

    store
        .update_with_whole_file(
            digest,
            file_path,
            file,
            UploadSizeInfo::ExactSize(value.len() as u64),
        )
        .await?;
    Ok(())
}

// Ensure that update_with_whole_file() moves the file without making a copy.
#[cfg(target_family = "unix")]
#[nativelink_test]
async fn update_with_whole_file_uses_same_inode() -> Result<(), Error> {
    use std::os::unix::fs::MetadataExt;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let value: String = "x".repeat(1024);

    let digest = DigestInfo::try_new(HASH1, value.len())?;

    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
            &FilesystemSpec {
                content_path: content_path.clone(),
                temp_path: temp_path.clone(),
                read_buffer_size: 1,
                ..Default::default()
            },
            |from, to| std::fs::rename(from, to),
        )
        .await?,
    );

    let file_path = OsString::from(format!("{temp_path}/dummy_file"));
    let original_inode = {
        let mut file = fs::create_file(&file_path).await?;
        file.write_all(value.as_bytes()).await?;
        file.flush().await?;
        let original_inode = file.as_ref().metadata().await?.ino();

        let result = store
            .update_with_whole_file(
                digest,
                file_path,
                file,
                UploadSizeInfo::ExactSize(value.len() as u64),
            )
            .await?;
        assert!(
            result.1.is_none(),
            "Expected filesystem store to consume the file"
        );
        original_inode
    };

    let expected_file_name = content_file_path(&content_path, &StoreKey::Digest(digest)).await?;
    // Content blobs are stored read-only (0o444), so they cannot be opened for
    // write (`fs::create_file` opens read+write+truncate). Stat the path
    // directly to read the inode instead of opening the file.
    let new_inode = tokio::fs::metadata(&expected_file_name).await?.ino();
    assert_eq!(
        original_inode, new_inode,
        "Expected the same inode for the file"
    );

    Ok(())
}

#[nativelink_test]
async fn file_slot_taken_when_ready() -> Result<(), Error> {
    static FILE_SEMAPHORE: Semaphore = Semaphore::const_new(1);
    static WRITER_SEMAPHORE: Semaphore = Semaphore::const_new(1);
    static FILE_PERMIT: Mutex<Option<tokio::sync::SemaphorePermit<'_>>> = Mutex::new(None);
    static WRITER_PERMIT: Mutex<Option<tokio::sync::SemaphorePermit<'_>>> = Mutex::new(None);

    struct SingleSemaphoreHooks;
    impl FileEntryHooks for SingleSemaphoreHooks {
        async fn on_make_and_open(_encoded_file_path: &EncodedFilePath) -> Result<(), Error> {
            *FILE_PERMIT.lock() =
                Some(FILE_SEMAPHORE.acquire().await.map_err(|e| {
                    make_err!(Code::Internal, "Unable to acquire semaphore: {e:?}")
                })?);
            // Drop the writer permit now that we have one.
            WRITER_PERMIT.lock().take();
            Ok(())
        }
    }

    *WRITER_PERMIT.lock() = Some(WRITER_SEMAPHORE.acquire().await.unwrap());
    *FILE_PERMIT.lock() = Some(FILE_SEMAPHORE.acquire().await.unwrap());

    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let value_1: String = "x".repeat(1024);
    let value_2: String = "y".repeat(1024);

    let digest_1 = DigestInfo::try_new(HASH1, value_1.len())?;
    let digest_2 = DigestInfo::try_new(HASH2, value_2.len())?;

    let store = Box::pin(
        FilesystemStore::<TestFileEntry<SingleSemaphoreHooks>>::new_with_timeout_and_rename_fn(
            &FilesystemSpec {
                content_path: content_path.clone(),
                temp_path: temp_path.clone(),
                read_buffer_size: 1,
                ..Default::default()
            },
            |from, to| std::fs::rename(from, to),
        )
        .await?,
    );

    let value_1 = Bytes::from(value_1);
    let value_2 = Bytes::from(value_2);

    let (mut writer_1, reader_1) = make_buf_channel_pair();
    let (mut writer_2, reader_2) = make_buf_channel_pair();
    let size_1 = UploadSizeInfo::ExactSize(value_1.len().try_into()?);
    let size_2 = UploadSizeInfo::ExactSize(value_2.len().try_into()?);
    let store_ref = &store;
    let update_1_fut = async move {
        let result = store_ref.update(digest_1, reader_1, size_1).await;
        FILE_PERMIT.lock().take();
        result
    };
    let update_2_fut = async move {
        let result = store_ref.update(digest_2, reader_2, size_2).await;
        FILE_PERMIT.lock().take();
        result
    };

    let writer_1_fut = async move {
        let _permit = WRITER_SEMAPHORE.acquire().await.unwrap();
        writer_1.send(value_1.slice(0..1)).await?;
        writer_1.send(value_1.slice(1..2)).await?;
        writer_1.send(value_1.slice(2..3)).await?;
        writer_1.send(value_1.slice(3..)).await?;
        writer_1.send_eof()?;
        Ok::<_, Error>(())
    };
    let writer_2_fut = async move {
        writer_2.send(value_2.slice(0..1)).await?;
        writer_2.send(value_2.slice(1..2)).await?;
        writer_2.send(value_2.slice(2..3)).await?;
        // Allow the update to get a file permit.
        FILE_PERMIT.lock().take();
        writer_2.send(value_2.slice(3..)).await?;
        writer_2.send_eof()?;
        Ok::<_, Error>(())
    };

    let (res_1, res_2, res_3, res_4) = tokio::time::timeout(Duration::from_secs(10), async move {
        tokio::join!(update_1_fut, update_2_fut, writer_1_fut, writer_2_fut)
    })
    .await
    .map_err(|err| Error::from_std_err(Code::Internal, &err).append("Deadlock detected"))?;
    res_1.merge(res_2).merge(res_3).merge(res_4)
}

// If we insert a file larger than the max_bytes eviction policy, it should be safely
// evicted, without deadlocking.
#[nativelink_test]
async fn safe_small_safe_eviction() -> Result<(), Error> {
    let store_spec = FilesystemSpec {
        content_path: make_temp_path("safe_fs"),
        temp_path: make_temp_path("safe_fs_temp"),
        eviction_policy: Some(EvictionPolicy {
            max_bytes: 1,
            ..Default::default()
        }),
        ..Default::default()
    };
    let store = Store::new(<FilesystemStore>::new(&store_spec).await?);

    // > than the max_bytes
    let bytes = 2;

    let data = make_random_data(bytes);
    let digest = DigestInfo::try_new(VALID_HASH, data.len()).unwrap();

    assert_eq!(
        store.has(digest).await,
        Ok(None),
        "Expected data to not exist in store"
    );

    store.update_oneshot(digest, data.clone().into()).await?;

    assert_eq!(
        store.has(digest).await,
        Ok(None),
        "Expected data to not exist in store, because eviction"
    );

    let (tx, mut rx) = make_buf_channel_pair();

    assert_eq!(
        store.get(digest, tx).await,
        Err(Error {
            code: Code::NotFound,
            messages: vec![format!(
                "{VALID_HASH}-{bytes} not found in filesystem store here"
            )],
            context: ErrorContext::None,
        }),
        "Expected data to not exist in store, because eviction"
    );

    assert!(rx.recv().await.is_err());

    Ok(())
}

#[nativelink_test]
async fn add_too_early_files() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let demo_file_folder = format!("{content_path}/{STR_FOLDER_V2}");
    fs::create_dir_all(&demo_file_folder).await?;
    let demo_file_path = format!("{demo_file_folder}/foo-0");
    std::fs::write(&demo_file_path, "demo text")
        .err_tip(|| format!("writing to {demo_file_path}"))?;
    debug!(%demo_file_path, "demo file path");

    // Add 60 seconds to the access time to trigger the logging message about access times
    fs_set_times::set_atime(
        &demo_file_path,
        SystemTime::now()
            .checked_add(Duration::from_mins(1))
            .unwrap()
            .into(),
    )?;

    FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        read_buffer_size: 1,
        ..Default::default()
    })
    .await
    .err_tip(|| "during FileSystemStore::new")?;

    assert!(logs_contain(
        "File access time newer than FilesystemStore start time file_name=foo-0 atime=20"
    ));

    Ok(())
}

#[nativelink_test]
async fn check_health_ok_when_content_path_is_a_directory() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    fs::create_dir_all(&content_path).await?;
    fs::create_dir_all(&temp_path).await?;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path,
        eviction_policy: None,
        ..Default::default()
    })
    .await?;

    match HealthStatusIndicator::check_health(&*store, Cow::Borrowed("test")).await {
        HealthStatus::Ok { .. } => Ok(()),
        other => panic!("expected HealthStatus::Ok, got {other:?}"),
    }
}

#[nativelink_test]
async fn check_health_failed_when_content_path_is_missing() -> Result<(), Error> {
    // Construct the store against a real path, then delete it so the
    // stat() inside check_health fails with ENOENT.
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    fs::create_dir_all(&content_path).await?;
    fs::create_dir_all(&temp_path).await?;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path,
        eviction_policy: None,
        ..Default::default()
    })
    .await?;

    fs::remove_dir_all(&content_path).await?;

    match HealthStatusIndicator::check_health(&*store, Cow::Borrowed("test")).await {
        HealthStatus::Failed { message, .. } => {
            assert!(
                message.contains("stat") || message.contains("not a directory"),
                "unexpected failure message: {message}",
            );
            Ok(())
        }
        other => panic!("expected HealthStatus::Failed, got {other:?}"),
    }
}

/// `get_executable_source` must return a private **0o555** inode that
/// is created exactly once: distinct from the read-only **0o444** CAS blob,
/// stable across calls (so callers hardlink-many), and leaving the CAS blob's
/// mode/inode untouched. This is what lets the worker materialize executable
/// inputs by hardlink alone — with no per-action writable fd — which is the
/// fix for the `ETXTBSY` ("Text file busy") race on executable inputs.
#[cfg(target_family = "unix")]
#[nativelink_test]
async fn executable_hardlink_source_created_once_and_readonly() -> Result<(), Error> {
    use std::os::unix::fs::MetadataExt;

    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;

    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest, VALUE1.into()).await?;

    // The CAS blob itself is stored read-only 0o444.
    let blob_path = content_file_path(&content_path, &StoreKey::Digest(digest)).await?;
    let blob_meta = fs::metadata(&blob_path).await?;
    assert_eq!(
        blob_meta.mode() & 0o777,
        0o444,
        "CAS blob must be stored read-only 0o444"
    );
    let blob_ino = blob_meta.ino();

    // First call materializes the executable variant: a separate 0o555 inode
    // with identical content, which callers share.
    let ExecutableSource::Shared(exec1) = store.get_executable_source(&digest).await? else {
        panic!("a file that is not a main executable must be shared");
    };
    let exec_meta1 = fs::metadata(&exec1).await?;
    assert_eq!(
        exec_meta1.mode() & 0o777,
        0o555,
        "executable variant must be 0o555 (read + execute, no write)"
    );
    assert_ne!(
        exec_meta1.ino(),
        blob_ino,
        "executable variant must be a private inode, not the shared CAS blob"
    );
    assert_eq!(
        read_file_contents(exec1.as_os_str()).await?,
        VALUE1.as_bytes(),
        "executable variant content must match the CAS blob"
    );

    // Second call is created-once: same path and same inode (callers hardlink
    // this one inode many times rather than re-copying per action).
    let exec2 = store.get_executable_source(&digest).await?;
    assert_eq!(
        ExecutableSource::Shared(exec1.clone()),
        exec2,
        "executable variant path must be stable"
    );
    assert_eq!(
        fs::metadata(exec2.path()).await?.ino(),
        exec_meta1.ino(),
        "second call must reuse the same variant inode (created once)"
    );

    // Creating the variant must not have mutated the shared CAS blob.
    let blob_meta_after = fs::metadata(&blob_path).await?;
    assert_eq!(
        blob_meta_after.mode() & 0o777,
        0o444,
        "CAS blob mode must be untouched by variant creation"
    );
    assert_eq!(
        blob_meta_after.ino(),
        blob_ino,
        "CAS blob inode must be untouched by variant creation"
    );

    // Hardlinking the variant yields an executable that shares its inode — the
    // hardlink-only materialization the worker now performs.
    let dest = OsString::from(format!("{temp_path}/materialized_exec"));
    fs::hard_link(&exec1, &dest).await?;
    let dest_meta = fs::metadata(&dest).await?;
    assert_eq!(
        dest_meta.ino(),
        exec_meta1.ino(),
        "hardlinked executable must share the variant inode"
    );
    assert_eq!(
        dest_meta.mode() & 0o111,
        0o111,
        "materialized executable must carry the +x bits"
    );

    Ok(())
}

/// A store whose `.exec` directory cannot be cleared must still start and
/// serve ordinary CAS reads. It must not, however, trust an executable variant
/// left behind by an earlier process: that file may be stale or torn after an
/// unclean shutdown, so the executable hardlink fast path stays disabled until
/// the directory can be wiped on a later writable startup.
#[cfg(target_family = "unix")]
#[nativelink_test]
async fn read_only_executable_dir_preserves_cas_reads_without_reusing_variants() -> Result<(), Error>
{
    use std::os::unix::fs::PermissionsExt;

    struct RestoreWritable(String);

    impl Drop for RestoreWritable {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;

            std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755))
                .expect("restore executable digest directory permissions");
        }
    }

    drop_all_fs_read_caps()?;

    let content_path = make_temp_path("content_path_read_only_exec");
    let temp_path = make_temp_path("temp_path_read_only_exec");
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let spec = FilesystemSpec {
        content_path: content_path.clone(),
        temp_path,
        ..Default::default()
    };

    {
        let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
        store.update_oneshot(digest, VALUE1.into()).await?;
        store.get_executable_source(&digest).await?;
    }

    let executable_digest_dir = format!("{content_path}.exec/{DIGEST_FOLDER_V2}");
    fs::set_permissions(
        &executable_digest_dir,
        std::fs::Permissions::from_mode(0o555),
    )
    .await?;
    let _restore_permissions = RestoreWritable(executable_digest_dir);

    let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?,
        VALUE1.as_bytes(),
        "read-only executable cleanup must not prevent ordinary CAS reads"
    );
    debug!("Reading executable source for {digest:?}");
    let res = store.get_executable_source(&digest).await;
    debug!("Executable source result is {res:?}");
    let err = res.expect_err("a surviving executable variant must not be trusted");
    assert_eq!(err.code, Code::FailedPrecondition);

    Ok(())
}

/// Regression test for #2474: the `.exec` variant directory was never
/// registered in `evicting_map`, so it was invisible to `max_bytes` and only
/// ever cleared by the startup `remove_dir_all` — growing without bound at
/// runtime. Evicting a digest from the primary CAS must also delete its
/// `.exec` sibling, bounding total `.exec` disk use to the primary store's
/// own eviction policy instead of letting it grow forever.
#[cfg(target_family = "unix")]
#[nativelink_test]
async fn evicting_digest_deletes_its_executable_variant() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let digest2 = DigestInfo::try_new(HASH2, VALUE2.len())?;

    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            eviction_policy: Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest1, VALUE1.into()).await?;

    let variant_path = OsString::from(format!("{content_path}.exec/{DIGEST_FOLDER_V2}/{digest1}"));
    store.get_executable_source(&digest1).await?;
    fs::metadata(&variant_path)
        .await
        .err_tip(|| "Executable variant should exist right after creation")?;

    // max_count: 1 means inserting a second digest evicts the first from the
    // primary evicting_map, which must also delete digest1's `.exec` sibling.
    store.update_oneshot(digest2, VALUE2.into()).await?;

    let err = fs::metadata(&variant_path)
        .await
        .expect_err("Executable variant must be deleted when its digest is evicted");
    assert_eq!(
        err.code,
        Code::NotFound,
        "Expected the executable variant to be gone, got: {err:?}"
    );

    Ok(())
}

/// The warm variant path never consults the eviction index, so a toolchain
/// binary that every action hardlinks from its variant looked idle to the LRU
/// and was evicted first when the store filled, taking its variant with it
/// mid-batch. A variant hit must count as a use of the blob.
#[cfg(target_family = "unix")]
#[nativelink_test]
async fn executable_variant_hit_refreshes_blob_recency() -> Result<(), Error> {
    const HASH3: &str = "0123456789abcdef000000000000000000030000000000000123456789abcdef";
    const VALUE3: &str = "5555555555";
    let content_path = make_temp_path("content_path");
    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let digest2 = DigestInfo::try_new(HASH2, VALUE2.len())?;
    let digest3 = DigestInfo::try_new(HASH3, VALUE3.len())?;

    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: Some(EvictionPolicy {
                max_count: 2,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest1, VALUE1.into()).await?;
    store.get_executable_source(&digest1).await?;
    store.update_oneshot(digest2, VALUE2.into()).await?;

    // digest1 is the older entry, but its variant is used again here.
    let sources = store.get_executable_sources(&[digest1]).await;
    assert_eq!(sources.len(), 1);
    let variant_path = OsString::from(format!("{content_path}.exec/{DIGEST_FOLDER_V2}/{digest1}"));
    assert_eq!(
        sources.into_iter().next().unwrap()?,
        ExecutableSource::Shared(variant_path.clone())
    );

    // The third insert evicts one entry; it must be the one not used since.
    store.update_oneshot(digest3, VALUE3.into()).await?;
    assert!(
        store.has(digest1).await?.is_some(),
        "the blob behind a used variant must stay resident"
    );
    assert!(
        store.has(digest2).await?.is_none(),
        "the entry not used since must be the one evicted"
    );
    fs::metadata(&variant_path)
        .await
        .err_tip(|| "the used variant must survive the eviction")?;
    Ok(())
}

/// A variant left on disk after its blob dropped out of the index is not a
/// hit: handing it out would keep an untracked file in use for good. It is a
/// miss, so the caller fills the fast store again and the blob is indexed.
#[cfg(target_family = "unix")]
#[nativelink_test]
async fn orphaned_executable_variant_is_a_miss() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: make_temp_path("temp_path"),
            ..Default::default()
        })
        .await?,
    );
    // The variant without its blob, as a deletion that never ran leaves it.
    let variant_path = format!("{content_path}.exec/{DIGEST_FOLDER_V2}/{digest}");
    fs::create_dir_all(format!("{content_path}.exec/{DIGEST_FOLDER_V2}")).await?;
    std::fs::write(&variant_path, VALUE1)?;

    let sources = store.get_executable_sources(&[digest]).await;
    assert_eq!(sources.len(), 1);
    let err = sources
        .into_iter()
        .next()
        .unwrap()
        .expect_err("an orphaned variant must not be handed out");
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    Ok(())
}

/// The start of a thin 64-bit Mach-O file of `filetype`.
#[cfg(target_family = "unix")]
fn mach_o(filetype: u32) -> Bytes {
    let mut file: Vec<u8> = [0xfeed_facf_u32, 0x0100_000c, 0, filetype]
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    file.resize(64, 0);
    file.into()
}

#[cfg(target_family = "unix")]
const MH_EXECUTE: u32 = 0x2;
#[cfg(target_os = "macos")]
const MH_DYLIB: u32 = 0x6;

/// On macOS a main executable's variant is kept apart from the shared ones and
/// handed out to be cloned, whether it is created, found by one digest or
/// found in a batch, while a library beside it stays shared.
#[cfg(target_os = "macos")]
#[nativelink_test]
async fn main_executable_variant_is_kept_apart_to_be_cloned() -> Result<(), Error> {
    use std::os::unix::fs::MetadataExt;

    let content_path = make_temp_path("content_path");
    let main_digest = DigestInfo::try_new(HASH1, 64)?;
    let dylib_digest = DigestInfo::try_new(HASH2, 64)?;
    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: make_temp_path("temp_path"),
            ..Default::default()
        })
        .await?,
    );
    store
        .update_oneshot(main_digest, mach_o(MH_EXECUTE))
        .await?;
    store.update_oneshot(dylib_digest, mach_o(MH_DYLIB)).await?;

    let main = ExecutableSource::Private(OsString::from(format!(
        "{content_path}.exec/main/{main_digest}"
    )));
    let dylib = ExecutableSource::Shared(OsString::from(format!(
        "{content_path}.exec/{DIGEST_FOLDER_V2}/{dylib_digest}"
    )));
    assert_eq!(store.get_executable_source(&main_digest).await?, main);
    let meta = fs::metadata(main.path()).await?;
    assert_eq!(meta.mode() & 0o777, 0o555);
    assert_eq!(read_file_contents(main.path()).await?, mach_o(MH_EXECUTE));

    assert_eq!(store.get_executable_source(&main_digest).await?, main);
    let sources: Vec<ExecutableSource> = store
        .get_executable_sources(&[main_digest, dylib_digest])
        .await
        .into_iter()
        .collect::<Result<_, _>>()?;
    assert_eq!(sources, [main.clone(), dylib]);
    assert_eq!(
        fs::metadata(main.path()).await?.ino(),
        meta.ino(),
        "a main-executable variant must be found again, not created again"
    );
    Ok(())
}

/// Where a variant is decides how it is materialized, so a main executable's
/// variant goes with its blob exactly as a shared one does: evicting the blob
/// deletes it, and one left without its blob is a miss.
#[cfg(target_os = "macos")]
#[nativelink_test]
async fn main_executable_variant_is_evicted_with_its_blob() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let main_digest = DigestInfo::try_new(HASH1, 64)?;
    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?,
    );
    store
        .update_oneshot(main_digest, mach_o(MH_EXECUTE))
        .await?;
    let variant_path = store
        .get_executable_source(&main_digest)
        .await?
        .path()
        .to_owned();

    store
        .update_oneshot(DigestInfo::try_new(HASH2, VALUE2.len())?, VALUE2.into())
        .await?;
    let err = fs::metadata(&variant_path)
        .await
        .expect_err("evicting the blob must delete its main-executable variant");
    assert_eq!(err.code, Code::NotFound, "{err:?}");

    std::fs::write(&variant_path, mach_o(MH_EXECUTE))?;
    let sources = store.get_executable_sources(&[main_digest]).await;
    let err = sources
        .into_iter()
        .next()
        .unwrap()
        .expect_err("an orphaned main-executable variant must not be handed out");
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    Ok(())
}

/// Only dyld resolves `@executable_path` through the inode's name, so other
/// systems keep sharing every variant.
#[cfg(all(target_family = "unix", not(target_os = "macos")))]
#[nativelink_test]
async fn main_executable_variant_is_shared_off_macos() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let digest = DigestInfo::try_new(HASH1, 64)?;
    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: make_temp_path("temp_path"),
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest, mach_o(MH_EXECUTE)).await?;

    assert_eq!(
        store.get_executable_source(&digest).await?,
        ExecutableSource::Shared(OsString::from(format!(
            "{content_path}.exec/{DIGEST_FOLDER_V2}/{digest}"
        )))
    );
    Ok(())
}

/// This test simulates a full disk without needing one. It writes past the `RLIMIT_FSIZE`
/// cap, thus failing with `EFBIG`, which tokio defers exactly like `ENOSPC`. The
/// [`SIGXFSZ`](`libc::SIGXFSZ`) signal must be ignored or the kernel will kill the process
/// instead of failing the write.
///
/// SAFETY: [`SIG_IGN`](`libc::SIG_IGN`) is process-wide but no other test relies on
/// [`SIGXFSZ`](`libc::SIGXFSZ`).
#[cfg(unix)]
#[nativelink_test]
async fn deferred_write_error_does_not_emplace_truncated_file() -> Result<(), Error> {
    use rlimit::Resource;

    const FILE_SIZE_LIMIT: u64 = 1024 * 1024;

    let content_path = make_temp_path("content_path");
    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: make_temp_path("temp_path"),
        ..Default::default()
    })
    .await?;
    let data = vec![0u8; 2 * 1024 * 1024]; // 2MiB
    let digest = DigestInfo::try_new(&"aa".repeat(32), data.len())?;

    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
    let (old_soft, hard) = Resource::FSIZE.get()?;
    Resource::FSIZE.set(FILE_SIZE_LIMIT, hard)?;

    let result = store.update_oneshot(digest, data.into()).await;
    Resource::FSIZE.set(old_soft, hard)?;

    assert!(result.is_err(), "deferred write error must surface");

    let ghosts = std::fs::read_dir(format!("{content_path}/{DIGEST_FOLDER_V2}"))?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<String>>();
    assert!(
        ghosts.is_empty(),
        "no file may reach the content path, found {ghosts:?}"
    );
    Ok(())
}

async fn setup_store_for_duplicates()
-> Result<(DigestInfo, core::pin::Pin<Box<Arc<FilesystemStore>>>), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;

    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest, VALUE1.into()).await?;
    Ok((digest, store))
}

#[nativelink_test]
async fn duplicate_upload_of_same_entry() -> Result<(), Error> {
    let (digest, store) = setup_store_for_duplicates().await?;

    let entry = store.get_file_entry_for_digest(&digest).await?;

    assert!(
        check_duplicate_files(&store.get_evicting_map(), &StoreKey::Digest(digest), &entry).await?,
        "Expected duplicate"
    );
    assert!(logs_contain(
        "Tried to check duplicate of an entry we already have!"
    ));
    Ok(())
}

#[nativelink_test]
async fn detect_duplicate_upload_different_size() -> Result<(), Error> {
    let (digest, store) = setup_store_for_duplicates().await?;

    let key = &StoreKey::Digest(digest);
    let temp_key = make_temp_key(key);
    let (entry, _temp_file, _temp_full_path) = store.make_temp_file(temp_key).await?;

    assert!(
        !check_duplicate_files(&store.get_evicting_map(), key, &Arc::new(entry)).await?,
        "Expected non-duplicate"
    );
    assert!(logs_contain(
        "Different data sizes, so non-duplicate entry_data_size=0 existing_data_size=10"
    ));
    Ok(())
}

#[nativelink_test]
async fn detect_duplicate_upload() -> Result<(), Error> {
    let (digest, store) = setup_store_for_duplicates().await?;

    let key = &StoreKey::Digest(digest);
    let temp_key = make_temp_key(key);
    let (mut entry, mut temp_file, temp_full_path) = store.make_temp_file(temp_key).await?;
    info!(?temp_full_path, "Temp full path");
    let mut data = Bytes::from_static(VALUE1.as_bytes());
    temp_file.write_all_buf(&mut data).await?;
    temp_file.flush().await?;
    *entry.data_size_mut() = 10;

    let arc_entry = Arc::new(entry);
    assert!(
        check_duplicate_files(&store.get_evicting_map(), key, &arc_entry).await?,
        "Expected duplicate"
    );
    assert!(logs_contain(
        "Identical files, so don't need to edit, skipping emplace"
    ));
    // Keep it alive until here to avoid early drop and delete, which breaks the test
    drop(arc_entry);
    Ok(())
}

#[nativelink_test]
async fn detect_same_key_different_contents() -> Result<(), Error> {
    let (digest, store) = setup_store_for_duplicates().await?;

    let key = &StoreKey::Digest(digest);
    let temp_key = make_temp_key(key);
    let (mut entry, mut temp_file, _temp_full_path) = store.make_temp_file(temp_key).await?;
    let mut data = Bytes::from_static(VALUE2.as_bytes());
    temp_file.write_all_buf(&mut data).await?;
    temp_file.flush().await?;
    *entry.data_size_mut() = 10;

    assert!(
        !check_duplicate_files(&store.get_evicting_map(), key, &Arc::new(entry)).await?,
        "Expected non-duplicate"
    );
    assert!(logs_contain("Files are different, so non-duplicate"));
    Ok(())
}

/// An upload must repair a stale index entry instead of failing the duplicate
/// comparison with ENOENT. Cover both digest and arbitrary string keys.
#[nativelink_test]
async fn upload_self_heals_map_disk_divergence() -> Result<(), Error> {
    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        block_size: 1,
        ..Default::default()
    })
    .await?;
    for key in [
        StoreKey::Digest(DigestInfo::try_new(HASH1, VALUE1.len())?),
        StoreKey::new_str("upload-with-missing-file-123"),
    ] {
        store.update_oneshot(key.borrow(), VALUE1.into()).await?;
        let stale_entry = store.get_evicting_map().get(&key).await.unwrap();
        stale_entry
            .get_file_path_locked(|path| async move { fs::remove_file(path).await })
            .await?;
        assert_eq!(store.has(key.borrow()).await?, Some(VALUE1.len() as u64));

        store.update_oneshot(key.borrow(), VALUE1.into()).await?;
        let replacement = store.get_evicting_map().get(&key).await.unwrap();
        assert!(!Arc::ptr_eq(&stale_entry, &replacement));
        assert_eq!(
            store.get_part_unchunked(key, 0, None).await?,
            VALUE1.as_bytes(),
        );
    }
    assert!(logs_contain("Map/disk divergence in check_duplicate_files"));
    Ok(())
}

#[nativelink_test]
async fn stale_read_does_not_remove_replacement_upload() -> Result<(), Error> {
    static READ_FAILED: Semaphore = Semaphore::const_new(0);
    static RESUME_READ: Semaphore = Semaphore::const_new(0);

    struct GatedReadHooks;
    impl FileEntryHooks for GatedReadHooks {
        async fn on_read_error() {
            READ_FAILED.add_permits(1);
            RESUME_READ.acquire().await.unwrap().forget();
        }
    }

    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let store = FilesystemStore::<TestFileEntry<GatedReadHooks>>::new(&FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        ..Default::default()
    })
    .await?;
    store.update_oneshot(digest, VALUE1.into()).await?;
    store
        .get_file_entry_for_digest(&digest)
        .await?
        .get_file_path_locked(|path| async move { fs::remove_file(path).await })
        .await?;
    let reading_store = store.clone();
    let read = spawn!("stale_read", async move {
        reading_store.get_part_unchunked(digest, 0, None).await
    });
    tokio::time::timeout(Duration::from_secs(5), READ_FAILED.acquire())
        .await
        .expect("read never reached the missing file")
        .unwrap()
        .forget();

    store.update_oneshot(digest, VALUE1.into()).await?;
    let replacement = store.get_file_entry_for_digest(&digest).await?;
    RESUME_READ.add_permits(1);
    assert_eq!(read.await.unwrap().unwrap_err().code, Code::NotFound);
    assert!(Arc::ptr_eq(
        &replacement,
        &store.get_file_entry_for_digest(&digest).await?,
    ));
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?,
        VALUE1.as_bytes(),
    );
    Ok(())
}

#[nativelink_test]
async fn duplicate_comparison_checks_every_byte_and_empty_files() -> Result<(), Error> {
    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        ..Default::default()
    })
    .await?;
    let key = StoreKey::new_str("duplicate-boundaries");
    // The old loop underflowed for empty files and skipped the last byte for
    // files whose length was one more than a full comparison chunk.
    for size in [0, 1, 16 * 1024 + 1] {
        let original = Bytes::from(vec![b'a'; size]);
        store.update_oneshot(key.borrow(), original.clone()).await?;
        store.update_oneshot(key.borrow(), original.clone()).await?;
        let mut replacement = original.to_vec();
        if let Some(last) = replacement.last_mut() {
            *last = b'b';
        }
        let replacement = Bytes::from(replacement);
        store
            .update_oneshot(key.borrow(), replacement.clone())
            .await?;
        assert_eq!(
            store.get_part_unchunked(key.borrow(), 0, None).await?,
            replacement
        );
    }
    Ok(())
}

#[nativelink_test]
async fn failed_publish_preserves_previous_generation() -> Result<(), Error> {
    static FAIL_RENAME: AtomicBool = AtomicBool::new(false);
    fn rename_fn(from: &OsStr, to: &OsStr) -> Result<(), std::io::Error> {
        if FAIL_RENAME.load(Ordering::Acquire) {
            return Err(std::io::Error::other("publish blocked by test"));
        }
        std::fs::rename(from, to)
    }

    let store = FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
        &FilesystemSpec {
            content_path: make_temp_path("content_path"),
            temp_path: make_temp_path("temp_path"),
            ..Default::default()
        },
        rename_fn,
    )
    .await?;
    let key = StoreKey::new_str("replace-me");
    store.update_oneshot(key.borrow(), VALUE1.into()).await?;
    FAIL_RENAME.store(true, Ordering::Release);
    assert!(
        store
            .update_oneshot(key.borrow(), VALUE2.into())
            .await
            .is_err()
    );
    assert_eq!(
        store.get_part_unchunked(key, 0, None).await?,
        VALUE1.as_bytes()
    );
    Ok(())
}

#[nativelink_test]
async fn older_upload_finishing_last_does_not_replace_newer_generation() -> Result<(), Error> {
    static STARTED: Semaphore = Semaphore::const_new(0);
    struct StartedHooks;
    impl FileEntryHooks for StartedHooks {
        async fn on_make_and_open(_path: &EncodedFilePath) -> Result<(), Error> {
            STARTED.add_permits(1);
            Ok(())
        }
    }

    let content_path = make_temp_path("content_path");
    let store = FilesystemStore::<TestFileEntry<StartedHooks>>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: make_temp_path("temp_path"),
        ..Default::default()
    })
    .await?;
    let (mut tx, rx) = make_buf_channel_pair();
    let older_store = store.clone();
    let upload = spawn!("older_upload", async move {
        older_store
            .update("key", rx, UploadSizeInfo::ExactSize(VALUE1.len() as u64))
            .await
    });
    tx.send(VALUE1.into()).await?;
    tokio::time::timeout(Duration::from_secs(5), STARTED.acquire())
        .await
        .expect("first upload never started")
        .unwrap()
        .forget();
    store.update_oneshot("key", VALUE2.into()).await?;
    tx.send_eof()?;
    upload.await.unwrap()?;
    assert_eq!(
        store.get_part_unchunked("key", 0, None).await?,
        VALUE2.as_bytes()
    );
    assert_eq!(
        list_file_names(&format!("{content_path}/{STR_FOLDER_V2}")).await?,
        vec!["key-2"],
        "the rejected generation must be retired from the content directory",
    );
    Ok(())
}

// Drop root capabilities to read all files so we can write tests about permissions
#[cfg(target_os = "linux")]
fn drop_all_fs_read_caps() -> Result<(), Error> {
    use caps::{CapSet, Capability};

    debug!(
        effective = ?caps::read(None, CapSet::Effective)?,
        permitted = ?caps::read(None, CapSet::Permitted)?,
        "Capabilities"
    );
    if caps::has_cap(None, CapSet::Permitted, Capability::CAP_DAC_READ_SEARCH)? {
        caps::drop(None, CapSet::Effective, Capability::CAP_DAC_READ_SEARCH)?;
    }
    if caps::has_cap(None, CapSet::Permitted, Capability::CAP_DAC_OVERRIDE)? {
        caps::drop(None, CapSet::Effective, Capability::CAP_DAC_OVERRIDE)?;
    }
    Ok(())
}

// There are no capabilities to drop off Linux; a non-root run already gets
// permission errors, which is all these tests need.
#[cfg(all(unix, not(target_os = "linux")))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "Keeps the Linux signature, which can fail"
)]
const fn drop_all_fs_read_caps() -> Result<(), Error> {
    Ok(())
}

#[cfg(unix)]
#[nativelink_test]
async fn duplicate_comparison_propagates_permission_errors() -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;

    drop_all_fs_read_caps()?;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: make_temp_path("content_path"),
        temp_path: make_temp_path("temp_path"),
        ..Default::default()
    })
    .await?;
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    store.update_oneshot(digest, VALUE1.into()).await?;
    debug!("Did first update");
    let entry = store.get_file_entry_for_digest(&digest).await?;
    entry
        .get_file_path_locked(|path| async move {
            debug!("Locked down {path:?} permissions");
            let res = fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).await;
            debug!(
                "{path:?} permissions are now {:?}",
                fs::metadata(&path).await?.permissions()
            );
            res
        })
        .await?;
    let result = store.update_oneshot(digest, VALUE1.into()).await;
    debug!("Checked {digest}, got {result:?}");
    entry
        .get_file_path_locked(|path| async move {
            debug!("Opened up {path:?} permissions");
            let res = fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).await;
            debug!(
                "{path:?} permissions are now {:?}",
                fs::metadata(&path).await?.permissions()
            );
            res
        })
        .await?;
    assert_eq!(result.unwrap_err().code, Code::PermissionDenied);
    assert!(Arc::ptr_eq(
        &entry,
        &store.get_file_entry_for_digest(&digest).await?
    ));
    Ok(())
}

/// Map/disk divergence (map says present, file is gone) must surface as a
/// recoverable warn and remove the stale entry — not a fatal error.
#[nativelink_test]
async fn get_part_on_map_disk_divergence_warns_and_removes_entry() -> Result<(), Error> {
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let content_path = make_temp_path("content_path");
    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: None,
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest, VALUE1.into()).await?;

    // Delete the backing file out from under the still-present map entry.
    let content_file = content_file_path(&content_path, &StoreKey::Digest(digest)).await?;
    fs::remove_file(&content_file).await?;

    let err = store
        .get_part_unchunked(digest, 0, None)
        .await
        .expect_err("divergent read must fail");
    assert_eq!(
        err.code,
        Code::NotFound,
        "divergent read must surface NotFound"
    );

    assert!(
        logs_contain("Filesystem store map/disk divergence"),
        "divergence must be logged as a recoverable warn"
    );
    assert!(
        !logs_contain("process probably need restarted"),
        "stale fatal-sounding message must be gone"
    );
    assert_eq!(
        store.has(digest).await?,
        None,
        "stale entry must be removed from the map"
    );

    Ok(())
}

/// unref must be idempotent when the file is already gone: the entry is
/// marked Temp so a second unref early-returns instead of racing the
/// vanished path again.
#[nativelink_test]
async fn unref_is_idempotent_when_file_already_gone() -> Result<(), Error> {
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let content_path = make_temp_path("content_path");
    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: None,
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest, VALUE1.into()).await?;
    let file_entry = store.get_file_entry_for_digest(&digest).await?;

    let content_file = content_file_path(&content_path, &StoreKey::Digest(digest)).await?;
    fs::remove_file(&content_file).await?;

    // First unref: rename hits ENOENT (benign) and flips the entry to Temp.
    file_entry.unref().await;
    // Second unref: must hit the Temp early-return, proving the flip stuck.
    file_entry.unref().await;

    assert!(
        logs_contain("File is already a temp file"),
        "second unref should early-return as a Temp file (idempotent)"
    );

    Ok(())
}

/// rename ENOENT is ambiguous: a missing temp directory must not be mistaken
/// for a vanished source. With the source still present, unref must warn and
/// leave the content file intact rather than flip to Temp and orphan it.
#[nativelink_test]
async fn unref_does_not_orphan_content_file_when_temp_dir_missing() -> Result<(), Error> {
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    let store = Box::pin(
        FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            eviction_policy: None,
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest, VALUE1.into()).await?;
    let file_entry = store.get_file_entry_for_digest(&digest).await?;

    // Remove the temp dir so rename's destination parent is gone (ENOENT)
    // while the source content file is perfectly intact.
    fs::remove_dir_all(format!("{temp_path}/{DIGEST_FOLDER_V2}")).await?;

    file_entry.unref().await;

    assert!(
        logs_contain("Failed to rename file"),
        "missing temp dir (source present) must warn, not be treated as benign"
    );
    assert!(
        !logs_contain("treating as benign"),
        "an intact content file must not take the benign vanished-source path"
    );
    // The content file must still exist — not orphaned by a wrong Temp flip.
    let content_file = content_file_path(&content_path, &StoreKey::Digest(digest)).await?;
    assert_eq!(
        read_file_contents(&content_file).await?,
        VALUE1.as_bytes(),
        "content file must remain intact after a failed unref rename"
    );

    Ok(())
}

// Exercises the macOS flush coalescer's round machinery under a burst of
// concurrent uploads (on other platforms this is a plain concurrency smoke
// test). Two hundred small, independently durable blobs are used because each
// upload would otherwise issue its own multi-millisecond `F_FULLFSYNC` on
// macOS. The data volume is deliberately small so file I/O does not hide the
// synchronization behavior: every blob must complete and survive restart,
// while the device-wide barrier count must remain far below the blob count.
#[nativelink_test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_upload_burst_round_trip_test() -> Result<(), Error> {
    const NUM_BLOBS: u64 = 200;
    // Each in-flight upload holds its file and, on macOS, a duplicate
    // descriptor for `fsync`. Two hundred of those exceed the usual soft
    // limit of 256, so raise this process before the burst.
    #[cfg(unix)]
    {
        const OPEN_FILES: u64 = 4096;
        let limit = rlimit::increase_nofile_limit(OPEN_FILES)
            .err_tip(|| "Raising the open-file limit for the upload burst")?;
        if limit < OPEN_FILES {
            return Err(make_err!(
                Code::Internal,
                "open-file hard limit is {limit}; {NUM_BLOBS} concurrent uploads need {OPEN_FILES}"
            ));
        }
    }
    let content_path = make_temp_path("content_path_burst");
    let temp_path = make_temp_path("temp_path_burst");
    let spec = FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        eviction_policy: None,
        block_size: 1,
        ..Default::default()
    };
    let make_digest = |i: u64| {
        let mut hash = [0u8; 32];
        hash[0] = 0xbb;
        hash[1..9].copy_from_slice(&i.to_le_bytes());
        DigestInfo::new(hash, 25)
    };
    {
        let filesystem_store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
        let store = Store::new(filesystem_store.clone());
        let mut handles = Vec::new();
        for i in 0..NUM_BLOBS {
            let store = store.clone();
            handles.push(tokio::spawn(async move {
                let content = format!("burst-content-{i:011}");
                store
                    .update_oneshot(make_digest(i), content.into_bytes().into())
                    .await
            }));
        }
        for handle in handles {
            handle.await.expect("upload task panicked")?;
        }
        #[cfg(target_os = "macos")]
        {
            let full_flush_count = filesystem_store
                .full_flush_count_for_test()
                .expect("writable test store must have a flush coalescer");
            assert!(
                full_flush_count > 0 && full_flush_count < NUM_BLOBS / 2,
                "{NUM_BLOBS} concurrent uploads should share device-wide barriers; observed {full_flush_count} F_FULLFSYNC rounds"
            );
        }
        for i in 0..NUM_BLOBS {
            assert_eq!(
                store.get_part_unchunked(make_digest(i), 0, None).await?,
                format!("burst-content-{i:011}").as_bytes(),
                "round trip failed for blob {i}"
            );
        }
    }
    // A fresh store over the same paths must find every published blob.
    let store = Store::new(FilesystemStore::<FileEntryImpl>::new(&spec).await?);
    for i in 0..NUM_BLOBS {
        assert_eq!(
            store.has(make_digest(i)).await?,
            Some(25),
            "blob {i} missing after restart"
        );
    }
    Ok(())
}

/// Regression test. Operations on the eviction map (add/removal) can run at different times
/// w.r.t. moving files on a filesystem. In the past, file names contained only the digest and size.
///
/// The following happened in past.
/// - An entry was evicted from the map. The removal fs task was scheduled.
/// - Meanwhile, a client reuploads the file. A new entry is added to the map, and the file is moved
///   into the cache on the filesystem.
/// - Now the fs removal task runs, removing the file on the filesystem, leaving an entry in the map.
///
/// This was mitigated by making file names unique using a generation counter.
#[nativelink_test]
async fn stale_unref_must_not_delete_reuploaded_file() -> Result<(), Error> {
    static UNREF_GATE: Semaphore = Semaphore::const_new(0);

    struct GatedUnrefHooks;
    impl FileEntryHooks for GatedUnrefHooks {
        async fn on_unref_async<Fe: FileEntry>(entry: &Fe) {
            if entry.len() == VALUE1.len() as u64 {
                let _permit = UNREF_GATE
                    .acquire()
                    .await
                    .expect("unref gate closed unexpectedly");
            }
        }
    }

    // Sized apart from VALUE1 so the hook can tell the two unrefs apart.
    let other_value = "y".repeat(64);
    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let digest2 = DigestInfo::try_new(HASH2, other_value.len())?;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Arc::new(
        FilesystemStore::<TestFileEntry<GatedUnrefHooks>>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            eviction_policy: Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }),
            block_size: 1,
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest1, VALUE1.into()).await?;
    assert!(
        content_file_exists(&content_path, &StoreKey::Digest(digest1)).await?,
        "digest1 should be on disk after its upload"
    );

    // Evict digest1, suspending its unref before the rename.
    let evicting_store = store.clone();
    let eviction = spawn!("stale_unref_eviction", async move {
        evicting_store
            .update_oneshot(digest2, other_value.into())
            .await
    });
    while store.has(digest1).await?.is_some() {
        tokio::task::yield_now().await;
    }
    assert!(
        content_file_exists(&content_path, &StoreKey::Digest(digest1)).await?,
        "digest1's file should outlive its map entry until unref runs"
    );

    // The client sees the blob as missing and re-uploads it.
    store.update_oneshot(digest1, VALUE1.into()).await?;
    assert_eq!(
        store.has(digest1).await?,
        Some(VALUE1.len() as u64),
        "the re-uploaded blob should be resident"
    );
    assert_eq!(
        store.get_part_unchunked(digest1, 0, None).await?,
        VALUE1.as_bytes(),
        "the re-uploaded blob should be readable"
    );

    // Let the evicted entry finish its unref.
    UNREF_GATE.add_permits(1);
    eviction
        .await
        .expect("eviction task panicked")
        .err_tip(|| "Failed to insert digest2")?;

    assert!(
        content_file_exists(&content_path, &StoreKey::Digest(digest1)).await?,
        "stale cleanup deleted the re-uploaded file for {digest1}"
    );
    assert_eq!(
        store.get_part_unchunked(digest1, 0, None).await?,
        VALUE1.as_bytes(),
        "the re-uploaded blob should still be readable after the stale unref"
    );
    Ok(())
}

/// Control for [`stale_unref_must_not_delete_reuploaded_file`]: the same
/// evict-then-reupload sequence, with a difference that `unref()` is allowed to
/// finish before the reupload rather than after it.
#[nativelink_test]
async fn reupload_after_completed_unref_is_readable() -> Result<(), Error> {
    static UNREF_GATE: Semaphore = Semaphore::const_new(0);

    struct GatedUnrefHooks;
    impl FileEntryHooks for GatedUnrefHooks {
        async fn on_unref_async<Fe: FileEntry>(entry: &Fe) {
            if entry.len() == VALUE1.len() as u64 {
                let _permit = UNREF_GATE
                    .acquire()
                    .await
                    .expect("unref gate closed unexpectedly");
            }
        }
    }

    let other_value = "y".repeat(64);
    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let digest2 = DigestInfo::try_new(HASH2, other_value.len())?;
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");

    let store = Arc::new(
        FilesystemStore::<TestFileEntry<GatedUnrefHooks>>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            eviction_policy: Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }),
            block_size: 1,
            ..Default::default()
        })
        .await?,
    );
    store.update_oneshot(digest1, VALUE1.into()).await?;

    // Same eviction, drained fully before the client re-uploads.
    let evicting_store = store.clone();
    let eviction = spawn!("completed_unref_eviction", async move {
        evicting_store
            .update_oneshot(digest2, other_value.into())
            .await
    });
    while store.has(digest1).await?.is_some() {
        tokio::task::yield_now().await;
    }
    UNREF_GATE.add_permits(1);
    eviction
        .await
        .expect("eviction task panicked")
        .err_tip(|| "Failed to insert digest2")?;

    // No stale unref is outstanding by the time this lands.
    store.update_oneshot(digest1, VALUE1.into()).await?;
    assert!(
        content_file_exists(&content_path, &StoreKey::Digest(digest1)).await?,
        "the re-uploaded file should be on disk for {digest1}"
    );
    assert_eq!(
        store.get_part_unchunked(digest1, 0, None).await?,
        VALUE1.as_bytes(),
        "the re-uploaded blob should be readable"
    );
    Ok(())
}

/// Legacy `s/` entries, one per way `-` can appear in an arbitrary string key.
const LEGACY_STR_ENTRIES: [(&str, &str); 4] = [
    ("foo", "no hyphen"),
    ("foo-bar", "embedded hyphen"),
    ("foo-1", "numeric suffix"),
    ("foo-bar-12345", "hyphens and a numeric suffix"),
];

#[nativelink_test]
async fn upgrade_from_v1_folders_stamps_generation_on_all_keys() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    fs::create_dir_all(format!("{content_path}/{STR_FOLDER_V1}")).await?;
    fs::create_dir_all(format!("{content_path}/{DIGEST_FOLDER_V1}")).await?;

    for (key, value) in LEGACY_STR_ENTRIES {
        std::fs::write(format!("{content_path}/{STR_FOLDER_V1}/{key}"), value)
            .err_tip(|| format!("writing legacy string entry {key}"))?;
    }
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    std::fs::write(
        format!("{content_path}/{DIGEST_FOLDER_V1}/{digest}"),
        VALUE1,
    )?;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        block_size: 1,
        ..Default::default()
    })
    .await?;

    assert_entries_readable(&store).await?;
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?,
        Bytes::from(VALUE1),
        "the legacy digest entry should survive the upgrade"
    );

    assert_eq!(
        list_file_names(&format!("{content_path}/{STR_FOLDER_V2}")).await?,
        vec!["foo-0", "foo-1-0", "foo-bar-0", "foo-bar-12345-0"],
    );
    assert_eq!(
        list_file_names(&format!("{content_path}/{DIGEST_FOLDER_V2}")).await?,
        vec![format!("{digest}-0")],
    );
    for legacy_folder in [STR_FOLDER_V1, DIGEST_FOLDER_V1] {
        assert_eq!(
            list_file_names(&format!("{content_path}/{legacy_folder}")).await?,
            Vec::<String>::new(),
            "{legacy_folder} should be drained by a successful migration"
        );
    }

    Ok(())
}

/// The pre-Dec-2024 layout kept every blob directly under `content_path`, so
/// both migrations must run, in order.
#[nativelink_test]
async fn upgrade_from_flat_layout_moves_digests_then_stamps_generation() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    fs::create_dir_all(&content_path).await?;

    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let digest2 = DigestInfo::try_new(HASH2, VALUE2.len())?;
    std::fs::write(format!("{content_path}/{digest1}"), VALUE1)?;
    std::fs::write(format!("{content_path}/{digest2}"), VALUE2)?;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        block_size: 1,
        ..Default::default()
    })
    .await?;

    assert_eq!(
        store.get_part_unchunked(digest1, 0, None).await?,
        Bytes::from(VALUE1),
    );
    assert_eq!(
        store.get_part_unchunked(digest2, 0, None).await?,
        Bytes::from(VALUE2),
    );

    let mut expected = vec![format!("{digest1}-0"), format!("{digest2}-0")];
    expected.sort();
    assert_eq!(
        list_file_names(&format!("{content_path}/{DIGEST_FOLDER_V2}")).await?,
        expected,
    );

    Ok(())
}

#[nativelink_test]
async fn upgraded_layout_is_not_migrated_again_on_restart() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    fs::create_dir_all(format!("{content_path}/{STR_FOLDER_V1}")).await?;
    fs::create_dir_all(format!("{content_path}/{DIGEST_FOLDER_V1}")).await?;

    for (key, value) in LEGACY_STR_ENTRIES {
        std::fs::write(format!("{content_path}/{STR_FOLDER_V1}/{key}"), value)?;
    }
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    std::fs::write(
        format!("{content_path}/{DIGEST_FOLDER_V1}/{digest}"),
        VALUE1,
    )?;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        block_size: 1,
        ..Default::default()
    })
    .await?;
    assert_entries_readable(&store).await?;
    let after_upgrade = list_file_names(&format!("{content_path}/{STR_FOLDER_V2}")).await?;
    // Another test may keep a file open throughout these restarts.
    // Restarting this store must not wait for the process-wide counter.
    let unrelated_permit = fs::get_permit().await;
    drop(store);

    for restart in 1..=2 {
        let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
            content_path: content_path.clone(),
            temp_path: temp_path.clone(),
            block_size: 1,
            ..Default::default()
        })
        .await?;
        assert_entries_readable(&store)
            .await
            .err_tip(|| format!("after restart {restart}"))?;
        assert_eq!(
            store.get_part_unchunked(digest, 0, None).await?,
            Bytes::from(VALUE1),
        );
        assert_eq!(
            list_file_names(&format!("{content_path}/{STR_FOLDER_V2}")).await?,
            after_upgrade,
            "restart {restart} renamed already-migrated files"
        );
        assert_eq!(
            list_file_names(&format!("{content_path}/{DIGEST_FOLDER_V2}")).await?,
            vec![format!("{digest}-0")],
        );
        drop(store);
    }

    drop(unrelated_permit);
    Ok(())
}

#[nativelink_test]
async fn generations_assigned_after_upgrade_survive_restart() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    fs::create_dir_all(format!("{content_path}/{STR_FOLDER_V1}")).await?;
    std::fs::write(format!("{content_path}/{STR_FOLDER_V1}/foo-1"), "legacy")?;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        block_size: 1,
        ..Default::default()
    })
    .await?;
    store
        .update_oneshot(StoreKey::new_str("foo-1"), VALUE1.into())
        .await?;
    store
        .update_oneshot(StoreKey::new_str("bar"), VALUE2.into())
        .await?;
    drop(store);
    wait_for_no_open_files().await?;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        block_size: 1,
        ..Default::default()
    })
    .await?;
    assert_eq!(
        store
            .get_part_unchunked(StoreKey::new_str("foo-1"), 0, None)
            .await?,
        Bytes::from(VALUE1),
        "the rewritten entry should replace the migrated legacy one"
    );
    assert_eq!(
        store
            .get_part_unchunked(StoreKey::new_str("bar"), 0, None)
            .await?,
        Bytes::from(VALUE2),
    );
    assert_eq!(
        store.has(StoreKey::new_str("foo")).await?,
        None,
        "`foo-1` must never be read back as key `foo` with generation 1"
    );

    Ok(())
}

#[nativelink_test]
async fn startup_keeps_newest_generation_and_advances_counter() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    let dir = format!("{content_path}/{STR_FOLDER_V2}");
    fs::create_dir_all(&dir).await?;
    // Simulate a crash with multiple generations left on disk. Use creation
    // order opposite to generation order to avoid depending on directory order.
    std::fs::write(format!("{dir}/key-100"), VALUE2)?;
    std::fs::write(format!("{dir}/key-3"), VALUE1)?;
    let spec = FilesystemSpec {
        content_path,
        temp_path,
        block_size: 1,
        ..Default::default()
    };
    let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    assert_eq!(
        store.get_part_unchunked("key", 0, None).await?,
        VALUE2.as_bytes()
    );
    assert_eq!(list_file_names(&dir).await?, vec!["key-100"]);
    store.update_oneshot("key", VALUE1.into()).await?;
    assert_eq!(list_file_names(&dir).await?, vec!["key-101"]);
    drop(store);
    wait_for_no_open_files().await?;
    let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    assert_eq!(
        store.get_part_unchunked("key", 0, None).await?,
        VALUE1.as_bytes()
    );
    Ok(())
}

#[nativelink_test]
async fn failed_flat_migration_remains_readable() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    fs::create_dir_all(&content_path).await?;
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    std::fs::write(format!("{content_path}/{digest}"), VALUE1)?;
    let store = FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
        &FilesystemSpec {
            content_path,
            temp_path: make_temp_path("temp_path"),
            ..Default::default()
        },
        |_, _| Err(std::io::Error::other("migration blocked by test")),
    )
    .await?;
    assert_eq!(
        store.get_part_unchunked(digest, 0, None).await?,
        VALUE1.as_bytes()
    );
    Ok(())
}

#[nativelink_test]
async fn replacing_unmigrated_entry_retires_legacy_file() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let legacy_dir = format!("{content_path}/{STR_FOLDER_V1}");
    fs::create_dir_all(&legacy_dir).await?;
    let legacy_file = format!("{legacy_dir}/key");
    std::fs::write(&legacy_file, VALUE1)?;
    let store = FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(
        &FilesystemSpec {
            content_path,
            temp_path: make_temp_path("temp_path"),
            ..Default::default()
        },
        |from, to| {
            if from.to_string_lossy().ends_with("/s/key") {
                return Err(std::io::Error::other("migration blocked by test"));
            }
            std::fs::rename(from, to)
        },
    )
    .await?;
    store.update_oneshot("key", VALUE2.into()).await?;
    assert_eq!(
        store.get_part_unchunked("key", 0, None).await?,
        VALUE2.as_bytes()
    );
    assert!(
        !Path::new(&legacy_file).exists(),
        "retired legacy content must not reappear after restart"
    );
    Ok(())
}

#[nativelink_test]
async fn partial_migration_stays_readable_and_retries_next_startup() -> Result<(), Error> {
    const STUCK_KEY: &str = "stuck";
    const MOVED_KEY: &str = "moved";
    static BLOCK_MIGRATION: AtomicBool = AtomicBool::new(true);

    fn rename_fn(from: &OsStr, to: &OsStr) -> Result<(), std::io::Error> {
        if BLOCK_MIGRATION.load(Ordering::Acquire)
            && from
                .to_string_lossy()
                .ends_with(&format!("/{STR_FOLDER_V1}/{STUCK_KEY}"))
        {
            return Err(std::io::Error::other("migration blocked by test"));
        }
        std::fs::rename(from, to)
    }

    let content_path = make_temp_path("content_path");
    let temp_path = make_temp_path("temp_path");
    fs::create_dir_all(format!("{content_path}/{STR_FOLDER_V1}")).await?;
    std::fs::write(
        format!("{content_path}/{STR_FOLDER_V1}/{STUCK_KEY}"),
        VALUE1,
    )?;
    std::fs::write(
        format!("{content_path}/{STR_FOLDER_V1}/{MOVED_KEY}"),
        VALUE2,
    )?;

    let spec = FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        block_size: 1,
        ..Default::default()
    };

    let store =
        FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(&spec, rename_fn).await?;
    assert_eq!(
        store
            .get_part_unchunked(StoreKey::new_str(STUCK_KEY), 0, None)
            .await?,
        Bytes::from(VALUE1),
        "a file that failed to migrate must still be served from where it sits"
    );
    assert_eq!(
        store
            .get_part_unchunked(StoreKey::new_str(MOVED_KEY), 0, None)
            .await?,
        Bytes::from(VALUE2),
    );
    assert_eq!(
        list_file_names(&format!("{content_path}/{STR_FOLDER_V1}")).await?,
        vec![STUCK_KEY.to_string()],
    );
    assert_eq!(
        list_file_names(&format!("{content_path}/{STR_FOLDER_V2}")).await?,
        vec![format!("{MOVED_KEY}-0")],
    );
    drop(store);
    wait_for_no_open_files().await?;

    BLOCK_MIGRATION.store(false, Ordering::Release);
    let store =
        FilesystemStore::<FileEntryImpl>::new_with_timeout_and_rename_fn(&spec, rename_fn).await?;
    assert_eq!(
        list_file_names(&format!("{content_path}/{STR_FOLDER_V1}")).await?,
        Vec::<String>::new(),
        "the retry should drain the legacy folder"
    );
    assert_eq!(
        list_file_names(&format!("{content_path}/{STR_FOLDER_V2}")).await?,
        vec![format!("{MOVED_KEY}-0"), format!("{STUCK_KEY}-0")],
    );
    assert_eq!(
        store
            .get_part_unchunked(StoreKey::new_str(STUCK_KEY), 0, None)
            .await?,
        Bytes::from(VALUE1),
    );

    Ok(())
}

#[nativelink_test]
async fn incomplete_whole_file_does_not_replace_existing_blob() -> Result<(), Error> {
    let temp_path = make_temp_path("whole_file_integrity");
    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: make_temp_path("whole_file_integrity_content"),
        temp_path: temp_path.clone(),
        block_size: 1,
        ..Default::default()
    })
    .await?;
    let key = DigestInfo::try_new(HASH1, 78)?;
    let good = Bytes::from(vec![7; 78]);
    store.update_oneshot(key, good.clone()).await?;
    let path = OsString::from(format!("{temp_path}/incomplete"));
    let file = fs::create_file(&path).await?;
    let error = store
        .update_with_whole_file(key, path, file, UploadSizeInfo::ExactSize(78))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::InvalidArgument);
    assert_eq!(store.get_part_unchunked(key, 0, None).await?, good);
    Ok(())
}

/// A file shorter than its digest left on disk before a restart (an older
/// version's truncated write) is indexed at its own length. Handing it out
/// for that digest would give an action a short input.
#[nativelink_test]
async fn a_file_left_short_of_its_digest_is_dropped_on_first_use() -> Result<(), Error> {
    let content_path = make_temp_path("content_path");
    let dir = format!("{content_path}/{DIGEST_FOLDER_V2}");
    fs::create_dir_all(&dir).await?;
    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    std::fs::write(format!("{dir}/{digest}-1"), &VALUE1[..5])?;
    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path,
        temp_path: make_temp_path("temp_path"),
        block_size: 1,
        ..Default::default()
    })
    .await?;

    let err = store.get_file_entry_for_digest(&digest).await.unwrap_err();
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    assert_eq!(store.has(digest).await?, None);
    assert!(list_file_names(&dir).await?.is_empty());
    Ok(())
}

#[nativelink_test]
async fn lustre_profile_sets_defaults_shards_depth_1_and_survives_restart() -> Result<(), Error> {
    let content_path = make_temp_path("lustre_content");
    let temp_path = make_temp_path("lustre_temp");
    let spec = FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Lustre,
        ..Default::default()
    };

    let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    let profile = store.profile();
    assert_eq!(profile.effective_type, ResolvedFilesystemType::Lustre);
    assert_eq!(profile.sync_mode, ResolvedSyncMode::Data);
    assert_eq!(profile.read_buffer_size, 1024 * 1024);
    assert_eq!(profile.directory_sharding_depth, 1);
    assert_eq!(profile.temp_sharding_depth, 1);
    assert_eq!(profile.exec_sharding_depth, 1);
    assert!(profile.tolerant_chmod);
    assert_eq!(store.full_flush_count_for_test(), None);
    assert!(!Path::new(&format!("{content_path}.flush_sentinel")).exists());

    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let str_key = StoreKey::new_str("lustre-ac-key");
    store.update_oneshot(digest, VALUE1.into()).await?;
    store
        .update_oneshot(str_key.borrow(), VALUE2.into())
        .await?;

    // Digest lands in d2/<first-byte-hex>/<digest>-<gen>.
    let bucket = format!("{:02x}", digest.packed_hash()[0]);
    let bucket_dir = format!("{content_path}/{DIGEST_FOLDER_V2}/{bucket}");
    let bucket_files = list_file_names(&bucket_dir).await?;
    assert_eq!(bucket_files.len(), 1);
    assert!(
        bucket_files[0].starts_with(&format!("{digest}-")),
        "unexpected sharded filename: {bucket_files:?}"
    );

    #[cfg(target_family = "unix")]
    {
        let exec_source = store.get_executable_source(&digest).await?;
        let exec_path_str = exec_source.path().to_string_lossy();
        assert!(
            exec_path_str.contains(&format!("/{bucket}/{digest}")),
            "expected sharded executable variant path, got {exec_path_str}"
        );
    }

    drop(store);
    wait_for_no_open_files().await?;

    // Restart and verify both sharded digest and sharded string keys are recovered.
    let restarted = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    assert_eq!(
        restarted.get_part_unchunked(digest, 0, None).await?,
        Bytes::from(VALUE1)
    );
    assert_eq!(
        restarted
            .get_part_unchunked(str_key.borrow(), 0, None)
            .await?,
        Bytes::from(VALUE2)
    );
    Ok(())
}

#[nativelink_test]
async fn sharding_depth_2_creates_leaf_buckets_lazily_and_survives_restart() -> Result<(), Error> {
    let content_path = make_temp_path("shard2_content");
    let temp_path = make_temp_path("shard2_temp");
    let spec = FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::CephFs,
        directory_sharding_depth: Some(2),
        ..Default::default()
    };

    let store = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    assert_eq!(store.profile().directory_sharding_depth, 2);
    assert_eq!(store.profile().temp_sharding_depth, 1);

    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let str_key = StoreKey::new_str("depth-two-str-key");
    store.update_oneshot(digest, VALUE1.into()).await?;
    store
        .update_oneshot(str_key.borrow(), VALUE2.into())
        .await?;

    let b0 = format!("{:02x}", digest.packed_hash()[0]);
    let b1 = format!("{:02x}", digest.packed_hash()[1]);
    let leaf_dir = format!("{content_path}/{DIGEST_FOLDER_V2}/{b0}/{b1}");
    let leaf_files = list_file_names(&leaf_dir).await?;
    assert_eq!(leaf_files.len(), 1);
    assert!(leaf_files[0].starts_with(&format!("{digest}-")));

    // Only the accessed level-2 directory should exist inside bucket `b0`.
    let level1_children =
        list_file_names(&format!("{content_path}/{DIGEST_FOLDER_V2}/{b0}")).await?;
    assert_eq!(level1_children, vec![b1]);

    drop(store);
    wait_for_no_open_files().await?;

    let restarted = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    assert_eq!(
        restarted.get_part_unchunked(digest, 0, None).await?,
        Bytes::from(VALUE1)
    );
    assert_eq!(
        restarted
            .get_part_unchunked(str_key.borrow(), 0, None)
            .await?,
        Bytes::from(VALUE2)
    );
    Ok(())
}

#[nativelink_test]
async fn upgrading_from_flat_to_sharded_adopts_existing_files_seamlessly() -> Result<(), Error> {
    let content_path = make_temp_path("flat_to_sharded_content");
    let temp_path = make_temp_path("flat_to_sharded_temp");

    let digest_flat = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let digest_new = DigestInfo::try_new(HASH2, VALUE2.len())?;
    let str_key = StoreKey::new_str("upgraded-key");

    // Step 1: Populate a flat (depth 0) store.
    let flat_store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Local,
        directory_sharding_depth: Some(0),
        ..Default::default()
    })
    .await?;
    flat_store
        .update_oneshot(digest_flat, VALUE1.into())
        .await?;
    flat_store
        .update_oneshot(str_key.borrow(), VALUE1.into())
        .await?;
    drop(flat_store);
    wait_for_no_open_files().await?;

    // Step 2: Restart on the same directories with Lustre (sharding depth 1).
    let lustre_spec = FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Lustre,
        ..Default::default()
    };
    let sharded_store = FilesystemStore::<FileEntryImpl>::new(&lustre_spec).await?;
    assert_eq!(
        sharded_store
            .get_part_unchunked(digest_flat, 0, None)
            .await?,
        Bytes::from(VALUE1),
        "pre-existing flat digest file must remain readable after enabling sharding"
    );
    assert_eq!(
        sharded_store
            .get_part_unchunked(str_key.borrow(), 0, None)
            .await?,
        Bytes::from(VALUE1),
        "pre-existing flat string file must remain readable after enabling sharding"
    );

    // New writes land in sharded buckets, and overwriting the string key replaces
    // the older flat generation cleanly.
    sharded_store
        .update_oneshot(digest_new, VALUE2.into())
        .await?;
    sharded_store
        .update_oneshot(str_key.borrow(), VALUE2.into())
        .await?;
    drop(sharded_store);
    wait_for_no_open_files().await?;

    // Step 3: Restart again and verify mixed + replaced keys all resolve to latest data.
    let restarted = FilesystemStore::<FileEntryImpl>::new(&lustre_spec).await?;
    assert_eq!(
        restarted.get_part_unchunked(digest_flat, 0, None).await?,
        Bytes::from(VALUE1)
    );
    assert_eq!(
        restarted.get_part_unchunked(digest_new, 0, None).await?,
        Bytes::from(VALUE2)
    );
    assert_eq!(
        restarted
            .get_part_unchunked(str_key.borrow(), 0, None)
            .await?,
        Bytes::from(VALUE2)
    );
    Ok(())
}

#[nativelink_test]
async fn invalid_sharding_depth_is_rejected() -> Result<(), Error> {
    let content_path = make_temp_path("invalid_shard_content");
    let temp_path = make_temp_path("invalid_shard_temp");
    let err = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        directory_sharding_depth: Some(3),
        ..Default::default()
    })
    .await
    .unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument, "{err:?}");
    assert!(!Path::new(&content_path).exists());
    assert!(!Path::new(&temp_path).exists());
    Ok(())
}

#[nativelink_test]
async fn nfs_profile_skips_silly_renames_and_special_filesystem_dirs() -> Result<(), Error> {
    let content_path = make_temp_path("nfs_special_content");
    let temp_path = make_temp_path("nfs_special_temp");

    fs::create_dir_all(format!("{content_path}/{DIGEST_FOLDER_V2}")).await?;
    fs::create_dir_all(format!("{content_path}/.lustre")).await?;
    fs::create_dir_all(format!("{content_path}/.snapshot")).await?;
    fs::create_dir_all(format!("{temp_path}/{DIGEST_FOLDER_V2}/0a")).await?;

    let nfs_content_placeholder = format!("{content_path}/{DIGEST_FOLDER_V2}/.nfs00000001234");
    let lustre_internal = format!("{content_path}/.lustre/fid");
    let snapshot_file = format!("{content_path}/.snapshot/snap1");
    let corrupt_content_file = format!("{content_path}/{DIGEST_FOLDER_V2}/not-a-valid-key");
    let nfs_temp_placeholder = format!("{temp_path}/{DIGEST_FOLDER_V2}/.nfs00000005678");
    let stale_temp_file = format!("{temp_path}/{DIGEST_FOLDER_V2}/0a/stale-upload");

    std::fs::write(&nfs_content_placeholder, b"open-on-peer")?;
    std::fs::write(&lustre_internal, b"fid")?;
    std::fs::write(&snapshot_file, b"snap")?;
    std::fs::write(&corrupt_content_file, b"junk")?;
    std::fs::write(&nfs_temp_placeholder, b"open-temp")?;
    std::fs::write(&stale_temp_file, b"partial")?;

    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Nfs,
        ..Default::default()
    })
    .await?;
    assert_eq!(store.profile().sync_mode, ResolvedSyncMode::None);
    assert!(store.profile().ignore_nfs_silly_renames);

    // Special filesystem entries and `.nfs*` placeholders must remain untouched.
    assert!(Path::new(&nfs_content_placeholder).exists());
    assert!(Path::new(&lustre_internal).exists());
    assert!(Path::new(&snapshot_file).exists());
    assert!(Path::new(&nfs_temp_placeholder).exists());

    // Genuine invalid content files and stale sharded temp files must be cleaned.
    assert!(!Path::new(&corrupt_content_file).exists());
    assert!(!Path::new(&stale_temp_file).exists());
    Ok(())
}

#[nativelink_test]
async fn shared_storage_multi_node_discovery_eviction_and_isolation() -> Result<(), Error> {
    let content_path = make_temp_path("shared_lustre_content");
    let temp_path = make_temp_path("shared_lustre_temp");

    let node_a = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Lustre,
        shared_storage: true,
        ..Default::default()
    })
    .await?;

    // Node B has a tiny local in-memory eviction budget (`max_count: 1`) on the
    // same shared mount to prove local LRU eviction never deletes shared blobs.
    let node_b = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Lustre,
        shared_storage: true,
        eviction_policy: Some(EvictionPolicy {
            max_count: 1,
            ..Default::default()
        }),
        ..Default::default()
    })
    .await?;

    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let digest2 = DigestInfo::try_new(HASH2, VALUE2.len())?;
    let ac_key = StoreKey::new_str("shared-ac-entry");

    // Node A uploads CAS digests and an AC string key.
    node_a.update_oneshot(digest1, VALUE1.into()).await?;
    node_a.update_oneshot(digest2, VALUE2.into()).await?;
    node_a
        .update_oneshot(ac_key.borrow(), VALUE1.into())
        .await?;

    // Verify deterministic shared sharded path on disk (no `-{gen}` suffix).
    let bucket1 = format!("{:02x}", digest1.packed_hash()[0]);
    let shared_path1 = format!("{content_path}/{DIGEST_FOLDER_SHARED_V2}/{bucket1}/{digest1}");
    assert!(
        Path::new(&shared_path1).exists(),
        "expected deterministic shared path at {shared_path1}"
    );
    let str_shared_root = format!("{content_path}/{STR_FOLDER_SHARED_V2}");
    let str_buckets = list_file_names(&str_shared_root).await?;
    assert_eq!(str_buckets.len(), 1);
    assert_eq!(str_buckets[0].len(), 2);
    let shared_ac_path = format!("{str_shared_root}/{}/shared-ac-entry", str_buckets[0]);
    assert!(
        Path::new(&shared_ac_path).exists(),
        "expected deterministic shared string path at {shared_ac_path}"
    );

    // Node B discovers Node A's blobs immediately via `has_with_results` and `get_part`.
    let mut sizes = [None, None, None];
    node_b
        .has_with_results(
            &[digest1.into(), digest2.into(), ac_key.borrow()],
            &mut sizes,
        )
        .await?;
    assert_eq!(
        sizes,
        [
            Some(VALUE1.len() as u64),
            Some(VALUE2.len() as u64),
            Some(VALUE1.len() as u64),
        ]
    );
    assert_eq!(
        node_b.get_part_unchunked(digest1, 0, None).await?,
        Bytes::from(VALUE1)
    );
    // Reading digest2 evicts digest1 from Node B's `max_count: 1` local index,
    // but MUST NOT remove the shared blob on disk.
    assert_eq!(
        node_b.get_part_unchunked(digest2, 0, None).await?,
        Bytes::from(VALUE2)
    );
    assert!(
        Path::new(&shared_path1).exists(),
        "local eviction on Node B must not delete shared blob from disk"
    );
    assert_eq!(
        node_a.get_part_unchunked(digest1, 0, None).await?,
        Bytes::from(VALUE1)
    );
    assert_eq!(
        node_b.get_part_unchunked(digest1, 0, None).await?,
        Bytes::from(VALUE1)
    );

    // Duplicate CAS upload from Node B deduplicates cleanly without error.
    node_b.update_oneshot(digest1, VALUE1.into()).await?;
    assert_eq!(
        node_a.get_part_unchunked(digest1, 0, None).await?,
        Bytes::from(VALUE1)
    );

    // Updating a mutable AC string key on Node B becomes visible to Node A.
    node_b
        .update_oneshot(ac_key.borrow(), VALUE2.into())
        .await?;
    assert_eq!(
        node_a.get_part_unchunked(ac_key.borrow(), 0, None).await?,
        Bytes::from(VALUE2)
    );

    // Starting Node C on the same shared mount must not wipe Node A's active
    // temp upload or Node B's materialized `.exec` variant.
    let (_temp_entry, _temp_slot, node_a_temp_file) = node_a
        .make_temp_file(make_temp_key(&digest1.into()))
        .await?;
    #[cfg(target_family = "unix")]
    let node_b_exec = node_b.get_executable_source(&digest1).await?;

    let node_c = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path: temp_path.clone(),
        filesystem_type: FilesystemType::Lustre,
        shared_storage: true,
        ..Default::default()
    })
    .await?;
    assert!(
        Path::new(&node_a_temp_file).exists(),
        "Node C startup must not wipe Node A's in-flight temp file"
    );
    #[cfg(target_family = "unix")]
    assert!(
        Path::new(node_b_exec.path()).exists(),
        "Node C startup must not wipe Node B's executable variant"
    );
    assert_eq!(
        node_c.get_part_unchunked(digest1, 0, None).await?,
        Bytes::from(VALUE1)
    );

    // External GC (deleting digest2 directly from disk) self-heals on read.
    let bucket2 = format!("{:02x}", digest2.packed_hash()[0]);
    std::fs::remove_file(format!(
        "{content_path}/{DIGEST_FOLDER_SHARED_V2}/{bucket2}/{digest2}"
    ))?;
    let gc_err = node_a
        .get_part_unchunked(digest2, 0, None)
        .await
        .unwrap_err();
    assert_eq!(gc_err.code, Code::NotFound, "{gc_err:?}");
    assert_eq!(node_a.has(digest2).await?, None);

    // Explicit `remove` unlinks the shared file on disk.
    assert!(StoreDriver::remove(core::pin::Pin::new(node_b.as_ref()), digest1.into()).await?);
    assert!(!Path::new(&shared_path1).exists());
    assert_eq!(node_c.has(digest1).await?, None);

    Ok(())
}

#[nativelink_test]
async fn all_supported_filesystem_types_round_trip_and_pass_health() -> Result<(), Error> {
    let cases = [
        (
            FilesystemType::Local,
            ResolvedFilesystemType::Local,
            ResolvedSyncMode::Full,
            0u8,
            32 * 1024usize,
        ),
        (
            FilesystemType::Tmpfs,
            ResolvedFilesystemType::Tmpfs,
            ResolvedSyncMode::None,
            0,
            32 * 1024,
        ),
        (
            FilesystemType::Lustre,
            ResolvedFilesystemType::Lustre,
            ResolvedSyncMode::Data,
            1,
            1024 * 1024,
        ),
        (
            FilesystemType::Nfs,
            ResolvedFilesystemType::Nfs,
            ResolvedSyncMode::None,
            1,
            1024 * 1024,
        ),
        (
            FilesystemType::CephFs,
            ResolvedFilesystemType::CephFs,
            ResolvedSyncMode::Data,
            1,
            1024 * 1024,
        ),
        (
            FilesystemType::Gpfs,
            ResolvedFilesystemType::Gpfs,
            ResolvedSyncMode::Data,
            1,
            1024 * 1024,
        ),
        (
            FilesystemType::BeeGfs,
            ResolvedFilesystemType::BeeGfs,
            ResolvedSyncMode::Data,
            1,
            1024 * 1024,
        ),
        (
            FilesystemType::Weka,
            ResolvedFilesystemType::Weka,
            ResolvedSyncMode::Data,
            1,
            512 * 1024,
        ),
        (
            FilesystemType::Fuse,
            ResolvedFilesystemType::Fuse,
            ResolvedSyncMode::Data,
            1,
            512 * 1024,
        ),
        (
            FilesystemType::Smb,
            ResolvedFilesystemType::Smb,
            ResolvedSyncMode::Data,
            1,
            256 * 1024,
        ),
    ];

    futures::future::try_join_all(cases.into_iter().map(
        |(fs_type, expected_type, expected_sync, expected_shard, expected_buf)| async move {
            let label = expected_type.as_str();
            let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
                content_path: make_temp_path(&format!("fs_type_{label}_content")),
                temp_path: make_temp_path(&format!("fs_type_{label}_temp")),
                filesystem_type: fs_type,
                ..Default::default()
            })
            .await?;

            let profile = store.profile();
            assert_eq!(profile.effective_type, expected_type, "profile {label}");
            assert_eq!(profile.sync_mode, expected_sync, "sync_mode {label}");
            assert_eq!(
                profile.directory_sharding_depth, expected_shard,
                "sharding {label}"
            );
            assert_eq!(profile.read_buffer_size, expected_buf, "read_buf {label}");

            let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
            store.update_oneshot(digest, VALUE1.into()).await?;
            assert_eq!(
                store.get_part_unchunked(digest, 0, None).await?,
                Bytes::from(VALUE1)
            );
            assert!(
                matches!(
                    HealthStatusIndicator::check_health(store.as_ref(), "test".into()).await,
                    HealthStatus::Ok { .. }
                ),
                "health check failed for {label}"
            );
            Ok::<_, Error>(())
        },
    ))
    .await?;

    // Verify explicit `sync_mode: Full` overrides a parallel profile's default.
    let full_override = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: make_temp_path("fs_sync_override_content"),
        temp_path: make_temp_path("fs_sync_override_temp"),
        filesystem_type: FilesystemType::Lustre,
        sync_mode: FilesystemSyncMode::Full,
        ..Default::default()
    })
    .await?;
    assert_eq!(full_override.profile().sync_mode, ResolvedSyncMode::Full);
    Ok(())
}

#[nativelink_test]
async fn shared_storage_same_size_action_cache_digest_overwrite_takes_effect() -> Result<(), Error>
{
    let content_path = make_temp_path("shared_ac_same_size_content");
    let temp_path = make_temp_path("shared_ac_same_size_temp");
    let spec = FilesystemSpec {
        content_path,
        temp_path,
        filesystem_type: FilesystemType::Lustre,
        shared_storage: true,
        ..Default::default()
    };

    let node_a = FilesystemStore::<FileEntryImpl>::new(&spec).await?;
    let node_b = FilesystemStore::<FileEntryImpl>::new(&spec).await?;

    // Action Cache keys use `StoreKey::Digest(action_digest)` whose payload is
    // a mutable `ActionResult` that often keeps the exact same byte length when
    // overwritten with a new output digest.
    let ac_digest = DigestInfo::try_new(HASH1, 999)?;
    let v1 = Bytes::from(vec![0x11u8; 128]);
    let v2 = Bytes::from(vec![0x22u8; 128]);

    node_a.update_oneshot(ac_digest, v1.clone()).await?;
    assert_eq!(node_b.get_part_unchunked(ac_digest, 0, None).await?, v1);

    node_b.update_oneshot(ac_digest, v2.clone()).await?;
    assert_eq!(
        node_b.get_part_unchunked(ac_digest, 0, None).await?,
        v2,
        "writer node must observe same-size AC overwrite"
    );
    assert_eq!(
        node_a.get_part_unchunked(ac_digest, 0, None).await?,
        v2,
        "peer node must observe same-size AC overwrite"
    );
    Ok(())
}

#[cfg(unix)]
#[nativelink_test]
async fn executable_variant_missing_source_returns_not_found_and_self_heals() -> Result<(), Error> {
    let content_path = make_temp_path("exec_missing_src_content");
    let temp_path = make_temp_path("exec_missing_src_temp");
    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path,
        filesystem_type: FilesystemType::Lustre,
        shared_storage: true,
        ..Default::default()
    })
    .await?;

    let digest = DigestInfo::try_new(HASH1, VALUE1.len())?;
    store.update_oneshot(digest, VALUE1.into()).await?;

    // Externally unlink the shared blob while it is still indexed locally.
    let bucket = format!("{:02x}", digest.packed_hash()[0]);
    std::fs::remove_file(format!(
        "{content_path}/{DIGEST_FOLDER_SHARED_V2}/{bucket}/{digest}"
    ))?;

    let err = store
        .get_executable_source(&digest)
        .await
        .expect_err("externally GC'd source must fail executable variant creation");
    assert_eq!(
        err.code,
        Code::NotFound,
        "missing backing blob must report NotFound, not Internal: {err:?}"
    );
    assert!(
        store.get_evicting_map().get(&digest.into()).await.is_none(),
        "stale map entry must be self-healed on ENOENT"
    );
    Ok(())
}

#[cfg(unix)]
#[nativelink_test]
async fn shared_storage_orphaned_executable_variant_rediscovers_or_cleans_up() -> Result<(), Error>
{
    let content_path = make_temp_path("exec_shared_orphan_content");
    let temp_path = make_temp_path("exec_shared_orphan_temp");
    let store = FilesystemStore::<FileEntryImpl>::new(&FilesystemSpec {
        content_path: content_path.clone(),
        temp_path,
        filesystem_type: FilesystemType::Lustre,
        shared_storage: true,
        eviction_policy: Some(EvictionPolicy {
            max_count: 1,
            ..Default::default()
        }),
        ..Default::default()
    })
    .await?;

    let digest1 = DigestInfo::try_new(HASH1, VALUE1.len())?;
    let digest2 = DigestInfo::try_new(HASH2, VALUE2.len())?;
    store.update_oneshot(digest1, VALUE1.into()).await?;
    let variant_path = store
        .get_executable_source(&digest1)
        .await?
        .path()
        .to_owned();

    // Evict digest1 from local LRU (max_count: 1) while it remains on shared disk.
    store.update_oneshot(digest2, VALUE2.into()).await?;
    // Simulate a variant file still on disk when `get_executable_sources` runs.
    if let Some(parent) = Path::new(&variant_path).parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&variant_path, VALUE1.as_bytes())?;

    let res = store
        .get_executable_sources(&[digest1])
        .await
        .into_iter()
        .next()
        .unwrap()?;
    assert_eq!(res.path(), variant_path);
    assert!(
        store
            .get_evicting_map()
            .get(&digest1.into())
            .await
            .is_some(),
        "shared rediscovery must re-index digest1"
    );

    // Now delete digest1 from shared disk AND evict locally; an orphaned variant
    // must return NotFound and be cleaned up.
    let bucket1 = format!("{:02x}", digest1.packed_hash()[0]);
    std::fs::remove_file(format!(
        "{content_path}/{DIGEST_FOLDER_SHARED_V2}/{bucket1}/{digest1}"
    ))?;
    store.update_oneshot(digest2, VALUE2.into()).await?;
    std::fs::write(&variant_path, VALUE1.as_bytes())?;

    let err = store
        .get_executable_sources(&[digest1])
        .await
        .into_iter()
        .next()
        .unwrap()
        .expect_err("orphaned variant for GC'd shared blob must fail");
    assert_eq!(err.code, Code::NotFound, "{err:?}");
    assert!(
        !Path::new(&variant_path).exists(),
        "orphaned variant for GC'd shared blob must be deleted"
    );
    Ok(())
}
