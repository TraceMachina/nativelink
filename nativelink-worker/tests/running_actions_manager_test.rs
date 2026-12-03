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

#![recursion_limit = "256"]

use serial_test::serial;

#[serial]
mod tests {
    #[cfg(target_family = "unix")]
    use core::pin::Pin;
    use core::str::from_utf8;
    use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
    #[cfg(target_family = "unix")]
    use core::task::Poll;
    use core::time::Duration;
    use std::collections::HashMap;
    use std::env;
    use std::ffi::OsString;
    use std::io::{Cursor, Write};
    #[cfg(target_family = "unix")]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, LazyLock, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(target_family = "unix")]
    use async_trait::async_trait;
    use bytes::Bytes;
    use futures::prelude::*;
    use nativelink_config::cas_server::{
        DiskEnforcement, EnvironmentSource, MemoryEnforcement, ResourceEnforcementConfig,
        UploadActionResultConfig, UploadCacheResultsStrategy,
    };
    use nativelink_config::stores::{
        EvictionPolicy, FastSlowSpec, FilesystemSpec, MemorySpec, StoreDirection, StoreSpec,
    };
    #[cfg(target_family = "unix")]
    use nativelink_error::make_err;
    use nativelink_error::{Code, Error, ResultExt, make_input_err};
    use nativelink_macro::nativelink_test;
    #[cfg(target_family = "unix")]
    use nativelink_metric::{
        MetricFieldData, MetricKind, MetricPublishKnownKindData, MetricsComponent,
    };
    use nativelink_proto::build::bazel::remote::execution::v2::command::EnvironmentVariable;
    #[cfg_attr(target_family = "windows", allow(unused_imports))]
    use nativelink_proto::build::bazel::remote::execution::v2::{
        Action, ActionResult as ProtoActionResult, Command, Directory, DirectoryNode,
        ExecuteRequest, ExecuteResponse, FileNode, NodeProperties, Platform, SymlinkNode, Tree,
        digest_function::Value as ProtoDigestFunction, platform::Property,
    };
    use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
        ActionResourceUsage, HistoricalExecuteResponse, ResourceOutcome, StartExecute,
    };
    use nativelink_proto::google::rpc::Status;
    #[cfg(target_family = "unix")]
    use nativelink_store::ac_utils::compute_buf_digest;
    use nativelink_store::ac_utils::{
        get_and_decode_digest, get_and_decode_unverified, serialize_and_upload_message,
    };
    use nativelink_store::fast_slow_store::FastSlowStore;
    use nativelink_store::filesystem_store::{FileEntry, FilesystemStore};
    use nativelink_store::memory_store::MemoryStore;
    #[cfg(target_family = "unix")]
    use nativelink_util::action_messages::DirectoryInfo;
    #[cfg(target_family = "unix")]
    use nativelink_util::action_messages::STORE_UNREACHABLE_ERROR_TIP;
    #[cfg_attr(target_family = "windows", allow(unused_imports))]
    use nativelink_util::action_messages::SymlinkInfo;
    use nativelink_util::action_messages::{
        ActionResult, ExecutionMetadata, FileInfo, NameOrPath, OperationId,
    };
    #[cfg(target_family = "unix")]
    use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
    use nativelink_util::common::{DigestInfo, fs, make_temp_path};
    use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
    #[cfg(target_family = "unix")]
    use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
    #[cfg(target_family = "unix")]
    use nativelink_util::store_trait::{RemoveItemCallback, StoreDriver, UploadSizeInfo};
    use nativelink_util::store_trait::{Store, StoreKey, StoreLike};
    use nativelink_worker::directory_cache::{DirectoryCache, DirectoryCacheConfig};
    #[cfg(target_os = "linux")]
    use nativelink_worker::namespace_utils;
    #[cfg(target_family = "unix")]
    use nativelink_worker::running_actions_manager::MemoryLimit;
    #[cfg(target_family = "unix")]
    use nativelink_worker::running_actions_manager::download_to_directory_bounded;
    use nativelink_worker::running_actions_manager::{
        Callbacks, ExecutionConfiguration, KillReason, PersistentWorkersSettings,
        ResourceEnforcement, RunningAction, RunningActionImpl, RunningActionsManager,
        RunningActionsManagerArgs, RunningActionsManagerImpl, classify_outcome,
        download_to_directory, log_excerpt, parse_kb_field, with_input_fetch_stats, with_phases,
    };
    use pretty_assertions::assert_eq;
    use prost::Message;
    #[cfg(target_family = "unix")]
    use tokio::sync::watch;
    use tokio::sync::{Semaphore, oneshot};
    use tracing::info;

    const DEFAULT_MAX_UPLOAD_TIMEOUT: u64 = 600;
    const DEFAULT_MAX_DOWNLOAD_TIMEOUT: u64 = 600;
    const DEFAULT_MAX_CLEANUP_WAIT: u64 = 30;
    const DEFAULT_MAX_CLEANUP_BACKOFF: u64 = 500;

    #[cfg(target_os = "linux")]
    fn use_namespaces() -> nativelink_worker::running_actions_manager::UseNamespaces {
        // Keep the host's /tmp visible here: several tests stage wrappers and
        // payloads under the temp dir, which is /tmp outside of Bazel. The
        // private /tmp has its own dedicated test below.
        if namespace_utils::namespaces_supported(true, false) {
            nativelink_worker::running_actions_manager::UseNamespaces::YesAndMount {
                isolate_tmp: false,
            }
        } else if namespace_utils::namespaces_supported(false, false) {
            nativelink_worker::running_actions_manager::UseNamespaces::Yes
        } else {
            nativelink_worker::running_actions_manager::UseNamespaces::No
        }
    }

    async fn setup_stores() -> Result<
        (
            Arc<FilesystemStore>,
            Arc<MemoryStore>,
            Arc<FastSlowStore>,
            Arc<MemoryStore>,
        ),
        Error,
    > {
        setup_stores_with_eviction_policy(None).await
    }

    async fn setup_stores_with_eviction_policy(
        eviction_policy: Option<EvictionPolicy>,
    ) -> Result<
        (
            Arc<FilesystemStore>,
            Arc<MemoryStore>,
            Arc<FastSlowStore>,
            Arc<MemoryStore>,
        ),
        Error,
    > {
        setup_stores_at(make_temp_path("content_path"), eviction_policy).await
    }

    /// Same, with the fast store's content directory chosen by the test.
    async fn setup_stores_at(
        content_path: String,
        eviction_policy: Option<EvictionPolicy>,
    ) -> Result<
        (
            Arc<FilesystemStore>,
            Arc<MemoryStore>,
            Arc<FastSlowStore>,
            Arc<MemoryStore>,
        ),
        Error,
    > {
        let fast_config = FilesystemSpec {
            content_path,
            temp_path: make_temp_path("temp_path"),
            eviction_policy,
            ..Default::default()
        };
        let slow_config = MemorySpec::default();
        let fast_store = FilesystemStore::new(&fast_config).await?;
        let slow_store = MemoryStore::new(&slow_config);
        let ac_store = MemoryStore::new(&slow_config);
        let cas_store = FastSlowStore::new(
            &FastSlowSpec {
                fast: StoreSpec::Filesystem(fast_config),
                slow: StoreSpec::Memory(slow_config),
                fast_direction: StoreDirection::default(),
                slow_direction: StoreDirection::default(),
                bypass_dedup_threshold_bytes: 0,
                has_slow_write_wait_timeout_s: 0,
                leader_inactivity_timeout_s: 0,
            },
            Store::new(fast_store.clone()),
            Store::new(slow_store.clone()),
        );
        Ok((fast_store, slow_store, cas_store, ac_store))
    }

    async fn run_action(action: Arc<RunningActionImpl>) -> Result<ActionResult, Error> {
        action
            .clone()
            .prepare_action()
            .and_then(RunningAction::execute)
            .and_then(RunningAction::upload_results)
            .and_then(RunningAction::get_finished_result)
            .then(|result| async move {
                action.cleanup().await?;
                result
            })
            .await
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn readonly_inputs_reuse_subtrees_and_fall_back_for_outputs() -> Result<(), Error> {
        if !namespace_utils::namespaces_supported(true, true) {
            assert!(
                env::var_os("NATIVELINK_REQUIRE_MOUNT_TESTS").is_none(),
                "mount namespaces required by NATIVELINK_REQUIRE_MOUNT_TESTS"
            );
            eprintln!("SKIP: mount namespaces unavailable");
            return Ok(());
        }
        let (_fast, _slow, cas, _ac) = setup_stores().await?;
        let root = make_temp_path("readonly_actions");
        fs::create_dir_all(&root).await?;
        let cache = Arc::new(
            DirectoryCache::new(
                DirectoryCacheConfig {
                    cache_root: PathBuf::from(&root).join("cache"),
                    ..Default::default()
                },
                cas.clone(),
            )
            .await?,
        );
        let manager = Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
            root_action_directory: root.clone(),
            execution_configuration: ExecutionConfiguration::default(),
            cas_store: cas.clone(),
            ac_store: None,
            historical_store: Store::new(cas.clone()),
            upload_action_result_config: &UploadActionResultConfig {
                upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                ..Default::default()
            },
            max_action_timeout: Duration::from_secs(30),
            max_upload_timeout: Duration::from_secs(30),
            max_download_timeout: Duration::from_secs(30),
            max_cleanup_wait: Duration::from_secs(30),
            max_cleanup_backoff: Duration::from_millis(10),
            timeout_handled_externally: false,
            active_input_leases: true,
            readonly_input_mounts: vec!["sdk".into()],
            directory_cache: Some(cache.clone()),
            // The private /tmp is the default with a mount namespace; with
            // the test root under /tmp it also hides the cache sources.
            use_namespaces:
                nativelink_worker::running_actions_manager::UseNamespaces::YesAndMount {
                    isolate_tmp: true,
                },
        })?);
        let tool = Bytes::from_static(b"#!/bin/sh\nif [ $# -gt 0 ]; then printf sdk-content > \"$1\"; else printf sdk-content; fi");
        let tool_digest = compute_buf_digest(&tool, &mut DigestHasherFunc::Sha256.hasher());
        cas.as_ref().update_oneshot(tool_digest, tool).await?;
        let sdk_digest = serialize_and_upload_message(
            &Directory {
                files: vec![FileNode {
                    name: "tool".into(),
                    digest: Some(tool_digest.into()),
                    is_executable: true,
                    ..Default::default()
                }],
                symlinks: vec![
                    SymlinkNode {
                        name: "alias".into(),
                        target: "tool".into(),
                        ..Default::default()
                    },
                    SymlinkNode {
                        name: "escape".into(),
                        target: "/bin/sh".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let empty_digest = serialize_and_upload_message(
            &Directory::default(),
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        for i in 0..8 {
            let sdk_digest = if i == 7 {
                // Force a new SDK entry to fail construction while CAS remains usable.
                let directory = Directory {
                    files: vec![FileNode {
                        name: "tool".into(),
                        digest: Some(tool_digest.into()),
                        is_executable: true,
                        ..Default::default()
                    }],
                    symlinks: vec![SymlinkNode {
                        name: "alias".into(),
                        target: "./tool".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                fs::remove_dir_all(PathBuf::from(&root).join("cache")).await?;
                tokio::fs::write(PathBuf::from(&root).join("cache"), b"blocked").await?;
                serialize_and_upload_message(
                    &directory,
                    cas.as_pin(),
                    &mut DigestHasherFunc::Sha256.hasher(),
                )
                .await?
            } else {
                sdk_digest
            };
            // Change an unrelated input path, keeping the SDK digest stable.
            let input_digest = serialize_and_upload_message(
                &Directory {
                    directories: vec![
                        DirectoryNode {
                            name: format!("other{i}"),
                            digest: Some(empty_digest.into()),
                        },
                        DirectoryNode {
                            name: "sdk".into(),
                            digest: Some(sdk_digest.into()),
                        },
                    ],
                    ..Default::default()
                },
                cas.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let output_path = if i == 2 { "sdk/result" } else { "result" };
            let script = if i == 2 {
                "./sdk/alias > sdk/result"
            } else if i == 7 {
                "./sdk/alias > result"
            } else {
                "./sdk/alias > result && ! touch sdk/forbidden"
            };
            let command_digest = serialize_and_upload_message(
                &Command {
                    arguments: if (4..=6).contains(&i) {
                        // Execute the mounted tool directly, including from a nested cwd.
                        let program = match i {
                            5 => "../sdk/alias",
                            6 => "./sdk/escape",
                            _ => "./sdk/alias",
                        };
                        vec![program.into(), "result".into()]
                    } else {
                        vec!["/bin/sh".into(), "-c".into(), script.into()]
                    },
                    working_directory: if i == 5 {
                        format!("other{i}")
                    } else {
                        String::new()
                    },
                    environment_variables: vec![EnvironmentVariable {
                        name: "PATH".into(),
                        value: env::var("PATH").unwrap(),
                    }],
                    output_paths: vec![output_path.into()],
                    ..Default::default()
                },
                cas.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action_digest = serialize_and_upload_message(
                &Action {
                    command_digest: Some(command_digest.into()),
                    input_root_digest: Some(input_digest.into()),
                    ..Default::default()
                },
                cas.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = manager
                .create_and_add_action(
                    "test-worker".into(),
                    StartExecute {
                        execute_request: Some(ExecuteRequest {
                            action_digest: Some(action_digest.into()),
                            digest_function: ProtoDigestFunction::Sha256.into(),
                            ..Default::default()
                        }),
                        operation_id: OperationId::default().to_string(),
                        ..Default::default()
                    },
                )
                .await?
                .prepare_action()
                .await?;
            if i == 7 {
                assert!(
                    PathBuf::from(action.get_work_directory())
                        .join("sdk/tool")
                        .is_file()
                );
                assert_eq!(cache.stats().await.in_use_entries, 0);
            }
            if i < 2 {
                assert!(
                    fs::read_dir(format!("{}/sdk", action.get_work_directory()))
                        .await?
                        .as_mut()
                        .next_entry()
                        .await?
                        .is_none(),
                    "parent workspace must contain only a mount point"
                );
                assert_eq!(
                    cache.stats().await.entries,
                    1,
                    "changed roots must reuse the SDK entry"
                );
                assert_eq!(cache.stats().await.in_use_entries, 1);
            }
            if i == 3 {
                // An abandoned prepared action must keep its source pinned
                // until background cleanup removes the workspace, then release it.
                let work_directory = action.get_work_directory().clone();
                assert_eq!(cache.stats().await.in_use_entries, 1);
                drop(action);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while cache.stats().await.in_use_entries != 0 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await?;
                assert!(!PathBuf::from(&work_directory).exists());
                continue;
            }
            if i == 6 {
                let error =
                    action.clone().execute().await.expect_err(
                        "an executable symlink escaping the mounted tree must be rejected",
                    );
                assert_eq!(error.code, Code::InvalidArgument);
                action.cleanup().await?;
                continue;
            }
            let result = action
                .clone()
                .execute()
                .await?
                .upload_results()
                .await?
                .get_finished_result()
                .await?;
            assert_eq!(result.exit_code, 0);
            assert_eq!(result.output_files.len(), 1);
            let output = cas
                .as_ref()
                .get_part_unchunked(result.output_files[0].digest, 0, None)
                .await?;
            assert_eq!(output.as_ref(), b"sdk-content");
            action.cleanup().await?;
            assert_eq!(
                cache.stats().await.in_use_entries,
                0,
                "cleanup must release the tree pin"
            );
        }
        fs::remove_dir_all(root).await?;
        Ok(())
    }

    const NOW_TIME: u64 = 10000;

    fn make_system_time(add_time: u64) -> SystemTime {
        UNIX_EPOCH
            .checked_add(Duration::from_secs(NOW_TIME + add_time))
            .unwrap()
    }

    fn monotonic_clock(counter: &AtomicU64) -> SystemTime {
        let count = counter.fetch_add(1, Ordering::Relaxed);
        make_system_time(count)
    }

    fn increment_clock(time: &mut SystemTime) -> SystemTime {
        let previous_time = *time;
        *time = previous_time.checked_add(Duration::from_secs(1)).unwrap();
        previous_time
    }

    #[nativelink_test]
    async fn download_to_directory_file_download_test() -> Result<(), Box<dyn core::error::Error>> {
        const FILE1_NAME: &str = "file1.txt";
        const FILE1_CONTENT: &str = "HELLOFILE1";
        const FILE2_NAME: &str = "file2.exec";
        const FILE2_CONTENT: &str = "HELLOFILE2";
        const FILE2_MODE: u32 = 0o710;
        const FILE2_MTIME: u64 = 5;

        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;

        let root_directory_digest = {
            // Make and insert (into store) our digest info needed to create our directory & files.
            let file1_content_digest = DigestInfo::new([2u8; 32], FILE1_CONTENT.len() as u64);
            slow_store
                .as_ref()
                .update_oneshot(file1_content_digest, FILE1_CONTENT.into())
                .await?;
            let file2_content_digest = DigestInfo::new([3u8; 32], FILE2_CONTENT.len() as u64);
            slow_store
                .as_ref()
                .update_oneshot(file2_content_digest, FILE2_CONTENT.into())
                .await?;

            let root_directory = Directory {
                files: vec![
                    FileNode {
                        name: FILE1_NAME.to_string(),
                        digest: Some(file1_content_digest.into()),
                        is_executable: false,
                        node_properties: None,
                    },
                    FileNode {
                        name: FILE2_NAME.to_string(),
                        digest: Some(file2_content_digest.into()),
                        is_executable: true,
                        node_properties: Some(NodeProperties {
                            properties: vec![],
                            mtime: Some(
                                SystemTime::UNIX_EPOCH
                                    .checked_add(Duration::from_secs(FILE2_MTIME))
                                    .unwrap()
                                    .into(),
                            ),
                            unix_mode: Some(FILE2_MODE),
                        }),
                    },
                ],
                ..Default::default()
            };

            let root_directory_digest =
                DigestInfo::new([1u8; 32], root_directory.encoded_len() as u64);
            slow_store
                .as_ref()
                .update_oneshot(root_directory_digest, root_directory.encode_to_vec().into())
                .await?;
            root_directory_digest
        };

        let download_dir = {
            // Tell it to download the digest info to a directory.
            let download_dir = make_temp_path("download_dir");
            fs::create_dir_all(&download_dir)
                .await
                .err_tip(|| format!("Could not make download_dir : {download_dir}"))?;
            download_to_directory(
                cas_store.as_ref(),
                fast_store.as_pin(),
                &root_directory_digest,
                &download_dir,
            )
            .await?;
            download_dir
        };
        {
            // Now ensure that our download_dir has the files.
            let file1_content = fs::read(format!("{download_dir}/{FILE1_NAME}")).await?;
            assert_eq!(from_utf8(&file1_content)?, FILE1_CONTENT);

            let file2_path = format!("{download_dir}/{FILE2_NAME}");
            let file2_content = fs::read(&file2_path).await?;
            assert_eq!(from_utf8(&file2_content)?, FILE2_CONTENT);

            let file2_metadata = fs::metadata(&file2_path).await?;
            // Note: We sent 0o710, but because is_executable was set it turns into 0o711.
            #[cfg(target_family = "unix")]
            assert_eq!(file2_metadata.mode() & 0o777, FILE2_MODE | 0o111);
            assert_eq!(
                file2_metadata
                    .modified()?
                    .duration_since(SystemTime::UNIX_EPOCH)?
                    .as_secs(),
                FILE2_MTIME
            );
        }
        Ok(())
    }

    // The first fetch of a tree pulls every file from the CAS; a second one
    // finds them all in the worker's local store. Executable files count too.
    #[nativelink_test]
    async fn download_to_directory_counts_fetched_and_cached_input_bytes()
    -> Result<(), Box<dyn core::error::Error>> {
        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let plain = DigestInfo::new([12u8; 32], 10);
        let exec = DigestInfo::new([13u8; 32], 7);
        slow_store
            .as_ref()
            .update_oneshot(plain, "0123456789".into())
            .await?;
        slow_store
            .as_ref()
            .update_oneshot(exec, "#!/bin/".into())
            .await?;
        let directory = Directory {
            files: vec![
                FileNode {
                    name: "plain.txt".to_string(),
                    digest: Some(plain.into()),
                    is_executable: false,
                    node_properties: None,
                },
                FileNode {
                    name: "tool.sh".to_string(),
                    digest: Some(exec.into()),
                    is_executable: true,
                    node_properties: None,
                },
            ],
            ..Default::default()
        };
        let root = DigestInfo::new([11u8; 32], directory.encoded_len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(root, directory.encode_to_vec().into())
            .await?;

        for (round, expected_cached) in [(0, 0u64), (1, 17)] {
            let dir = make_temp_path(&format!("stats_dir_{round}"));
            fs::create_dir_all(&dir).await?;
            let (result, stats) = with_input_fetch_stats(download_to_directory(
                cas_store.as_ref(),
                fast_store.as_pin(),
                &root,
                &dir,
            ))
            .await;
            result?;
            assert_eq!(stats.bytes(), (17, expected_cached), "round {round}");
        }
        Ok(())
    }

    #[nativelink_test]
    async fn with_phases_reads_the_result_metadata() -> Result<(), Box<dyn core::error::Error>> {
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + secs);
        let result = ActionResult {
            output_files: vec![FileInfo {
                name_or_path: NameOrPath::Path("out".to_string()),
                digest: DigestInfo::new([1u8; 32], 300),
                is_executable: false,
            }],
            stdout_digest: DigestInfo::new([2u8; 32], 20),
            stderr_digest: DigestInfo::new([3u8; 32], 5),
            execution_metadata: ExecutionMetadata {
                input_fetch_start_timestamp: at(0),
                input_fetch_completed_timestamp: at(2),
                output_upload_start_timestamp: at(10),
                output_upload_completed_timestamp: at(13),
                ..ActionResult::default().execution_metadata
            },
            ..ActionResult::default()
        };
        let mut usage = ActionResourceUsage::default();
        with_phases(&mut usage, &result);
        assert_eq!(usage.input_fetch_ms, 2_000);
        assert_eq!(usage.output_upload_ms, 3_000);
        assert_eq!(usage.output_bytes, 325);

        // A phase that never started reads as zero, not as decades.
        let mut unset = ActionResourceUsage::default();
        with_phases(&mut unset, &ActionResult::default());
        assert_eq!((unset.input_fetch_ms, unset.output_upload_ms), (0, 0));
        Ok(())
    }

    #[nativelink_test]
    async fn active_action_input_lease_survives_fast_store_pressure()
    -> Result<(), Box<dyn core::error::Error>> {
        const FILE_CONTENT: &[u8] = b"leased input";
        const PRESSURE_CONTENT: &[u8] = b"pressure";

        let (fast_store, slow_store, cas_store, _ac_store) =
            setup_stores_with_eviction_policy(Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }))
            .await?;

        let file_digest = DigestInfo::new([7u8; 32], FILE_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(file_digest, FILE_CONTENT.into())
            .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory {
                files: vec![FileNode {
                    name: "input.txt".to_string(),
                    digest: Some(file_digest.into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            slow_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let command_digest = serialize_and_upload_message(
            &Command::default(),
            slow_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action_digest = serialize_and_upload_message(
            &Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            },
            slow_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let operation_id = OperationId::default().to_string();

        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let directory_cache = Arc::new(
            DirectoryCache::new(
                DirectoryCacheConfig {
                    cache_root: make_temp_path("directory_cache").into(),
                    ..Default::default()
                },
                cas_store.clone(),
            )
            .await?,
        );
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::from_mins(10),
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: true,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: Some(directory_cache),
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: operation_id.clone(),
                    ..Default::default()
                },
            )
            .await?
            .prepare_action()
            .await?;

        let pressure_digest = DigestInfo::new([8u8; 32], PRESSURE_CONTENT.len() as u64);
        fast_store
            .as_ref()
            .update_oneshot(pressure_digest, PRESSURE_CONTENT.into())
            .await?;
        assert!(
            fast_store
                .as_ref()
                .has(StoreKey::Digest(file_digest))
                .await?
                .is_some(),
            "an active action input must survive fast-tier pressure",
        );

        let duplicate_result = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id,
                    ..Default::default()
                },
            )
            .await;
        let duplicate_error =
            duplicate_result.expect_err("a duplicate operation id must be rejected");
        assert_eq!(duplicate_error.code, Code::AlreadyExists);
        assert!(
            fs::metadata(action.get_work_directory()).await.is_ok(),
            "a duplicate operation must not remove the active action directory",
        );

        let action = action.cleanup().await?;
        let second_pressure_digest = DigestInfo::new([9u8; 32], PRESSURE_CONTENT.len() as u64);
        fast_store
            .as_ref()
            .update_oneshot(second_pressure_digest, PRESSURE_CONTENT.into())
            .await?;
        assert_eq!(
            fast_store
                .as_ref()
                .has(StoreKey::Digest(file_digest))
                .await?,
            None,
            "released action inputs must become ordinary eviction candidates",
        );

        drop(action);
        Ok(())
    }

    #[nativelink_test]
    async fn action_inputs_stay_evictable_when_leases_disabled()
    -> Result<(), Box<dyn core::error::Error>> {
        const FILE_CONTENT: &[u8] = b"unleased input";
        const PRESSURE_CONTENT: &[u8] = b"pressure";
        // High enough that action preparation never triggers eviction; the
        // pressure loop below inserts this many fresh digests so every entry
        // that predates it is evicted.
        const MAX_COUNT: u64 = 10;

        let (fast_store, slow_store, cas_store, _ac_store) =
            setup_stores_with_eviction_policy(Some(EvictionPolicy {
                max_count: MAX_COUNT,
                ..Default::default()
            }))
            .await?;

        let file_digest = DigestInfo::new([7u8; 32], FILE_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(file_digest, FILE_CONTENT.into())
            .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory {
                files: vec![FileNode {
                    name: "input.txt".to_string(),
                    digest: Some(file_digest.into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            slow_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let command_digest = serialize_and_upload_message(
            &Command::default(),
            slow_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action_digest = serialize_and_upload_message(
            &Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            },
            slow_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let directory_cache = Arc::new(
            DirectoryCache::new(
                DirectoryCacheConfig {
                    cache_root: make_temp_path("directory_cache").into(),
                    ..Default::default()
                },
                cas_store.clone(),
            )
            .await?,
        );
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::from_mins(10),
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: Some(directory_cache),
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    ..Default::default()
                },
            )
            .await?
            .prepare_action()
            .await?;

        for pressure_index in 0..MAX_COUNT {
            let pressure_digest = DigestInfo::new(
                [0x80 + u8::try_from(pressure_index)?; 32],
                PRESSURE_CONTENT.len() as u64,
            );
            fast_store
                .as_ref()
                .update_oneshot(pressure_digest, PRESSURE_CONTENT.into())
                .await?;
        }
        assert_eq!(
            fast_store
                .as_ref()
                .has(StoreKey::Digest(file_digest))
                .await?,
            None,
            "with active input leases disabled, the fast tier must honor its eviction limits even while an action is running",
        );

        let action = action.cleanup().await?;
        drop(action);
        Ok(())
    }

    #[nativelink_test]
    async fn download_to_directory_folder_download_test() -> Result<(), Box<dyn core::error::Error>>
    {
        const DIRECTORY1_NAME: &str = "folder1";
        const FILE1_NAME: &str = "file1.txt";
        const FILE1_CONTENT: &str = "HELLOFILE1";
        const DIRECTORY2_NAME: &str = "folder2";

        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;

        let root_directory_digest = {
            // Make and insert (into store) our digest info needed to create our directory & files.
            let directory1_digest = {
                let file1_content_digest = DigestInfo::new([2u8; 32], FILE1_CONTENT.len() as u64);
                slow_store
                    .as_ref()
                    .update_oneshot(file1_content_digest, FILE1_CONTENT.into())
                    .await?;
                let directory1 = Directory {
                    files: vec![FileNode {
                        name: FILE1_NAME.to_string(),
                        digest: Some(file1_content_digest.into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                let directory1_digest = DigestInfo::new([1u8; 32], directory1.encoded_len() as u64);
                slow_store
                    .as_ref()
                    .update_oneshot(directory1_digest, directory1.encode_to_vec().into())
                    .await?;
                directory1_digest
            };
            let directory2_digest = DigestInfo::new([3u8; 32], 0);
            {
                // Now upload an empty directory.
                slow_store
                    .as_ref()
                    .update_oneshot(
                        directory2_digest,
                        Directory::default().encode_to_vec().into(),
                    )
                    .await?;
            }
            {
                let root_directory = Directory {
                    directories: vec![
                        DirectoryNode {
                            name: DIRECTORY1_NAME.to_string(),
                            digest: Some(directory1_digest.into()),
                        },
                        DirectoryNode {
                            name: DIRECTORY2_NAME.to_string(),
                            digest: Some(directory2_digest.into()),
                        },
                    ],
                    ..Default::default()
                };
                let root_directory_digest =
                    DigestInfo::new([5u8; 32], root_directory.encoded_len() as u64);
                slow_store
                    .as_ref()
                    .update_oneshot(root_directory_digest, root_directory.encode_to_vec().into())
                    .await?;
                root_directory_digest
            }
        };

        let download_dir = {
            // Tell it to download the digest info to a directory.
            let download_dir = make_temp_path("download_dir");
            fs::create_dir_all(&download_dir)
                .await
                .err_tip(|| format!("Could not make download_dir : {download_dir}"))?;
            download_to_directory(
                cas_store.as_ref(),
                fast_store.as_pin(),
                &root_directory_digest,
                &download_dir,
            )
            .await?;
            download_dir
        };
        {
            // Now ensure that our download_dir has the files.
            let file1_content = fs::read(format!("{download_dir}/{DIRECTORY1_NAME}/{FILE1_NAME}"))
                .await
                .err_tip(|| "On file_1 read")?;
            assert_eq!(from_utf8(&file1_content)?, FILE1_CONTENT);

            let folder2_path = format!("{download_dir}/{DIRECTORY2_NAME}");
            let folder2_metadata = fs::metadata(&folder2_path)
                .await
                .err_tip(|| "On folder2_metadata metadata")?;
            assert_eq!(folder2_metadata.is_dir(), true);
        }
        Ok(())
    }

    /// Uploads a one-level input tree and stages it into a fresh directory.
    async fn stage_tree(
        slow_store: &Arc<MemoryStore>,
        cas_store: &Arc<FastSlowStore>,
        fast_store: &Arc<FilesystemStore>,
        files: Vec<FileNode>,
    ) -> Result<String, Error> {
        let root_digest = serialize_and_upload_message(
            &Directory {
                files,
                ..Default::default()
            },
            slow_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let download_dir = make_temp_path("download_dir");
        fs::create_dir_all(&download_dir).await?;
        download_to_directory(
            cas_store.as_ref(),
            fast_store.as_pin(),
            &root_digest,
            &download_dir,
        )
        .await?;
        Ok(download_dir)
    }

    /// Every source of a tree is resolved before the batch links any of them,
    /// and a fast store at its ceiling evicts between the two: here the
    /// executable's fetch evicts the plain blob, whose resolved path is then
    /// gone when the batch reaches it. The link is made again from a fresh
    /// fetch instead of failing the action.
    #[nativelink_test]
    async fn download_to_directory_relinks_plain_input_evicted_during_staging()
    -> Result<(), Box<dyn core::error::Error>> {
        const PLAIN_CONTENT: &str = "plain input";
        const EXEC_CONTENT: &str = "#!/bin/sh\nexit 0\n";

        let (fast_store, slow_store, cas_store, _ac_store) =
            setup_stores_with_eviction_policy(Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }))
            .await?;
        let plain_digest = DigestInfo::new([31u8; 32], PLAIN_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(plain_digest, PLAIN_CONTENT.into())
            .await?;
        let exec_digest = DigestInfo::new([32u8; 32], EXEC_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(exec_digest, EXEC_CONTENT.into())
            .await?;

        let download_dir = stage_tree(
            &slow_store,
            &cas_store,
            &fast_store,
            vec![
                FileNode {
                    name: "plain.txt".to_string(),
                    digest: Some(plain_digest.into()),
                    ..Default::default()
                },
                FileNode {
                    name: "tool".to_string(),
                    digest: Some(exec_digest.into()),
                    is_executable: true,
                    ..Default::default()
                },
            ],
        )
        .await?;

        let plain = fs::read(format!("{download_dir}/plain.txt")).await?;
        assert_eq!(from_utf8(&plain)?, PLAIN_CONTENT);
        let tool_path = format!("{download_dir}/tool");
        let tool = fs::read(&tool_path).await?;
        assert_eq!(from_utf8(&tool)?, EXEC_CONTENT);
        #[cfg(target_family = "unix")]
        assert_ne!(
            fs::metadata(&tool_path).await?.mode() & 0o111,
            0,
            "the executable must keep its bit after staging"
        );
        Ok(())
    }

    /// An executable is resolved to its variant before the batch, and a file
    /// that needs a private copy is fetched after it: in a store that holds one
    /// blob that fetch evicts the executable, whose variant the eviction
    /// deletes before the batch can link it. The variant is built again from a
    /// fresh fetch and linked.
    #[nativelink_test]
    async fn download_to_directory_relinks_executable_input_evicted_during_staging()
    -> Result<(), Box<dyn core::error::Error>> {
        const EXEC_CONTENT: &str = "#!/bin/sh\necho tool\n";
        const STAMPED_CONTENT: &str = "stamped";
        const STAMPED_MODE: u32 = 0o640;

        let (fast_store, slow_store, cas_store, _ac_store) =
            setup_stores_with_eviction_policy(Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }))
            .await?;
        let exec_digest = DigestInfo::new([33u8; 32], EXEC_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(exec_digest, EXEC_CONTENT.into())
            .await?;
        let stamped_digest = DigestInfo::new([34u8; 32], STAMPED_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(stamped_digest, STAMPED_CONTENT.into())
            .await?;

        let download_dir = stage_tree(
            &slow_store,
            &cas_store,
            &fast_store,
            vec![
                FileNode {
                    name: "tool".to_string(),
                    digest: Some(exec_digest.into()),
                    is_executable: true,
                    ..Default::default()
                },
                FileNode {
                    name: "stamped.txt".to_string(),
                    digest: Some(stamped_digest.into()),
                    node_properties: Some(NodeProperties {
                        unix_mode: Some(STAMPED_MODE),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
        )
        .await?;

        let tool_path = format!("{download_dir}/tool");
        let tool = fs::read(&tool_path).await?;
        assert_eq!(from_utf8(&tool)?, EXEC_CONTENT);
        #[cfg(target_family = "unix")]
        assert_ne!(
            fs::metadata(&tool_path).await?.mode() & 0o111,
            0,
            "the executable must keep its bit after staging"
        );
        let stamped_path = format!("{download_dir}/stamped.txt");
        let stamped = fs::read(&stamped_path).await?;
        assert_eq!(from_utf8(&stamped)?, STAMPED_CONTENT);
        #[cfg(target_family = "unix")]
        assert_eq!(
            fs::metadata(&stamped_path).await?.mode() & 0o777,
            STAMPED_MODE
        );
        Ok(())
    }

    /// An executable variant whose blob is gone from the index is a miss, so
    /// staging fetches the blob again: the file is linked, and the blob is
    /// indexed so its next eviction takes the variant with it.
    #[nativelink_test]
    async fn download_to_directory_reindexes_an_orphaned_executable_variant()
    -> Result<(), Box<dyn core::error::Error>> {
        const EXEC_CONTENT: &str = "#!/bin/sh\necho orphan\n";

        let content_path = make_temp_path("content_path");
        let (fast_store, slow_store, cas_store, _ac_store) =
            setup_stores_at(content_path.clone(), None).await?;
        let exec_digest = DigestInfo::new([35u8; 32], EXEC_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(exec_digest, EXEC_CONTENT.into())
            .await?;
        // Its variant on disk with nothing in the fast store's index.
        let variant_dir = format!("{content_path}.exec/d2");
        fs::create_dir_all(&variant_dir).await?;
        let variant_path = format!("{variant_dir}/{exec_digest}");
        std::fs::write(&variant_path, EXEC_CONTENT)?;
        #[cfg(target_family = "unix")]
        std::fs::set_permissions(&variant_path, std::fs::Permissions::from_mode(0o555))?;
        assert!(fast_store.has(exec_digest).await?.is_none());

        let download_dir = stage_tree(
            &slow_store,
            &cas_store,
            &fast_store,
            vec![FileNode {
                name: "tool".to_string(),
                digest: Some(exec_digest.into()),
                is_executable: true,
                ..Default::default()
            }],
        )
        .await?;

        let tool_path = format!("{download_dir}/tool");
        assert_eq!(from_utf8(&fs::read(&tool_path).await?)?, EXEC_CONTENT);
        #[cfg(target_family = "unix")]
        assert_ne!(fs::metadata(&tool_path).await?.mode() & 0o111, 0);
        assert!(
            fast_store.has(exec_digest).await?.is_some(),
            "the blob behind an orphaned variant must be indexed again"
        );
        Ok(())
    }

    /// Cached inputs cut on disk after they were indexed keep their indexed
    /// length. The next action gets whole copies of each: a plain file, an
    /// executable whose blob and executable copy were both cut, and a file
    /// that needs a private copy.
    #[nativelink_test]
    async fn download_to_directory_fetches_again_an_input_cut_after_it_was_indexed()
    -> Result<(), Box<dyn core::error::Error>> {
        const PLAIN_CONTENT: &str = "plain input, whole";
        const EXEC_CONTENT: &str = "#!/bin/sh\necho whole tool\n";
        const STAMPED_CONTENT: &str = "stamped input, whole";

        let content_path = make_temp_path("content_path");
        let (fast_store, slow_store, cas_store, _ac_store) =
            setup_stores_at(content_path.clone(), None).await?;
        let plain_digest = DigestInfo::new([36u8; 32], PLAIN_CONTENT.len() as u64);
        let exec_digest = DigestInfo::new([37u8; 32], EXEC_CONTENT.len() as u64);
        let stamped_digest = DigestInfo::new([38u8; 32], STAMPED_CONTENT.len() as u64);
        for (digest, content) in [
            (plain_digest, PLAIN_CONTENT),
            (exec_digest, EXEC_CONTENT),
            (stamped_digest, STAMPED_CONTENT),
        ] {
            slow_store
                .as_ref()
                .update_oneshot(digest, content.into())
                .await?;
        }
        let files = vec![
            FileNode {
                name: "plain.txt".to_string(),
                digest: Some(plain_digest.into()),
                ..Default::default()
            },
            FileNode {
                name: "tool".to_string(),
                digest: Some(exec_digest.into()),
                is_executable: true,
                ..Default::default()
            },
            FileNode {
                name: "stamped.txt".to_string(),
                digest: Some(stamped_digest.into()),
                node_properties: Some(NodeProperties {
                    unix_mode: Some(0o640),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ];
        stage_tree(&slow_store, &cas_store, &fast_store, files.clone()).await?;

        for digest in [plain_digest, exec_digest, stamped_digest] {
            let path = fast_store
                .get_file_entry_for_digest(&digest)
                .await?
                .get_file_path_locked(|path| async move { Ok(path) })
                .await?;
            cut_file(&path, 4)?;
        }
        #[cfg(target_family = "unix")]
        cut_file(format!("{content_path}.exec/d2/{exec_digest}"), 4)?;

        let download_dir = stage_tree(&slow_store, &cas_store, &fast_store, files).await?;
        for (name, content) in [
            ("plain.txt", PLAIN_CONTENT),
            ("tool", EXEC_CONTENT),
            ("stamped.txt", STAMPED_CONTENT),
        ] {
            let staged = fs::read(format!("{download_dir}/{name}")).await?;
            assert_eq!(from_utf8(&staged)?, content, "{name}");
        }
        // The executable drops its copy, then its blob when the copy is made
        // again from it.
        #[cfg(target_family = "unix")]
        assert_eq!(fast_store.short_copies_dropped(), 4);
        Ok(())
    }

    /// Cuts a store's read-only file to `len` bytes in place, as a full disk
    /// or a crash can.
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "the test cuts the file"
    )]
    fn cut_file(path: impl AsRef<Path>, len: u64) -> Result<(), Error> {
        let path = path.as_ref();
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(path, perms)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(len)?;
        Ok(())
    }

    #[nativelink_test]
    async fn download_to_directory_zero_digest_empty_file_test()
    -> Result<(), Box<dyn core::error::Error>> {
        // Regression test: zero-digest files used to fall through a
        // synthetic FileEntry path that pointed at a non-existent content
        // path on disk. The worker's prefetched-hardlink path silently
        // failed to materialise the empty file. Verify that an empty file
        // declared as part of an input directory now lands on disk at the
        // expected location with zero bytes — exercising the
        // FilesystemStore + running_actions_manager output-materialisation
        // path. Complements PR #2338's DirectoryCache zero-byte test
        // which covers a different code path (the input directory cache
        // short-circuit).
        const EMPTY_FILE_NAME: &str = "empty.txt";
        const SECOND_EMPTY_FILE_NAME: &str = "also_empty.log";
        const NESTED_EMPTY_FILE_NAME: &str = "nested_empty";
        const NESTED_DIR_NAME: &str = "subdir";
        const NON_EMPTY_FILE_NAME: &str = "non_empty.txt";
        const NON_EMPTY_CONTENT: &str = "non-empty";

        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;

        // SHA-256 of empty content.
        let zero_digest = DigestInfo::try_new(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            0,
        )?;
        let non_empty_digest = DigestInfo::new([7u8; 32], NON_EMPTY_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(non_empty_digest, NON_EMPTY_CONTENT.into())
            .await?;

        // A nested subdirectory containing yet another zero-digest file —
        // confirms the recursive download path also takes the empty-file
        // branch (i.e. NotFound from get_file_entry_for_digest is handled
        // by every caller, not just the root). The cas_store is a
        // FastSlowStore, so the subdir Directory proto must live in slow.
        let nested_dir = Directory {
            files: vec![FileNode {
                name: NESTED_EMPTY_FILE_NAME.to_string(),
                digest: Some(zero_digest.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let nested_dir_digest = DigestInfo::new([9u8; 32], nested_dir.encoded_len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(nested_dir_digest, nested_dir.encode_to_vec().into())
            .await?;

        let root_directory = Directory {
            files: vec![
                FileNode {
                    name: EMPTY_FILE_NAME.to_string(),
                    digest: Some(zero_digest.into()),
                    ..Default::default()
                },
                // Second zero-digest at the same level — proves the path
                // is not single-use / not dependent on any one filename.
                FileNode {
                    name: SECOND_EMPTY_FILE_NAME.to_string(),
                    digest: Some(zero_digest.into()),
                    ..Default::default()
                },
                FileNode {
                    name: NON_EMPTY_FILE_NAME.to_string(),
                    digest: Some(non_empty_digest.into()),
                    ..Default::default()
                },
            ],
            directories: vec![DirectoryNode {
                name: NESTED_DIR_NAME.to_string(),
                digest: Some(nested_dir_digest.into()),
            }],
            ..Default::default()
        };
        let root_directory_digest = DigestInfo::new([8u8; 32], root_directory.encoded_len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(root_directory_digest, root_directory.encode_to_vec().into())
            .await?;

        let download_dir = make_temp_path("download_dir");
        fs::create_dir_all(&download_dir).await?;
        // The whole download succeeding is itself the strongest assertion
        // that NotFound from get_file_entry_for_digest is HANDLED by the
        // download_to_directory caller — if NotFound propagated it would
        // surface as an Err here.
        download_to_directory(
            cas_store.as_ref(),
            fast_store.as_pin(),
            &root_directory_digest,
            &download_dir,
        )
        .await?;

        // All three zero-digest files must exist on disk as regular files
        // with exactly zero bytes — strict assertions so a silent
        // regression (missing file, wrong type, non-zero length) is
        // impossible.
        for relative in [
            EMPTY_FILE_NAME.to_string(),
            SECOND_EMPTY_FILE_NAME.to_string(),
            format!("{NESTED_DIR_NAME}/{NESTED_EMPTY_FILE_NAME}"),
        ] {
            let path = format!("{download_dir}/{relative}");
            let meta = fs::metadata(&path)
                .await
                .err_tip(|| format!("Expected zero-digest file to be materialised at {path}"))?;
            assert!(meta.is_file(), "{path} must be a regular file");
            assert!(!meta.is_symlink(), "{path} must not be a symlink");
            assert_eq!(meta.len(), 0, "{path} must be exactly zero bytes");
            // Read back to confirm it is actually readable (not a phantom
            // dirent) and truly empty.
            let bytes = fs::read(&path).await?;
            assert_eq!(bytes, Vec::<u8>::new(), "{path} must read back as empty");
        }

        // Sanity-check the non-zero-digest path still works.
        let non_empty_path = format!("{download_dir}/{NON_EMPTY_FILE_NAME}");
        let non_empty_bytes = fs::read(&non_empty_path).await?;
        assert_eq!(from_utf8(&non_empty_bytes)?, NON_EMPTY_CONTENT);
        Ok(())
    }

    // Windows does not support symlinks.
    #[cfg(not(target_family = "windows"))]
    #[nativelink_test]
    async fn download_to_directory_symlink_download_test() -> Result<(), Box<dyn core::error::Error>>
    {
        const FILE_NAME: &str = "file.txt";
        const FILE_CONTENT: &str = "HELLOFILE";
        const SYMLINK_NAME: &str = "symlink_file.txt";
        const SYMLINK_TARGET: &str = "file.txt";

        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;

        let root_directory_digest = {
            // Make and insert (into store) our digest info needed to create our directory & files.
            let file_content_digest = DigestInfo::new([1u8; 32], FILE_CONTENT.len() as u64);
            slow_store
                .as_ref()
                .update_oneshot(file_content_digest, FILE_CONTENT.into())
                .await?;

            let root_directory = Directory {
                files: vec![FileNode {
                    name: FILE_NAME.to_string(),
                    digest: Some(file_content_digest.into()),
                    is_executable: false,
                    node_properties: None,
                }],
                symlinks: vec![SymlinkNode {
                    name: SYMLINK_NAME.to_string(),
                    target: SYMLINK_TARGET.to_string(),
                    node_properties: None,
                }],
                ..Default::default()
            };

            let root_directory_digest =
                DigestInfo::new([2u8; 32], root_directory.encoded_len() as u64);
            slow_store
                .as_ref()
                .update_oneshot(root_directory_digest, root_directory.encode_to_vec().into())
                .await?;
            root_directory_digest
        };

        let download_dir = {
            // Tell it to download the digest info to a directory.
            let download_dir = make_temp_path("download_dir");
            fs::create_dir_all(&download_dir)
                .await
                .err_tip(|| format!("Could not make download_dir : {download_dir}"))?;
            download_to_directory(
                cas_store.as_ref(),
                fast_store.as_pin(),
                &root_directory_digest,
                &download_dir,
            )
            .await?;
            download_dir
        };
        {
            // Now ensure that our download_dir has the files.
            let symlink_path = format!("{download_dir}/{SYMLINK_NAME}");
            let symlink_content = fs::read(&symlink_path)
                .await
                .err_tip(|| "On symlink read")?;
            assert_eq!(from_utf8(&symlink_content)?, FILE_CONTENT);

            let symlink_metadata = fs::symlink_metadata(&symlink_path)
                .await
                .err_tip(|| "On symlink symlink_metadata")?;
            assert_eq!(symlink_metadata.is_symlink(), true);
        }
        Ok(())
    }

    /// Staging runs as separate passes over the whole tree — collect, create
    /// directories, materialize the individual nodes, then link the rest — so
    /// every node kind has to survive being handled out of order with respect
    /// to the walk that found it.
    ///
    /// A tree with one node kind per directory would pass even if the passes
    /// ran in the wrong order, so this nests them several levels deep and mixes
    /// the kinds: a plain file, an executable (which resolves through the 0o555
    /// variant rather than the shared blob), a zero-digest file, a file with
    /// metadata to stamp (which needs a private inode), and a symlink. The
    /// deepest leaves are what catch a missing directory, since nothing else
    /// creates their parents.
    #[nativelink_test]
    async fn download_to_directory_deep_mixed_tree_test() -> Result<(), Box<dyn core::error::Error>>
    {
        const PLAIN_CONTENT: &str = "plain";
        const EXEC_CONTENT: &str = "exec";
        const STAMPED_CONTENT: &str = "stamped";
        const STAMPED_MODE: u32 = 0o640;
        const STAMPED_MTIME: u64 = 42;

        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;

        let plain_digest = DigestInfo::new([21u8; 32], PLAIN_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(plain_digest, PLAIN_CONTENT.into())
            .await?;
        let exec_digest = DigestInfo::new([22u8; 32], EXEC_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(exec_digest, EXEC_CONTENT.into())
            .await?;
        let stamped_digest = DigestInfo::new([23u8; 32], STAMPED_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(stamped_digest, STAMPED_CONTENT.into())
            .await?;
        // SHA-256 of empty content.
        let zero_digest = DigestInfo::try_new(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            0,
        )?;

        // The deepest level, holding every node kind that is not a plain
        // hardlink, three directories below the root.
        let leaf = Directory {
            files: vec![
                FileNode {
                    name: "exec.sh".to_string(),
                    digest: Some(exec_digest.into()),
                    is_executable: true,
                    node_properties: None,
                },
                FileNode {
                    name: "zero.txt".to_string(),
                    digest: Some(zero_digest.into()),
                    ..Default::default()
                },
                FileNode {
                    name: "stamped.txt".to_string(),
                    digest: Some(stamped_digest.into()),
                    is_executable: false,
                    node_properties: Some(NodeProperties {
                        properties: vec![],
                        mtime: Some(
                            SystemTime::UNIX_EPOCH
                                .checked_add(Duration::from_secs(STAMPED_MTIME))
                                .unwrap()
                                .into(),
                        ),
                        unix_mode: Some(STAMPED_MODE),
                    }),
                },
            ],
            symlinks: vec![SymlinkNode {
                name: "link".to_string(),
                target: "exec.sh".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let leaf_digest = DigestInfo::new([24u8; 32], leaf.encoded_len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(leaf_digest, leaf.encode_to_vec().into())
            .await?;

        let middle = Directory {
            directories: vec![DirectoryNode {
                name: "leaf".to_string(),
                digest: Some(leaf_digest.into()),
            }],
            files: vec![FileNode {
                name: "middle.txt".to_string(),
                digest: Some(plain_digest.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let middle_digest = DigestInfo::new([25u8; 32], middle.encoded_len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(middle_digest, middle.encode_to_vec().into())
            .await?;

        // A sibling of `middle`, so the batch creates directories that are not
        // on a single root-to-leaf path.
        let sibling = Directory {
            files: vec![FileNode {
                name: "sibling.txt".to_string(),
                digest: Some(plain_digest.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let sibling_digest = DigestInfo::new([26u8; 32], sibling.encoded_len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(sibling_digest, sibling.encode_to_vec().into())
            .await?;

        let root = Directory {
            directories: vec![
                DirectoryNode {
                    name: "middle".to_string(),
                    digest: Some(middle_digest.into()),
                },
                DirectoryNode {
                    name: "sibling".to_string(),
                    digest: Some(sibling_digest.into()),
                },
            ],
            files: vec![FileNode {
                name: "root.txt".to_string(),
                digest: Some(plain_digest.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let root_digest = DigestInfo::new([27u8; 32], root.encoded_len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(root_digest, root.encode_to_vec().into())
            .await?;

        let download_dir = make_temp_path("deep_mixed_tree");
        fs::create_dir_all(&download_dir).await?;
        download_to_directory(
            cas_store.as_ref(),
            fast_store.as_pin(),
            &root_digest,
            &download_dir,
        )
        .await?;

        let leaf_dir = format!("{download_dir}/middle/leaf");
        assert_eq!(
            from_utf8(&fs::read(format!("{download_dir}/root.txt")).await?)?,
            PLAIN_CONTENT
        );
        assert_eq!(
            from_utf8(&fs::read(format!("{download_dir}/middle/middle.txt")).await?)?,
            PLAIN_CONTENT
        );
        assert_eq!(
            from_utf8(&fs::read(format!("{download_dir}/sibling/sibling.txt")).await?)?,
            PLAIN_CONTENT
        );
        assert_eq!(
            from_utf8(&fs::read(format!("{leaf_dir}/exec.sh")).await?)?,
            EXEC_CONTENT
        );
        assert_eq!(
            from_utf8(&fs::read(format!("{leaf_dir}/stamped.txt")).await?)?,
            STAMPED_CONTENT
        );

        let zero_metadata = fs::metadata(format!("{leaf_dir}/zero.txt")).await?;
        assert_eq!(zero_metadata.len(), 0, "zero-digest file must be empty");

        #[cfg(target_family = "unix")]
        {
            let link_metadata = fs::symlink_metadata(format!("{leaf_dir}/link")).await?;
            assert!(link_metadata.is_symlink());

            let exec_metadata = fs::metadata(format!("{leaf_dir}/exec.sh")).await?;
            assert_eq!(
                exec_metadata.mode() & 0o111,
                0o111,
                "an executable input must arrive executable"
            );

            let stamped_metadata = fs::metadata(format!("{leaf_dir}/stamped.txt")).await?;
            assert_eq!(stamped_metadata.mode() & 0o777, STAMPED_MODE);
            assert_eq!(
                stamped_metadata
                    .modified()?
                    .duration_since(SystemTime::UNIX_EPOCH)?
                    .as_secs(),
                STAMPED_MTIME
            );
            assert_eq!(
                stamped_metadata.nlink(),
                1,
                "a stamped file must be a private inode, not a link to the shared blob"
            );
        }
        Ok(())
    }

    #[nativelink_test]
    async fn ensure_output_files_full_directories_are_created_no_working_directory_test()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        {
            let command = Command {
                arguments: vec!["touch".to_string(), "./some/path/test.txt".to_string()],
                output_files: vec!["some/path/test.txt".to_string()],
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory {
                    directories: vec![DirectoryNode {
                        name: "some_cwd".to_string(),
                        digest: Some(
                            serialize_and_upload_message(
                                &Directory::default(),
                                cas_store.as_pin(),
                                &mut DigestHasherFunc::Sha256.hasher(),
                            )
                            .await?
                            .into(),
                        ),
                    }],
                    ..Default::default()
                },
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let running_action = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: None,
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;

            let running_action = running_action.clone().prepare_action().await?;

            // The folder should have been created for our output file.
            assert_eq!(
                fs::metadata(format!(
                    "{}/{}",
                    running_action.get_work_directory(),
                    "some/path"
                ))
                .await
                .is_ok(),
                true,
                "Expected path to exist"
            );

            running_action.cleanup().await?;
        };
        Ok(())
    }

    #[nativelink_test]
    async fn ensure_output_files_full_directories_are_created_test()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        {
            let working_directory = "some_cwd";
            let command = Command {
                arguments: vec!["touch".to_string(), "./some/path/test.txt".to_string()],
                output_files: vec!["some/path/test.txt".to_string()],
                working_directory: working_directory.to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory {
                    directories: vec![DirectoryNode {
                        name: "some_cwd".to_string(),
                        digest: Some(
                            serialize_and_upload_message(
                                &Directory::default(),
                                cas_store.as_pin(),
                                &mut DigestHasherFunc::Sha256.hasher(),
                            )
                            .await?
                            .into(),
                        ),
                    }],
                    ..Default::default()
                },
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let running_action = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: None,
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;

            let running_action = running_action.clone().prepare_action().await?;

            // The folder should have been created for our output file.
            assert_eq!(
                fs::metadata(format!(
                    "{}/{}/{}",
                    running_action.get_work_directory(),
                    working_directory,
                    "some/path"
                ))
                .await
                .is_ok(),
                true,
                "Expected path to exist"
            );

            running_action.cleanup().await?;
        };
        Ok(())
    }

    #[nativelink_test]
    async fn blake3_upload_files() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        let action_result = {
            #[cfg(target_family = "unix")]
            let arguments = vec![
                "sh".to_string(),
                "-c".to_string(),
                "printf '123 ' > ./test.txt; printf 'foo-stdout '; >&2 printf 'bar-stderr  '"
                    .to_string(),
            ];
            #[cfg(target_family = "windows")]
            let arguments = vec![
                "cmd".to_string(),
                "/C".to_string(),
                // Note: Windows adds two spaces after 'set /p=XXX'.
                "echo | set /p=123> ./test.txt & echo | set /p=foo-stdout & echo | set /p=bar-stderr 1>&2 & exit 0"
                    .to_string(),
            ];
            let working_directory = "some_cwd";
            let command = Command {
                arguments,
                output_paths: vec!["test.txt".to_string()],
                working_directory: working_directory.to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Blake3.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory {
                    directories: vec![DirectoryNode {
                        name: working_directory.to_string(),
                        digest: Some(
                            serialize_and_upload_message(
                                &Directory::default(),
                                cas_store.as_pin(),
                                &mut DigestHasherFunc::Blake3.hasher(),
                            )
                            .await?
                            .into(),
                        ),
                    }],
                    ..Default::default()
                },
                cas_store.as_pin(),
                &mut DigestHasherFunc::Blake3.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Blake3.hasher(),
            )
            .await?;

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Blake3.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: None,
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;

            run_action(running_action_impl.clone()).await?
        };
        let file_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.output_files[0].digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&file_content)?, "123 ");
        let stdout_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.stdout_digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&stdout_content)?, "foo-stdout ");
        let stderr_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.stderr_digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&stderr_content)?, "bar-stderr  ");
        let mut clock_time = make_system_time(0);
        assert_eq!(
            action_result,
            ActionResult {
                output_files: vec![FileInfo {
                    name_or_path: NameOrPath::Path("test.txt".to_string()),
                    digest: DigestInfo::try_new(
                        "3f488ba478fc6716c756922c9f34ebd7e84b85c3e03e33e22e7a3736cafdc6d8",
                        4
                    )?,
                    is_executable: false,
                }],
                stdout_digest: DigestInfo::try_new(
                    "af1720193ae81515067a3ef39f0dfda3ad54a1a9d216e55d32fe5c1e178c6a7d",
                    11
                )?,
                stderr_digest: DigestInfo::try_new(
                    "65e0abbae32a3aedaf040b654c6f02ace03c7690c17a8415a90fc2ec9c809a16",
                    12
                )?,
                exit_code: 0,
                output_folders: vec![],
                output_file_symlinks: vec![],
                output_directory_symlinks: vec![],
                server_logs: HashMap::new(),
                execution_metadata: ExecutionMetadata {
                    worker: WORKER_ID.to_string(),
                    queued_timestamp: SystemTime::UNIX_EPOCH,
                    worker_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_completed_timestamp: increment_clock(&mut clock_time),
                    execution_start_timestamp: increment_clock(&mut clock_time),
                    execution_completed_timestamp: increment_clock(&mut clock_time),
                    output_upload_start_timestamp: increment_clock(&mut clock_time),
                    output_upload_completed_timestamp: increment_clock(&mut clock_time),
                    worker_completed_timestamp: increment_clock(&mut clock_time),
                },
                error: None,
                message: String::new(),
            }
        );
        Ok(())
    }

    #[nativelink_test]
    async fn upload_files_from_above_cwd_test() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        let action_result = {
            #[cfg(target_family = "unix")]
            let arguments = vec![
                "sh".to_string(),
                "-c".to_string(),
                "printf '123 ' > ./test.txt; printf 'foo-stdout '; >&2 printf 'bar-stderr  '"
                    .to_string(),
            ];
            #[cfg(target_family = "windows")]
            let arguments = vec![
                "cmd".to_string(),
                "/C".to_string(),
                // Note: Windows adds two spaces after 'set /p=XXX'.
                "echo | set /p=123> ./test.txt & echo | set /p=foo-stdout & echo | set /p=bar-stderr 1>&2 & exit 0"
                    .to_string(),
            ];
            let working_directory = "some_cwd";
            let command = Command {
                arguments,
                output_paths: vec!["test.txt".to_string()],
                working_directory: working_directory.to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory {
                    directories: vec![DirectoryNode {
                        name: working_directory.to_string(),
                        digest: Some(
                            serialize_and_upload_message(
                                &Directory::default(),
                                cas_store.as_pin(),
                                &mut DigestHasherFunc::Sha256.hasher(),
                            )
                            .await?
                            .into(),
                        ),
                    }],
                    ..Default::default()
                },
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: None,
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;

            run_action(running_action_impl.clone()).await?
        };
        let file_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.output_files[0].digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&file_content)?, "123 ");
        let stdout_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.stdout_digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&stdout_content)?, "foo-stdout ");
        let stderr_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.stderr_digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&stderr_content)?, "bar-stderr  ");
        let mut clock_time = make_system_time(0);
        assert_eq!(
            action_result,
            ActionResult {
                output_files: vec![FileInfo {
                    name_or_path: NameOrPath::Path("test.txt".to_string()),
                    digest: DigestInfo::try_new(
                        "c69e10a5f54f4e28e33897fbd4f8701595443fa8c3004aeaa20dd4d9a463483b",
                        4
                    )?,
                    is_executable: false,
                }],
                stdout_digest: DigestInfo::try_new(
                    "15019a676f057d97d1ad3af86f3cc1e623cb33b18ff28422bbe3248d2471cc94",
                    11
                )?,
                stderr_digest: DigestInfo::try_new(
                    "2375ab8a01ca11e1ea7606dfb58756c153d49733cde1dbfb5a1e00f39afacf06",
                    12
                )?,
                exit_code: 0,
                output_folders: vec![],
                output_file_symlinks: vec![],
                output_directory_symlinks: vec![],
                server_logs: HashMap::new(),
                execution_metadata: ExecutionMetadata {
                    worker: WORKER_ID.to_string(),
                    queued_timestamp: SystemTime::UNIX_EPOCH,
                    worker_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_completed_timestamp: increment_clock(&mut clock_time),
                    execution_start_timestamp: increment_clock(&mut clock_time),
                    execution_completed_timestamp: increment_clock(&mut clock_time),
                    output_upload_start_timestamp: increment_clock(&mut clock_time),
                    output_upload_completed_timestamp: increment_clock(&mut clock_time),
                    worker_completed_timestamp: increment_clock(&mut clock_time),
                },
                error: None,
                message: String::new(),
            }
        );
        Ok(())
    }

    /// The CAS already holds a copy of an output under its digest, but an
    /// empty one, as a failed upload leaves. The worker's presence check
    /// counts it missing and uploads the output over it, so the result it
    /// reports names a blob that reads back whole.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn upload_file_replaces_a_copy_of_another_length()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let output_digest = DigestInfo::try_new(
            "c69e10a5f54f4e28e33897fbd4f8701595443fa8c3004aeaa20dd4d9a463483b",
            4,
        )?;
        slow_store.update_oneshot(output_digest, "".into()).await?;

        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "printf '123 ' > ./test.txt".to_string(),
            ],
            output_paths: vec!["test.txt".to_string()],
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;
        let action_result = run_action(running_action_impl).await?;

        assert_eq!(action_result.output_files[0].digest, output_digest);
        let file_content = slow_store
            .as_ref()
            .get_part_unchunked(output_digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&file_content)?, "123 ");
        Ok(())
    }

    // Windows does not support symlinks.
    #[cfg(not(target_family = "windows"))]
    #[nativelink_test]
    async fn upload_dir_and_symlink_test() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        let queued_timestamp = make_system_time(1000);
        let action_result = {
            let command = Command {
                arguments: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "mkdir -p dir1/dir2 && \
                         echo foo > dir1/file && \
                         touch dir1/file2 && \
                         ln -s ../file dir1/dir2/sym && \
                         ln -s dir1/file rel_sym && \
                         ln -s /dev/null empty_sym"
                        .to_string(),
                ],
                // `dir1` exercises the directory upload path,
                // `rel_sym` exercises the relative-symlink-preserved path,
                // `empty_sym` exercises the absolute-symlink-resolved path
                // against `/dev/null`. Pre-fix this test asserted `empty_sym`
                // was kept as a `SymlinkInfo` with target `/dev/null`; that
                // behavior is now incorrect because absolute symlinks are
                // worker-local and must be resolved before upload. Reading
                // `/dev/null` returns 0 bytes immediately by its character-
                // device contract, so the worker produces an empty-file
                // output with the canonical sha256 empty digest.
                output_paths: vec![
                    "dir1".to_string(),
                    "empty_sym".to_string(),
                    "rel_sym".to_string(),
                ],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory::default(),
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: Some(queued_timestamp.into()),
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;

            run_action(running_action_impl.clone()).await?
        };
        let tree = get_and_decode_digest::<Tree>(
            slow_store.as_ref(),
            action_result.output_folders[0].tree_digest.into(),
        )
        .await?;
        let root_directory = Directory {
            files: vec![
                FileNode {
                    name: "file".to_string(),
                    digest: Some(
                        DigestInfo::try_new(
                            "b5bb9d8014a0f9b1d61e21e796d78dccdf1352f23cd32812f4850b878ae4944c",
                            4,
                        )?
                        .into(),
                    ),
                    ..Default::default()
                },
                FileNode {
                    name: "file2".to_string(),
                    digest: Some(
                        DigestInfo::try_new(
                            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                            0,
                        )?
                        .into(),
                    ),
                    ..Default::default()
                },
            ],
            directories: vec![DirectoryNode {
                name: "dir2".to_string(),
                digest: Some(
                    DigestInfo::try_new(
                        "cce0098e0b0f1d785edb0da50beedb13e27dcd459b091b2f8f82543cb7cd0527",
                        16,
                    )?
                    .into(),
                ),
            }],
            ..Default::default()
        };
        assert_eq!(
            tree,
            Tree {
                root: Some(root_directory.clone()),
                children: vec![
                    Directory {
                        symlinks: vec![SymlinkNode {
                            name: "sym".to_string(),
                            target: "../file".to_string(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    root_directory
                ],
            }
        );
        let mut clock_time = make_system_time(0);
        assert_eq!(
            action_result,
            ActionResult {
                // `empty_sym` was an absolute symlink — the worker resolves
                // it and uploads the underlying (empty) file. The resulting
                // digest is the well-known sha256 of zero bytes.
                output_files: vec![FileInfo {
                    name_or_path: NameOrPath::Path("empty_sym".to_string()),
                    digest: DigestInfo::try_new(
                        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                        0,
                    )?,
                    is_executable: false,
                }],
                stdout_digest: DigestInfo::try_new(
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                    0
                )?,
                stderr_digest: DigestInfo::try_new(
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                    0
                )?,
                exit_code: 0,
                output_folders: vec![DirectoryInfo {
                    path: "dir1".to_string(),
                    tree_digest: DigestInfo::try_new(
                        "adbb04fa6e166e663c1310bbf8ba494e468b1b6c33e1e5346e2216b6904c9917",
                        490
                    )?,
                }],
                output_file_symlinks: vec![SymlinkInfo {
                    name_or_path: NameOrPath::Path("rel_sym".to_string()),
                    target: "dir1/file".to_string(),
                }],
                output_directory_symlinks: vec![],
                server_logs: HashMap::new(),
                execution_metadata: ExecutionMetadata {
                    worker: WORKER_ID.to_string(),
                    queued_timestamp,
                    worker_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_completed_timestamp: increment_clock(&mut clock_time),
                    execution_start_timestamp: increment_clock(&mut clock_time),
                    execution_completed_timestamp: increment_clock(&mut clock_time),
                    output_upload_start_timestamp: increment_clock(&mut clock_time),
                    output_upload_completed_timestamp: increment_clock(&mut clock_time),
                    worker_completed_timestamp: increment_clock(&mut clock_time),
                },
                error: None,
                message: String::new(),
            }
        );
        Ok(())
    }

    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn upload_non_searchable_and_unreadable_output_directories()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        // Mirrors npm tarballs extracted with `bsdtar --no-same-permissions`
        // whose directories are archived as 0666 (leaving 0644, readable but
        // not searchable), as well as 0000 directories, three-level nested
        // 0644 directories, symlinks inside 0644 directories, relative output
        // symlinks targeting files/dirs inside a 0644 directory, declared
        // outputs nested beneath non-searchable ancestors, and `work_directory`
        // itself left at 0644.
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "mkdir -p pkg/dist/nested/leaf pkg/locked locked_parent locked_target/subdir && \
                 printf 'root' > pkg/file.txt && \
                 printf 'types' > pkg/dist/types.d.ts && \
                 printf '#!/bin/sh\\n' > pkg/dist/run.sh && \
                 chmod 0755 pkg/dist/run.sh && \
                 ln -s ../file.txt pkg/dist/link && \
                 printf 'deep' > pkg/dist/nested/leaf/deep.txt && \
                 printf 'secret' > pkg/locked/secret.txt && \
                 printf 'out' > locked_parent/out.txt && \
                 ln -s out.txt locked_parent/out_link && \
                 printf 'target' > locked_target/file.txt && \
                 ln -s locked_target/file.txt rel_file_to_locked && \
                 ln -s locked_target/subdir rel_dir_to_locked && \
                 chmod 0644 pkg/dist/nested/leaf && \
                 chmod 0644 pkg/dist/nested && \
                 chmod 0644 pkg/dist && \
                 chmod 0000 pkg/locked && \
                 chmod 0644 pkg && \
                 chmod 0644 locked_parent && \
                 chmod 0644 locked_target && \
                 chmod 0644 ."
                    .to_string(),
            ],
            output_paths: vec![
                "pkg".to_string(),
                "locked_parent/out.txt".to_string(),
                "locked_parent/out_link".to_string(),
                "locked_parent/missing.txt".to_string(),
                "rel_file_to_locked".to_string(),
                "rel_dir_to_locked".to_string(),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let action_result = run_action(running_action_impl).await?;
        assert_eq!(action_result.exit_code, 0);
        assert_eq!(action_result.output_files.len(), 1);
        assert_eq!(
            action_result.output_files[0].name_or_path,
            NameOrPath::Path("locked_parent/out.txt".to_string())
        );
        assert_eq!(action_result.output_file_symlinks.len(), 2);
        assert_eq!(
            action_result.output_file_symlinks[0].name_or_path,
            NameOrPath::Path("locked_parent/out_link".to_string())
        );
        assert_eq!(action_result.output_file_symlinks[0].target, "out.txt");
        assert_eq!(
            action_result.output_file_symlinks[1].name_or_path,
            NameOrPath::Path("rel_file_to_locked".to_string())
        );
        assert_eq!(
            action_result.output_file_symlinks[1].target,
            "locked_target/file.txt"
        );
        assert_eq!(action_result.output_directory_symlinks.len(), 1);
        assert_eq!(
            action_result.output_directory_symlinks[0].name_or_path,
            NameOrPath::Path("rel_dir_to_locked".to_string())
        );
        assert_eq!(
            action_result.output_directory_symlinks[0].target,
            "locked_target/subdir"
        );
        assert_eq!(action_result.output_folders.len(), 1);
        assert_eq!(action_result.output_folders[0].path, "pkg");

        let tree = get_and_decode_digest::<Tree>(
            slow_store.as_ref(),
            action_result.output_folders[0].tree_digest.into(),
        )
        .await?;
        let root = tree.root.expect("Tree root should be present");
        assert_eq!(root.files.len(), 1);
        assert_eq!(root.files[0].name, "file.txt");
        assert_eq!(root.directories.len(), 2);
        assert_eq!(root.directories[0].name, "dist");
        assert_eq!(root.directories[1].name, "locked");

        let dist_dir = get_and_decode_digest::<Directory>(
            slow_store.as_ref(),
            DigestInfo::try_from(root.directories[0].digest.clone().unwrap())?.into(),
        )
        .await?;
        assert_eq!(dist_dir.files.len(), 2);
        assert_eq!(dist_dir.files[0].name, "run.sh");
        assert!(dist_dir.files[0].is_executable);
        assert_eq!(dist_dir.files[1].name, "types.d.ts");
        assert!(!dist_dir.files[1].is_executable);
        assert_eq!(dist_dir.symlinks.len(), 1);
        assert_eq!(dist_dir.symlinks[0].name, "link");
        assert_eq!(dist_dir.symlinks[0].target, "../file.txt");
        assert_eq!(dist_dir.directories.len(), 1);
        assert_eq!(dist_dir.directories[0].name, "nested");

        let nested_dir = get_and_decode_digest::<Directory>(
            slow_store.as_ref(),
            DigestInfo::try_from(dist_dir.directories[0].digest.clone().unwrap())?.into(),
        )
        .await?;
        assert_eq!(nested_dir.directories.len(), 1);
        assert_eq!(nested_dir.directories[0].name, "leaf");

        let leaf_dir = get_and_decode_digest::<Directory>(
            slow_store.as_ref(),
            DigestInfo::try_from(nested_dir.directories[0].digest.clone().unwrap())?.into(),
        )
        .await?;
        assert_eq!(leaf_dir.files.len(), 1);
        assert_eq!(leaf_dir.files[0].name, "deep.txt");

        let locked_dir = get_and_decode_digest::<Directory>(
            slow_store.as_ref(),
            DigestInfo::try_from(root.directories[1].digest.clone().unwrap())?.into(),
        )
        .await?;
        assert_eq!(locked_dir.files.len(), 1);
        assert_eq!(locked_dir.files[0].name, "secret.txt");

        Ok(())
    }

    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn upload_unreadable_output_file_fails_with_permission_denied()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        // Root bypasses 0000 file permissions, so the negative assertion only
        // applies when the test runs unprivileged.
        if fs::metadata(&root_action_directory).await?.uid() == 0 {
            return Ok(());
        }

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "mkdir -p dir && printf 'nope' > dir/unreadable && chmod 0000 dir/unreadable"
                    .to_string(),
            ],
            output_paths: vec!["dir".to_string()],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let err = run_action(running_action_impl)
            .await
            .expect_err("Uploading an unreadable file must still fail");
        assert_eq!(err.code, Code::PermissionDenied);

        Ok(())
    }

    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn upload_does_not_chmod_directories_outside_work_directory()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        if fs::metadata(&root_action_directory).await?.uid() == 0 {
            return Ok(());
        }

        // Create a non-searchable directory outside each action's `work`
        // directory, and ensure an absolute symlink output (`out -> host`), an
        // output path crossing a symlink (`link/sub`), and an escaping relative
        // symlink (`rel_escape -> ../../outside_dir/sub/file.txt`) all leave
        // its mode untouched.
        let outside_dir = format!("{root_action_directory}/outside_dir");
        let outside_sub = format!("{outside_dir}/sub");
        fs::create_dir_all(&outside_sub).await?;
        std::fs::write(format!("{outside_sub}/file.txt"), b"outside")?;
        std::fs::set_permissions(&outside_sub, std::fs::Permissions::from_mode(0o644))?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        for (script, output_path) in [
            (format!("ln -s '{outside_sub}' out"), "out"),
            (
                format!("rm -rf link && ln -s '{outside_dir}' link"),
                "link/sub",
            ),
            (
                "ln -s '../../outside_dir/sub/file.txt' rel_escape".to_string(),
                "rel_escape",
            ),
        ] {
            let command = Command {
                arguments: vec!["sh".to_string(), "-c".to_string(), script],
                output_paths: vec![output_path.to_string()],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory::default(),
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(ExecuteRequest {
                            action_digest: Some(action_digest.into()),
                            digest_function: ProtoDigestFunction::Sha256.into(),
                            ..Default::default()
                        }),
                        operation_id: OperationId::default().to_string(),
                        queued_timestamp: Some(make_system_time(1000).into()),
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;

            let err = run_action(running_action_impl)
                .await
                .expect_err("Uploading non-searchable directory outside work tree must fail");
            assert_eq!(err.code, Code::PermissionDenied);
            assert_eq!(
                std::fs::symlink_metadata(&outside_sub)?
                    .permissions()
                    .mode()
                    & 0o777,
                0o644,
                "directory outside work_directory must not be chmodded for {output_path}"
            );
        }

        std::fs::set_permissions(&outside_sub, std::fs::Permissions::from_mode(0o755))?;
        fs::remove_dir_all(&outside_dir).await?;

        Ok(())
    }

    // The fixture is built with the `ln -s` shell builtin (matching the
    // convention used by `upload_dir_and_symlink_test` above), so this test
    // only runs on Unix-like platforms. Windows itself does support symlinks
    // via `std::os::windows::fs::{symlink_file, symlink_dir}`, but creating
    // them from a shell isn't portable.
    #[cfg(not(target_family = "windows"))]
    #[nativelink_test]
    async fn upload_absolute_symlink_resolves_contents() -> Result<(), Box<dyn core::error::Error>>
    {
        // Regression test: when an action produces an absolute symlink as one
        // of its declared outputs (for example because the work directory was
        // populated via DirectoryCache and contains absolute symlinks into the
        // cache), uploading the literal symlink target yields a path that is
        // meaningless on the client. The worker must resolve absolute
        // symlinks and upload the underlying file/directory contents.
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        // Create an out-of-tree file whose absolute path the action will
        // symlink into the work directory.
        let external_root = make_temp_path("external_payload");
        fs::create_dir_all(&external_root).await?;
        let external_file = format!("{external_root}/payload.txt");
        tokio::fs::write(&external_file, b"hello-from-outside").await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        let queued_timestamp = make_system_time(1000);
        let action_result = {
            let command = Command {
                arguments: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!("ln -s {external_file} resolved_output"),
                ],
                output_paths: vec!["resolved_output".to_string()],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory::default(),
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: Some(queued_timestamp.into()),
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;

            run_action(running_action_impl.clone()).await?
        };

        // With the fix, the absolute symlink should be resolved and the
        // payload uploaded as a regular file with the payload's content
        // hash. The output_file_symlinks list must be empty.
        assert_eq!(
            action_result.output_file_symlinks.len(),
            0,
            "absolute symlink should be resolved to file, not uploaded as symlink"
        );
        assert_eq!(
            action_result.output_directory_symlinks.len(),
            0,
            "no directory symlinks expected"
        );
        assert_eq!(
            action_result.output_files.len(),
            1,
            "absolute symlink should appear as an uploaded file"
        );
        let uploaded = &action_result.output_files[0];
        assert_eq!(
            uploaded.name_or_path,
            NameOrPath::Path("resolved_output".to_string())
        );
        assert_eq!(
            usize::try_from(uploaded.digest.size_bytes())?,
            b"hello-from-outside".len()
        );
        // Verify the blob actually landed in CAS by re-reading it.
        let key: StoreKey<'_> = uploaded.digest.into();
        let blob = slow_store.as_ref().get_part_unchunked(key, 0, None).await?;
        assert_eq!(blob.as_ref(), b"hello-from-outside");
        Ok(())
    }

    // The fixture is built with the `ln -s` shell builtin (matching the
    // convention used by `upload_dir_and_symlink_test` above), so this test
    // only runs on Unix-like platforms. Windows itself does support symlinks
    // via `std::os::windows::fs::{symlink_file, symlink_dir}`, but creating
    // them from a shell isn't portable.
    #[cfg(not(target_family = "windows"))]
    #[nativelink_test]
    async fn upload_absolute_symlink_to_directory_uploads_tree()
    -> Result<(), Box<dyn core::error::Error>> {
        // Regression test (companion to upload_absolute_symlink_resolves_contents):
        // exercises the directory branch. When an absolute symlink points
        // at a directory, the worker must walk it and upload a Tree proto
        // — NOT preserve the symlink. The previous implementation produced
        // an OutputType::DirectorySymlink with a worker-local absolute
        // target that is meaningless on the client.
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        // Out-of-tree directory the action will absolute-symlink to.
        let external_root = make_temp_path("external_dir_payload");
        fs::create_dir_all(&external_root).await?;
        tokio::fs::write(format!("{external_root}/inner.txt"), b"inner-payload").await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        let queued_timestamp = make_system_time(1000);
        let action_result = {
            let command = Command {
                arguments: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!("ln -s {external_root} resolved_dir"),
                ],
                output_paths: vec!["resolved_dir".to_string()],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory::default(),
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();
            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: Some(queued_timestamp.into()),
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;
            run_action(running_action_impl.clone()).await?
        };

        // The absolute directory symlink must be resolved into a Tree, not
        // preserved as DirectorySymlink/FileSymlink.
        assert_eq!(
            action_result.output_directory_symlinks.len(),
            0,
            "absolute dir symlink must be resolved, not uploaded as DirectorySymlink"
        );
        assert_eq!(
            action_result.output_file_symlinks.len(),
            0,
            "absolute dir symlink must not appear as FileSymlink either"
        );
        assert_eq!(
            action_result.output_files.len(),
            0,
            "directory target should not surface as an output file"
        );
        assert_eq!(
            action_result.output_folders.len(),
            1,
            "absolute dir symlink should produce a single output_folders entry"
        );
        let folder = &action_result.output_folders[0];
        assert_eq!(folder.path, "resolved_dir");
        // Walk the uploaded Tree and confirm inner.txt is present with
        // correct content. This proves the directory was actually walked
        // and uploaded — not a stub.
        let tree =
            get_and_decode_digest::<Tree>(slow_store.as_ref(), folder.tree_digest.into()).await?;
        let root = tree.root.expect("Tree must have a root Directory");
        let inner = root
            .files
            .iter()
            .find(|f| f.name == "inner.txt")
            .expect("inner.txt must be in uploaded Tree root");
        let inner_digest: DigestInfo = inner
            .digest
            .clone()
            .expect("inner.txt must have a digest")
            .try_into()?;
        let key: StoreKey<'_> = inner_digest.into();
        let blob = slow_store.as_ref().get_part_unchunked(key, 0, None).await?;
        assert_eq!(blob.as_ref(), b"inner-payload");
        Ok(())
    }

    #[nativelink_test]
    async fn cleanup_happens_on_job_failure() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        let queued_timestamp = make_system_time(1000);

        #[cfg(target_family = "unix")]
        let arguments = vec!["sh".to_string(), "-c".to_string(), "exit 33".to_string()];
        #[cfg(target_family = "windows")]
        let arguments = vec!["cmd".to_string(), "/C".to_string(), "exit 33".to_string()];

        let action_result = {
            let command = Command {
                arguments,
                output_paths: vec![],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory::default(),
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: Some(queued_timestamp.into()),
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;

            run_action(running_action_impl.clone()).await?
        };
        let mut clock_time = make_system_time(0);
        assert_eq!(
            action_result,
            ActionResult {
                output_files: vec![],
                stdout_digest: DigestInfo::try_new(
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                    0
                )?,
                stderr_digest: DigestInfo::try_new(
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                    0
                )?,
                exit_code: 33,
                output_folders: vec![],
                output_file_symlinks: vec![],
                output_directory_symlinks: vec![],
                server_logs: HashMap::new(),
                execution_metadata: ExecutionMetadata {
                    worker: WORKER_ID.to_string(),
                    queued_timestamp,
                    worker_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_completed_timestamp: increment_clock(&mut clock_time),
                    execution_start_timestamp: increment_clock(&mut clock_time),
                    execution_completed_timestamp: increment_clock(&mut clock_time),
                    output_upload_start_timestamp: increment_clock(&mut clock_time),
                    output_upload_completed_timestamp: increment_clock(&mut clock_time),
                    worker_completed_timestamp: increment_clock(&mut clock_time),
                },
                error: None,
                message: String::new(),
            }
        );
        let mut dir_stream = fs::read_dir(&root_action_directory).await?;
        assert!(
            dir_stream.as_mut().next_entry().await?.is_none(),
            "Expected empty directory at {root_action_directory}"
        );
        Ok(())
    }

    #[nativelink_test]
    async fn kill_ends_action() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        #[cfg(target_family = "unix")]
        let (arguments, process_started_file) = {
            let process_started_file = {
                let tmp_dir = make_temp_path("root_action_directory");
                fs::create_dir_all(&tmp_dir).await.unwrap();
                format!("{tmp_dir}/process_started")
            };
            (
                vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!("touch {process_started_file} && sleep 24h"),
                ],
                process_started_file,
            )
        };
        #[cfg(target_family = "windows")]
        // Windows is weird with timeout, so we use ping. See:
        // https://www.ibm.com/support/pages/timeout-command-run-batch-job-exits-immediately-and-returns-error-input-redirection-not-supported-exiting-process-immediately
        let arguments = vec![
            "cmd".to_string(),
            "/C".to_string(),
            "ping -n 99999 127.0.0.1".to_string(),
        ];

        let command = Command {
            arguments,
            output_paths: vec![],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let running_action_impl = running_actions_manager
            .clone()
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        // The inputs first: a kill that lands while they are still fetching
        // ends the action there, and this test is about killing the command.
        let running_action_impl = running_action_impl.prepare_action().await?;
        let run_action_fut = running_action_impl
            .clone()
            .execute()
            .and_then(RunningAction::upload_results)
            .and_then(RunningAction::get_finished_result)
            .then(|result| async move {
                running_action_impl.cleanup().await?;
                result
            });
        tokio::pin!(run_action_fut);

        #[cfg(target_family = "unix")]
        loop {
            assert_eq!(futures::poll!(&mut run_action_fut), Poll::Pending);
            tokio::task::yield_now().await;
            match fs::metadata(&process_started_file).await {
                Ok(_) => break,
                Err(err) => {
                    assert_eq!(err.code, Code::NotFound, "Unknown error {err:?}");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }

        let result = futures::join!(run_action_fut, running_actions_manager.kill_all())
            .0
            .unwrap();

        // Check that the action was killed.
        #[cfg(all(target_family = "unix", not(target_os = "macos")))]
        assert_eq!(9, result.exit_code, "Wrong exit_code - {result:?}");
        // Mac for some reason sometimes returns 1 and 9.
        #[cfg(all(target_family = "unix", target_os = "macos"))]
        assert!(
            9 == result.exit_code || 1 == result.exit_code,
            "Wrong exit_code - {result:?}"
        );
        // Note: Windows kill command returns exit code 1.
        #[cfg(target_family = "windows")]
        assert_eq!(1, result.exit_code);

        Ok(())
    }

    // This script runs a command under a wrapper script set in a config.
    // The wrapper script will print a constant string to stderr, and the test itself will
    // print to stdout. We then check the results of both to make sure the shell script was
    // invoked and the actual command was invoked under the shell script.
    #[cfg_attr(feature = "nix", ignore)]
    #[nativelink_test]
    async fn entrypoint_does_invoke_if_set() -> Result<(), Box<dyn core::error::Error>> {
        #[cfg(target_family = "unix")]
        const TEST_WRAPPER_SCRIPT_CONTENT: &str = "\
#!/usr/bin/env bash
# Print some static text to stderr. This is what the test uses to
# make sure the script did run.
>&2 printf \"Wrapper script did run\"

# Now run the real command.
exec \"$@\"
";
        #[cfg(target_family = "windows")]
        const TEST_WRAPPER_SCRIPT_CONTENT: &str = "\
@echo off
:: Print some static text to stderr. This is what the test uses to
:: make sure the script did run.
echo | set /p=\"Wrapper script did run\" 1>&2

:: Run command, but morph the echo to ensure it doesn't
:: add a new line to the end of the output.
%1 | set /p=%2
exit 0
";
        const WORKER_ID: &str = "foo_worker_id";
        const EXPECTED_STDOUT: &str = "Action did run";

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let test_wrapper_script = {
            let test_wrapper_dir = make_temp_path("wrapper_dir");
            fs::create_dir_all(&test_wrapper_dir).await?;
            #[cfg(target_family = "unix")]
            let test_wrapper_script = OsString::from(test_wrapper_dir + "/test_wrapper_script.sh");
            #[cfg(target_family = "windows")]
            let test_wrapper_script =
                OsString::from(test_wrapper_dir + "\\test_wrapper_script.bat");
            {
                let mut file_options = std::fs::OpenOptions::new();
                file_options.create(true);
                file_options.truncate(true);
                file_options.write(true);
                #[cfg(target_family = "unix")]
                file_options.mode(0o777);
                let mut test_wrapper_script_handle = file_options
                    .open(OsString::from(&test_wrapper_script))
                    .unwrap();
                test_wrapper_script_handle
                    .write_all(TEST_WRAPPER_SCRIPT_CONTENT.as_bytes())
                    .unwrap();
                test_wrapper_script_handle.sync_all().unwrap();
                // Note: Github runners appear to use some kind of filesystem driver
                // that does not sync data as expected. This is the easiest solution.
                // See: https://github.com/pantsbuild/pants/issues/10507
                // See: https://github.com/moby/moby/issues/9547
                std::process::Command::new("sync").output().unwrap();
            }
            test_wrapper_script
        };

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    cgroup_leaves: None,
                    max_concurrent_input_downloads: 0,
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 0,
                    resource_enforcement: None,
                    kill_grace: Duration::ZERO,
                    set_tmpdir: false,
                    buck2_file_capture: None,
                    entrypoint: Some(test_wrapper_script.into_string().unwrap()),
                    additional_environment: None,
                    disk: nativelink_worker::disk::DiskSettings::default(),
                },
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        #[cfg(target_family = "unix")]
        let arguments = vec!["printf".to_string(), EXPECTED_STDOUT.to_string()];
        #[cfg(target_family = "windows")]
        let arguments = vec!["echo".to_string(), EXPECTED_STDOUT.to_string()];
        let command = Command {
            arguments,
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let running_action_impl = running_actions_manager
            .clone()
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let result = run_action(running_action_impl).await?;
        assert_eq!(result.exit_code, 0, "Exit code should be 0");

        let expected_stdout = DigestHasherFunc::Sha256
            .hasher()
            .compute_from_reader(Cursor::new(EXPECTED_STDOUT))
            .await?;
        // Note: This string should match what is in worker_for_test.sh
        let expected_stderr = DigestHasherFunc::Sha256
            .hasher()
            .compute_from_reader(Cursor::new("Wrapper script did run"))
            .await?;
        assert_eq!(expected_stdout, result.stdout_digest);
        assert_eq!(expected_stderr, result.stderr_digest);

        Ok(())
    }

    #[cfg_attr(feature = "nix", ignore)]
    #[nativelink_test]
    async fn entrypoint_injects_properties() -> Result<(), Box<dyn core::error::Error>> {
        #[cfg(target_family = "unix")]
        const TEST_WRAPPER_SCRIPT_CONTENT: &str = "\
#!/usr/bin/env bash
# Print some static text to stderr. This is what the test uses to
# make sure the script did run.
>&2 printf \"Wrapper script did run with property $PROPERTY $VALUE $INNER_TIMEOUT\"

# Now run the real command.
exec \"$@\"
";
        #[cfg(target_family = "windows")]
        const TEST_WRAPPER_SCRIPT_CONTENT: &str = "\
@echo off
:: Print some static text to stderr. This is what the test uses to
:: make sure the script did run.
echo | set /p=\"Wrapper script did run with property %PROPERTY% %VALUE% %INNER_TIMEOUT%\" 1>&2

:: Run command, but morph the echo to ensure it doesn't
:: add a new line to the end of the output.
%1 | set /p=%2
exit 0
";
        const WORKER_ID: &str = "foo_worker_id";
        const EXPECTED_STDOUT: &str = "Action did run";
        const TASK_TIMEOUT: Duration = Duration::from_secs(122);

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let test_wrapper_script = {
            let test_wrapper_dir = make_temp_path("wrapper_dir");
            fs::create_dir_all(&test_wrapper_dir).await?;
            #[cfg(target_family = "unix")]
            let test_wrapper_script = OsString::from(test_wrapper_dir + "/test_wrapper_script.sh");
            #[cfg(target_family = "windows")]
            let test_wrapper_script =
                OsString::from(test_wrapper_dir + "\\test_wrapper_script.bat");
            {
                let mut file_options = std::fs::OpenOptions::new();
                file_options.create(true);
                file_options.truncate(true);
                file_options.write(true);
                #[cfg(target_family = "unix")]
                file_options.mode(0o777);
                let mut test_wrapper_script_handle = file_options
                    .open(OsString::from(&test_wrapper_script))
                    .unwrap();
                test_wrapper_script_handle
                    .write_all(TEST_WRAPPER_SCRIPT_CONTENT.as_bytes())
                    .unwrap();
                test_wrapper_script_handle.sync_all().unwrap();
                // Note: Github runners appear to use some kind of filesystem driver
                // that does not sync data as expected. This is the easiest solution.
                // See: https://github.com/pantsbuild/pants/issues/10507
                // See: https://github.com/moby/moby/issues/9547
                std::process::Command::new("sync").output().unwrap();
            }
            test_wrapper_script
        };

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    cgroup_leaves: None,
                    max_concurrent_input_downloads: 0,
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 0,
                    resource_enforcement: None,
                    kill_grace: Duration::ZERO,
                    set_tmpdir: false,
                    buck2_file_capture: None,
                    entrypoint: Some(test_wrapper_script.into_string().unwrap()),
                    additional_environment: Some(HashMap::from([
                        (
                            "PROPERTY".to_string(),
                            EnvironmentSource::Property("property_name".to_string()),
                        ),
                        (
                            "VALUE".to_string(),
                            EnvironmentSource::Value("raw_value".to_string()),
                        ),
                        (
                            "INNER_TIMEOUT".to_string(),
                            EnvironmentSource::TimeoutMillis,
                        ),
                        (
                            "PATH".to_string(),
                            EnvironmentSource::Value(env::var("PATH").unwrap()),
                        ),
                    ])),
                    disk: nativelink_worker::disk::DiskSettings::default(),
                },
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        #[cfg(target_family = "unix")]
        let arguments = vec!["printf".to_string(), EXPECTED_STDOUT.to_string()];
        #[cfg(target_family = "windows")]
        let arguments = vec!["echo".to_string(), EXPECTED_STDOUT.to_string()];
        let command = Command {
            arguments,
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            platform: Some(Platform {
                properties: vec![Property {
                    name: "property_name".into(),
                    value: "property_value".into(),
                }],
            }),
            timeout: Some(prost_types::Duration {
                seconds: TASK_TIMEOUT.as_secs().try_into().unwrap_or(i64::MAX),
                nanos: 0,
            }),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let running_action_impl = running_actions_manager
            .clone()
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let result = run_action(running_action_impl).await?;
        assert_eq!(result.exit_code, 0, "Exit code should be 0");

        let expected_stdout = DigestHasherFunc::Sha256
            .hasher()
            .compute_from_reader(Cursor::new(EXPECTED_STDOUT))
            .await?;
        // Note: This string should match what is in worker_for_test.sh
        let expected_stderr =
            "Wrapper script did run with property property_value raw_value 122000";
        let expected_stderr_digest = DigestHasherFunc::Sha256
            .hasher()
            .compute_from_reader(Cursor::new(expected_stderr))
            .await?;

        let actual_stderr: Bytes = cas_store
            .as_ref()
            .get_part_unchunked(result.stderr_digest, 0, None)
            .await?;
        let actual_stderr_decoded = from_utf8(&actual_stderr)?;
        assert_eq!(expected_stderr, actual_stderr_decoded);
        assert_eq!(expected_stdout, result.stdout_digest);
        assert_eq!(expected_stderr_digest, result.stderr_digest);

        Ok(())
    }

    /// Each axis of `resource_enforcement` is honoured on its own: the disk
    /// guard with memory off, memory with the guard off, and nothing when
    /// both are off.
    #[nativelink_test]
    async fn resource_enforcement_config_honours_each_axis_alone()
    -> Result<(), Box<dyn core::error::Error>> {
        let config = |memory, disk| ResourceEnforcementConfig {
            memory,
            disk,
            disk_property_name: "disk_kb".to_string(),
            memory_property_name: "memory_kb".to_string(),
            memory_headroom_percent: 20,
            disk_headroom_percent: 20,
            memory_pressure_kill_percent: 0,
            memory_pressure_kill_after_s: 30,
            ..Default::default()
        };
        assert!(
            ResourceEnforcement::from_config(&config(
                MemoryEnforcement::None,
                DiskEnforcement::None
            ))
            .is_none()
        );
        let guard_only = ResourceEnforcement::from_config(&config(
            MemoryEnforcement::None,
            DiskEnforcement::Guard,
        ))
        .expect("the guard alone is enforcement");
        assert!(guard_only.memory.is_none());
        assert_eq!(guard_only.disk_property_name.as_deref(), Some("disk_kb"));
        let memory_only = ResourceEnforcement::from_config(&config(
            MemoryEnforcement::Soft,
            DiskEnforcement::None,
        ))
        .expect("memory alone is enforcement");
        let memory = memory_only.memory.expect("the memory axis is on");
        assert_eq!(memory.property_name, "memory_kb");
        assert_eq!(memory.headroom_percent, 20);
        assert!(memory_only.disk_property_name.is_none());
        Ok(())
    }

    /// The sampler reads `Pss` out of `smaps_rollup`, not a field that
    /// happens to share the prefix, and `VmRSS` out of `status`.
    #[nativelink_test]
    async fn parse_kb_field_reads_the_named_field() -> Result<(), Box<dyn core::error::Error>> {
        let rollup = "00400000-7fff Rollup\nRss:                1234 kB\nPss_Anon:            100 kB\nPss:                 567 kB\n";
        assert_eq!(parse_kb_field(rollup, "Pss:"), Some(567));
        assert_eq!(parse_kb_field(rollup, "Rss:"), Some(1234));
        assert_eq!(parse_kb_field("VmRSS:\t  42 kB\n", "VmRSS:"), Some(42));
        assert_eq!(parse_kb_field("VmRSS:\t  42 kB\n", "Pss:"), None);
        Ok(())
    }

    /// A manager with only the enforcement given, for the guard tests. Used by the unix-only tests below.
    #[cfg(target_family = "unix")]
    async fn enforcing_manager(
        root_action_directory: &str,
        cas_store: &Arc<FastSlowStore>,
        execution_configuration: ExecutionConfiguration,
    ) -> Result<Arc<RunningActionsManagerImpl>, Error> {
        Ok(Arc::new(RunningActionsManagerImpl::new(
            RunningActionsManagerArgs {
                root_action_directory: root_action_directory.to_string(),
                execution_configuration,
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
        )?))
    }

    /// Uploads a command with an empty input root and returns the action digest. Used by the unix-only tests below.
    #[cfg(target_family = "unix")]
    async fn upload_action(
        cas_store: &Arc<FastSlowStore>,
        command: &Command,
    ) -> Result<DigestInfo, Error> {
        let command_digest = serialize_and_upload_message(
            command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        serialize_and_upload_message(
            &Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            },
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await
    }

    /// A dispatch of the action carrying the scheduler's properties. Used by the unix-only tests below.
    #[cfg(target_family = "unix")]
    fn dispatch_with_properties(
        action_digest: DigestInfo,
        properties: &[(&str, String)],
    ) -> StartExecute {
        StartExecute {
            request_metadata: None,
            execute_request: Some(ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            }),
            operation_id: OperationId::default().to_string(),
            queued_timestamp: None,
            platform: Some(Platform {
                properties: properties
                    .iter()
                    .map(|(name, value)| Property {
                        name: (*name).to_string(),
                        value: value.clone(),
                    })
                    .collect(),
            }),
            worker_id: "foo_worker_id".to_string(),
        }
    }

    /// The guard counts what the admitted actions reserved: with almost all
    /// the free space reserved by one action still running, a second is
    /// refused although the disk itself would admit it, and admitted again
    /// once the first has cleaned up.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn disk_guard_counts_what_admitted_actions_reserved()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration {
                resource_enforcement: Some(ResourceEnforcement {
                    memory: None,
                    disk_property_name: Some("disk_kb".to_string()),
                    disk_soft: false,
                    disk_headroom_percent: 20,
                    pressure_kill: None,
                }),
                ..Default::default()
            },
        )
        .await?;
        let action_digest = upload_action(
            &cas_store,
            &Command {
                arguments: vec!["true".to_string()],
                working_directory: ".".to_string(),
                ..Default::default()
            },
        )
        .await?;
        let free_kb = nativelink_worker::disk::VolumeProbe::stat(
            &nativelink_worker::disk::SystemProbe,
            &root_action_directory,
        )
        .expect("statvfs on unix")
        .free_kb;
        assert!(free_kb > 4096, "the test needs a few MiB free");
        let dispatch = |reserved_kb: u64| {
            dispatch_with_properties(action_digest, &[("disk_kb", reserved_kb.to_string())])
        };

        // Most of it, admitted and held; the rest is slack for whatever else
        // the machine writes while the test runs.
        let first = running_actions_manager
            .create_and_add_action(WORKER_ID.to_string(), dispatch(free_kb / 4 * 3))
            .await?
            .prepare_action()
            .await?;

        // Half of what the disk shows: refused, because the first holds it.
        let second = running_actions_manager
            .create_and_add_action(WORKER_ID.to_string(), dispatch(free_kb / 2))
            .await?;
        let err = second
            .clone()
            .prepare_action()
            .await
            .expect_err("the free space is spoken for");
        assert_eq!(err.code, Code::ResourceExhausted, "{err}");
        assert!(
            err.to_string()
                .contains("reserved by the actions already admitted"),
            "{err}"
        );
        second.cleanup().await?;

        // The first is done; the same reservation now fits.
        first.cleanup().await?;
        let third = running_actions_manager
            .create_and_add_action(WORKER_ID.to_string(), dispatch(free_kb / 2))
            .await?
            .prepare_action()
            .await?;
        third.cleanup().await?;
        Ok(())
    }

    /// The scheduler's properties replace the client's only with enforcement
    /// on. An environment variable read from a property the client never
    /// sent sees the scheduler's value then, and nothing otherwise, so an
    /// upgrade alone changes no action's environment.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn scheduler_properties_reach_the_action_only_with_enforcement_on()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let action_digest = upload_action(
            &cas_store,
            &Command {
                arguments: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "printf '%s' \"$MEM\"".to_string(),
                ],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            },
        )
        .await?;
        let environment = Some(HashMap::from([(
            "MEM".to_string(),
            EnvironmentSource::Property("memory_kb".to_string()),
        )]));
        let mut seen = Vec::new();
        for enforcement in [
            Some(ResourceEnforcement {
                memory: None,
                disk_property_name: Some("disk_kb".to_string()),
                disk_soft: false,
                disk_headroom_percent: 20,
                pressure_kill: None,
            }),
            None,
        ] {
            let root_action_directory = make_temp_path("root_action_directory");
            fs::create_dir_all(&root_action_directory).await?;
            let running_actions_manager = enforcing_manager(
                &root_action_directory,
                &cas_store,
                ExecutionConfiguration {
                    resource_enforcement: enforcement,
                    additional_environment: environment.clone(),
                    ..Default::default()
                },
            )
            .await?;
            let running_action = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    dispatch_with_properties(action_digest, &[("memory_kb", "4096".to_string())]),
                )
                .await?;
            let result = run_action(running_action).await?;
            assert_eq!(result.exit_code, 0);
            let stdout = slow_store
                .as_ref()
                .get_part_unchunked(result.stdout_digest, 0, None)
                .await?;
            seen.push(String::from_utf8(stdout.to_vec())?);
        }
        assert_eq!(seen, ["4096", ""]);
        Ok(())
    }

    /// An action reserving more disk than is free is refused while another
    /// action runs, since one of them finishing may free it. Alone, the same
    /// action runs: nothing here would free the disk, and a scheduler that
    /// does not count refusals would offer it and see it refused for ever.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn action_reserving_more_disk_than_is_free_waits_only_for_other_actions()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        // The guard alone: the memory axis is off.
        let running_actions_manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration {
                resource_enforcement: Some(ResourceEnforcement {
                    memory: None,
                    disk_property_name: Some("disk_kb".to_string()),
                    disk_soft: false,
                    disk_headroom_percent: 20,
                    pressure_kill: None,
                }),
                ..Default::default()
            },
        )
        .await?;
        let action_digest = upload_action(
            &cas_store,
            &Command {
                arguments: vec!["true".to_string()],
                working_directory: ".".to_string(),
                ..Default::default()
            },
        )
        .await?;
        // More than any test machine has free.
        let too_large =
            || dispatch_with_properties(action_digest, &[("disk_kb", (u64::MAX / 2).to_string())]);

        let other = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                dispatch_with_properties(action_digest, &[]),
            )
            .await?;
        let refused = running_actions_manager
            .create_and_add_action(WORKER_ID.to_string(), too_large())
            .await?;
        let err = run_action(refused)
            .await
            .expect_err("with another action running it must wait");
        assert_eq!(err.code, Code::ResourceExhausted, "{err}");
        assert!(
            err.to_string().contains("Not enough free disk"),
            "the refusal should name the disk: {err}"
        );
        other.cleanup().await?;

        let alone = running_actions_manager
            .create_and_add_action(WORKER_ID.to_string(), too_large())
            .await?;
        let result = run_action(alone).await?;
        assert_eq!(result.exit_code, 0, "alone, the action runs");
        Ok(())
    }

    /// With the guard alone an action's directory, inputs included, is
    /// walked to measure what the action wrote only when it reserved disk:
    /// nothing else needs the figure, and the walk stats every entry.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn the_disk_guard_measures_only_an_action_that_reserved_disk()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration {
                resource_enforcement: Some(ResourceEnforcement {
                    memory: None,
                    disk_property_name: Some("disk_kb".to_string()),
                    disk_soft: false,
                    disk_headroom_percent: 20,
                    pressure_kill: None,
                }),
                ..Default::default()
            },
        )
        .await?;
        let action_digest = upload_action(
            &cas_store,
            &Command {
                arguments: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "dd if=/dev/zero of=written.bin bs=1024 count=256 2>/dev/null".to_string(),
                ],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            },
        )
        .await?;
        let peak_disk_kb = async |properties: &[(&str, String)]| {
            let action = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    dispatch_with_properties(action_digest, properties),
                )
                .await?;
            run_action(action.clone()).await?;
            Ok::<_, Error>(
                action
                    .resource_usage()
                    .expect("usage is reported for every executed action")
                    .peak_disk_kb,
            )
        };

        assert_eq!(
            peak_disk_kb(&[]).await?,
            0,
            "an unreserved action was walked"
        );
        let reserved = peak_disk_kb(&[("disk_kb", "1048576".to_string())]).await?;
        assert!(reserved >= 256, "the reserved action's 256 KiB: {reserved}");
        Ok(())
    }

    /// Every directory reads as one filesystem type.
    #[derive(Debug)]
    struct EveryPathIs(i64);

    impl nativelink_worker::disk::VolumeProbe for EveryPathIs {
        fn filesystem_type(&self, _path: &str) -> Option<i64> {
            Some(self.0)
        }
    }

    /// A volume with fixed figures.
    #[derive(Debug)]
    struct ScriptedVolume(nativelink_worker::disk::VolumeStat);

    impl nativelink_worker::disk::VolumeProbe for ScriptedVolume {
        fn filesystem_type(&self, _path: &str) -> Option<i64> {
            None
        }
        fn stat(&self, _path: &str) -> Option<nativelink_worker::disk::VolumeStat> {
            Some(self.0)
        }
    }

    /// With a scheduler that vetoes on disk, the guard reads reservations
    /// from the scheduler's property and refuses any action below the floor
    /// while another runs; with one that does not, an unreserved action is
    /// never refused, so an older scheduler is not offered it for ever.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn the_guard_reads_the_schedulers_property_and_its_floor()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        const GIB: u64 = 1 << 20;
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        // 100 GiB, 5 kept in reserve, 5.5 free: half a GiB of room.
        let running_actions_manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration {
                resource_enforcement: Some(ResourceEnforcement {
                    memory: None,
                    disk_property_name: Some("disk_kb".to_string()),
                    disk_soft: false,
                    disk_headroom_percent: 20,
                    pressure_kill: None,
                }),
                disk: nativelink_worker::disk::DiskSettings {
                    probe: Some(Arc::new(ScriptedVolume(
                        nativelink_worker::disk::VolumeStat {
                            size_kb: 100 * GIB,
                            free_kb: 5 * GIB + GIB / 2,
                        },
                    ))),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await?;
        let action_digest = upload_action(
            &cas_store,
            &Command {
                arguments: vec!["true".to_string()],
                working_directory: ".".to_string(),
                ..Default::default()
            },
        )
        .await?;
        let prepare = async |properties: &[(&str, String)]| {
            let action = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    dispatch_with_properties(action_digest, properties),
                )
                .await?;
            let prepared = action.clone().prepare_action().await;
            Ok::<_, Error>((action, prepared))
        };
        let (other, prepared) = prepare(&[]).await?;
        prepared?;

        // An older scheduler: an unreserved action runs whatever the room.
        let (action, prepared) = prepare(&[]).await?;
        prepared?;
        action.cleanup().await?;

        running_actions_manager.registered_disk(None, Some("scheduler_disk"));
        let (action, prepared) = prepare(&[]).await?;
        let err = prepared.expect_err("below the floor with a disk-vetoing scheduler");
        assert_eq!(err.code, Code::ResourceExhausted, "{err}");
        assert!(err.to_string().contains("floor"), "{err}");
        action.cleanup().await?;
        // A reservation under the worker's own property name is not read.
        let (action, prepared) = prepare(&[("disk_kb", (100 * GIB).to_string())]).await?;
        let err = prepared.expect_err("still below the floor");
        assert!(err.to_string().contains("floor"), "{err}");
        action.cleanup().await?;
        let (action, prepared) = prepare(&[("scheduler_disk", (2 * GIB).to_string())]).await?;
        let err = prepared.expect_err("the scheduler's property is the reservation");
        assert!(err.to_string().contains("reserved 2097152 KiB"), "{err}");
        action.cleanup().await?;
        other.cleanup().await?;
        // Alone, it runs.
        let (action, prepared) = prepare(&[("scheduler_disk", (2 * GIB).to_string())]).await?;
        prepared?;
        action.cleanup().await?;
        Ok(())
    }

    /// A disk pressure kill is not a client failure. With a scheduler that
    /// vetoes on disk the result says so (`KILLED_DISK_PRESSURE`, with what
    /// the action wrote), and the scheduler requeues it reserving that; with
    /// one that does not (the worker never kills for one, but a scheduler can
    /// change under a kill already asked), it is an attempt that spends
    /// `max_job_retries`.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn a_disk_pressure_kill_ends_in_a_requeue_not_a_failure()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let action_digest = upload_action(
            &cas_store,
            &Command {
                arguments: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "dd if=/dev/zero of=written.bin bs=1024 count=64 2>/dev/null; sleep 60"
                        .to_string(),
                ],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            },
        )
        .await?;
        for scheduler_vetoes in [true, false] {
            let root_action_directory = make_temp_path("root_action_directory");
            fs::create_dir_all(&root_action_directory).await?;
            let running_actions_manager = enforcing_manager(
                &root_action_directory,
                &cas_store,
                ExecutionConfiguration {
                    resource_enforcement: Some(ResourceEnforcement {
                        memory: None,
                        disk_property_name: Some("disk_kb".to_string()),
                        disk_soft: false,
                        disk_headroom_percent: 20,
                        pressure_kill: None,
                    }),
                    // A limit, so every action is walked and may be chosen.
                    disk: nativelink_worker::disk::DiskSettings {
                        limit_kb: Some(1 << 30),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await?;
            if scheduler_vetoes {
                running_actions_manager.registered_disk(None, Some("disk_kb"));
            }
            let action = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    dispatch_with_properties(action_digest, &[]),
                )
                .await?;
            // As the disk account would on its next turn.
            action.request_disk_pressure_kill();
            let result = run_action(action.clone()).await;
            if scheduler_vetoes {
                let result = result?;
                assert_eq!(
                    result.error.as_ref().map(|err| err.code),
                    Some(Code::ResourceExhausted),
                    "{result:?}"
                );
                let usage = action.resource_usage().expect("usage is reported");
                assert_eq!(usage.outcome, ResourceOutcome::KilledDiskPressure as i32);
            } else {
                // An attempt, not backpressure: as backpressure it would be
                // rerun at the same size for ever.
                let err = result.expect_err("handed back as an attempt");
                assert_eq!(err.code, Code::Aborted, "{err}");
            }
        }
        Ok(())
    }

    /// An action's last walk, which its result waits on, does not queue
    /// behind the other actions' periodic walks: with every walk permit held
    /// the action still finishes.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn the_last_walk_does_not_wait_for_a_walk_permit()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration {
                resource_enforcement: Some(ResourceEnforcement {
                    memory: None,
                    disk_property_name: Some("disk_kb".to_string()),
                    disk_soft: false,
                    disk_headroom_percent: 20,
                    pressure_kill: None,
                }),
                ..Default::default()
            },
        )
        .await?;
        // A walk that holds the pool's only permit until told to let go.
        assert_eq!(running_actions_manager.walk_pool().permits(), 1);
        let walker = running_actions_manager.walk_pool().walker();
        let (held_tx, held_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = nativelink_util::spawn!("hold_the_walk_permit", async move {
            walker
                .walk(move || {
                    let _sent = held_tx.send(());
                    let _released = release_rx.recv();
                })
                .await
        });
        held_rx.await?;

        let action_digest = upload_action(
            &cas_store,
            &Command {
                arguments: vec!["true".to_string()],
                working_directory: ".".to_string(),
                ..Default::default()
            },
        )
        .await?;
        let action = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                dispatch_with_properties(action_digest, &[("disk_kb", "1024".to_string())]),
            )
            .await?;
        let mut run = nativelink_util::spawn!("walked_action", run_action(action));
        let give_up = std::time::Instant::now() + Duration::from_secs(20);
        let finished = loop {
            if let Poll::Ready(result) = futures::poll!(&mut run) {
                break result;
            }
            assert!(
                std::time::Instant::now() < give_up,
                "the result waited on the held walk permit"
            );
            tokio::task::yield_now().await;
        };
        assert_eq!(finished??.exit_code, 0);
        release_tx.send(())?;
        holder.await?;
        Ok(())
    }

    /// A typed disk figure above what the volume leaves after its reserve
    /// and its caches is not what the guard holds actions to: held to it,
    /// the cache controller would give the actions the caches' space for
    /// good.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn a_typed_disk_above_the_volume_is_held_to_what_the_volume_leaves()
    -> Result<(), Box<dyn core::error::Error>> {
        const GIB: u64 = 1 << 20;
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration {
                resource_enforcement: Some(ResourceEnforcement {
                    memory: None,
                    disk_property_name: Some("disk_kb".to_string()),
                    disk_soft: false,
                    disk_headroom_percent: 20,
                    pressure_kill: None,
                }),
                disk: nativelink_worker::disk::DiskSettings {
                    dedicated: true,
                    probe: Some(Arc::new(ScriptedVolume(
                        nativelink_worker::disk::VolumeStat {
                            size_kb: 100 * GIB,
                            free_kb: 100 * GIB,
                        },
                    ))),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await?;
        running_actions_manager.check_volumes().await;
        // The store has no budget, so it counts as half of the 95 GiB the
        // reserve leaves: 47.5 GiB for actions.
        let derived_kb = running_actions_manager
            .derived_disk_kb()
            .expect("a dedicated disk has a capacity");
        assert_eq!(derived_kb, 95 * GIB / 2);
        running_actions_manager.registered_disk(Some(90 * GIB), Some("disk_kb"));
        assert_eq!(
            running_actions_manager.disk().action_room_kb(),
            Some(derived_kb)
        );
        // A figure within it is kept.
        running_actions_manager.registered_disk(Some(20 * GIB), Some("disk_kb"));
        assert_eq!(
            running_actions_manager.disk().action_room_kb(),
            Some(20 * GIB)
        );
        Ok(())
    }

    /// What an action wrote is first walked ten seconds into its command,
    /// not at the first sample, and then while it still runs. On a paused
    /// clock, which runs ahead while the command does.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn an_action_is_first_walked_ten_seconds_into_its_command()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration {
                resource_enforcement: Some(ResourceEnforcement {
                    memory: None,
                    disk_property_name: Some("disk_kb".to_string()),
                    disk_soft: false,
                    disk_headroom_percent: 20,
                    pressure_kill: None,
                }),
                ..Default::default()
            },
        )
        .await?;
        let action_digest = upload_action(
            &cas_store,
            &Command {
                arguments: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "dd if=/dev/zero of=written.bin bs=1024 count=64 2>/dev/null; sleep 3"
                        .to_string(),
                ],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            },
        )
        .await?;
        let action = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                dispatch_with_properties(action_digest, &[("disk_kb", "1048576".to_string())]),
            )
            .await?;
        let started = tokio::time::Instant::now();
        let mut run = nativelink_util::spawn!("walked_action", run_action(action.clone()));
        let seen_after = loop {
            if action.disk_walks() > 0 {
                break started.elapsed();
            }
            assert!(
                futures::poll!(&mut run).is_pending(),
                "the action ended before any walk while it ran"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(
            seen_after >= Duration::from_secs(10),
            "first walked {seen_after:?} in"
        );
        assert!(action.disk_written_peak_kb() >= 64, "and saw what it wrote");
        run.await??;
        Ok(())
    }

    /// A worker on an overlay filesystem says so and still runs actions.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn overlay_is_detected_and_the_worker_starts() -> Result<(), Box<dyn core::error::Error>>
    {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let action_digest = upload_action(
            &cas_store,
            &Command {
                arguments: vec!["true".to_string()],
                working_directory: ".".to_string(),
                ..Default::default()
            },
        )
        .await?;
        for (filesystem_type, overlay) in [
            (nativelink_worker::disk::OVERLAYFS_SUPER_MAGIC, true),
            (0xef53, false),
        ] {
            let root_action_directory = make_temp_path("root_action_directory");
            fs::create_dir_all(&root_action_directory).await?;
            let running_actions_manager = enforcing_manager(
                &root_action_directory,
                &cas_store,
                ExecutionConfiguration {
                    disk: nativelink_worker::disk::DiskSettings {
                        probe: Some(Arc::new(EveryPathIs(filesystem_type))),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await?;
            running_actions_manager.check_volumes().await;
            assert_eq!(running_actions_manager.on_overlay(), overlay);
            let action = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    dispatch_with_properties(action_digest, &[]),
                )
                .await?;
            assert_eq!(run_action(action).await?.exit_code, 0);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn process_has_terminated(pid: u32) -> Result<bool, std::io::Error> {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => Ok(nativelink_worker::reaper::parse_zombie_ppid(&stat).is_some()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(err) => Err(err),
        }
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn process_termination_does_not_require_reaping()
    -> Result<(), Box<dyn core::error::Error>> {
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().expect("just spawned");
        let _owned = nativelink_worker::reaper::OwnedChild::new(Some(pid));
        assert!(
            !process_has_terminated(pid)?,
            "a live child is not terminated"
        );

        child.start_kill()?;
        tokio::time::timeout(Duration::from_secs(1), async {
            while !process_has_terminated(pid)? {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, std::io::Error>(())
        })
        .await??;
        // Keep the child's exit status owned by this handle: it must still be
        // present as a zombie, which a signal-0 existence check would reject.
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        assert!(nativelink_worker::reaper::parse_zombie_ppid(&stat).is_some());
        child.wait().await?;
        assert!(process_has_terminated(pid)?, "a reaped child is terminated");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn timed_out_action_takes_its_children_with_it() -> Result<(), Box<dyn core::error::Error>>
    {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        // Under the (existing) action root, so its parent directory exists.
        let pid_file = format!("{root_action_directory}/children.pids");

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                // Host pids and a host-visible pid file: the point is what the kill
                // reaches, not the namespaces.
                use_namespaces: nativelink_worker::running_actions_manager::UseNamespaces::No,
            })?);
        // Two grandchildren that would outlive a kill aimed at the shell
        // alone; their pids land in a file outside the action directory.
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("sleep 60 & echo $! > {pid_file}; sleep 60 & echo $! >> {pid_file}; wait"),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            timeout: Some(prost_types::Duration {
                seconds: 1,
                nanos: 0,
            }),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let result = run_action(running_action_impl).await?;
        let err = result
            .error
            .expect("a timed-out action must carry an error");
        assert_eq!(err.code, Code::DeadlineExceeded, "{err}");

        let pids: Vec<u32> = std::fs::read_to_string(&pid_file)?
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect();
        assert_eq!(pids.len(), 2, "both children should have written their pid");
        // Check termination, not reaping: a dead orphan can retain its pid
        // until its parent's next reaper sweep.
        tokio::time::sleep(Duration::from_millis(200)).await;
        for pid in pids {
            assert!(
                process_has_terminated(pid)?,
                "child {pid} outlived the timed-out action"
            );
        }
        Ok(())
    }

    /// A memory store that counts the reads in flight against it, standing
    /// in for the CAS or the object store a worker fetches inputs from.
    /// Unix only, with the one test that drives it.
    #[cfg(target_family = "unix")]
    #[derive(Debug)]
    struct MeteredSlowStore {
        inner: Arc<MemoryStore>,
        in_flight: AtomicU64,
        max_in_flight: AtomicU64,
    }

    #[cfg(target_family = "unix")]
    impl MeteredSlowStore {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: MemoryStore::new(&MemorySpec::default()),
                in_flight: AtomicU64::new(0),
                max_in_flight: AtomicU64::new(0),
            })
        }

        fn max_in_flight(&self) -> u64 {
            self.max_in_flight.load(Ordering::SeqCst)
        }
    }

    #[cfg(target_family = "unix")]
    impl MetricsComponent for MeteredSlowStore {
        fn publish(
            &self,
            _kind: MetricKind,
            _field_metadata: MetricFieldData,
        ) -> Result<MetricPublishKnownKindData, nativelink_metric::Error> {
            Ok(MetricPublishKnownKindData::Component)
        }
    }

    #[cfg(target_family = "unix")]
    #[async_trait]
    impl StoreDriver for MeteredSlowStore {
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
            let now_in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight
                .fetch_max(now_in_flight, Ordering::SeqCst);
            // Let every other read that is ready start before this one
            // answers, so an unbounded caller shows as one.
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            let result = self
                .inner
                .as_store_driver_pin()
                .get_part(key, writer, offset, length)
                .await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            result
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

    #[cfg(target_family = "unix")]
    default_health_status_indicator!(MeteredSlowStore);

    /// A fast filesystem tier over a metered slow store, as a worker's CAS
    /// is laid out.
    #[cfg(target_family = "unix")]
    async fn metered_cas() -> Result<
        (
            Arc<FilesystemStore>,
            Arc<MeteredSlowStore>,
            Arc<FastSlowStore>,
        ),
        Error,
    > {
        let fast_config = FilesystemSpec {
            content_path: make_temp_path("content_path"),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: None,
            ..Default::default()
        };
        let fast_store = FilesystemStore::new(&fast_config).await?;
        let slow_store = MeteredSlowStore::new();
        let cas_store = FastSlowStore::new(
            &FastSlowSpec {
                fast: StoreSpec::Filesystem(fast_config),
                slow: StoreSpec::Memory(MemorySpec::default()),
                fast_direction: StoreDirection::default(),
                slow_direction: StoreDirection::default(),
                bypass_dedup_threshold_bytes: 0,
                has_slow_write_wait_timeout_s: 0,
                leader_inactivity_timeout_s: 0,
            },
            Store::new(fast_store.clone()),
            Store::new(slow_store.clone()),
        );
        Ok((fast_store, slow_store, cas_store))
    }

    #[cfg(target_family = "unix")]
    const fn digest_bytes(tree: u8, index: u8) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        bytes[0] = tree;
        bytes[1] = index;
        bytes
    }

    /// A flat tree of `files` cold files `f0..` in the slow store, every
    /// digest distinct per `tree`, so two trees never share a blob.
    #[cfg(target_family = "unix")]
    async fn seed_tree(
        slow_store: &MeteredSlowStore,
        tree: u8,
        files: u8,
    ) -> Result<DigestInfo, Error> {
        let mut nodes = Vec::new();
        for i in 0..files {
            let content = format!("{tree}:{i:030}");
            let digest = DigestInfo::new(digest_bytes(tree, i + 1), content.len() as u64);
            slow_store
                .inner
                .as_ref()
                .update_oneshot(digest, content.into())
                .await?;
            nodes.push(FileNode {
                name: format!("f{i}"),
                digest: Some(digest.into()),
                is_executable: false,
                node_properties: None,
            });
        }
        let root = Directory {
            files: nodes,
            ..Default::default()
        };
        let root_digest = DigestInfo::new(digest_bytes(tree, 0xEE), root.encoded_len() as u64);
        slow_store
            .inner
            .as_ref()
            .update_oneshot(root_digest, root.encode_to_vec().into())
            .await?;
        Ok(root_digest)
    }

    #[cfg(target_family = "unix")]
    async fn assert_tree_downloaded(dir: &str, tree: u8, files: u8) -> Result<(), Error> {
        for i in 0..files {
            let data = tokio::fs::read(format!("{dir}/f{i}")).await?;
            assert_eq!(data, format!("{tree}:{i:030}").into_bytes());
        }
        Ok(())
    }

    /// Every blob fetched into the store takes a permit from the one pool,
    /// so a tree of many cold files never has more reads open against the
    /// slow store than the pool holds.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn download_to_directory_bounds_fetches_by_the_pool()
    -> Result<(), Box<dyn core::error::Error>> {
        const FILES: u8 = 40;
        const PERMITS: usize = 3;

        let (fast_store, slow_store, cas_store) = metered_cas().await?;
        let root_digest = seed_tree(&slow_store, 1, FILES).await?;

        let download_dir = make_temp_path("download_dir");
        fs::create_dir_all(&download_dir).await?;
        let downloads = Semaphore::new(PERMITS);
        download_to_directory_bounded(
            cas_store.as_ref(),
            fast_store.as_pin(),
            &root_digest,
            &download_dir,
            &downloads,
        )
        .await?;

        let peak = slow_store.max_in_flight();
        assert!(
            peak >= 1 && peak <= PERMITS as u64,
            "{peak} reads in flight against a pool of {PERMITS}"
        );
        assert_tree_downloaded(&download_dir, 1, FILES).await?;
        Ok(())
    }

    /// The pool is the worker's, not the call's: two actions staging cold
    /// trees at the same time share its permits, so together they never
    /// have more reads open against the slow store than it holds.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn concurrent_downloads_share_one_pool() -> Result<(), Box<dyn core::error::Error>> {
        const FILES: u8 = 40;
        const PERMITS: usize = 3;

        let (fast_store, slow_store, cas_store) = metered_cas().await?;
        let root_a = seed_tree(&slow_store, 1, FILES).await?;
        let root_b = seed_tree(&slow_store, 2, FILES).await?;
        let dir_a = make_temp_path("download_dir_a");
        let dir_b = make_temp_path("download_dir_b");
        fs::create_dir_all(&dir_a).await?;
        fs::create_dir_all(&dir_b).await?;

        let downloads = Semaphore::new(PERMITS);
        tokio::try_join!(
            download_to_directory_bounded(
                cas_store.as_ref(),
                fast_store.as_pin(),
                &root_a,
                &dir_a,
                &downloads,
            ),
            download_to_directory_bounded(
                cas_store.as_ref(),
                fast_store.as_pin(),
                &root_b,
                &dir_b,
                &downloads,
            ),
        )?;

        let peak = slow_store.max_in_flight();
        assert!(
            peak >= 1 && peak <= PERMITS as u64,
            "{peak} reads in flight across two downloads sharing a pool of {PERMITS}"
        );
        assert_tree_downloaded(&dir_a, 1, FILES).await?;
        assert_tree_downloaded(&dir_b, 2, FILES).await?;
        Ok(())
    }

    /// A tree the fast store already holds is read from disk, not fetched:
    /// staging it takes no permit, so it is not held up while the other
    /// actions' fetches have the whole pool.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn resident_tree_stages_while_the_pool_is_taken()
    -> Result<(), Box<dyn core::error::Error>> {
        const FILES: u8 = 8;

        let (fast_store, slow_store, cas_store) = metered_cas().await?;
        let root_digest = seed_tree(&slow_store, 1, FILES).await?;
        let downloads = Semaphore::new(1);
        let first = make_temp_path("download_dir_first");
        fs::create_dir_all(&first).await?;
        download_to_directory_bounded(
            cas_store.as_ref(),
            fast_store.as_pin(),
            &root_digest,
            &first,
            &downloads,
        )
        .await?;

        let _taken = downloads.acquire().await?;
        let second = make_temp_path("download_dir_second");
        fs::create_dir_all(&second).await?;
        tokio::time::timeout(
            Duration::from_secs(10),
            download_to_directory_bounded(
                cas_store.as_ref(),
                fast_store.as_pin(),
                &root_digest,
                &second,
                &downloads,
            ),
        )
        .await
        .map_err(|_| "staging a resident tree waited for a download permit")??;
        assert_tree_downloaded(&second, 1, FILES).await?;
        Ok(())
    }

    /// `max_concurrent_input_downloads` of 0, the default, is a pool of 64
    /// that every action shares. Any other value is the size of that pool.
    #[nativelink_test]
    async fn input_download_pool_is_shared_and_bounded_unless_configured()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, _) = setup_stores().await?;
        for (configured, expected) in [(0, 64), (7, 7)] {
            let manager = RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: make_temp_path("root_action_directory"),
                execution_configuration: ExecutionConfiguration {
                    max_concurrent_input_downloads: configured,
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::from_mins(10),
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?;
            assert_eq!(manager.free_input_downloads(), expected);
        }
        Ok(())
    }

    /// A store whose uploads wait at a gate, counting how many are waiting
    /// at once. Every upload of an output file arrives here with that file
    /// open, so the peak is the number of files the worker had open together.
    /// Unix only, with the one test that drives it.
    #[cfg(target_family = "unix")]
    #[derive(Debug)]
    struct GatedStore {
        inner: Store,
        gate: watch::Sender<bool>,
        in_flight: AtomicU64,
        max_in_flight: AtomicU64,
    }

    #[cfg(target_family = "unix")]
    impl GatedStore {
        fn new(inner: Arc<MemoryStore>) -> Arc<Self> {
            Arc::new(Self {
                inner: Store::new(inner),
                gate: watch::Sender::new(true),
                in_flight: AtomicU64::new(0),
                max_in_flight: AtomicU64::new(0),
            })
        }

        fn set_open(&self, open: bool) {
            self.gate.send_replace(open);
        }

        fn in_flight(&self) -> u64 {
            self.in_flight.load(Ordering::SeqCst)
        }

        fn max_in_flight(&self) -> u64 {
            self.max_in_flight.load(Ordering::SeqCst)
        }
    }

    #[cfg(target_family = "unix")]
    impl MetricsComponent for GatedStore {
        fn publish(
            &self,
            _kind: MetricKind,
            _field_metadata: MetricFieldData,
        ) -> Result<MetricPublishKnownKindData, nativelink_metric::Error> {
            Ok(MetricPublishKnownKindData::Component)
        }
    }

    #[cfg(target_family = "unix")]
    #[async_trait]
    impl StoreDriver for GatedStore {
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
            let now_in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight
                .fetch_max(now_in_flight, Ordering::SeqCst);
            let mut gate = self.gate.subscribe();
            gate.wait_for(|open| *open)
                .await
                .map_err(|_| make_input_err!("gate dropped"))?;
            let result = self
                .inner
                .as_store_driver_pin()
                .update(key, reader, size_info)
                .await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            result
        }

        async fn get_part(
            self: Pin<&Self>,
            key: StoreKey<'_>,
            writer: &mut DropCloserWriteHalf,
            offset: u64,
            length: Option<u64>,
        ) -> Result<(), Error> {
            self.inner
                .as_store_driver_pin()
                .get_part(key, writer, offset, length)
                .await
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

    #[cfg(target_family = "unix")]
    default_health_status_indicator!(GatedStore);

    /// A store that answers `has` and uploads normally but can be told to
    /// never finish a read of one digest, or any write: what a wedged tier
    /// looks like to the worker.
    #[cfg(target_family = "unix")]
    #[derive(Debug)]
    struct HangingStore {
        inner: Store,
        hang_on: DigestInfo,
        hang_reads: AtomicBool,
        hang_updates: AtomicBool,
    }

    #[cfg(target_family = "unix")]
    impl HangingStore {
        fn new(inner: Arc<MemoryStore>, hang_on: DigestInfo) -> Arc<Self> {
            Arc::new(Self {
                inner: Store::new(inner),
                hang_on,
                hang_reads: AtomicBool::new(true),
                hang_updates: AtomicBool::new(false),
            })
        }
    }

    #[cfg(target_family = "unix")]
    impl MetricsComponent for HangingStore {
        fn publish(
            &self,
            _kind: MetricKind,
            _field_metadata: MetricFieldData,
        ) -> Result<MetricPublishKnownKindData, nativelink_metric::Error> {
            Ok(MetricPublishKnownKindData::Component)
        }
    }

    #[cfg(target_family = "unix")]
    #[async_trait]
    impl StoreDriver for HangingStore {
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
            if self.hang_updates.load(Ordering::Acquire) {
                future::pending::<()>().await;
            }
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
            if self.hang_reads.load(Ordering::Acquire) && key == StoreKey::Digest(self.hang_on) {
                future::pending::<()>().await;
            }
            self.inner
                .as_store_driver_pin()
                .get_part(key, writer, offset, length)
                .await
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

    #[cfg(target_family = "unix")]
    default_health_status_indicator!(HangingStore);

    /// A store that refuses the first `failures` reads of one digest with a
    /// chosen code and serves it after that: a slow tier whose own retrier
    /// gave up, as the worker sees it.
    #[cfg(target_family = "unix")]
    #[derive(Debug)]
    struct FlakyStore {
        inner: Store,
        fail_on: Mutex<DigestInfo>,
        failures: u64,
        /// When set, reads are refused until then rather than by count.
        until: Option<tokio::time::Instant>,
        code: Code,
        reads: AtomicU64,
        /// Uploads of the flaky digest still to refuse, with `code`. A
        /// refused upload takes the first chunk and gives up, as a CAS out
        /// of transfer budget does, so what it read is gone.
        refused_updates: AtomicU64,
    }

    #[cfg(target_family = "unix")]
    impl FlakyStore {
        fn new(
            inner: Arc<MemoryStore>,
            fail_on: DigestInfo,
            failures: u64,
            code: Code,
        ) -> Arc<Self> {
            Arc::new(Self {
                inner: Store::new(inner),
                fail_on: Mutex::new(fail_on),
                failures,
                until: None,
                code,
                reads: AtomicU64::new(0),
                refused_updates: AtomicU64::new(0),
            })
        }

        /// Refuses every read of `fail_on` until `until`, an outage of the
        /// store rather than a number of failures.
        fn until(
            inner: Arc<MemoryStore>,
            fail_on: DigestInfo,
            until: tokio::time::Instant,
            code: Code,
        ) -> Arc<Self> {
            Arc::new(Self {
                inner: Store::new(inner),
                fail_on: Mutex::new(fail_on),
                failures: u64::MAX,
                until: Some(until),
                code,
                reads: AtomicU64::new(0),
                refused_updates: AtomicU64::new(0),
            })
        }

        /// Reads of the flaky digest so far, refused or served.
        fn reads(&self) -> u64 {
            self.reads.load(Ordering::SeqCst)
        }

        /// Makes another digest the flaky one: the Action itself, whose
        /// digest the setup only knows once it has uploaded it.
        fn retarget(&self, digest: DigestInfo) {
            *self.fail_on.lock().unwrap() = digest;
        }

        /// Refuses the next `times` uploads of the flaky digest.
        fn refuse_updates(&self, times: u64) {
            self.refused_updates.store(times, Ordering::SeqCst);
        }

        fn refusals_left(&self) -> u64 {
            self.refused_updates.load(Ordering::SeqCst)
        }
    }

    #[cfg(target_family = "unix")]
    impl MetricsComponent for FlakyStore {
        fn publish(
            &self,
            _kind: MetricKind,
            _field_metadata: MetricFieldData,
        ) -> Result<MetricPublishKnownKindData, nativelink_metric::Error> {
            Ok(MetricPublishKnownKindData::Component)
        }
    }

    #[cfg(target_family = "unix")]
    #[async_trait]
    impl StoreDriver for FlakyStore {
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
            mut reader: DropCloserReadHalf,
            size_info: UploadSizeInfo,
        ) -> Result<u64, Error> {
            if key == StoreKey::Digest(*self.fail_on.lock().unwrap())
                && self
                    .refused_updates
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok()
            {
                drop(reader.recv().await);
                return Err(make_err!(self.code, "flaky store refused an upload"));
            }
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
            if key == StoreKey::Digest(*self.fail_on.lock().unwrap()) {
                let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
                if read <= self.failures
                    && self
                        .until
                        .is_none_or(|until| tokio::time::Instant::now() < until)
                {
                    return Err(make_err!(self.code, "flaky store refused read {read}"));
                }
            }
            self.inner
                .as_store_driver_pin()
                .get_part(key, writer, offset, length)
                .await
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

    #[cfg(target_family = "unix")]
    default_health_status_indicator!(FlakyStore);

    /// The one input file of the actions `fetch_setup` builds.
    #[cfg(target_family = "unix")]
    const FETCH_SETUP_FILE_CONTENT: &[u8] = b"never arrives";

    /// A manager whose CAS never finishes reading one input of the action it
    /// returns the digest of; the store comes back too, so a test can lift
    /// that or make writes hang instead.
    #[cfg(target_family = "unix")]
    async fn hung_fetch_setup(
        max_download_timeout: Duration,
    ) -> Result<
        (
            Arc<RunningActionsManagerImpl>,
            DigestInfo,
            Arc<HangingStore>,
        ),
        Box<dyn core::error::Error>,
    > {
        fetch_setup(max_download_timeout, HangingStore::new).await
    }

    /// A manager whose CAS reads one input of the action it returns the
    /// digest of through the store `make_slow` wraps around the memory store
    /// holding everything; the wrapper comes back too.
    #[cfg(target_family = "unix")]
    async fn fetch_setup<S: StoreDriver>(
        max_download_timeout: Duration,
        make_slow: impl FnOnce(Arc<MemoryStore>, DigestInfo) -> Arc<S>,
    ) -> Result<(Arc<RunningActionsManagerImpl>, DigestInfo, Arc<S>), Box<dyn core::error::Error>>
    {
        fetch_setup_tree(
            max_download_timeout,
            None,
            false,
            ExecutionConfiguration::default(),
            make_slow,
        )
        .await
    }

    /// The second file of a nested `fetch_setup_tree`, at the root.
    #[cfg(target_family = "unix")]
    const FETCH_SETUP_OTHER_CONTENT: &[u8] = b"other input\n";

    /// `fetch_setup` with the action's own timeout set and, when `nested`,
    /// the flaky file under a subdirectory beside a second file at the
    /// root, so that a failed attempt leaves a partly built tree behind.
    #[cfg(target_family = "unix")]
    async fn fetch_setup_tree<S: StoreDriver>(
        max_download_timeout: Duration,
        action_timeout: Option<Duration>,
        nested: bool,
        execution_configuration: ExecutionConfiguration,
        make_slow: impl FnOnce(Arc<MemoryStore>, DigestInfo) -> Arc<S>,
    ) -> Result<(Arc<RunningActionsManagerImpl>, DigestInfo, Arc<S>), Box<dyn core::error::Error>>
    {
        let inner = MemoryStore::new(&MemorySpec::default());
        let file_digest = DigestInfo::new([9u8; 32], FETCH_SETUP_FILE_CONTENT.len() as u64);
        inner
            .as_ref()
            .update_oneshot(file_digest, FETCH_SETUP_FILE_CONTENT.into())
            .await?;
        let other_digest = DigestInfo::new([8u8; 32], FETCH_SETUP_OTHER_CONTENT.len() as u64);
        inner
            .as_ref()
            .update_oneshot(other_digest, FETCH_SETUP_OTHER_CONTENT.into())
            .await?;
        let slow_store = make_slow(inner.clone(), file_digest);
        let fast_config = FilesystemSpec {
            content_path: make_temp_path("content_path"),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: None,
            ..Default::default()
        };
        let fast_store: Arc<FilesystemStore> = FilesystemStore::new(&fast_config).await?;
        let cas_store = FastSlowStore::new(
            &FastSlowSpec {
                fast: StoreSpec::Filesystem(fast_config),
                slow: StoreSpec::Memory(MemorySpec::default()),
                fast_direction: StoreDirection::default(),
                slow_direction: StoreDirection::default(),
                bypass_dedup_threshold_bytes: 0,
                has_slow_write_wait_timeout_s: 0,
                leader_inactivity_timeout_s: 0,
            },
            Store::new(fast_store),
            Store::new(slow_store.clone()),
        );
        let flaky_file = FileNode {
            name: "input.txt".to_string(),
            digest: Some(file_digest.into()),
            ..Default::default()
        };
        let root = if nested {
            let sub_digest = serialize_and_upload_message(
                &Directory {
                    files: vec![flaky_file],
                    ..Default::default()
                },
                inner.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            Directory {
                files: vec![FileNode {
                    name: "other.txt".to_string(),
                    digest: Some(other_digest.into()),
                    ..Default::default()
                }],
                directories: vec![DirectoryNode {
                    name: "sub".to_string(),
                    digest: Some(sub_digest.into()),
                }],
                ..Default::default()
            }
        } else {
            Directory {
                files: vec![flaky_file],
                ..Default::default()
            }
        };
        let input_root_digest = serialize_and_upload_message(
            &root,
            inner.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let command_digest = serialize_and_upload_message(
            &Command {
                arguments: vec!["sh".to_string(), "-c".to_string(), "echo hi".to_string()],
                ..Default::default()
            },
            inner.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action_digest = serialize_and_upload_message(
            &Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                timeout: action_timeout.map(|timeout| prost_types::Duration {
                    seconds: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
                    nanos: 0,
                }),
                ..Default::default()
            },
            inner.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration,
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::from_mins(10),
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout,
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        Ok((running_actions_manager, action_digest, slow_store))
    }

    #[cfg(target_family = "unix")]
    fn start_execute_for(action_digest: DigestInfo, operation_id: &str) -> StartExecute {
        StartExecute {
            request_metadata: None,
            execute_request: Some(ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            }),
            operation_id: operation_id.to_string(),
            ..Default::default()
        }
    }

    /// An input whose fetch never completes fails the action at
    /// `max_download_timeout` with `DeadlineExceeded` instead of holding its
    /// slot for good, and the action then cleans up like any other.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn prepare_action_times_out_on_a_hung_fetch() -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, _store) =
            hung_fetch_setup(Duration::from_secs(1)).await?;
        let operation_id = OperationId::default();
        let started = std::time::Instant::now();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let action_directory = action.get_work_directory().clone();
        let result = action.clone().prepare_action().await;
        let err = result.expect_err("the fetch never completes, prepare must fail");
        assert_eq!(err.code, Code::DeadlineExceeded, "{err:?}");
        assert!(err.to_string().contains("max_download_timeout"), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "took {:?}",
            started.elapsed()
        );
        action.cleanup().await?;
        assert!(
            !Path::new(&action_directory).exists(),
            "the work directory is gone after cleanup"
        );
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    /// A kill that arrives while the inputs are still fetching ends the
    /// action at once with `Aborted`; it does not wait for the fetch, a
    /// later `execute` fails instead of panicking, and cleanup runs.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn prepare_action_stops_on_a_kill() -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, _store) =
            hung_fetch_setup(Duration::from_mins(1)).await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let action_directory = action.get_work_directory().clone();
        let started = std::time::Instant::now();
        let killer = {
            let manager = running_actions_manager.clone();
            let operation_id = operation_id.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                manager.kill_operation(&operation_id).await
            }
        };
        let (kill_res, prepare_res) = tokio::join!(killer, action.clone().prepare_action());
        kill_res?;
        let err = prepare_res.expect_err("a killed fetch must not complete");
        assert_eq!(err.code, Code::Aborted, "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "took {:?}",
            started.elapsed()
        );
        let err = action
            .clone()
            .execute()
            .await
            .expect_err("execute after a killed prepare must fail");
        assert_ne!(err.code, Code::Ok, "{err:?}");
        action.cleanup().await?;
        assert!(
            !Path::new(&action_directory).exists(),
            "the work directory is gone after cleanup"
        );
        Ok(())
    }

    /// An input read that fails with a transient code is fetched again from
    /// this worker, after 1 s then 2 s, and the action goes on once the
    /// store answers; the retries are the worker's own, the scheduler sees
    /// one action executing within its ceilings.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn prepare_action_retries_a_transient_fetch_failure()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, store) =
            fetch_setup(Duration::from_mins(10), |inner, digest| {
                FlakyStore::new(inner, digest, 2, Code::Unavailable)
            })
            .await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let started = tokio::time::Instant::now();
        let action = action.prepare_action().await?;
        let elapsed = started.elapsed();
        assert_eq!(store.reads(), 3, "two refused reads, then the one served");
        // Two backoffs of 1 s and 2 s, each shortened by up to a quarter.
        assert!(elapsed > Duration::from_secs(2), "{elapsed:?}");
        assert!(
            elapsed <= Duration::from_secs(3) + Duration::from_millis(10),
            "{elapsed:?}"
        );
        let staged = std::fs::read(format!("{}/input.txt", action.get_work_directory()))?;
        assert_eq!(staged, FETCH_SETUP_FILE_CONTENT);
        action.cleanup().await?;
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    /// The Action is read with the same retries as the inputs: a store that
    /// refuses it twice with `Unavailable` (a CAS pod being replaced) delays
    /// the start by 1 s then 2 s, and the action is created rather than
    /// failed on the spot.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn create_and_add_action_retries_a_transient_action_read()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, store) =
            fetch_setup(Duration::from_mins(10), |inner, digest| {
                FlakyStore::new(inner, digest, 2, Code::Unavailable)
            })
            .await?;
        store.retarget(action_digest);
        let operation_id = OperationId::default();
        let started = tokio::time::Instant::now();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let elapsed = started.elapsed();
        assert_eq!(
            store.reads(),
            3,
            "two refused reads of the Action, then the one served"
        );
        assert!(elapsed > Duration::from_secs(2), "{elapsed:?}");
        assert!(
            elapsed <= Duration::from_secs(3) + Duration::from_millis(10),
            "{elapsed:?}"
        );
        let action = action.prepare_action().await?;
        action.cleanup().await?;
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    /// An Action read that never recovers stops at `max_download_timeout`
    /// and fails with the store's code, so a dead store still ends the action
    /// and the scheduler sees why.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn create_and_add_action_stops_retrying_the_action_read_at_the_deadline()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, store) =
            fetch_setup(Duration::from_secs(5), |inner, digest| {
                FlakyStore::new(inner, digest, u64::MAX, Code::Unavailable)
            })
            .await?;
        store.retarget(action_digest);
        let operation_id = OperationId::default();
        let started = tokio::time::Instant::now();
        let err = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await
            .expect_err("a store that never answers must fail the action");
        // The fast-slow store reports a slow tier that dropped mid-read as
        // `Internal`; the refusal itself is in the chain.
        assert!(
            matches!(err.code, Code::Internal | Code::Unavailable),
            "{err:?}"
        );
        assert!(
            err.to_string().contains("flaky store refused read"),
            "{err}"
        );
        assert!(
            err.to_string()
                .contains("the next retry would start after max_download_timeout"),
            "{err}"
        );
        assert!(
            err.to_string().contains(STORE_UNREACHABLE_ERROR_TIP),
            "the scheduler is told the store was down: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(
            store.reads() >= 2,
            "retried at least once: {}",
            store.reads()
        );
        Ok(())
    }

    /// What a store outage refuses to read.
    #[cfg(target_family = "unix")]
    #[derive(Clone, Copy, Debug)]
    enum Refused {
        Action,
        Command,
        Input,
    }

    /// A store that answers every read of one blob with a transient code
    /// for a while is waited out on this worker, so the scheduler sees no
    /// extra attempt, as long as the outage ends a longest retry pause
    /// before `max_download_timeout`. An outage that lasts until then fails
    /// the action with the store-unreachable tip, which the scheduler
    /// charges to the store rather than to the action's own retries.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn a_store_outage_is_waited_out_unless_it_outlasts_the_download_timeout()
    -> Result<(), Box<dyn core::error::Error>> {
        const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(2);
        // The longest pause between two reads.
        const LONGEST_PAUSE: Duration = Duration::from_secs(30);
        let command_digest = serialize_and_upload_message(
            &Command {
                arguments: vec!["sh".to_string(), "-c".to_string(), "echo hi".to_string()],
                ..Default::default()
            },
            MemoryStore::new(&MemorySpec::default()).as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        for refused in [Refused::Action, Refused::Command, Refused::Input] {
            for code in [Code::Unavailable, Code::ResourceExhausted] {
                for outage in [
                    Duration::from_secs(1),
                    // A longest pause and a second short of the timeout.
                    Duration::from_secs(89),
                    Duration::from_secs(119),
                    DOWNLOAD_TIMEOUT,
                    DOWNLOAD_TIMEOUT + Duration::from_secs(1),
                ] {
                    let case = format!("{refused:?}, {code:?}, outage {outage:?}");
                    let ends = tokio::time::Instant::now() + outage;
                    let (running_actions_manager, action_digest, store) =
                        fetch_setup(DOWNLOAD_TIMEOUT, |inner, digest| {
                            FlakyStore::until(inner, digest, ends, code)
                        })
                        .await?;
                    match refused {
                        Refused::Action => store.retarget(action_digest),
                        Refused::Command => store.retarget(command_digest),
                        Refused::Input => {}
                    }
                    let result = async {
                        let action = running_actions_manager
                            .create_and_add_action(
                                "test-worker".to_string(),
                                start_execute_for(
                                    action_digest,
                                    &OperationId::default().to_string(),
                                ),
                            )
                            .await?;
                        let action = action.prepare_action().await?;
                        action.cleanup().await
                    }
                    .await;
                    assert!(store.reads() >= 1, "{case}: the store was read");
                    if outage + LONGEST_PAUSE < DOWNLOAD_TIMEOUT {
                        result.map_err(|err| err.append(case.clone()))?;
                    } else if let Err(err) = result {
                        assert!(
                            err.to_string().contains(STORE_UNREACHABLE_ERROR_TIP),
                            "{case}: {err}"
                        );
                    } else {
                        assert!(
                            outage < DOWNLOAD_TIMEOUT,
                            "{case}: an outage this long cannot be waited out"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// A first attempt that fails after part of the tree is built (the
    /// subdirectory exists, the file in it does not) is cleared before the
    /// next, which stages the whole tree.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn prepare_action_restages_a_partly_built_tree() -> Result<(), Box<dyn core::error::Error>>
    {
        let (running_actions_manager, action_digest, store) = fetch_setup_tree(
            Duration::from_mins(10),
            None,
            true,
            ExecutionConfiguration::default(),
            |inner, digest| FlakyStore::new(inner, digest, 1, Code::Unavailable),
        )
        .await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let action = action.prepare_action().await?;
        assert_eq!(store.reads(), 2, "one refused read, then the one served");
        let work_directory = action.get_work_directory();
        assert_eq!(
            std::fs::read(format!("{work_directory}/sub/input.txt"))?,
            FETCH_SETUP_FILE_CONTENT
        );
        assert_eq!(
            std::fs::read(format!("{work_directory}/other.txt"))?,
            FETCH_SETUP_OTHER_CONTENT
        );
        action.cleanup().await?;
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    /// A kill that lands during the pause before the next attempt ends the
    /// prepare at once with `Aborted`, not at the end of the pause.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn a_kill_during_the_retry_pause_stops_prepare() -> Result<(), Box<dyn core::error::Error>>
    {
        let (running_actions_manager, action_digest, store) =
            fetch_setup(Duration::from_mins(10), |inner, digest| {
                FlakyStore::new(inner, digest, u64::MAX, Code::Unavailable)
            })
            .await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let action_directory = action.get_work_directory().clone();
        let started = tokio::time::Instant::now();
        // Attempts at 0 s and ~1 s; the 2 s pause after the second runs
        // until ~3 s, and the kill lands in the middle of it.
        let killer = {
            let manager = running_actions_manager.clone();
            let operation_id = operation_id.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                manager.kill_operation(&operation_id).await
            }
        };
        let (kill_res, prepare_res) = tokio::join!(killer, action.clone().prepare_action());
        kill_res?;
        let err = prepare_res.expect_err("a killed fetch must not complete");
        assert_eq!(err.code, Code::Aborted, "{err:?}");
        assert_eq!(store.reads(), 2, "{err:?}");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(2500),
            "the kill ended the pause early: {elapsed:?}"
        );
        action.cleanup().await?;
        assert!(
            !Path::new(&action_directory).exists(),
            "the work directory is gone after cleanup"
        );
        Ok(())
    }

    /// A missing input is not a store hiccup: it fails prepare at once, and
    /// the store is asked exactly once.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn prepare_action_does_not_retry_a_missing_input()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, store) =
            fetch_setup(Duration::from_mins(10), |inner, digest| {
                FlakyStore::new(inner, digest, u64::MAX, Code::NotFound)
            })
            .await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let started = tokio::time::Instant::now();
        let err = action
            .clone()
            .prepare_action()
            .await
            .expect_err("a missing input must fail prepare");
        assert_eq!(err.code, Code::NotFound, "{err:?}");
        assert_eq!(store.reads(), 1, "no retry of a missing input");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        action.cleanup().await?;
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    /// A store that never recovers is retried only while the download
    /// deadline leaves room for another attempt; then the last error comes
    /// back, naming the attempts, before the deadline itself fires.
    #[cfg(target_family = "unix")]
    async fn check_prepare_stops_retrying_at_the_download_deadline(
        code: Code,
    ) -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, store) =
            fetch_setup(Duration::from_secs(5), |inner, digest| {
                FlakyStore::new(inner, digest, u64::MAX, code)
            })
            .await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let action_directory = action.get_work_directory().clone();
        let started = tokio::time::Instant::now();
        let err = action
            .clone()
            .prepare_action()
            .await
            .expect_err("the store never recovers, prepare must fail");
        let elapsed = started.elapsed();
        // Attempts at 0 s, ~1 s and ~3 s; the 4 s pause after the third
        // would end past the 5 s deadline.
        assert_eq!(store.reads(), 3, "{err:?}");
        assert_ne!(err.code, Code::DeadlineExceeded, "{err:?}");
        assert!(err.to_string().contains("failed 3 time(s)"), "{err:?}");
        assert!(
            err.to_string().contains(STORE_UNREACHABLE_ERROR_TIP),
            "{err:?}"
        );
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        action.cleanup().await?;
        assert!(
            !Path::new(&action_directory).exists(),
            "the work directory is gone after cleanup"
        );
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn prepare_action_stops_retrying_at_the_download_deadline()
    -> Result<(), Box<dyn core::error::Error>> {
        check_prepare_stops_retrying_at_the_download_deadline(Code::Unavailable).await
    }

    // Characterize the current policy: the same input returning DataLoss
    // consumes the preparation retry window just like an unavailable store.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn prepare_action_stops_retrying_unchanged_data_loss_at_the_download_deadline()
    -> Result<(), Box<dyn core::error::Error>> {
        check_prepare_stops_retrying_at_the_download_deadline(Code::DataLoss).await
    }

    /// An action with its own timeout is not retried past it: the scheduler
    /// ends the action soon after that passes, so a window of ten minutes
    /// shrinks to the four seconds the action may take.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn prepare_action_stops_retrying_at_the_action_timeout()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, store) = fetch_setup_tree(
            Duration::from_mins(10),
            Some(Duration::from_secs(4)),
            false,
            ExecutionConfiguration::default(),
            |inner, digest| FlakyStore::new(inner, digest, u64::MAX, Code::Unavailable),
        )
        .await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let started = tokio::time::Instant::now();
        let err = action
            .clone()
            .prepare_action()
            .await
            .expect_err("the store never recovers, prepare must fail");
        let elapsed = started.elapsed();
        // Attempts at 0 s, under 1 s and under 3 s (each pause is shortened
        // by up to a quarter); the pause after the third is at least 3 s
        // and would end past the 4 s the action is allowed.
        assert_eq!(store.reads(), 3, "{err:?}");
        assert!(err.to_string().contains("failed 3 time(s)"), "{err:?}");
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
        action.cleanup().await?;
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    /// A kill that arrives while the results upload ends it at once with
    /// `Aborted`: a kill is acknowledged in every phase, not only while the
    /// command runs.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn upload_results_stops_on_a_kill() -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, store) =
            hung_fetch_setup(Duration::from_mins(1)).await?;
        // The fetch completes; the write of the results never does.
        store.hang_reads.store(false, Ordering::Release);
        store.hang_updates.store(true, Ordering::Release);
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let action_directory = action.get_work_directory().clone();
        let started = std::time::Instant::now();
        let killer = {
            let manager = running_actions_manager.clone();
            let operation_id = operation_id.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                manager.kill_operation(&operation_id).await
            }
        };
        let (kill_res, upload_res) = tokio::join!(killer, async {
            action
                .clone()
                .prepare_action()
                .await?
                .execute()
                .await?
                .upload_results()
                .await
        });
        kill_res?;
        let err = upload_res.expect_err("a killed upload must not complete");
        assert_eq!(err.code, Code::Aborted, "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "took {:?}",
            started.elapsed()
        );
        action.cleanup().await?;
        assert!(!Path::new(&action_directory).exists());
        Ok(())
    }

    /// Runs `script` declaring `outputs` on a manager whose slow store
    /// refuses the first `refusals` uploads of `digest` with `code`, then
    /// uploads its results. Returns the result and the store.
    #[cfg(target_family = "unix")]
    async fn upload_against_refusals(
        script: &str,
        outputs: &[&str],
        digest: DigestInfo,
        refusals: u64,
        code: Code,
        max_upload_timeout: Duration,
    ) -> Result<(Result<ActionResult, Error>, Arc<FlakyStore>), Error> {
        let flaky = FlakyStore::new(MemoryStore::new(&MemorySpec::default()), digest, 0, code);
        let (running_actions_manager, cas_store) =
            manager_over(Store::new(flaky.clone()), max_upload_timeout).await?;
        let action = executed_action(
            &running_actions_manager,
            &cas_store,
            script.to_string(),
            outputs,
        )
        .await?;
        flaky.refuse_updates(refusals);
        let result = match action.clone().upload_results().await {
            Ok(action) => action.get_finished_result().await,
            Err(err) => Err(err),
        };
        action.cleanup().await?;
        Ok((result, flaky))
    }

    /// One MiB of zeros: many chunks, so a refusal leaves most of it unread.
    #[cfg(target_family = "unix")]
    const REFUSED_FILE_SIZE: usize = 1 << 20;

    #[cfg(target_family = "unix")]
    fn refused_file_digest() -> DigestInfo {
        compute_buf_digest(
            &vec![0u8; REFUSED_FILE_SIZE],
            &mut DigestHasherFunc::Sha256.hasher(),
        )
    }

    /// An output the CAS took part of and then refused, as one out of
    /// transfer budget does with `Unavailable`, is sent again whole from
    /// the file, and the action completes once instead of failing to the
    /// scheduler to be run again.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn an_output_the_cas_refused_is_uploaded_again_from_the_file()
    -> Result<(), Box<dyn core::error::Error>> {
        let digest = refused_file_digest();
        let (result, flaky) = upload_against_refusals(
            &format!("head -c {REFUSED_FILE_SIZE} /dev/zero > out.bin"),
            &["out.bin"],
            digest,
            2,
            Code::Unavailable,
            Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
        )
        .await?;
        let result = result?;
        assert_eq!(flaky.refusals_left(), 0, "both refusals were met");
        assert_eq!(result.output_files.len(), 1, "{result:?}");
        assert_eq!(result.output_files[0].digest, digest);
        let stored = flaky.inner.get_part_unchunked(digest, 0, None).await?;
        assert!(
            stored.len() == REFUSED_FILE_SIZE && stored.iter().all(|byte| *byte == 0),
            "the retry sent the whole file"
        );
        Ok(())
    }

    /// Captured output is sent again the same way.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn captured_output_the_cas_refused_is_uploaded_again()
    -> Result<(), Box<dyn core::error::Error>> {
        const STDOUT: &[u8] = b"refused once\n";
        let digest = compute_buf_digest(STDOUT, &mut DigestHasherFunc::Sha256.hasher());
        let (result, flaky) = upload_against_refusals(
            "echo refused once",
            &[],
            digest,
            1,
            Code::Unavailable,
            Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
        )
        .await?;
        let result = result?;
        assert_eq!(flaky.refusals_left(), 0, "the refusal was met");
        assert_eq!(result.stdout_digest, digest);
        assert_eq!(
            flaky.inner.get_part_unchunked(digest, 0, None).await?,
            Bytes::from_static(STDOUT)
        );
        Ok(())
    }

    /// An upload the CAS refuses for good is not sent again, and fails with
    /// the store's code, not that of the pipe the refusal broke.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn an_upload_refused_for_good_fails_with_the_stores_code()
    -> Result<(), Box<dyn core::error::Error>> {
        let (result, flaky) = upload_against_refusals(
            &format!("head -c {REFUSED_FILE_SIZE} /dev/zero > out.bin"),
            &["out.bin"],
            refused_file_digest(),
            1,
            Code::InvalidArgument,
            Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
        )
        .await?;
        let err = result.expect_err("a second attempt would have been taken");
        assert_eq!(err.code, Code::InvalidArgument, "{err:?}");
        assert_eq!(flaky.refusals_left(), 0);
        Ok(())
    }

    /// A CAS that keeps refusing is tried again only while
    /// `max_upload_timeout` leaves room for another attempt. The upload then
    /// fails with the store's code, before the timeout would, saying the
    /// worker could not reach its store.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn an_upload_refused_until_the_upload_timeout_fails_short_of_it()
    -> Result<(), Box<dyn core::error::Error>> {
        let (result, flaky) = upload_against_refusals(
            &format!("head -c {REFUSED_FILE_SIZE} /dev/zero > out.bin"),
            &["out.bin"],
            refused_file_digest(),
            u64::MAX,
            Code::Unavailable,
            Duration::from_secs(3),
        )
        .await?;
        let err = result.expect_err("every attempt is refused");
        assert_eq!(err.code, Code::Unavailable, "{err:?}");
        assert!(err.to_string().contains("max_upload_timeout"), "{err:?}");
        assert!(
            err.to_string().contains(STORE_UNREACHABLE_ERROR_TIP),
            "{err:?}"
        );
        assert!(u64::MAX - flaky.refusals_left() >= 2, "it was retried");
        Ok(())
    }

    /// A manager whose uploads to the slow store wait at a gate, with its
    /// CAS. The gate is the slow store: the manager insists on a filesystem
    /// fast store, and an upload is not done until both sides have it.
    #[cfg(target_family = "unix")]
    async fn gated_manager() -> Result<
        (
            Arc<RunningActionsManagerImpl>,
            Arc<GatedStore>,
            Arc<FastSlowStore>,
        ),
        Error,
    > {
        let gated = GatedStore::new(MemoryStore::new(&MemorySpec::default()));
        let (running_actions_manager, cas_store) = manager_over(
            Store::new(gated.clone()),
            Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
        )
        .await?;
        Ok((running_actions_manager, gated, cas_store))
    }

    /// A manager whose CAS has a filesystem fast store over `slow`, with
    /// that CAS.
    #[cfg(target_family = "unix")]
    async fn manager_over(
        slow: Store,
        max_upload_timeout: Duration,
    ) -> Result<(Arc<RunningActionsManagerImpl>, Arc<FastSlowStore>), Error> {
        let fast_config = FilesystemSpec {
            content_path: make_temp_path("content_path"),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: None,
            ..Default::default()
        };
        let fast_store: Arc<FilesystemStore> = FilesystemStore::new(&fast_config).await?;
        let cas_store = FastSlowStore::new(
            &FastSlowSpec {
                fast: StoreSpec::Filesystem(fast_config),
                slow: StoreSpec::Memory(MemorySpec::default()),
                fast_direction: StoreDirection::default(),
                slow_direction: StoreDirection::default(),
                bypass_dedup_threshold_bytes: 0,
                has_slow_write_wait_timeout_s: 0,
                leader_inactivity_timeout_s: 0,
            },
            Store::new(fast_store),
            slow,
        );
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout,
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        Ok((running_actions_manager, cas_store))
    }

    /// Runs `script` under `sh` as an action declaring `outputs`, through
    /// `execute`, leaving its upload to the caller.
    #[cfg(target_family = "unix")]
    async fn executed_action(
        running_actions_manager: &Arc<RunningActionsManagerImpl>,
        cas_store: &Arc<FastSlowStore>,
        script: String,
        outputs: &[&str],
    ) -> Result<Arc<RunningActionImpl>, Error> {
        const WORKER_ID: &str = "foo_worker_id";
        let command = Command {
            arguments: vec!["sh".to_string(), "-c".to_string(), script],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            output_paths: outputs.iter().map(ToString::to_string).collect(),
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?
            .prepare_action()
            .and_then(RunningAction::execute)
            .await
    }

    /// Runs `actions` actions that each write eight directories of
    /// thirty-two files, then uploads them all through one gate on one
    /// manager. Returns the most uploads seen at the gate at once, after
    /// waiting for at least `reach` there.
    #[cfg(target_family = "unix")]
    async fn peak_uploads_at_the_gate(actions: u64, reach: u64) -> Result<u64, Error> {
        const DIRS: u64 = 8;
        const FILES_PER_DIR: u64 = 32;
        let (running_actions_manager, gated, cas_store) = gated_manager().await?;
        let mut executed = Vec::new();
        for tag in 0..actions {
            // Every file's content is unique, so none is skipped as a
            // duplicate. Inputs are fetched and the command runs with the
            // gate open; the uploads then pile up against it.
            executed.push(
                executed_action(
                    &running_actions_manager,
                    &cas_store,
                    format!(
                        "for d in $(seq {DIRS}); do mkdir -p out/d$d; for f in $(seq {FILES_PER_DIR}); do echo {tag}-$d-$f > out/d$d/f$f; done; done"
                    ),
                    &["out"],
                )
                .await?,
            );
        }
        gated.set_open(false);
        let uploads: Vec<_> = executed
            .into_iter()
            .map(|action| nativelink_util::spawn!("gated_upload", action.upload_results()))
            .collect();
        let filled = async {
            while gated.in_flight() < reach {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), filled)
            .await
            .expect("the uploads should reach the bound");
        // Anything more that could be in flight arrives in this window.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let peak_at_gate = gated.in_flight();
        gated.set_open(true);
        for upload in uploads {
            let running_action_impl = upload.await.map_err(|e| make_input_err!("{e}"))??;
            let result = running_action_impl.clone().get_finished_result().await?;
            running_action_impl.cleanup().await?;
            assert_eq!(result.exit_code, 0);
            assert_eq!(result.output_folders.len(), 1);
        }
        assert_eq!(running_actions_manager.free_uploads(), 64);
        Ok(peak_at_gate.max(gated.max_in_flight()))
    }

    /// The upload pool holds each registered slot's share, 64 at the least,
    /// and does not shrink while uploads may hold its permits.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn the_upload_pool_grows_with_the_slots() -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, _gated, _cas_store) = gated_manager().await?;
        assert_eq!(running_actions_manager.free_uploads(), 64);
        running_actions_manager.registered_slots(2);
        assert_eq!(running_actions_manager.free_uploads(), 64);
        running_actions_manager.registered_slots(32);
        assert_eq!(running_actions_manager.free_uploads(), 512);
        running_actions_manager.registered_slots(8);
        assert_eq!(running_actions_manager.free_uploads(), 512);
        Ok(())
    }

    /// One action's output tree has at most its own share of the worker's
    /// upload permits open, across the whole tree rather than per
    /// directory: eight directories of thirty-two files never have more
    /// than sixteen files (plus stdout and stderr, which hold none) at the
    /// gate. Per-directory bounds would have all 256 open together.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn output_uploads_share_one_open_file_bound() -> Result<(), Box<dyn core::error::Error>> {
        const BOUND: u64 = 16;
        let peak = peak_uploads_at_the_gate(1, BOUND).await?;
        assert!(
            (BOUND..=BOUND + 2).contains(&peak),
            "{peak} at the gate at most, for one action bounded at {BOUND}"
        );
        Ok(())
    }

    /// Actions uploading together share the worker's one pool: five
    /// actions, each allowed sixteen files, never have more than the
    /// pool's sixty-four open between them (plus each one's stdout and
    /// stderr).
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn uploads_share_one_worker_wide_pool() -> Result<(), Box<dyn core::error::Error>> {
        const ACTIONS: u64 = 5;
        const POOL: u64 = 64;
        let peak = peak_uploads_at_the_gate(ACTIONS, POOL).await?;
        assert!(
            (POOL..=POOL + 2 * ACTIONS).contains(&peak),
            "{peak} at the gate at most, for {ACTIONS} actions sharing a pool of {POOL}"
        );
        Ok(())
    }

    /// The backlog counts what the upload has reached, with no pass over
    /// the outputs first: while uploads wait at the gate, a directory of a
    /// hundred files counts no more than the fan-out of 64 has reached.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn the_backlog_counts_only_files_the_upload_has_reached()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, gated, cas_store) = gated_manager().await?;
        let action = executed_action(
            &running_actions_manager,
            &cas_store,
            "mkdir out && for i in $(seq 100); do printf '%01000d' $i > out/f$i; done".to_string(),
            &["out"],
        )
        .await?;
        gated.set_open(false);
        let upload = nativelink_util::spawn!("held_upload", action.upload_results());
        tokio::time::timeout(Duration::from_secs(30), async {
            while gated.in_flight() < 16 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| make_input_err!("the uploads never reached the gate"))?;
        let counted = running_actions_manager.upload_backlog_bytes().unwrap_or(0);
        assert!(
            counted > 0 && counted <= 64 * 1_000,
            "{counted} bytes counted of 100,000, while at most 64 files were reached"
        );
        gated.set_open(true);
        let action = upload.await.map_err(|e| make_input_err!("{e}"))??;
        action.cleanup().await?;
        assert_eq!(running_actions_manager.upload_backlog_bytes(), Some(0));
        Ok(())
    }

    /// Without a cgroup leaf nothing shows that every process ended, so the
    /// action does not say so.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn an_action_without_a_leaf_does_not_say_its_processes_ended()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, _gated, cas_store) = gated_manager().await?;
        let action = executed_action(
            &running_actions_manager,
            &cas_store,
            "true".to_string(),
            &[],
        )
        .await?;
        assert!(!action.processes_ended());
        action.upload_results().await?.cleanup().await?;
        Ok(())
    }

    /// The upload backlog counts each output file the upload reaches: one
    /// the CAS already holds comes off at once, the rest as each uploads,
    /// and whatever is left when the upload ends, finished or killed, leaves
    /// the worker's total. A relative symlink holds no bytes.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn the_upload_backlog_counts_outputs_and_drains()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, gated, cas_store) = gated_manager().await?;
        // The 500 bytes of `top` are in the CAS already.
        cas_store
            .update_oneshot(
                DigestInfo::try_new(
                    "7c6f8c01dedcb774f794755b54de21d9f6cfe53ee742a4f0d43edc339831acbb",
                    500,
                )?,
                Bytes::from(vec![b'c'; 500]),
            )
            .await?;
        let finishing = executed_action(
            &running_actions_manager,
            &cas_store,
            "mkdir out && head -c 1000 /dev/zero | tr '\\0' a > out/a && \
             head -c 3000 /dev/zero | tr '\\0' b > out/b && \
             head -c 500 /dev/zero | tr '\\0' c > top && ln -s top link"
                .to_string(),
            &["out", "top", "link"],
        )
        .await?;
        let killed = executed_action(
            &running_actions_manager,
            &cas_store,
            "head -c 2000 /dev/zero | tr '\\0' d > big".to_string(),
            &["big"],
        )
        .await?;
        let killed_operation_id = killed.get_operation_id().clone();
        assert_eq!(running_actions_manager.upload_backlog_bytes(), Some(0));

        gated.set_open(false);
        let finishing = nativelink_util::spawn!("finishing_upload", finishing.upload_results());
        let killed = nativelink_util::spawn!("killed_upload", killed.upload_results());
        let counted = async {
            while running_actions_manager.upload_backlog_bytes() != Some(4_000 + 2_000) {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), counted)
            .await
            .map_err(|_| {
                make_input_err!(
                    "backlog {:?}, expected the outputs less what the CAS held",
                    running_actions_manager.upload_backlog_bytes()
                )
            })?;

        running_actions_manager
            .kill_operation(&killed_operation_id)
            .await?;
        let err = killed
            .await
            .map_err(|e| make_input_err!("{e}"))?
            .expect_err("a killed upload must not complete");
        assert_eq!(err.code, Code::Aborted, "{err:?}");
        assert_eq!(running_actions_manager.upload_backlog_bytes(), Some(4_000));

        gated.set_open(true);
        let finished = finishing.await.map_err(|e| make_input_err!("{e}"))??;
        assert_eq!(running_actions_manager.upload_backlog_bytes(), Some(0));
        finished.cleanup().await?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn action_writing_past_its_disk_reservation_is_killed()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    persistent_workers: PersistentWorkersSettings::default(),
                    resource_enforcement: Some(ResourceEnforcement {
                        memory: None,
                        disk_property_name: Some("disk_kb".to_string()),
                        disk_soft: true,
                        disk_headroom_percent: 20,
                        pressure_kill: None,
                    }),
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                // Thirty MiB of its own under the action directory, then a
                // long sleep: a disk sample sees it past the reservation.
                "dd if=/dev/zero of=fill.bin bs=1M count=30 status=none; sleep 60".to_string(),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        // The client tagged nothing; the reservation arrives the way a hint or
        // cold start does, on the scheduler's StartExecute, not on the Action.
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    // 1 MiB of disk reserved: thirty MiB written is far past
                    // it with 20% headroom.
                    platform: Some(Platform {
                        properties: vec![Property {
                            name: "disk_kb".into(),
                            value: "1024".into(),
                        }],
                    }),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let started = std::time::Instant::now();
        let result = run_action(running_action_impl.clone()).await?;
        let err = result
            .error
            .expect("an action over its reservation must fail with an error");
        assert_eq!(err.code, Code::FailedPrecondition, "{err}");
        assert!(
            err.to_string().contains("disk reservation"),
            "error should name the reservation: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the worker should have killed the action at a disk sample, long before its sleep ended"
        );
        // The measurement says what happened and what it was measured against.
        let usage = running_action_impl
            .resource_usage()
            .expect("usage is reported for every executed action");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledDisk as i32,
            "{usage:?}"
        );
        assert!(usage.enforced, "the worker's own limit ended it: {usage:?}");
        // The sample that ended it caught the write in progress, so the
        // figure is whatever had landed by then: past the reservation, not
        // necessarily the whole thirty MiB.
        assert!(
            usage.peak_disk_kb > 1024,
            "the measurement should carry what the action had written: {usage:?}"
        );
        Ok(())
    }

    /// Only what the action wrote counts: files modified at or after the
    /// directory's stamp, taken from the filesystem's own clock, which on
    /// Linux lags the wall clock by a tick. An input materialized before it, hard-linked or copied and
    /// whatever its link count now, keeps its earlier time and is not
    /// counted; nor are a symlink or the directories' own blocks.
    #[cfg(target_family = "unix")]
    #[test]
    fn directory_disk_kb_counts_written_files_by_time_and_private_ones_by_links() {
        let dir = tempfile::tempdir().unwrap();
        let before = SystemTime::now() - Duration::from_secs(90);
        // An input with one link, as after the store evicted its blob, and
        // one with two: both older than the action, both left out.
        let input = dir.path().join("input.bin");
        std::fs::write(&input, vec![0u8; 64 * 1024]).unwrap();
        std::fs::File::open(&input)
            .unwrap()
            .set_modified(before)
            .unwrap();
        let linked = dir.path().join("linked.bin");
        std::fs::write(&linked, vec![0u8; 64 * 1024]).unwrap();
        std::fs::File::open(&linked)
            .unwrap()
            .set_modified(before)
            .unwrap();
        std::fs::hard_link(&linked, dir.path().join("linked-2.bin")).unwrap();
        let since =
            nativelink_worker::running_actions_manager::directory_stamp(dir.path()).unwrap();
        let own = dir.path().join("own.bin");
        std::fs::write(&own, vec![0u8; 64 * 1024]).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(
            dir.path().join("sub").join("deep.bin"),
            vec![0u8; 32 * 1024],
        )
        .unwrap();
        std::os::unix::fs::symlink(&own, dir.path().join("own-symlink")).unwrap();
        let sample =
            nativelink_worker::running_actions_manager::directory_disk_kb(dir.path(), since);
        let kb = sample.written_kb;
        assert!(
            (90..=100).contains(&kb),
            "own 64 KiB plus deep 32 KiB, not the inputs: {kb} KiB"
        );
        // Held beyond the store: the one-link input as well, not the linked one.
        assert!(
            (150..=170).contains(&sample.private_kb),
            "written plus the 64 KiB single-link input: {} KiB",
            sample.private_kb
        );
    }

    /// A timed-out action gets SIGTERM first and keeps what it printed;
    /// SIGKILL follows only when it ignores the grace period. Linux only:
    /// the worker signals the process group, which only Linux sets up.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn timed_out_action_gets_a_grace_period_and_keeps_its_output()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    persistent_workers: PersistentWorkersSettings::default(),
                    kill_grace: Duration::from_secs(5),
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                // The namespaced stub turns SIGTERM into SIGKILL for its child,
                // so the grace period is only observable without it.
                #[cfg(target_os = "linux")]
                use_namespaces: nativelink_worker::running_actions_manager::UseNamespaces::No,
            })?);
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo partial; trap 'echo cleaned > cleanup.marker; exit 3' TERM; while :; do sleep 0.1; done"
                    .to_string(),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            timeout: Some(prost_types::Duration {
                seconds: 1,
                nanos: 0,
            }),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let running_action = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;
        let started = std::time::Instant::now();
        let running_action = running_action.prepare_action().await?.execute().await?;
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "the shell exits on SIGTERM, so the grace period should not run out"
        );
        // The trap ran, so SIGTERM arrived before any SIGKILL.
        let action_directory = std::fs::read_dir(&root_action_directory)?
            .filter_map(Result::ok)
            .find(|entry| entry.path().is_dir())
            .expect("the action directory exists until cleanup")
            .path();
        assert!(
            action_directory.join("work/cleanup.marker").exists(),
            "the shell's TERM trap should have written its marker"
        );
        let running_action = running_action.upload_results().await?;
        let usage = running_action
            .resource_usage()
            .expect("usage is reported for every executed action");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledTimeout as i32,
            "{usage:?}"
        );
        assert!(!usage.enforced, "{usage:?}");
        assert!(usage.wall_time_ms >= 900, "{usage:?}");
        let result = running_action.clone().get_finished_result().await?;
        running_action.cleanup().await?;
        let err = result
            .error
            .as_ref()
            .expect("a timed-out action carries the error");
        assert_eq!(err.code, Code::DeadlineExceeded, "{err}");
        // The shell left through its trap, not through SIGKILL.
        assert_eq!(result.exit_code, 3, "{result:?}");
        // What it printed before the kill was uploaded, not dropped.
        let partial = compute_buf_digest(b"partial\n", &mut DigestHasherFunc::Sha256.hasher());
        assert_eq!(result.stdout_digest, partial, "{result:?}");
        assert!(
            cas_store
                .as_pin()
                .has(StoreKey::Digest(partial))
                .await?
                .is_some(),
            "the killed action's stdout should be in CAS"
        );
        Ok(())
    }

    /// An action that exits leaving a process behind holding its stdout
    /// finishes when it exits, with what it printed, instead of sitting
    /// there until its timeout. On Linux the straggler is killed with the
    /// group; elsewhere the drain deadline ends the wait.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn an_action_that_leaves_a_process_on_its_pipes_still_finishes()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        // The sleep inherits stdout and would hold it for a minute.
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo partial; sleep 60 & exit 0".to_string(),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            timeout: Some(prost_types::Duration {
                seconds: 60,
                nanos: 0,
            }),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;
        let started = std::time::Instant::now();
        let result = run_action(running_action_impl).await?;
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the action waited on the straggler: {:?}",
            started.elapsed()
        );
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert!(result.error.is_none(), "{:?}", result.error);
        let stdout = slow_store
            .as_ref()
            .get_part_unchunked(result.stdout_digest, 0, None)
            .await?;
        assert_eq!(stdout, "partial\n", "what it printed is kept");
        Ok(())
    }

    /// Each action gets its own `TMPDIR` under its action directory.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn set_tmpdir_gives_each_action_its_own_directory()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    persistent_workers: PersistentWorkersSettings::default(),
                    set_tmpdir: true,
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "touch \"$TMPDIR/probe\" && printf %s \"$TMPDIR\" > out.txt".to_string(),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            output_paths: vec!["out.txt".to_string()],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;
        let result = run_action(running_action_impl.clone()).await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        let tmpdir = slow_store
            .as_ref()
            .get_part_unchunked(result.output_files[0].digest, 0, None)
            .await?;
        let tmpdir = String::from_utf8(tmpdir.to_vec())?;
        assert!(
            tmpdir.starts_with(&root_action_directory) && tmpdir.ends_with("/tmp"),
            "TMPDIR should sit under the action directory, got {tmpdir}"
        );
        let usage = running_action_impl
            .resource_usage()
            .expect("usage is reported for every executed action");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::Completed as i32,
            "{usage:?}"
        );
        Ok(())
    }

    /// The outcome names who ended the action: the worker's own kills by
    /// reason, a SIGKILL near the memory limit as the kernel, anything else
    /// from outside.
    #[nativelink_test]
    async fn outcome_classification() -> Result<(), Box<dyn core::error::Error>> {
        const SIGKILL: i32 = 9;
        const SIGTERM: i32 = 15;
        assert_eq!(
            classify_outcome(None, None, 900, Some(1000)),
            (ResourceOutcome::Completed, false)
        );
        assert_eq!(
            classify_outcome(Some(KillReason::Memory), None, 0, None),
            (ResourceOutcome::KilledMemory, true)
        );
        assert_eq!(
            classify_outcome(Some(KillReason::Timeout), Some(SIGKILL), 999, Some(1000)),
            (ResourceOutcome::KilledTimeout, false)
        );
        assert_eq!(
            classify_outcome(Some(KillReason::External), Some(SIGTERM), 0, None),
            (ResourceOutcome::KilledExternal, false)
        );
        // The kernel's SIGKILL within 10% of the limit is an OOM kill.
        assert_eq!(
            classify_outcome(None, Some(SIGKILL), 900, Some(1000)),
            (ResourceOutcome::KilledMemory, false)
        );
        assert_eq!(
            classify_outcome(None, Some(SIGKILL), 899, Some(1000)),
            (ResourceOutcome::KilledExternal, false)
        );
        // No yardstick, no verdict.
        assert_eq!(
            classify_outcome(None, Some(SIGKILL), 900, None),
            (ResourceOutcome::KilledExternal, false)
        );
        assert_eq!(
            classify_outcome(None, Some(SIGTERM), 1000, Some(1000)),
            (ResourceOutcome::KilledExternal, false)
        );
        Ok(())
    }

    /// With no cap configured the worker still keeps only a few MiB of an
    /// action's output in memory: the rest is on disk by the time the
    /// command has ended, and the result carries all of it.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn output_is_capped_by_default() -> Result<(), Box<dyn core::error::Error>> {
        const OUTPUT_BYTES: usize = 5_000_000;
        let (_, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("head -c {OUTPUT_BYTES} /dev/zero | tr '\\0' a"),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action_digest = serialize_and_upload_message(
            &Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            },
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let action = action.prepare_action().await?.execute().await?;
        let spill = Path::new(&root_action_directory)
            .join(operation_id.to_string())
            .join("nativelink.stdout");
        assert_eq!(
            std::fs::metadata(&spill)
                .map(|metadata| metadata.len())
                .ok(),
            Some(OUTPUT_BYTES as u64),
            "{} holds the output",
            spill.display()
        );
        let action = action.upload_results().await?;
        let result = action.clone().get_finished_result().await?;
        action.cleanup().await?;
        assert_eq!(result.exit_code, 0);
        let stdout = slow_store
            .as_ref()
            .get_part_unchunked(result.stdout_digest, 0, None)
            .await?;
        assert_eq!(stdout.len(), OUTPUT_BYTES);
        assert!(stdout.iter().all(|b| *b == b'a'), "the output is intact");
        Ok(())
    }

    /// Output past the cap spills to disk and is uploaded whole; the worker
    /// keeps only the cap in memory.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn output_past_the_cap_spills_to_disk_and_uploads_whole()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        const OUTPUT_BYTES: usize = 3_000_000;
        let (_, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 1_000_000,
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "head -c {OUTPUT_BYTES} /dev/zero | tr '\\0' a; head -c 100 /dev/zero | tr '\\0' b >&2"
                ),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;
        let result = run_action(running_action_impl).await?;
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout_digest.size_bytes(), OUTPUT_BYTES as u64);
        let stdout = slow_store
            .as_ref()
            .get_part_unchunked(result.stdout_digest, 0, None)
            .await?;
        assert_eq!(stdout.len(), OUTPUT_BYTES);
        assert!(
            stdout.iter().all(|b| *b == b'a'),
            "spilled output should be intact"
        );
        assert_eq!(
            result.stderr_digest.size_bytes(),
            100,
            "small stderr stays in memory"
        );
        Ok(())
    }

    /// The log excerpt of a failed command is cut by bytes: through a
    /// multibyte character it ends in U+FFFD instead of panicking, and
    /// bytes that were never text are shown the same way.
    #[nativelink_test]
    async fn log_excerpt_cuts_multibyte_output_safely() -> Result<(), Box<dyn core::error::Error>> {
        let text = "héllo wörld";
        assert_eq!(log_excerpt(text.as_bytes(), 2), "h\u{FFFD}");
        assert_eq!(log_excerpt(text.as_bytes(), 3), "hé");
        assert_eq!(log_excerpt(text.as_bytes(), 1000), text);
        assert_eq!(log_excerpt(&[0xff, b'a'], 1000), "\u{FFFD}a");
        assert_eq!(log_excerpt(b"", 1000), "");
        Ok(())
    }

    /// A directory under the action root that no running action owns and
    /// The sweep visits a directory whose operation is already marked as
    /// cleaning (its own cleanup is running). Taking the mark a second time
    /// must hand back `None`, not a guard built under the lock and dropped
    /// there, which deadlocked the runtime thread on its own mutex.
    #[nativelink_test]
    async fn orphan_sweep_skips_a_directory_already_being_cleaned_without_deadlocking()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::ZERO,
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let operation_id = OperationId::default();
        fs::create_dir_all(format!("{root_action_directory}/{operation_id}")).await?;
        let held = running_actions_manager
            .perform_cleanup(operation_id.clone())
            .expect("first mark is granted");
        // The second mark and the sweep on their own thread: a deadlock
        // blocks that thread, not this one, and the wait turns it into a
        // failure instead of a hung test.
        let (tx, rx) = std::sync::mpsc::channel();
        let manager = running_actions_manager.clone();
        let marked_operation_id = operation_id.clone();
        std::thread::spawn(move || {
            let second_mark = manager.perform_cleanup(marked_operation_id).is_some();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let swept = runtime.block_on(manager.sweep_orphaned_directories());
            drop(tx.send((second_mark, swept.map_err(|e| e.to_string()))));
        });
        let (second_mark, swept) = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the second cleanup mark deadlocked on its own lock");
        assert!(!second_mark, "a mark already held is not granted again");
        assert_eq!(
            swept,
            Ok(0),
            "a directory being cleaned is left to its cleanup"
        );
        assert!(
            Path::new(&format!("{root_action_directory}/{operation_id}")).exists(),
            "the sweep must not remove a directory being cleaned"
        );
        drop(held);
        assert_eq!(
            running_actions_manager.sweep_orphaned_directories().await?,
            1,
            "once the mark is released the settled directory is an orphan"
        );
        Ok(())
    }

    /// A manager with a root directory, a cleanup wait of two seconds and no
    /// directory cache.
    async fn manager_for_cleanup_tests(
        root_action_directory: &str,
    ) -> Result<(Arc<RunningActionsManagerImpl>, Arc<MemoryStore>), Box<dyn core::error::Error>>
    {
        let (_, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.to_string(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(2),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        Ok((running_actions_manager, slow_store))
    }

    async fn empty_action_digest(
        store: &Arc<MemoryStore>,
    ) -> Result<DigestInfo, Box<dyn core::error::Error>> {
        let command_digest = serialize_and_upload_message(
            &Command::default(),
            store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        Ok(serialize_and_upload_message(
            &Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            },
            store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?)
    }

    fn start_execute_with(action_digest: DigestInfo, operation_id: &OperationId) -> StartExecute {
        StartExecute {
            request_metadata: None,
            execute_request: Some(ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            }),
            operation_id: operation_id.to_string(),
            ..Default::default()
        }
    }

    /// An action's cleanup waits for a held mark (the sweep's, a retry's)
    /// and then cleans; it does not step aside and leave its entries behind.
    #[nativelink_test]
    async fn cleanup_waits_for_a_held_mark_then_cleans() -> Result<(), Box<dyn core::error::Error>>
    {
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let (running_actions_manager, store) =
            manager_for_cleanup_tests(&root_action_directory).await?;
        let action_digest = empty_action_digest(&store).await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_with(action_digest, &operation_id),
            )
            .await?;
        let action_directory = format!("{root_action_directory}/{operation_id}");
        assert!(Path::new(&action_directory).exists());
        let held = running_actions_manager
            .perform_cleanup(operation_id.clone())
            .expect("the mark is free");
        let mut cleanup = tokio::spawn(action.cleanup());
        tokio::select! {
            _ = &mut cleanup => panic!("cleanup ran while the mark was held"),
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        assert!(
            Path::new(&action_directory).exists(),
            "nothing is removed while the mark is held"
        );
        drop(held);
        tokio::time::timeout(Duration::from_secs(5), cleanup)
            .await
            .expect("cleanup did not resume when the mark was released")??;
        assert!(
            !Path::new(&action_directory).exists(),
            "the directory goes once cleanup runs"
        );
        // The manager entry went with it: nothing for kill_all to wait on.
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    /// A retry removes the stale directory of its earlier attempt only with
    /// the mark held, so it waits while the sweep (or anyone) holds it and
    /// never races a removal of the same tree.
    #[nativelink_test]
    async fn retry_waits_for_the_mark_before_removing_a_stale_directory()
    -> Result<(), Box<dyn core::error::Error>> {
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let (running_actions_manager, store) =
            manager_for_cleanup_tests(&root_action_directory).await?;
        let action_digest = empty_action_digest(&store).await?;
        let operation_id = OperationId::default();
        let stale = format!("{root_action_directory}/{operation_id}");
        fs::create_dir_all(&stale).await?;
        tokio::fs::write(format!("{stale}/left-behind"), b"x").await?;
        let held = running_actions_manager
            .perform_cleanup(operation_id.clone())
            .expect("the mark is free");
        let manager = running_actions_manager.clone();
        let start_execute = start_execute_with(action_digest, &operation_id);
        let mut retry = tokio::spawn(async move {
            manager
                .create_and_add_action("w".to_string(), start_execute)
                .await
        });
        tokio::select! {
            _ = &mut retry => panic!("the retry proceeded while the mark was held"),
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        assert!(
            Path::new(&format!("{stale}/left-behind")).exists(),
            "the stale tree is untouched while the mark is held"
        );
        drop(held);
        let action = tokio::time::timeout(Duration::from_secs(5), retry)
            .await
            .expect("the retry did not proceed once the mark was released")??;
        assert!(
            !Path::new(&format!("{stale}/left-behind")).exists(),
            "the stale tree was replaced by the retry's fresh directory"
        );
        action.cleanup().await?;
        Ok(())
    }

    /// that has settled is removed by the sweep; a running action's is kept.
    #[nativelink_test]
    async fn orphan_sweep_removes_settled_unowned_directories()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                // Zero: anything unowned counts as settled at once.
                max_cleanup_wait: Duration::ZERO,
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let stray = format!("{root_action_directory}/{}", OperationId::default());
        fs::create_dir_all(&stray).await?;
        let stray_file = format!("{root_action_directory}/{}", OperationId::default());
        tokio::fs::write(&stray_file, b"x").await?;
        // Settled and unowned, but not named for an operation: a cache, a
        // mount or an operator's files under the work directory.
        let foreign = format!("{root_action_directory}/directory_cache");
        fs::create_dir_all(&foreign).await?;
        tokio::fs::write(format!("{foreign}/kept"), b"x").await?;
        let not_canonical = format!(
            "{root_action_directory}/{}",
            OperationId::default().to_string().to_uppercase()
        );
        fs::create_dir_all(&not_canonical).await?;

        assert_eq!(
            running_actions_manager.sweep_orphaned_directories().await?,
            1
        );
        assert!(!Path::new(&stray).exists(), "the orphan should be gone");
        assert!(
            Path::new(&stray_file).exists(),
            "files are not the sweep's business"
        );
        assert!(
            Path::new(&format!("{foreign}/kept")).exists(),
            "a directory not named for an operation is not the sweep's business"
        );
        assert!(
            Path::new(&not_canonical).exists(),
            "nor is one this worker would not have named that way"
        );
        assert_eq!(
            running_actions_manager.sweep_orphaned_directories().await?,
            0
        );
        Ok(())
    }

    /// A symlink under the action root is not an action directory, whatever
    /// it points at: the sweep neither follows it nor removes it.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn orphan_sweep_leaves_symlinks_alone() -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::ZERO,
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        // A settled directory outside the root, reachable through a symlink
        // inside it, next to a real orphan.
        let elsewhere = make_temp_path("elsewhere");
        fs::create_dir_all(&elsewhere).await?;
        tokio::fs::write(format!("{elsewhere}/kept"), b"x").await?;
        let link = format!("{root_action_directory}/a-link");
        tokio::fs::symlink(&elsewhere, &link).await?;
        let orphan = format!("{root_action_directory}/{}", OperationId::default());
        fs::create_dir_all(&orphan).await?;

        assert_eq!(
            running_actions_manager.sweep_orphaned_directories().await?,
            1
        );
        assert!(!Path::new(&orphan).exists(), "the orphan should be gone");
        assert!(
            Path::new(&link).symlink_metadata().is_ok(),
            "the symlink is not the sweep's business"
        );
        assert!(
            Path::new(&format!("{elsewhere}/kept")).exists(),
            "and neither is what it points at"
        );
        Ok(())
    }

    /// An action that grows after its first sample and ends well inside the
    /// sampler's two second refresh still reports what it grew to: growth
    /// alone makes a sample read the exact figure.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn a_short_action_reports_the_memory_it_grew_to()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        // Small at the first sample, then a shell holding 100 MB in a
        // variable for a moment, all over in under two seconds.
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "sleep 0.5; s=$(head -c 100000000 /dev/zero | tr '\\0' a); sleep 0.6; echo ${#s}"
                    .to_string(),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let result = run_action(running_action_impl.clone()).await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        let usage = running_action_impl
            .resource_usage()
            .expect("usage is reported for every executed action");
        assert!(
            usage.peak_memory_kb >= 50_000,
            "the 100 MB the shell held must show in its peak: {usage:?}"
        );
        Ok(())
    }

    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn action_over_its_memory_reservation_is_killed_by_the_worker()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    resource_enforcement: Some(ResourceEnforcement {
                        memory: Some(MemoryLimit {
                            property_name: "memory_kb".to_string(),
                            headroom_percent: 20,
                            largest_reservation_kb: None,
                            whole_worker_limit_kb: None,
                        }),
                        disk_property_name: None,
                        disk_soft: false,
                        disk_headroom_percent: 20,
                        pressure_kill: None,
                    }),
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        // A shell holding 60 MB in a variable, then a child that would keep
        // the memory if only the shell were killed.
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "s=$(head -c 60000000 /dev/zero | tr '\\0' a); sleep 30; echo $s | head -c 1"
                    .to_string(),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        // The client tagged nothing; the reservation arrives the way a hint or
        // cold start does, on the scheduler's StartExecute, not on the Action.
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    // 2 MiB reserved: the shell is far over it within two samples.
                    platform: Some(Platform {
                        properties: vec![Property {
                            name: "memory_kb".into(),
                            value: "2048".into(),
                        }],
                    }),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let started = std::time::Instant::now();
        let result = run_action(running_action_impl.clone()).await?;
        let err = result
            .error
            .expect("an action over its reservation must fail with an error");
        assert_eq!(err.code, Code::FailedPrecondition, "{err}");
        assert!(
            err.to_string().contains("memory reservation"),
            "error should name the reservation: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the worker should have killed the action long before its 30s sleep ended"
        );
        // The measurement says what happened and what it was measured against.
        let usage = running_action_impl
            .resource_usage()
            .expect("usage is reported for every executed action");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledMemory as i32,
            "{usage:?}"
        );
        assert!(usage.enforced, "the worker's own limit ended it: {usage:?}");
        assert_eq!(
            usage.reserved.map(|r| r.memory_kb),
            Some(2048),
            "the reservation travels with the measurement: {usage:?}"
        );
        // No wall time assertion: the gross-overrun kill lands within a millisecond.
        Ok(())
    }

    /// Runs `script` reserving `reserved_kb` on a worker whose largest
    /// reservation is that and which gives its actions `whole_worker_kb`.
    #[cfg(target_family = "unix")]
    async fn run_reserving_the_whole_worker(
        script: &str,
        reserved_kb: u64,
        whole_worker_kb: u64,
    ) -> Result<(ActionResult, ActionResourceUsage), Box<dyn core::error::Error>> {
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration {
                resource_enforcement: Some(ResourceEnforcement {
                    memory: Some(MemoryLimit {
                        property_name: "memory_kb".to_string(),
                        headroom_percent: 20,
                        largest_reservation_kb: Some(reserved_kb),
                        whole_worker_limit_kb: Some(whole_worker_kb),
                    }),
                    disk_property_name: None,
                    disk_soft: false,
                    disk_headroom_percent: 20,
                    pressure_kill: None,
                }),
                ..Default::default()
            },
        )
        .await?;
        let command = Command {
            arguments: vec!["sh".to_string(), "-c".to_string(), script.to_string()],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let action_digest = upload_action(&cas_store, &command).await?;
        let action = manager
            .create_and_add_action(
                "foo_worker_id".to_string(),
                dispatch_with_properties(action_digest, &[("memory_kb", reserved_kb.to_string())]),
            )
            .await?;
        let result = run_action(action.clone()).await?;
        let usage = action
            .resource_usage()
            .expect("usage is reported for every executed action");
        Ok((result, usage))
    }

    /// An action that reserves the whole worker is held to what the worker
    /// gives its actions, not its reservation plus headroom: a steady 60 MB
    /// against 20000 KiB reserved (a 24000 KiB line) runs to its end, as the
    /// actions' bound and the container would let it.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn an_action_reserving_the_whole_worker_runs_past_its_headroom()
    -> Result<(), Box<dyn core::error::Error>> {
        let (result, usage) = run_reserving_the_whole_worker(
            "s=$(head -c 60000000 /dev/zero | tr '\\0' a); sleep 3; echo $s | head -c 1",
            20_000,
            4_000_000,
        )
        .await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::Completed as i32,
            "{usage:?}"
        );
        Ok(())
    }

    /// Past what the worker gives its actions it is still a memory kill,
    /// which the scheduler ends as one no worker can run, before the
    /// container's own limit takes the worker with it.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn an_action_reserving_the_whole_worker_is_killed_past_the_worker_line()
    -> Result<(), Box<dyn core::error::Error>> {
        let started = std::time::Instant::now();
        let (result, usage) = run_reserving_the_whole_worker(
            "s=$(head -c 60000000 /dev/zero | tr '\\0' a); sleep 30; echo $s | head -c 1",
            20_000,
            40_000,
        )
        .await?;
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledMemory as i32,
            "{usage:?}"
        );
        let err = result.error.expect("a memory kill fails the action");
        assert_eq!(err.code, Code::FailedPrecondition, "{err}");
        assert!(
            err.to_string()
                .contains("limit 40000 KiB all this worker gives its actions"),
            "{err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "killed before its sleep ended"
        );
        Ok(())
    }

    #[cfg_attr(feature = "nix", ignore)]
    #[nativelink_test]
    async fn entrypoint_sends_timeout_via_side_channel() -> Result<(), Box<dyn core::error::Error>>
    {
        #[cfg(target_family = "unix")]
        const TEST_WRAPPER_SCRIPT_CONTENT: &str = "\
#!/bin/bash
echo '{\"failure\":\"timeout\"}' > \"$SIDE_CHANNEL_FILE\"
exit 1
";
        #[cfg(target_family = "windows")]
        const TEST_WRAPPER_SCRIPT_CONTENT: &str = "\
@echo off
echo | set /p={\"failure\":\"timeout\"} 1>&2 > %SIDE_CHANNEL_FILE%
exit 1
";
        const WORKER_ID: &str = "foo_worker_id";

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let test_wrapper_script = {
            let test_wrapper_dir = make_temp_path("wrapper_dir");
            fs::create_dir_all(&test_wrapper_dir).await?;
            #[cfg(target_family = "unix")]
            let test_wrapper_script = OsString::from(test_wrapper_dir + "/test_wrapper_script.sh");
            #[cfg(target_family = "windows")]
            let test_wrapper_script =
                OsString::from(test_wrapper_dir + "\\test_wrapper_script.bat");
            {
                let mut file_options = std::fs::OpenOptions::new();
                file_options.create(true);
                file_options.truncate(true);
                file_options.write(true);
                #[cfg(target_family = "unix")]
                file_options.mode(0o777);
                let mut test_wrapper_script_handle = file_options
                    .open(OsString::from(&test_wrapper_script))
                    .unwrap();
                test_wrapper_script_handle
                    .write_all(TEST_WRAPPER_SCRIPT_CONTENT.as_bytes())
                    .unwrap();
                test_wrapper_script_handle.sync_all().unwrap();
                // Note: Github runners appear to use some kind of filesystem driver
                // that does not sync data as expected. This is the easiest solution.
                // See: https://github.com/pantsbuild/pants/issues/10507
                // See: https://github.com/moby/moby/issues/9547
                std::process::Command::new("sync").output().unwrap();
            }
            test_wrapper_script
        };

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    cgroup_leaves: None,
                    max_concurrent_input_downloads: 0,
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 0,
                    resource_enforcement: None,
                    kill_grace: Duration::ZERO,
                    set_tmpdir: false,
                    buck2_file_capture: None,
                    entrypoint: Some(test_wrapper_script.into_string().unwrap()),
                    additional_environment: Some(HashMap::from([(
                        "SIDE_CHANNEL_FILE".to_string(),
                        EnvironmentSource::SideChannelFile,
                    )])),
                    disk: nativelink_worker::disk::DiskSettings::default(),
                },
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let arguments = vec!["true".to_string()];
        let command = Command {
            arguments,
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let running_action_impl = running_actions_manager
            .clone()
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let result = run_action(running_action_impl).await?;
        assert_eq!(result.exit_code, 1, "Exit code should be 1");
        assert_eq!(
            result.error.err_tip(|| "Error should exist")?.code,
            Code::DeadlineExceeded
        );
        assert!(logs_contain(
            "Command returned non-zero exit code exit_code=1 stdout=\"\" stderr=\"\" command=[\"true\"]"
        ));
        Ok(())
    }

    /// The worker reads no device. A wrapper that measured what the action
    /// held on its GPU says so in the side channel file, and the figure
    /// travels to the scheduler in the action's resource usage, beside the
    /// memory and disk the worker sampled itself.
    #[cfg(target_family = "unix")]
    #[cfg_attr(feature = "nix", ignore)]
    #[nativelink_test]
    async fn entrypoint_reports_gpu_memory_via_side_channel()
    -> Result<(), Box<dyn core::error::Error>> {
        const TEST_WRAPPER_SCRIPT_CONTENT: &str = "\
#!/bin/bash
echo '{\"peak_gpu_memory_kb\": 5242880}' > \"$SIDE_CHANNEL_FILE\"
exec \"$@\"
";
        const WORKER_ID: &str = "foo_worker_id";

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let test_wrapper_script = {
            let test_wrapper_dir = make_temp_path("wrapper_dir");
            fs::create_dir_all(&test_wrapper_dir).await?;
            let test_wrapper_script = OsString::from(test_wrapper_dir + "/test_wrapper_script.sh");
            {
                let mut file_options = std::fs::OpenOptions::new();
                file_options.create(true);
                file_options.truncate(true);
                file_options.write(true);
                file_options.mode(0o777);
                let mut test_wrapper_script_handle = file_options
                    .open(OsString::from(&test_wrapper_script))
                    .unwrap();
                test_wrapper_script_handle
                    .write_all(TEST_WRAPPER_SCRIPT_CONTENT.as_bytes())
                    .unwrap();
                test_wrapper_script_handle.sync_all().unwrap();
                // See `entrypoint_sends_timeout_via_side_channel`.
                std::process::Command::new("sync").output().unwrap();
            }
            test_wrapper_script
        };

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    cgroup_leaves: None,
                    max_concurrent_input_downloads: 0,
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 0,
                    resource_enforcement: None,
                    kill_grace: Duration::ZERO,
                    set_tmpdir: false,
                    buck2_file_capture: None,
                    entrypoint: Some(test_wrapper_script.into_string().unwrap()),
                    additional_environment: Some(HashMap::from([(
                        "SIDE_CHANNEL_FILE".to_string(),
                        EnvironmentSource::SideChannelFile,
                    )])),
                    disk: nativelink_worker::disk::DiskSettings::default(),
                },
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let command = Command {
            arguments: vec!["true".to_string()],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_action_impl = running_actions_manager
            .clone()
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let result = run_action(running_action_impl.clone()).await?;
        assert_eq!(result.exit_code, 0, "the wrapped command ran: {result:?}");
        assert!(result.error.is_none(), "a report is not a failure");
        let usage = running_action_impl
            .resource_usage()
            .expect("usage is reported for every executed action");
        assert_eq!(usage.peak_gpu_memory_kb, 5_242_880, "{usage:?}");
        Ok(())
    }

    #[nativelink_test]
    async fn caches_results_in_action_cache_store() -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, ac_store) = setup_stores().await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: String::new(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::SuccessOnly,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action_digest = DigestInfo::new([2u8; 32], 32);
        let mut action_result = ActionResult {
            output_files: vec![FileInfo {
                name_or_path: NameOrPath::Path("test.txt".to_string()),
                digest: DigestInfo::try_new(
                    "a665a45920422f9d417e4867efdc4fb8a04a1f3fff1fa07e998e86f7f7a27ae3",
                    3,
                )?,
                is_executable: false,
            }],
            stdout_digest: DigestInfo::try_new(
                "426afaf613d8cfdd9fa8addcc030ae6c95a7950ae0301164af1d5851012081d5",
                10,
            )?,
            stderr_digest: DigestInfo::try_new(
                "7b2e400d08b8e334e3172d105be308b506c6036c62a9bde5c509d7808b28b213",
                10,
            )?,
            exit_code: 0,
            output_folders: vec![],
            output_file_symlinks: vec![],
            output_directory_symlinks: vec![],
            server_logs: HashMap::new(),
            execution_metadata: ExecutionMetadata {
                worker: "WORKER_ID".to_string(),
                queued_timestamp: SystemTime::UNIX_EPOCH,
                worker_start_timestamp: make_system_time(0),
                input_fetch_start_timestamp: make_system_time(1),
                input_fetch_completed_timestamp: make_system_time(2),
                execution_start_timestamp: make_system_time(3),
                execution_completed_timestamp: make_system_time(4),
                output_upload_start_timestamp: make_system_time(5),
                output_upload_completed_timestamp: make_system_time(6),
                worker_completed_timestamp: make_system_time(7),
            },
            error: None,
            message: String::new(),
        };
        running_actions_manager
            .cache_action_result(
                action_digest,
                &mut action_result,
                DigestHasherFunc::Sha256,
                false,
            )
            .await?;

        let retrieved_result =
            get_and_decode_unverified::<ProtoActionResult>(ac_store.as_ref(), action_digest.into())
                .await?;

        let proto_result: ProtoActionResult = action_result.try_into()?;
        assert_eq!(proto_result, retrieved_result);

        Ok(())
    }

    #[nativelink_test]
    async fn failed_action_does_not_cache_in_action_cache()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, ac_store) = setup_stores().await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: String::new(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Everything,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action_digest = DigestInfo::new([2u8; 32], 32);
        let mut action_result = ActionResult {
            output_files: vec![FileInfo {
                name_or_path: NameOrPath::Path("test.txt".to_string()),
                digest: DigestInfo::try_new(
                    "a665a45920422f9d417e4867efdc4fb8a04a1f3fff1fa07e998e86f7f7a27ae3",
                    3,
                )?,
                is_executable: false,
            }],
            stdout_digest: DigestInfo::try_new(
                "426afaf613d8cfdd9fa8addcc030ae6c95a7950ae0301164af1d5851012081d5",
                10,
            )?,
            stderr_digest: DigestInfo::try_new(
                "7b2e400d08b8e334e3172d105be308b506c6036c62a9bde5c509d7808b28b213",
                10,
            )?,
            exit_code: 1,
            output_folders: vec![],
            output_file_symlinks: vec![],
            output_directory_symlinks: vec![],
            server_logs: HashMap::new(),
            execution_metadata: ExecutionMetadata {
                worker: "WORKER_ID".to_string(),
                queued_timestamp: SystemTime::UNIX_EPOCH,
                worker_start_timestamp: make_system_time(0),
                input_fetch_start_timestamp: make_system_time(1),
                input_fetch_completed_timestamp: make_system_time(2),
                execution_start_timestamp: make_system_time(3),
                execution_completed_timestamp: make_system_time(4),
                output_upload_start_timestamp: make_system_time(5),
                output_upload_completed_timestamp: make_system_time(6),
                worker_completed_timestamp: make_system_time(7),
            },
            error: None,
            message: String::new(),
        };
        running_actions_manager
            .cache_action_result(
                action_digest,
                &mut action_result,
                DigestHasherFunc::Sha256,
                false,
            )
            .await?;

        let retrieved_result =
            get_and_decode_unverified::<ProtoActionResult>(ac_store.as_ref(), action_digest.into())
                .await?;

        let proto_result: ProtoActionResult = action_result.try_into()?;
        assert_eq!(proto_result, retrieved_result);

        Ok(())
    }

    // REv2 `Action.do_not_cache`: "If true, then the Action's result cannot be
    // cached". The worker reads the flag from the Action it fetches.
    #[nativelink_test]
    async fn create_and_add_action_reads_do_not_cache() -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig::default(),
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let command_digest = serialize_and_upload_message(
            &Command::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        for do_not_cache in [true, false] {
            let action_digest = serialize_and_upload_message(
                &Action {
                    command_digest: Some(command_digest.into()),
                    input_root_digest: Some(input_root_digest.into()),
                    do_not_cache,
                    ..Default::default()
                },
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let running_action = running_actions_manager
                .create_and_add_action(
                    "test-worker".into(),
                    StartExecute {
                        execute_request: Some(ExecuteRequest {
                            action_digest: Some(action_digest.into()),
                            digest_function: ProtoDigestFunction::Sha256.into(),
                            ..Default::default()
                        }),
                        operation_id: OperationId::default().to_string(),
                        ..Default::default()
                    },
                )
                .await?;
            assert_eq!(running_action.do_not_cache(), do_not_cache);
        }

        Ok(())
    }

    // REv2 `Action.do_not_cache`: "If true, then the Action's result cannot be
    // cached, and in-flight requests for the same Action may not be merged."
    #[nativelink_test]
    async fn do_not_cache_skips_action_cache() -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let ac = Store::new(ac_store.clone());

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: String::new(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(ac.clone()),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Everything,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action_digest = DigestInfo::new([2u8; 32], 32);
        let action_result = ActionResult::default();

        // A strategy that caches every result leaves the Action Cache
        // untouched when the action set `do_not_cache`.
        running_actions_manager
            .cache_action_result(
                action_digest,
                &mut action_result.clone(),
                DigestHasherFunc::Sha256,
                true,
            )
            .await?;
        assert_eq!(ac.has(action_digest).await?, None);

        // The same result without `do_not_cache` is written.
        running_actions_manager
            .cache_action_result(
                action_digest,
                &mut action_result.clone(),
                DigestHasherFunc::Sha256,
                false,
            )
            .await?;
        assert!(ac.has(action_digest).await?.is_some());

        Ok(())
    }

    // REv2 `Action.do_not_cache`: "If true, then the Action's result cannot be
    // cached". The historical results store is a debugging record under its
    // own digest, not the Action Cache, so it still gets the result.
    #[nativelink_test]
    async fn do_not_cache_still_uploads_historical_results()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let ac = Store::new(ac_store.clone());

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: String::new(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(ac.clone()),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Everything,
                    upload_historical_results_strategy: Some(
                        UploadCacheResultsStrategy::FailuresOnly,
                    ),
                    #[expect(
                        clippy::literal_string_with_formatting_args,
                        reason = "passed to `formatx` crate for runtime interpretation"
                    )]
                    failure_message_template: "{historical_results_hash}-{historical_results_size}"
                        .to_string(),
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action_digest = DigestInfo::new([2u8; 32], 32);
        let mut action_result = ActionResult {
            exit_code: 1,
            ..ActionResult::default()
        };
        running_actions_manager
            .cache_action_result(
                action_digest,
                &mut action_result,
                DigestHasherFunc::Sha256,
                true,
            )
            .await?;

        assert_eq!(ac.has(action_digest).await?, None);

        let historical_digest = {
            let (historical_results_hash, historical_results_size) = action_result
                .message
                .split_once('-')
                .expect("Message should be in format {hash}-{size}");
            DigestInfo::try_new(
                historical_results_hash,
                historical_results_size.parse::<i64>()?,
            )?
        };
        let retrieved_result = get_and_decode_digest::<HistoricalExecuteResponse>(
            cas_store.as_ref(),
            historical_digest.into(),
        )
        .await?;
        assert_eq!(retrieved_result.action_digest, Some(action_digest.into()));

        Ok(())
    }

    #[nativelink_test]
    async fn success_does_cache_in_historical_results() -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, ac_store) = setup_stores().await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: String::new(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_historical_results_strategy: Some(
                        UploadCacheResultsStrategy::SuccessOnly,
                    ),
                    #[expect(
                        clippy::literal_string_with_formatting_args,
                        reason = "passed to `formatx` crate for runtime interpretation"
                    )]
                    success_message_template: "{historical_results_hash}-{historical_results_size}"
                        .to_string(),
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action_digest = DigestInfo::new([2u8; 32], 32);
        let mut action_result = ActionResult {
            output_files: vec![FileInfo {
                name_or_path: NameOrPath::Path("test.txt".to_string()),
                digest: DigestInfo::try_new(
                    "a665a45920422f9d417e4867efdc4fb8a04a1f3fff1fa07e998e86f7f7a27ae3",
                    3,
                )?,
                is_executable: false,
            }],
            stdout_digest: DigestInfo::try_new(
                "426afaf613d8cfdd9fa8addcc030ae6c95a7950ae0301164af1d5851012081d5",
                10,
            )?,
            stderr_digest: DigestInfo::try_new(
                "7b2e400d08b8e334e3172d105be308b506c6036c62a9bde5c509d7808b28b213",
                10,
            )?,
            exit_code: 0,
            output_folders: vec![],
            output_file_symlinks: vec![],
            output_directory_symlinks: vec![],
            server_logs: HashMap::new(),
            execution_metadata: ExecutionMetadata {
                worker: "WORKER_ID".to_string(),
                queued_timestamp: SystemTime::UNIX_EPOCH,
                worker_start_timestamp: make_system_time(0),
                input_fetch_start_timestamp: make_system_time(1),
                input_fetch_completed_timestamp: make_system_time(2),
                execution_start_timestamp: make_system_time(3),
                execution_completed_timestamp: make_system_time(4),
                output_upload_start_timestamp: make_system_time(5),
                output_upload_completed_timestamp: make_system_time(6),
                worker_completed_timestamp: make_system_time(7),
            },
            error: None,
            message: String::new(),
        };
        running_actions_manager
            .cache_action_result(
                action_digest,
                &mut action_result,
                DigestHasherFunc::Sha256,
                false,
            )
            .await?;

        assert!(!action_result.message.is_empty(), "Message should be set");

        let historical_digest = {
            let (historical_results_hash, historical_results_size) = action_result
                .message
                .split_once('-')
                .expect("Message should be in format {hash}-{size}");

            DigestInfo::try_new(
                historical_results_hash,
                historical_results_size.parse::<i64>()?,
            )?
        };
        let retrieved_result = get_and_decode_digest::<HistoricalExecuteResponse>(
            cas_store.as_ref(),
            historical_digest.into(),
        )
        .await?;

        assert_eq!(
            HistoricalExecuteResponse {
                action_digest: Some(action_digest.into()),
                execute_response: Some(ExecuteResponse {
                    result: Some(action_result.try_into()?),
                    status: Some(Status::default()),
                    ..Default::default()
                }),
            },
            retrieved_result
        );

        Ok(())
    }

    #[nativelink_test]
    async fn failure_does_not_cache_in_historical_results()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, ac_store) = setup_stores().await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: String::new(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_historical_results_strategy: Some(
                        UploadCacheResultsStrategy::SuccessOnly,
                    ),
                    success_message_template: "{historical_results_hash}-{historical_results_size}"
                        .to_string(),
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action_digest = DigestInfo::new([2u8; 32], 32);
        let mut action_result = ActionResult {
            exit_code: 1,
            ..Default::default()
        };
        running_actions_manager
            .cache_action_result(
                action_digest,
                &mut action_result,
                DigestHasherFunc::Sha256,
                false,
            )
            .await?;

        assert!(
            action_result.message.is_empty(),
            "Message should not be set"
        );
        Ok(())
    }

    #[nativelink_test]
    async fn infra_failure_does_cache_in_historical_results()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, ac_store) = setup_stores().await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: String::new(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_historical_results_strategy: Some(
                        UploadCacheResultsStrategy::FailuresOnly,
                    ),
                    #[expect(
                        clippy::literal_string_with_formatting_args,
                        reason = "passed to `formatx` crate for runtime interpretation"
                    )]
                    failure_message_template: "{historical_results_hash}-{historical_results_size}"
                        .to_string(),
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action_digest = DigestInfo::new([2u8; 32], 32);
        let mut action_result = ActionResult {
            exit_code: 0,
            error: Some(make_input_err!("test error")),
            ..Default::default()
        };
        running_actions_manager
            .cache_action_result(
                action_digest,
                &mut action_result,
                DigestHasherFunc::Sha256,
                false,
            )
            .await?;

        assert!(!action_result.message.is_empty(), "Message should be set");

        let historical_digest = {
            let (historical_results_hash, historical_results_size) = action_result
                .message
                .split_once('-')
                .expect("Message should be in format {hash}-{size}");

            DigestInfo::try_new(
                historical_results_hash,
                historical_results_size.parse::<i64>()?,
            )?
        };

        let retrieved_result = get_and_decode_digest::<HistoricalExecuteResponse>(
            cas_store.as_ref(),
            historical_digest.into(),
        )
        .await?;

        assert_eq!(
            HistoricalExecuteResponse {
                action_digest: Some(action_digest.into()),
                execute_response: Some(ExecuteResponse {
                    result: Some(action_result.try_into()?),
                    status: Some(make_input_err!("test error").into()),
                    ..Default::default()
                }),
            },
            retrieved_result
        );
        Ok(())
    }

    #[nativelink_test]
    async fn action_result_has_used_in_message() -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, ac_store) = setup_stores().await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: String::new(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::SuccessOnly,
                    success_message_template: "{action_digest_hash}-{action_digest_size}"
                        .to_string(),
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        let action_digest = DigestInfo::new([2u8; 32], 32);
        let mut action_result = ActionResult {
            exit_code: 0,
            ..Default::default()
        };
        running_actions_manager
            .cache_action_result(
                action_digest,
                &mut action_result,
                DigestHasherFunc::Sha256,
                false,
            )
            .await?;

        assert!(!action_result.message.is_empty(), "Message should be set");

        let action_result_digest = {
            let (action_result_hash, action_result_size) = action_result
                .message
                .split_once('-')
                .expect("Message should be in format {hash}-{size}");

            DigestInfo::try_new(action_result_hash, action_result_size.parse::<i64>()?)?
        };

        let retrieved_result = get_and_decode_unverified::<ProtoActionResult>(
            ac_store.as_ref(),
            action_result_digest.into(),
        )
        .await?;

        let proto_result: ProtoActionResult = action_result.try_into()?;
        assert_eq!(proto_result, retrieved_result);
        Ok(())
    }

    #[nativelink_test]
    async fn ensure_worker_timeout_chooses_correct_values()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let (_, _, cas_store, ac_store) = setup_stores().await?;

        #[cfg(target_family = "unix")]
        let arguments = vec!["true".to_string()];
        #[cfg(target_family = "windows")]
        let arguments = vec![
            "cmd".to_string(),
            "/C".to_string(),
            "exit".to_string(),
            "0".to_string(),
        ];

        let command = Command {
            arguments,
            output_paths: vec![],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        {
            // Test to ensure that the task timeout is chosen if it is less than the max timeout.
            static SENT_TIMEOUT: AtomicI64 = AtomicI64::new(-1);
            const MAX_TIMEOUT_DURATION: Duration = Duration::from_secs(100);
            const TASK_TIMEOUT: Duration = Duration::from_secs(10);

            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                timeout: Some(prost_types::Duration {
                    seconds: TASK_TIMEOUT.as_secs().try_into().unwrap_or(i64::MAX),
                    nanos: 0,
                }),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
                RunningActionsManagerArgs {
                    root_action_directory: root_action_directory.clone(),
                    execution_configuration: ExecutionConfiguration::default(),
                    cas_store: cas_store.clone(),
                    ac_store: Some(Store::new(ac_store.clone())),
                    historical_store: Store::new(cas_store.clone()),
                    upload_action_result_config: &UploadActionResultConfig {
                        upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                        ..Default::default()
                    },
                    max_action_timeout: MAX_TIMEOUT_DURATION,
                    max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                    max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                    max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                    max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                    timeout_handled_externally: false,
                    active_input_leases: false,
                    #[cfg(target_os = "linux")]
                    readonly_input_mounts: Vec::new(),
                    directory_cache: None,
                    #[cfg(target_os = "linux")]
                    use_namespaces: use_namespaces(),
                },
                Callbacks {
                    now_fn: test_monotonic_clock,
                    sleep_fn: |duration| {
                        SENT_TIMEOUT.store(
                            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
                            Ordering::Relaxed,
                        );
                        Box::pin(future::pending())
                    },
                },
            )?);

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: Some(make_system_time(1000).into()),
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .and_then(|action| {
                    action
                        .clone()
                        .prepare_action()
                        .and_then(RunningAction::execute)
                        .then(|result| async move {
                            if let Err(e) = action.cleanup().await {
                                return Result::<ActionResult, Error>::Err(e).merge(result);
                            }
                            result
                        })
                })
                .await?;
            assert_eq!(
                SENT_TIMEOUT.load(Ordering::Relaxed),
                i64::try_from(TASK_TIMEOUT.as_millis())
                    .expect("TASK_TIMEOUT.as_millis() exceeds i64::MAX")
            );
        }
        {
            // Ensure if no timeout is set use max timeout.
            static SENT_TIMEOUT: AtomicI64 = AtomicI64::new(-1);
            const MAX_TIMEOUT_DURATION: Duration = Duration::from_secs(100);
            const TASK_TIMEOUT: Duration = Duration::from_secs(0);

            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                timeout: Some(prost_types::Duration {
                    seconds: TASK_TIMEOUT.as_secs().try_into().unwrap_or(i64::MAX),
                    nanos: 0,
                }),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
                RunningActionsManagerArgs {
                    root_action_directory: root_action_directory.clone(),
                    execution_configuration: ExecutionConfiguration::default(),
                    cas_store: cas_store.clone(),
                    ac_store: Some(Store::new(ac_store.clone())),
                    historical_store: Store::new(cas_store.clone()),
                    upload_action_result_config: &UploadActionResultConfig {
                        upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                        ..Default::default()
                    },
                    max_action_timeout: MAX_TIMEOUT_DURATION,
                    max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                    max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                    max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                    max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                    timeout_handled_externally: false,
                    active_input_leases: false,
                    #[cfg(target_os = "linux")]
                    readonly_input_mounts: Vec::new(),
                    directory_cache: None,
                    #[cfg(target_os = "linux")]
                    use_namespaces: use_namespaces(),
                },
                Callbacks {
                    now_fn: test_monotonic_clock,
                    sleep_fn: |duration| {
                        SENT_TIMEOUT.store(
                            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
                            Ordering::Relaxed,
                        );
                        Box::pin(future::pending())
                    },
                },
            )?);

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: Some(make_system_time(1000).into()),
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .and_then(|action| {
                    action
                        .clone()
                        .prepare_action()
                        .and_then(RunningAction::execute)
                        .then(|result| async move {
                            if let Err(e) = action.cleanup().await {
                                return Result::<ActionResult, Error>::Err(e).merge(result);
                            }
                            result
                        })
                })
                .await?;
            assert_eq!(
                SENT_TIMEOUT.load(Ordering::Relaxed),
                i64::try_from(MAX_TIMEOUT_DURATION.as_millis())
                    .expect("MAX_TIMEOUT_DURATION.as_millis() exceeds i64::MAX")
            );
        }
        {
            // A timeout over the maximum is clamped to it, not rejected.
            static SENT_TIMEOUT: AtomicI64 = AtomicI64::new(-1);
            const MAX_TIMEOUT_DURATION: Duration = Duration::from_secs(100);
            const TASK_TIMEOUT: Duration = Duration::from_secs(200);

            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                timeout: Some(prost_types::Duration {
                    seconds: TASK_TIMEOUT.as_secs().try_into().unwrap_or(i64::MAX),
                    nanos: 0,
                }),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
                RunningActionsManagerArgs {
                    root_action_directory: root_action_directory.clone(),
                    execution_configuration: ExecutionConfiguration::default(),
                    cas_store: cas_store.clone(),
                    ac_store: Some(Store::new(ac_store.clone())),
                    historical_store: Store::new(cas_store.clone()),
                    upload_action_result_config: &UploadActionResultConfig {
                        upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                        ..Default::default()
                    },
                    max_action_timeout: MAX_TIMEOUT_DURATION,
                    max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                    max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                    max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                    max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                    timeout_handled_externally: false,
                    active_input_leases: false,
                    #[cfg(target_os = "linux")]
                    readonly_input_mounts: Vec::new(),
                    directory_cache: None,
                    #[cfg(target_os = "linux")]
                    use_namespaces: use_namespaces(),
                },
                Callbacks {
                    now_fn: test_monotonic_clock,
                    sleep_fn: |duration| {
                        SENT_TIMEOUT.store(
                            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
                            Ordering::Relaxed,
                        );
                        Box::pin(future::pending())
                    },
                },
            )?);

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let result = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: Some(make_system_time(1000).into()),
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .and_then(|action| {
                    action
                        .clone()
                        .prepare_action()
                        .and_then(RunningAction::execute)
                        .then(|result| async move {
                            if let Err(e) = action.cleanup().await {
                                return Result::<ActionResult, Error>::Err(e).merge(result);
                            }
                            result
                        })
                })
                .await;
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(
                SENT_TIMEOUT.load(Ordering::Relaxed),
                i64::try_from(MAX_TIMEOUT_DURATION.as_millis())
                    .expect("MAX_TIMEOUT_DURATION.as_millis() exceeds i64::MAX")
            );
        }
        Ok(())
    }

    #[nativelink_test]
    async fn worker_times_out() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        type StaticOneshotTuple =
            Mutex<(Option<oneshot::Sender<()>>, Option<oneshot::Receiver<()>>)>;
        static TIMEOUT_ONESHOT: LazyLock<StaticOneshotTuple> = LazyLock::new(|| {
            let (tx, rx) = oneshot::channel();
            Mutex::new((Some(tx), Some(rx)))
        });
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| {
                    Box::pin(async move {
                        let rx = TIMEOUT_ONESHOT.lock().unwrap().1.take().unwrap();
                        rx.await.expect("Could not receive timeout signal");
                    })
                },
            },
        )?);

        #[cfg(target_family = "unix")]
        let arguments = vec!["sh".to_string(), "-c".to_string(), "sleep 24h".to_string()];
        #[cfg(target_family = "windows")]
        // Windows is weird with timeout, so we use ping. See:
        // https://www.ibm.com/support/pages/timeout-command-run-batch-job-exits-immediately-and-returns-error-input-redirection-not-supported-exiting-process-immediately
        let arguments = vec![
            "cmd".to_string(),
            "/C".to_string(),
            "ping -n 99999 127.0.0.1".to_string(),
        ];

        let command = Command {
            arguments,
            output_paths: vec![],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let execute_results_fut = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .and_then(|action| {
                action
                    .clone()
                    .prepare_action()
                    .and_then(RunningAction::execute)
                    .and_then(RunningAction::upload_results)
                    .and_then(RunningAction::get_finished_result)
                    .then(|result| async move {
                        if let Err(e) = action.cleanup().await {
                            return Result::<ActionResult, Error>::Err(e).merge(result);
                        }
                        result
                    })
            });

        let (results, ()) = tokio::join!(execute_results_fut, async move {
            tokio::task::yield_now().await;
            let tx = TIMEOUT_ONESHOT.lock().unwrap().0.take().unwrap();
            tx.send(()).expect("Could not send timeout signal");
        });
        assert_eq!(results?.error.unwrap().code, Code::DeadlineExceeded);

        #[cfg(target_family = "unix")]
        let command = "[\"sh\", \"-c\", \"sleep 24h\"]";
        #[cfg(target_family = "windows")]
        let command = "[\"cmd\", \"/C\", \"ping -n 99999 127.0.0.1\"]";

        #[cfg(target_family = "unix")]
        assert!(logs_contain(&format!(
            "Executing command args={command} command_directory=/"
        )));
        #[cfg(target_family = "windows")]
        assert!(logs_contain(&format!(
            "Executing command args={command} command_directory="
        )));
        assert!(logs_contain("Command complete exit_code="));

        assert!(!logs_contain(
            "Child process was not cleaned up before dropping the call to execute(), killing in background spawn"
        ));
        #[cfg(target_family = "unix")]
        assert!(logs_contain(
            "Command timed out seconds=0.0 command=sh -c sleep 24h command_directory=/"
        ));
        #[cfg(target_family = "windows")]
        assert!(logs_contain(
            "Command timed out seconds=0.0 command=cmd /C ping -n 99999 127.0.0.1 command_directory="
        ));

        Ok(())
    }

    #[nativelink_test]
    async fn kill_all_waits_for_all_tasks_to_finish() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);

        #[cfg(target_family = "unix")]
        let arguments = vec!["sh".to_string(), "-c".to_string(), "sleep 24h".to_string()];
        #[cfg(target_family = "windows")]
        // Windows is weird with timeout, so we use ping. See:
        // https://www.ibm.com/support/pages/timeout-command-run-batch-job-exits-immediately-and-returns-error-input-redirection-not-supported-exiting-process-immediately
        let arguments = vec![
            "cmd".to_string(),
            "/C".to_string(),
            "ping -n 99999 127.0.0.1".to_string(),
        ];

        let command = Command {
            arguments,
            output_paths: vec![],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let (cleanup_tx, cleanup_rx) = oneshot::channel();
        let cleanup_was_requested = AtomicBool::new(false);
        let action = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;
        let execute_results_fut = action
            .clone()
            .prepare_action()
            .and_then(RunningAction::execute)
            .and_then(RunningAction::upload_results)
            .and_then(RunningAction::get_finished_result)
            .then(|result| async {
                cleanup_was_requested.store(true, Ordering::Release);
                cleanup_rx.await.expect("Could not receive cleanup signal");
                if let Err(e) = action.cleanup().await {
                    return Result::<ActionResult, Error>::Err(e).merge(result);
                }
                result
            });

        tokio::pin!(execute_results_fut);
        {
            // Advance the action as far as possible and ensure we are not waiting on cleanup.
            for _ in 0..100 {
                assert!(futures::poll!(&mut execute_results_fut).is_pending());
                tokio::task::yield_now().await;
            }
            assert_eq!(cleanup_was_requested.load(Ordering::Acquire), false);
        }

        let kill_all_fut = running_actions_manager.kill_all();
        tokio::pin!(kill_all_fut);

        {
            // * Advance the action as far as possible.
            // * Ensure we are now waiting on cleanup.
            // * Ensure our kill_action is still pending.
            while !cleanup_was_requested.load(Ordering::Acquire) {
                // Wait for cleanup to be triggered.
                tokio::task::yield_now().await;
                assert!(futures::poll!(&mut execute_results_fut).is_pending());
                assert!(futures::poll!(&mut kill_all_fut).is_pending());
            }
        }
        // Allow cleanup, which allows execute_results_fut to advance.
        cleanup_tx.send(()).expect("Could not send cleanup signal");
        // Advance our two futures to completion now.
        let result = execute_results_fut.await;
        kill_all_fut.await;
        {
            // Ensure our results are correct. The kill lands on the command
            // or, when the fetch has not finished yet, on the fetch; either
            // way the action ends as aborted.
            let err = match result {
                Ok(action_result) => action_result
                    .error
                    .clone()
                    .err_tip(|| format!("No error exists in result : {action_result:?}"))?,
                Err(err) => err,
            };
            assert_eq!(err.code, Code::Aborted, "Expected Aborted : {err:?}");
        }

        Ok(())
    }

    /// Regression test for issue #2672: `cleanup_action` used to notify the
    /// action-done watch channel while holding the `running_actions` mutex,
    /// and `kill_all` used to take that mutex inside a `wait_for` closure,
    /// which runs while the channel's internal lock is held. On a
    /// multi-threaded runtime the two parked each other's threads forever.
    /// This races many concurrent cleanups against `kill_all`; a
    /// reintroduction shows up as the timeout firing rather than a wedge.
    #[nativelink_test(flavor = "multi_thread", worker_threads = 4)]
    async fn kill_all_does_not_deadlock_with_concurrent_cleanups()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);

        let command = Command {
            arguments: vec!["true".to_string()],
            output_paths: vec![],
            working_directory: ".".to_string(),
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        for iteration in 0..50 {
            let mut actions = Vec::new();
            for i in 0..4 {
                let execute_request = ExecuteRequest {
                    action_digest: Some(action_digest.into()),
                    digest_function: ProtoDigestFunction::Sha256.into(),
                    ..Default::default()
                };
                let running_action = running_actions_manager
                    .create_and_add_action(
                        WORKER_ID.to_string(),
                        StartExecute {
                            request_metadata: None,
                            execute_request: Some(execute_request),
                            operation_id: format!("kill-race-{iteration}-{i}"),
                            queued_timestamp: Some(make_system_time(1000).into()),
                            platform: action.platform.clone(),
                            worker_id: WORKER_ID.to_string(),
                        },
                    )
                    .await?;
                actions.push(running_action);
            }
            // Cleanups notify the action-done channel while kill_all waits
            // on it; running them concurrently is the racing window.
            let cleanups: Vec<_> = actions
                .into_iter()
                .map(|running_action| tokio::spawn(running_action.cleanup()))
                .collect();
            tokio::time::timeout(Duration::from_mins(1), running_actions_manager.kill_all())
                .await
                .expect("kill_all deadlocked against concurrent cleanup_action (issue #2672)");
            for cleanup in cleanups {
                drop(cleanup.await??);
            }
        }

        Ok(())
    }

    /// Regression Test for Issue #675
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn unix_executable_file_test() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        const FILE_1_NAME: &str = "file1";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                execution_configuration: ExecutionConfiguration::default(),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        // Create and run an action which
        // creates a file with owner executable permissions.
        let action_result = {
            let command = Command {
                arguments: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!("touch {FILE_1_NAME} && chmod 700 {FILE_1_NAME}"),
                ],
                output_paths: vec![FILE_1_NAME.to_string()],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory::default(),
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        ..Default::default()
                    },
                )
                .await?;

            run_action(running_action_impl.clone()).await?
        };
        // Ensure the file copied from worker to CAS is executable.
        assert!(
            action_result.output_files[0].is_executable,
            "Expected output file to be executable"
        );
        Ok(())
    }

    /// Regression for skipping the `pre_exec` hook when namespaces are off.
    /// With namespaces disabled (the default) the action spawn goes through
    /// `posix_spawn` instead of `fork`, and `process_group(0)` must still make
    /// the child its own process-group leader (pgid == pid).
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn no_namespace_action_is_process_group_leader() -> Result<(), Box<dyn core::error::Error>>
    {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                execution_configuration: ExecutionConfiguration::default(),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                // Pin namespaces off so this exercises the no-pre_exec/posix_spawn
                // path regardless of what the host kernel supports.
                use_namespaces: nativelink_worker::running_actions_manager::UseNamespaces::No,
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);

        // Print the shell's own pid (field 1) and process-group id (field 5)
        // from its /proc stat line; process_group(0) makes them equal.
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "read -r pid _ _ _ pgrp _ < /proc/$$/stat; printf '%s %s' \"$pid\" \"$pgrp\""
                    .to_string(),
            ],
            output_paths: vec![],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();
        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    ..Default::default()
                },
            )
            .await?;

        let action_result = run_action(running_action_impl.clone()).await?;
        assert_eq!(
            action_result.exit_code, 0,
            "action should run to completion via posix_spawn"
        );

        let stdout = cas_store
            .as_ref()
            .get_part_unchunked(action_result.stdout_digest, 0, None)
            .await?;
        let stdout = from_utf8(&stdout)?;
        let (pid, pgrp) = stdout.split_once(' ').expect("expected 'pid pgrp' output");
        assert_eq!(
            pid, pgrp,
            "spawned process should be its own process-group leader (pid={pid} pgrp={pgrp})"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn isolate_tmp_gives_action_a_private_tmp() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        if !namespace_utils::namespaces_supported(true, true) {
            return Ok(());
        }

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                execution_configuration: ExecutionConfiguration::default(),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                use_namespaces:
                    nativelink_worker::running_actions_manager::UseNamespaces::YesAndMount {
                        isolate_tmp: true,
                    },
            })?);

        // A file in the host's /tmp must be invisible to the action, and the
        // action's own scratch file in /tmp must never reach the host, while
        // outputs in the work directory still get uploaded.
        let unique = format!(
            "{}_{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        let host_tmp_file = format!("/tmp/nativelink_test_host_{unique}");
        let scratch_file = format!("/tmp/nativelink_test_scratch_{unique}");
        tokio::fs::write(&host_tmp_file, "host").await?;

        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "test ! -e {host_tmp_file} && echo scratch > {scratch_file} && test -f {scratch_file} && echo ok > out.txt"
                ),
            ],
            output_paths: vec!["out.txt".to_string()],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();
        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    execute_request: Some(execute_request),
                    operation_id,
                    ..Default::default()
                },
            )
            .await?;

        let action_result = run_action(running_action_impl.clone()).await;
        tokio::fs::remove_file(&host_tmp_file).await?;
        let action_result = action_result?;
        assert_eq!(
            action_result.exit_code, 0,
            "action should neither see the host's /tmp nor fail to write its own"
        );
        assert_eq!(
            action_result.output_files.len(),
            1,
            "out.txt should have been uploaded from the work directory"
        );
        assert_eq!(
            action_result.output_files[0].name_or_path,
            NameOrPath::Path("out.txt".to_string())
        );
        assert!(
            tokio::fs::metadata(&scratch_file).await.is_err(),
            "the action's /tmp scratch file leaked to the host"
        );
        Ok(())
    }

    #[nativelink_test]
    async fn action_directory_contents_are_cleaned() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let temp_action_directory = make_temp_path("root_action_directory/temp");
        fs::create_dir_all(&temp_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let queued_timestamp = make_system_time(1000);

        #[cfg(target_family = "unix")]
        let arguments = vec!["sh".to_string(), "-c".to_string(), "exit 0".to_string()];
        #[cfg(target_family = "windows")]
        let arguments = vec!["cmd".to_string(), "/C".to_string(), "exit 0".to_string()];

        let command = Command {
            arguments,
            output_paths: vec![],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: Some(queued_timestamp.into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        run_action(running_action_impl.clone()).await?;

        let mut dir_stream = fs::read_dir(&root_action_directory).await?;
        assert!(
            dir_stream.as_mut().next_entry().await?.is_none(),
            "Expected empty directory at {root_action_directory}"
        );
        Ok(())
    }

    // Run real subprocesses and hold their archive acknowledgement open. Files
    // must survive until acknowledgement on success, failure, kill and timeout.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn buck2_capture_finishes_before_cleanup_on_every_action_outcome()
    -> Result<(), Box<dyn core::error::Error>> {
        use nativelink_config::cas_server::Buck2FileCaptureConfig;
        use nativelink_proto::build::bazel::remote::execution::v2::{RequestMetadata, ToolDetails};

        async fn wait_for_file(path: &Path) -> Result<(), tokio::time::error::Elapsed> {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !path.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
        }

        // Resolve tools in the test environment: Nix has no /bin/coreutils,
        // and the collector deliberately receives an empty environment.
        let shell = which::which("sh")?;
        let cat = which::which("cat")?;
        let copy = which::which("cp")?;
        let sleep = which::which("sleep")?;

        for outcome in ["success", "failure", "cancel", "timeout", "bazel"] {
            let (_, _, cas_store, _) = setup_stores().await?;
            let root = PathBuf::from(make_temp_path("buck2_capture"));
            let actions = root.join("actions");
            let helper = root.join("helper");
            let control = root.join("helper.d");
            std::fs::create_dir_all(&actions)?;
            std::fs::create_dir_all(&control)?;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o700)
                .open(&helper)?
                .write_all(
                    format!(
                        r#"#!{shell}
set -eu
IFS= read -r config
printf '%s\n' "$config" >"$0.d/config"
printf 'ready\n'
"{cat}" >/dev/null
IFS= read -r source <"$0.d/source"
"{copy}" "$source" "$0.d/archive"
: >"$0.d/finalizing"
while [ ! -f "$0.d/release" ]; do "{sleep}" 0.01; done
"#,
                        shell = shell.display(),
                        cat = cat.display(),
                        copy = copy.display(),
                        sleep = sleep.display(),
                    )
                    .as_bytes(),
                )?;
            let manager = Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: actions.to_string_lossy().into_owned(),
                execution_configuration: ExecutionConfiguration {
                    persistent_workers: PersistentWorkersSettings::default(),
                    resource_enforcement: None,
                    buck2_file_capture: Some(Buck2FileCaptureConfig {
                        executable: helper.to_string_lossy().into_owned(),
                        gateway: "http://unused-test-gateway".to_string(),
                        token_file: control.join("token").to_string_lossy().into_owned(),
                        state_directory: control.join("state").to_string_lossy().into_owned(),
                        container_id: "execution-container".to_string(),
                        protected_paths: vec![],
                        internal_paths: vec![],
                        finalize_timeout_s: 1,
                    }),
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::from_mins(1),
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: nativelink_worker::running_actions_manager::UseNamespaces::No,
            })?);
            let exit = match outcome {
                "cancel" | "timeout" => format!("exec \"{}\" 30", sleep.display()),
                "failure" => "exit 7".to_string(),
                _ => "exit 0".to_string(),
            };
            let command_digest = serialize_and_upload_message(
                &Command {
                    arguments: vec![
                        shell.to_string_lossy().into_owned(),
                        "-c".to_string(),
                        format!("printf 'final bytes' >tail.log; : >running; {exit}"),
                    ],
                    ..Default::default()
                },
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory::default(),
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action_digest = serialize_and_upload_message(
                &Action {
                    command_digest: Some(command_digest.into()),
                    input_root_digest: Some(input_root_digest.into()),
                    timeout: (outcome == "timeout").then_some(prost_types::Duration {
                        seconds: 1,
                        nanos: 0,
                    }),
                    ..Default::default()
                },
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let operation_id = OperationId::default();
            let action = manager
                .create_and_add_action(
                    "worker".to_string(),
                    StartExecute {
                        execute_request: Some(ExecuteRequest {
                            action_digest: Some(action_digest.into()),
                            digest_function: ProtoDigestFunction::Sha256.into(),
                            ..Default::default()
                        }),
                        request_metadata: Some(RequestMetadata {
                            tool_details: Some(ToolDetails {
                                tool_name: if outcome == "bazel" { "bazel" } else { "buck2" }
                                    .to_string(),
                                ..Default::default()
                            }),
                            tool_invocation_id: "test-invocation".to_string(),
                            ..Default::default()
                        }),
                        operation_id: operation_id.to_string(),
                        ..Default::default()
                    },
                )
                .await?;
            let work = PathBuf::from(action.get_work_directory());
            std::fs::write(
                control.join("source"),
                format!("{}\n", work.join("tail.log").display()),
            )?;
            let run = tokio::spawn(run_action(action));
            if outcome == "cancel" {
                wait_for_file(&work.join("running")).await?;
                manager.kill_operation(&operation_id).await?;
            }
            if outcome == "bazel" {
                assert!(
                    !control.join("config").exists(),
                    "Bazel launched the collector"
                );
            } else {
                wait_for_file(&control.join("finalizing")).await?;
                assert!(!run.is_finished(), "cleanup bypassed capture for {outcome}");
                assert_eq!(std::fs::read(work.join("tail.log"))?, b"final bytes");
                // Disconnect cleanup must also wait on the archive, then drain.
                let draining_manager = manager.clone();
                let drain = tokio::spawn(async move { draining_manager.kill_all().await });
                tokio::task::yield_now().await;
                assert!(!drain.is_finished());
                std::fs::write(control.join("release"), b"")?;
                tokio::time::timeout(Duration::from_secs(10), drain).await??;
                assert_eq!(std::fs::read(control.join("archive"))?, b"final bytes");
            }
            let result = tokio::time::timeout(Duration::from_secs(10), run).await???;
            match outcome {
                "success" | "bazel" => assert_eq!(result.exit_code, 0),
                "failure" => assert_eq!(result.exit_code, 7),
                _ => assert_ne!(result.exit_code, 0),
            }
            assert!(
                !work.exists(),
                "action directory was not cleaned for {outcome}"
            );
            std::fs::remove_dir_all(&root)?;
        }
        Ok(())
    }

    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn persistent_worker_reuses_json_worker_between_actions()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        const WORKER_SCRIPT_NAME: &str = "worker.sh";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        async fn create_action(
            cas_store: &Arc<FastSlowStore>,
            worker_script_digest: DigestInfo,
        ) -> Result<(Action, DigestInfo), Error> {
            let command = Command {
                arguments: vec![format!("./{WORKER_SCRIPT_NAME}"), "@args.txt".to_string()],
                // The worker process gets the action's environment and no
                // more, as Bazel sends it; the script needs PATH for sed.
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap_or_default(),
                }],
                output_paths: vec!["count.txt".to_string()],
                platform: Some(Platform {
                    properties: vec![
                        Property {
                            name: "supports-workers".to_string(),
                            value: "1".to_string(),
                        },
                        Property {
                            name: "requires-worker-protocol".to_string(),
                            value: "json".to_string(),
                        },
                    ],
                }),
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let args_digest = DigestInfo::new([9u8; 32], 0);
            cas_store.update_oneshot(args_digest, Bytes::new()).await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory {
                    files: vec![
                        FileNode {
                            name: WORKER_SCRIPT_NAME.to_string(),
                            digest: Some(worker_script_digest.into()),
                            is_executable: true,
                            node_properties: None,
                        },
                        FileNode {
                            name: "args.txt".to_string(),
                            digest: Some(args_digest.into()),
                            is_executable: false,
                            node_properties: None,
                        },
                    ],
                    ..Default::default()
                },
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                platform: command.platform.clone(),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            Ok((action, action_digest))
        }

        async fn run_persistent_action(
            running_actions_manager: &Arc<RunningActionsManagerImpl>,
            slow_store: &Arc<MemoryStore>,
            action: &Action,
            action_digest: DigestInfo,
            operation_id: &str,
        ) -> Result<(String, ActionResourceUsage), Error> {
            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(ExecuteRequest {
                            action_digest: Some(action_digest.into()),
                            digest_function: ProtoDigestFunction::Sha256.into(),
                            ..Default::default()
                        }),
                        operation_id: operation_id.to_string(),
                        queued_timestamp: None,
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;
            let action_result = run_action(running_action_impl.clone()).await?;
            let count = slow_store
                .as_ref()
                .get_part_unchunked(action_result.output_files[0].digest, 0, None)
                .await
                .and_then(|content| {
                    String::from_utf8(content.to_vec()).map_err(|err| {
                        Error::from_std_err(Code::Internal, &err)
                            .append("Decoding persistent worker count.txt")
                    })
                })?;
            let usage = running_action_impl
                .resource_usage()
                .expect("usage is reported for every executed action");
            Ok((count, usage))
        }

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration {
                    // The pool is off unless asked for.
                    persistent_workers: PersistentWorkersSettings {
                        enabled: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::from_secs(30),
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);

        let worker_script = r#"#!/bin/sh
count=0
while IFS= read -r request; do
  if ! pwd -P >/dev/null 2>&1; then
    printf '{"exitCode":1,"output":"worker cwd was removed"}\n'
    continue
  fi
  count=$((count + 1))
  i=0
  while [ "$i" -lt 100000 ]; do i=$((i + 1)); done
  sandbox_dir=$(printf '%s' "$request" | sed -n 's/.*"sandboxDir":"\([^"]*\)".*/\1/p')
  printf '%s' "$count" > "$sandbox_dir/count.txt"
  printf '{"exitCode":0,"output":"count=%s"}\n' "$count"
done
"#;
        let worker_script_bytes = Bytes::from(worker_script);
        let worker_script_digest =
            compute_buf_digest(&worker_script_bytes, &mut DigestHasherFunc::Sha256.hasher());
        cas_store
            .update_oneshot(worker_script_digest, worker_script_bytes)
            .await?;
        let (action, action_digest) = create_action(&cas_store, worker_script_digest).await?;

        let (first, first_usage) = run_persistent_action(
            &running_actions_manager,
            &slow_store,
            &action,
            action_digest,
            "persistent_worker_first",
        )
        .await?;
        let (second, second_usage) = run_persistent_action(
            &running_actions_manager,
            &slow_store,
            &action,
            action_digest,
            "persistent_worker_second",
        )
        .await?;

        assert_eq!(first, "1");
        assert_eq!(
            second, "2",
            "second action must reuse the already-running persistent worker"
        );
        // Each request spins for well under one process-table snapshot's
        // lifetime, so CPU read from the snapshot would measure nothing; and
        // the pooled process is single-threaded, so a request charged more
        // than its own wall time carries another request's work.
        for usage in [&first_usage, &second_usage] {
            assert!(usage.cpu_time_ms > 0, "{usage:?}");
            assert!(usage.cpu_time_ms <= usage.wall_time_ms + 20, "{usage:?}");
        }
        Ok(())
    }

    // We've experienced deadlocks when uploading, so make only a single permit available and
    // check it's able to handle uploading some directories with some files in.

    // TODO(palfrey) This is unix only only because I was lazy and didn't spend the time to
    // build the bash-like commands in windows as well.

    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn upload_with_single_permit() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        // Take all but one FD permit away.
        let _permits = stream::iter(1..fs::OPEN_FILE_SEMAPHORE.available_permits())
            .then(|_| fs::OPEN_FILE_SEMAPHORE.acquire())
            .try_collect::<Vec<_>>()
            .await?;
        assert_eq!(1, fs::OPEN_FILE_SEMAPHORE.available_permits());

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);
        let action_result = {
            let arguments = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf '123 ' > ./test.txt; mkdir ./tst; printf '456 ' > ./tst/tst.txt; printf 'foo-stdout '; >&2 printf 'bar-stderr  '"
                .to_string(),
        ];
            let working_directory = "some_cwd";
            let command = Command {
                arguments,
                output_paths: vec!["test.txt".to_string(), "tst".to_string()],
                working_directory: working_directory.to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            };
            let command_digest = serialize_and_upload_message(
                &command,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory {
                    directories: vec![DirectoryNode {
                        name: working_directory.to_string(),
                        digest: Some(
                            serialize_and_upload_message(
                                &Directory::default(),
                                cas_store.as_pin(),
                                &mut DigestHasherFunc::Sha256.hasher(),
                            )
                            .await?
                            .into(),
                        ),
                    }],
                    ..Default::default()
                },
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                ..Default::default()
            };
            let action_digest = serialize_and_upload_message(
                &action,
                cas_store.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;

            let execute_request = ExecuteRequest {
                action_digest: Some(action_digest.into()),
                digest_function: ProtoDigestFunction::Sha256.into(),
                ..Default::default()
            };
            let operation_id = OperationId::default().to_string();

            let running_action_impl = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(execute_request),
                        operation_id,
                        queued_timestamp: None,
                        platform: action.platform.clone(),
                        worker_id: WORKER_ID.to_string(),
                    },
                )
                .await?;

            run_action(running_action_impl.clone()).await?
        };
        let file_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.output_files[0].digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&file_content)?, "123 ");
        let stdout_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.stdout_digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&stdout_content)?, "foo-stdout ");
        let stderr_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.stderr_digest, 0, None)
            .await?;
        assert_eq!(from_utf8(&stderr_content)?, "bar-stderr  ");
        let mut clock_time = make_system_time(0);
        assert_eq!(
            action_result,
            ActionResult {
                output_files: vec![FileInfo {
                    name_or_path: NameOrPath::Path("test.txt".to_string()),
                    digest: DigestInfo::try_new(
                        "c69e10a5f54f4e28e33897fbd4f8701595443fa8c3004aeaa20dd4d9a463483b",
                        4
                    )?,
                    is_executable: false,
                }],
                stdout_digest: DigestInfo::try_new(
                    "15019a676f057d97d1ad3af86f3cc1e623cb33b18ff28422bbe3248d2471cc94",
                    11
                )?,
                stderr_digest: DigestInfo::try_new(
                    "2375ab8a01ca11e1ea7606dfb58756c153d49733cde1dbfb5a1e00f39afacf06",
                    12
                )?,
                exit_code: 0,
                output_folders: vec![DirectoryInfo {
                    path: "tst".to_string(),
                    tree_digest: DigestInfo::try_new(
                        "95711c1905d4898a70209dd6e98241dcafb479c00241a1ea4ed8415710d706f3",
                        166,
                    )?,
                },],
                output_file_symlinks: vec![],
                output_directory_symlinks: vec![],
                server_logs: HashMap::new(),
                execution_metadata: ExecutionMetadata {
                    worker: WORKER_ID.to_string(),
                    queued_timestamp: SystemTime::UNIX_EPOCH,
                    worker_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_start_timestamp: increment_clock(&mut clock_time),
                    input_fetch_completed_timestamp: increment_clock(&mut clock_time),
                    execution_start_timestamp: increment_clock(&mut clock_time),
                    execution_completed_timestamp: increment_clock(&mut clock_time),
                    output_upload_start_timestamp: increment_clock(&mut clock_time),
                    output_upload_completed_timestamp: increment_clock(&mut clock_time),
                    worker_completed_timestamp: increment_clock(&mut clock_time),
                },
                error: None,
                message: String::new(),
            }
        );
        Ok(())
    }

    #[nativelink_test]
    async fn running_actions_manager_respects_action_timeout()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        // Ignore the sleep and immediately timeout.
        static ACTION_TIMEOUT: i64 = 1;
        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_work_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                // If action_timeout is the passed duration then return immediately,
                // which will cause the action to be killed and pass the test,
                // otherwise return pending and fail the test.
                sleep_fn: |duration| {
                    assert_eq!(duration.as_secs(), ACTION_TIMEOUT as u64);
                    Box::pin(future::ready(()))
                },
            },
        )?);
        #[cfg(target_family = "unix")]
        let arguments = vec!["sh".to_string(), "-c".to_string(), "sleep 2".to_string()];
        #[cfg(target_family = "windows")]
        let arguments = vec![
            "cmd".to_string(),
            "/C".to_string(),
            "ping -n 99999 127.0.0.1".to_string(),
        ];
        let command = Command {
            arguments,
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            platform: Some(Platform {
                properties: vec![Property {
                    name: "property_name".into(),
                    value: "property_value".into(),
                }],
            }),
            timeout: Some(prost_types::Duration {
                seconds: ACTION_TIMEOUT,
                nanos: 0,
            }),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let running_action_impl = running_actions_manager
            .clone()
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let result = run_action(running_action_impl).await?;

        #[cfg(target_family = "unix")]
        assert_eq!(result.exit_code, 9, "Action process should be been killed");
        #[cfg(target_family = "windows")]
        assert_eq!(result.exit_code, 1, "Action process should be been killed");
        Ok(())
    }

    #[nativelink_test]
    async fn test_handles_stale_directory_on_retry() -> Result<(), Error> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, ac_store, cas_store, _) = setup_stores().await?;
        let root_action_directory = make_temp_path("retry_work_directory");

        // Ensure root directory exists
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    cgroup_leaves: None,
                    max_concurrent_input_downloads: 0,
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 0,
                    resource_enforcement: None,
                    kill_grace: Duration::ZERO,
                    set_tmpdir: false,
                    buck2_file_capture: None,
                    entrypoint: None,
                    additional_environment: None,
                    disk: nativelink_worker::disk::DiskSettings::default(),
                },
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        // Create a simple action
        let command = Command {
            arguments: vec!["echo".to_string(), "test".to_string()],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };

        // Use a fixed operation ID to simulate retry with same ID
        let operation_id = "test-retry-operation-fixed-id".to_string();

        // Create the directory manually to simulate a previous failed action
        let action_directory = format!("{root_action_directory}/{operation_id}");
        eprintln!("Creating directory: {action_directory}");
        fs::create_dir_all(&action_directory).await?;

        // Also create the work subdirectory to ensure conflict
        let work_directory = format!("{action_directory}/work");
        fs::create_dir_all(&work_directory).await?;

        // Add a marker file to detect if directory is deleted and recreated
        let marker_file = format!("{action_directory}/marker.txt");
        tokio::fs::write(&marker_file, "test").await?;

        // Verify the directory was created
        assert!(
            tokio::fs::metadata(&action_directory).await.is_ok(),
            "Directory should exist"
        );
        assert!(
            tokio::fs::metadata(&work_directory).await.is_ok(),
            "Work directory should exist"
        );
        assert!(
            tokio::fs::metadata(&marker_file).await.is_ok(),
            "Marker file should exist"
        );

        // Now try to create an action with the same operation ID
        // This should fail with "File exists" error
        eprintln!("Attempting to create action with existing directory...");
        let result = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id: operation_id.clone(),
                    queued_timestamp: Some(SystemTime::now().into()),
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await;

        // Verify the behavior - with the fix, it should succeed after removing stale directory
        match result {
            Ok(_) => {
                // Check if the directory still exists and if marker file is gone
                let dir_exists = tokio::fs::metadata(&action_directory).await.is_ok();
                let marker_exists = tokio::fs::metadata(&marker_file).await.is_ok();
                eprintln!(
                    "SUCCESS: Directory collision handled gracefully. Directory exists: {dir_exists}, Marker exists: {marker_exists}"
                );
                assert!(
                    dir_exists,
                    "Directory should exist after successful creation"
                );
                assert!(
                    !marker_exists,
                    "Marker file should be gone - stale directory was cleaned up"
                );
                eprintln!(
                    "PASSED: The fix is working - stale directory was removed and action proceeded"
                );
            }
            Err(err) => {
                panic!("Expected success after fix, but got error: {err}");
            }
        }

        // Clean up
        fs::remove_dir_all(&root_action_directory).await?;
        Ok(())
    }

    #[nativelink_test]
    async fn test_retry_after_cleanup_succeeds() -> Result<(), Error> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, ac_store, cas_store, _) = setup_stores().await?;
        let root_action_directory = make_temp_path("retry_after_cleanup_work_directory");

        // Ensure root directory exists
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    cgroup_leaves: None,
                    max_concurrent_input_downloads: 0,
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 0,
                    resource_enforcement: None,
                    kill_grace: Duration::ZERO,
                    set_tmpdir: false,
                    buck2_file_capture: None,
                    entrypoint: None,
                    additional_environment: None,
                    disk: nativelink_worker::disk::DiskSettings::default(),
                },
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        // Create a simple action
        let command = Command {
            arguments: vec!["echo".to_string(), "test".to_string()],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };

        let operation_id = "test-retry-after-cleanup-fixed-id".to_string();

        // First, create and execute an action
        let action1 = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request.clone()),
                    operation_id: operation_id.clone(),
                    queued_timestamp: Some(SystemTime::now().into()),
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        // Clean up the action
        action1.cleanup().await?;

        // Give cleanup a moment to complete
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Now try to create another action with the same operation ID
        // This should succeed because the directory has been cleaned up
        let result = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id: operation_id.clone(),
                    queued_timestamp: Some(SystemTime::now().into()),
                    platform: None,
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await;

        assert!(
            result.is_ok(),
            "Expected success when creating action after cleanup, got: {:?}",
            result.err()
        );

        // Clean up
        if let Ok(action2) = result {
            action2.cleanup().await?;
        }
        fs::remove_dir_all(&root_action_directory).await?;
        Ok(())
    }

    #[nativelink_test]
    async fn test_canonical_path() -> Result<(), Error> {
        let (_fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);
        let operation_id = OperationId::default().to_string();
        let file_content_digest = DigestInfo::new([2u8; 32], 5);
        slow_store
            .as_ref()
            .update_oneshot(file_content_digest, "hello".into())
            .await?;
        let command = Command {
            arguments: vec!["touch".to_string(), "./some/path/test.txt".to_string()],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory {
                directories: vec![DirectoryNode {
                    name: "some_cwd".to_string(),
                    digest: Some(
                        serialize_and_upload_message(
                            &Directory::default(),
                            cas_store.as_pin(),
                            &mut DigestHasherFunc::Sha256.hasher(),
                        )
                        .await?
                        .into(),
                    ),
                }],
                ..Default::default()
            },
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let running_action_impl = running_actions_manager
            .create_and_add_action(
                "foo_worker_id".to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id,
                    queued_timestamp: None,
                    platform: action.platform.clone(),
                    worker_id: "foo_worker_id".to_string(),
                },
            )
            .await?;

        let mut bash_path = which::which("bash")
            .map_err(|e| Error::from_std_err(Code::Internal, &e))
            .err_tip(|| "Getting bash path")?;
        while let Ok(ref new_path) = std::fs::read_link(&bash_path) {
            bash_path = new_path
                .to_owned()
                .canonicalize()
                .err_tip(|| format!("Canonicalising {}", new_path.display()))?;
        }
        let cwd: PathBuf = env::current_dir()?;
        let relative_bash = pathdiff::diff_paths(&bash_path, &cwd).ok_or_else(|| {
            Error::new(
                Code::Internal,
                format!(
                    "Getting diff for {} and {}",
                    bash_path.display(),
                    cwd.display()
                ),
            )
        })?;
        info!(?relative_bash, ?cwd, "Canonicalise input");
        let canonical_path = running_action_impl
            .canonicalise_path(relative_bash.as_os_str(), &cwd.to_string_lossy().into())
            .await
            .err_tip(|| {
                format!(
                    "Canonicalising with {} and {}",
                    relative_bash.display(),
                    cwd.display()
                )
            })?;

        // Because of how pathdiff works, we get a relative_bash starting with
        // ../../../bin/bash in many test cases, so /usr/bin/bash is a good answer
        // But the initial bash path may well be /bin/bash, so permit this case
        // Note the canonicalisation like this only happens if both paths exist
        if canonical_path.to_str().unwrap() != "/usr/bin/bash"
            || bash_path.to_str().unwrap() != "/bin/bash"
        {
            // If it's anything else, check
            assert_eq!(canonical_path, bash_path);
        }
        Ok(())
    }

    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn test_arg0_is_relative_path() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);

        // Can't just use /bin/sh because of Nix paths
        let sh_path = which::which("sh")
            .map_err(|e| Error::from_std_err(Code::Internal, &e))
            .err_tip(|| "Getting sh_path path")?
            .to_string_lossy()
            .to_string();

        let input_root_digest = serialize_and_upload_message(
            &Directory {
                symlinks: vec![SymlinkNode {
                    name: "my_sh".to_string(),
                    target: sh_path,
                    node_properties: None,
                }],
                ..Default::default()
            },
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let command = Command {
            arguments: vec![
                "./my_sh".to_string(),
                "-c".to_string(),
                "printf \"%s\" \"$0\" > out.txt".to_string(),
            ],
            output_paths: vec!["out.txt".to_string()],
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let action_result = run_action(running_action_impl).await?;

        let stderr_content = slow_store
            .as_ref()
            .get_part_unchunked(action_result.stderr_digest, 0, None)
            .await?;
        assert_eq!(
            action_result.exit_code,
            0,
            "Action should succeed. stderr: {}",
            from_utf8(&stderr_content).unwrap_or("unreadable stderr")
        );

        assert_eq!(action_result.output_files.len(), 1);
        assert_eq!(
            action_result.output_files[0].name_or_path,
            NameOrPath::Path("out.txt".to_string())
        );

        let out_digest = action_result.output_files[0].digest;
        let out_content = slow_store
            .as_ref()
            .get_part_unchunked(out_digest, 0, None)
            .await?;

        assert_eq!(from_utf8(&out_content)?, "./my_sh");

        Ok(())
    }

    #[nativelink_test]
    async fn canonicalisation_failure() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let (_, _, cas_store, ac_store) = setup_stores().await?;

        let arguments = vec![
            "garbage/to-canonicalise".to_string(),
            "arguments".to_string(),
            "to test".to_string(),
        ];
        let command = Command {
            arguments,
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::MAX,
                max_download_timeout: Duration::MAX,
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let res = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .and_then(|action| action.prepare_action().and_then(RunningAction::execute))
            .await;
        assert!(res.is_err(), "{res:#?}");
        assert_eq!(res.unwrap_err(), Error::new_with_messages(Code::NotFound, vec![
            if cfg!(target_family = "windows") { "The system cannot find the path specified. (os error 3)" } else { "No such file or directory (os error 2)" },
            "Could not canonicalize path for command root garbage/to-canonicalise.",
            "Canonicalisation failure. Command=[\n    \"garbage/to-canonicalise\",\n    \"arguments\",\n    \"to test\",\n]"
            ].into_iter().map(String::from).collect()

        ));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_pgid_from_stat_extracts_field_after_comm() {
        use nativelink_worker::running_actions_manager::parse_pgid_from_stat;
        // /proc/<pid>/stat layout: pid (comm) state ppid pgrp ...
        assert_eq!(
            parse_pgid_from_stat("315 (perl) S 1 60 60 0 -1 0"),
            Some(60)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_pgid_from_stat_handles_comm_with_spaces_and_parens() {
        use nativelink_worker::running_actions_manager::parse_pgid_from_stat;
        // `comm` may contain spaces and parentheses; parsing must be relative
        // to the final ')'. Here pgrp == 777.
        assert_eq!(
            parse_pgid_from_stat("1234 (weird )( name) R 1 777 777 0 -1 0"),
            Some(777)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_cpu_ticks_from_stat_sums_user_and_system_time() {
        use nativelink_worker::running_actions_manager::parse_cpu_ticks_from_stat;
        // Fields after the final ')': state ppid pgrp session tty tpgid flags
        // minflt cminflt majflt cmajflt utime stime ...
        // utime = 120, stime = 34, so 154 ticks.
        assert_eq!(
            parse_cpu_ticks_from_stat(
                "315 (perl) S 1 60 60 0 -1 0 100 0 200 0 120 34 7 9 20 0 1 0"
            ),
            Some(154)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_cpu_ticks_from_stat_handles_comm_with_spaces_and_parens() {
        use nativelink_worker::running_actions_manager::parse_cpu_ticks_from_stat;
        // Same trap as the pgid parser: a `comm` containing ')' would shift
        // every field if parsed from the left.
        assert_eq!(
            parse_cpu_ticks_from_stat(
                "1234 (weird )( name) R 1 777 777 0 -1 0 1 2 3 4 11 22 0 0 0 0"
            ),
            Some(33)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_cpu_ticks_from_stat_rejects_malformed_input() {
        use nativelink_worker::running_actions_manager::parse_cpu_ticks_from_stat;
        assert_eq!(parse_cpu_ticks_from_stat("no parenthesis here"), None);
        // Truncated before utime.
        assert_eq!(
            parse_cpu_ticks_from_stat("123 (only) S 1 60 60 0 -1 0"),
            None
        );
        assert_eq!(parse_cpu_ticks_from_stat(""), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_pgid_from_stat_rejects_malformed_input() {
        use nativelink_worker::running_actions_manager::parse_pgid_from_stat;
        assert_eq!(parse_pgid_from_stat("no parenthesis here"), None);
        assert_eq!(parse_pgid_from_stat("123 (only) S"), None); // too few fields
        assert_eq!(parse_pgid_from_stat(""), None);
    }

    // Regression test for #2636: deeply nested directories with a single
    // semaphore permit previously deadlocked because dir_futures and
    // file_futures competed for the same permit inside try_join3.
    // The fix awaits dir_futures first so permits are released before
    // file/symlink uploads begin.

    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn upload_with_single_permit_nested_dirs() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        fn test_monotonic_clock() -> SystemTime {
            static CLOCK: AtomicU64 = AtomicU64::new(0);
            monotonic_clock(&CLOCK)
        }

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        // Take all but one FD permit away to trigger the deadlock scenario.
        let _permits = stream::iter(1..fs::OPEN_FILE_SEMAPHORE.available_permits())
            .then(|_| fs::OPEN_FILE_SEMAPHORE.acquire())
            .try_collect::<Vec<_>>()
            .await?;
        assert_eq!(1, fs::OPEN_FILE_SEMAPHORE.available_permits());

        let running_actions_manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
            RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            },
            Callbacks {
                now_fn: test_monotonic_clock,
                sleep_fn: |_duration| Box::pin(future::pending()),
            },
        )?);

        // Create 3-level nested dirs: out/a/b/ with files at each level.
        // This exercises recursive upload_directory under permit starvation.
        let arguments = vec![
            "sh".to_string(),
            "-c".to_string(),
            concat!(
                "mkdir -p ./out/a/b && ",
                "printf 'root ' > ./out/root.txt && ",
                "printf 'mid ' > ./out/a/mid.txt && ",
                "printf 'leaf ' > ./out/a/b/leaf.txt && ",
                "printf 'ok-stdout '; >&2 printf 'ok-stderr '"
            )
            .to_string(),
        ];
        let working_directory = "some_cwd";
        let command = Command {
            arguments,
            output_paths: vec!["out".to_string()],
            working_directory: working_directory.to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory {
                directories: vec![DirectoryNode {
                    name: working_directory.to_string(),
                    digest: Some(
                        serialize_and_upload_message(
                            &Directory::default(),
                            cas_store.as_pin(),
                            &mut DigestHasherFunc::Sha256.hasher(),
                        )
                        .await?
                        .into(),
                    ),
                }],
                ..Default::default()
            },
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let execute_request = ExecuteRequest {
            action_digest: Some(action_digest.into()),
            digest_function: ProtoDigestFunction::Sha256.into(),
            ..Default::default()
        };
        let operation_id = OperationId::default().to_string();

        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(execute_request),
                    operation_id,
                    queued_timestamp: None,
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        // This would deadlock before the fix in #2636 because nested
        // dir_futures and file_futures would compete for the single permit.
        let action_result = run_action(running_action_impl.clone()).await?;

        assert_eq!(action_result.exit_code, 0, "action should succeed");
        // Verify the nested directory tree was uploaded.
        assert_eq!(
            action_result.output_folders.len(),
            1,
            "expected one output directory"
        );
        assert_eq!(action_result.output_folders[0].path, "out");
        Ok(())
    }

    /// The members of an action are reached by two links, each needed
    /// where the other fails: process group, which survives an intermediate
    /// shell exiting and reparenting the work to the worker, and parent
    /// pid, which reaches a Bazel test that `set -m` put in a group of its
    /// own. Nothing in the worker's own group is ever counted.
    #[test]
    fn action_member_pids_follow_parent_and_group_links() {
        use nativelink_worker::running_actions_manager::{ProcEntry, action_member_pids};
        let entry = |pid, ppid, pgrp| ProcEntry { pid, ppid, pgrp };
        let worker_pgid = 1;
        let table = [
            entry(1, 0, 1),       // the worker, pid 1 in its pod
            entry(100, 1, 100),   // the action: test-setup.sh, group leader
            entry(102, 1, 100),   // a helper the shell forked and lost; kept its group
            entry(200, 100, 200), // the test binary, in its own group under set -m
            entry(201, 200, 200), // the test's child
            entry(202, 1, 200),   // the test's grandchild, reparented, still in its group
            entry(300, 1, 300),   // another action
            entry(301, 300, 300), // that action's child
            entry(400, 100, 1),   // impossible, but a member's child in the worker's group
        ];
        let members = action_member_pids(100, worker_pgid, &table);
        let mut got: Vec<u32> = members.into_iter().collect();
        got.sort_unstable();
        assert_eq!(got, vec![100, 102, 200, 201, 202]);
        // Nothing left of the action: an empty set, not the worker.
        assert!(action_member_pids(100, worker_pgid, &table[..1]).is_empty());
    }

    /// Once the wrapper is gone, a `set -m` test has no parent or group
    /// link to the action; the group an earlier sample found still reaches
    /// it. A remembered group with nothing left in it is dropped, so a
    /// reused group id is never signalled, and the worker's group is never
    /// a seed.
    #[test]
    fn action_membership_keeps_a_remembered_group() {
        use std::collections::HashSet;

        use nativelink_worker::running_actions_manager::{ProcEntry, action_membership};
        let entry = |pid, ppid, pgrp| ProcEntry { pid, ppid, pgrp };
        let worker_pgid = 1;
        let table = [
            entry(1, 0, 1),     // the worker
            entry(200, 1, 200), // the test, reparented after its wrapper exited
            entry(201, 200, 200),
            entry(300, 1, 300), // another action
        ];
        assert!(
            action_membership(&[100], worker_pgid, &table)
                .pids
                .is_empty()
        );
        let members = action_membership(&[100, 200, 250, worker_pgid], worker_pgid, &table);
        assert_eq!(members.pids, HashSet::from([200, 201]));
        assert_eq!(members.groups, HashSet::from([200]));
    }

    /// Live version of the above: a shell under `set -m` puts its
    /// background job in a new process group, as Bazel's test-setup.sh
    /// does with the test binary, and the sampler's membership still
    /// reaches it.
    #[cfg(target_os = "linux")]
    #[test]
    fn action_member_pids_live_reach_a_job_control_child() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;

        use nativelink_worker::running_actions_manager::{
            action_membership_live, parse_pgid_from_stat,
        };
        let mut child = std::process::Command::new("bash")
            .args(["-c", "set -m; sleep 30 & echo $!; wait"])
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("bash spawns");
        let shell_pid = child.id();
        let mut line = String::new();
        BufReader::new(child.stdout.take().expect("stdout is piped"))
            .read_line(&mut line)
            .expect("the shell prints the job's pid");
        let sleep_pid: u32 = line.trim().parse().expect("a pid");
        let sleep_stat =
            std::fs::read_to_string(format!("/proc/{sleep_pid}/stat")).expect("the job is alive");
        let sleep_pgrp = parse_pgid_from_stat(&sleep_stat).expect("a stat line");
        let members = action_membership_live(&[shell_pid]).pids;
        // SAFETY: killing the two processes this test started.
        unsafe {
            libc::kill(sleep_pid.cast_signed(), libc::SIGKILL);
            libc::kill(shell_pid.cast_signed(), libc::SIGKILL);
        }
        drop(child.wait());
        assert_ne!(
            sleep_pgrp, shell_pid,
            "set -m must have moved the job to its own process group for this test to mean anything"
        );
        assert!(members.contains(&shell_pid), "{members:?}");
        assert!(
            members.contains(&sleep_pid),
            "the job in its own process group must be a member: {members:?}"
        );
    }

    /// A kill needs the pressure to hold for the whole window; a dip starts
    /// over, and so does a kill, so the next one waits a full window.
    #[test]
    fn pressure_window_kills_only_after_sustained_pressure() {
        use nativelink_worker::running_actions_manager::PressureWindow;
        use tokio::time::Instant;
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut window = PressureWindow::new(40, Duration::from_secs(30));
        assert!(!window.observe(55.0, at(0)));
        assert!(!window.observe(55.0, at(29)));
        assert!(
            window.observe(40.0, at(30)),
            "at the threshold, for the window: kill"
        );
        assert!(
            !window.observe(55.0, at(31)),
            "a kill starts the window over"
        );
        assert!(!window.observe(55.0, at(60)));
        assert!(!window.observe(10.0, at(61)), "a dip starts over");
        assert!(!window.observe(55.0, at(62)));
        assert!(!window.observe(55.0, at(91)));
        assert!(window.observe(55.0, at(92)));
    }

    /// A sample reuses the last exact memory figure, never above its RSS,
    /// only while the RSS stays under 90% of the ceiling, within 10% of
    /// where it was, and for under two seconds; a sample before any exact
    /// figure must read one.
    #[test]
    fn exact_memory_is_reread_near_the_ceiling_on_drift_and_with_age() {
        use nativelink_worker::running_actions_manager::ExactMemoryGate;
        use tokio::time::Instant;
        let t0 = Instant::now();
        let at = |millis| t0 + Duration::from_millis(millis);

        let mut gate = ExactMemoryGate::new(Some(10_000));
        assert_eq!(gate.reuse(1_000, at(0)), None, "nothing read yet");
        gate.record(5_000, 2_000, at(0));
        assert_eq!(gate.reuse(5_000, at(250)), Some(2_000));
        assert_eq!(gate.reuse(5_500, at(250)), Some(2_000), "10% up");
        assert_eq!(gate.reuse(4_500, at(250)), Some(2_000), "10% down");
        assert_eq!(gate.reuse(5_501, at(250)), None, "over 10% up");
        assert_eq!(gate.reuse(4_499, at(250)), None, "over 10% down");
        assert_eq!(gate.reuse(5_000, at(1_999)), Some(2_000));
        assert_eq!(gate.reuse(5_000, at(2_000)), None, "two seconds old");

        gate.record(8_900, 8_900, at(0));
        assert_eq!(gate.reuse(8_999, at(250)), Some(8_900), "under 90%");
        assert_eq!(gate.reuse(9_000, at(250)), None, "at 90% of the ceiling");
        assert_eq!(
            gate.reuse(8_100, at(250)),
            Some(8_100),
            "never above the RSS"
        );

        let mut unlimited = ExactMemoryGate::new(None);
        unlimited.record(50_000, 40_000, at(0));
        assert_eq!(unlimited.reuse(50_000, at(250)), Some(40_000));
    }

    /// RFC-0018: the peak the keepalive reports only rises; the last figure
    /// follows every sample.
    #[test]
    fn memory_watch_peak_is_monotonic() {
        use nativelink_worker::running_actions_manager::ActionMemoryWatch;
        let watch = ActionMemoryWatch::default();
        assert_eq!(watch.peak_memory_kb(), 0, "nothing sampled yet");
        for (sample, peak) in [(100, 100), (400, 400), (250, 400), (0, 400), (401, 401)] {
            watch.observe(sample);
            assert_eq!(watch.last_memory_kb(), sample);
            assert_eq!(watch.peak_memory_kb(), peak, "after sampling {sample}");
        }
    }

    /// The kill lands on the action furthest over its reservation, or the
    /// largest when none is over, never on one without a sample, one
    /// already asked to die, or one that reserves the whole worker;
    /// nothing qualifying means no kill.
    #[test]
    fn pressure_victim_is_the_furthest_over_its_reservation() {
        use nativelink_worker::running_actions_manager::{PressureCandidate, pick_pressure_victim};
        const GIB: u64 = 1024 * 1024;
        let c = |item, last_kb, reserved_kb, kill_requested| PressureCandidate {
            item,
            last_kb,
            reserved_kb,
            kill_requested,
        };
        // A uses more but is within its reservation; B is 4 GiB over.
        assert_eq!(
            pick_pressure_victim(
                [
                    c("a", 15 * GIB, 16 * GIB, false),
                    c("b", 6 * GIB, 2 * GIB, false)
                ],
                None
            ),
            Some("b")
        );
        // Nobody over: the largest.
        assert_eq!(
            pick_pressure_victim(
                [
                    c("a", 500, 1_000, false),
                    c("c", 7_000, 8_000, false),
                    c("d", 0, 0, false)
                ],
                None
            ),
            Some("c")
        );
        // Already asked, or unsampled: never.
        assert_eq!(
            pick_pressure_victim([c("a", 0, 0, false), c("b", 9_000, 0, true)], None),
            None
        );
        // Reserving the whole worker: never, even when furthest over.
        assert_eq!(
            pick_pressure_victim(
                [
                    c("a", 40 * GIB, 32 * GIB, false),
                    c("b", 3 * GIB, 2 * GIB, false)
                ],
                Some(32 * GIB)
            ),
            Some("b")
        );
        assert_eq!(
            pick_pressure_victim([c("a", 40 * GIB, 32 * GIB, false)], Some(32 * GIB)),
            None
        );
        assert_eq!(
            pick_pressure_victim(Vec::<PressureCandidate<&str>>::new(), None),
            None
        );
    }

    /// With 20% headroom a 52 GiB pod advertises 40 GiB, so the largest
    /// reservation it is ever given is 40 GiB, well under its cgroup limit.
    /// An action holding that whole figure is still never the victim.
    #[test]
    fn pressure_victim_skips_an_action_reserving_the_advertised_memory() {
        use nativelink_config::cas_server::{CapacityConfig, CpuUnit, WorkerProperty};
        use nativelink_worker::capacity::{ObservedCapacity, advertised_memory_kb};
        use nativelink_worker::running_actions_manager::{PressureCandidate, pick_pressure_victim};
        const GIB: u64 = 1024 * 1024;
        let capacity = CapacityConfig {
            cpu_property_name: "cpu_count".to_string(),
            memory_property_name: "memory_kb".to_string(),
            cpu_unit: CpuUnit::Cores,
            overhead_cpu_millicores: 1000,
            overhead_memory_kb: 4 * GIB,
            memory_headroom_percent: None,
        };
        let largest = advertised_memory_kb(
            Some(&capacity),
            20,
            Some(ObservedCapacity {
                cpu_millicores: 14_000,
                memory_kb: 52 * GIB,
            }),
            &HashMap::<String, WorkerProperty>::new(),
            "memory_kb",
        );
        assert_eq!(largest, Some(40 * GIB));
        let candidates = || {
            [PressureCandidate {
                item: "whole",
                last_kb: 45 * GIB,
                reserved_kb: 40 * GIB,
                kill_requested: false,
            }]
        };
        assert_eq!(
            pick_pressure_victim(candidates(), Some(52 * GIB)),
            Some("whole")
        );
        assert_eq!(pick_pressure_victim(candidates(), largest), None);
    }

    /// An action running `arguments` on a manager with `memory: soft` and
    /// the pressure kill armed at a threshold the host never reaches, so
    /// only the test asks for a kill, under a 1 GiB reservation.
    #[cfg(target_os = "linux")]
    async fn pressure_armed_action(
        arguments: Vec<String>,
    ) -> Result<Arc<RunningActionImpl>, Box<dyn core::error::Error>> {
        #[cfg(target_os = "linux")]
        use nativelink_worker::running_actions_manager::UseNamespaces;
        use nativelink_worker::running_actions_manager::{MemoryLimit, PressureKill};
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    resource_enforcement: Some(ResourceEnforcement {
                        memory: Some(MemoryLimit {
                            property_name: "memory_kb".to_string(),
                            headroom_percent: 20,
                            largest_reservation_kb: None,
                            whole_worker_limit_kb: None,
                        }),
                        disk_property_name: None,
                        disk_soft: false,
                        disk_headroom_percent: 20,
                        // Armed, but a threshold the host never reaches: the
                        // test asks for the kill itself.
                        pressure_kill: Some(PressureKill {
                            full_avg10_percent: 100,
                            after: Duration::from_hours(1),
                        }),
                    }),
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: UseNamespaces::No,
            })?);
        let command = Command {
            arguments,
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_action_impl = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    // A reservation the sleep stays well under: nothing but
                    // the pressure kill can end it early.
                    platform: Some(Platform {
                        properties: vec![Property {
                            name: "memory_kb".into(),
                            value: "1048576".into(),
                        }],
                    }),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;
        Ok(running_action_impl)
    }

    /// A pressure kill goes through the same path as a ceiling breach: the
    /// process group dies at once, the result says the worker killed it for
    /// memory, so the scheduler requeues it with a larger reservation, and
    /// the error names the pressure.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn action_killed_under_memory_pressure_is_a_memory_kill()
    -> Result<(), Box<dyn core::error::Error>> {
        let running_action_impl =
            pressure_armed_action(vec!["sleep".to_string(), "30".to_string()]).await?;

        let started = std::time::Instant::now();
        let run = tokio::spawn(run_action(running_action_impl.clone()));
        // The monitor would do this once the sampler has a figure; the test
        // stands in for it.
        while running_action_impl.last_memory_kb() == 0 {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "the sampler never reported the sleeping action's memory"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        running_action_impl.request_memory_pressure_kill(55);
        let result = run.await??;
        let err = result
            .error
            .expect("a pressure-killed action must fail with an error");
        assert_eq!(err.code, Code::FailedPrecondition, "{err}");
        assert!(
            err.to_string().contains("memory pressure") && err.to_string().contains("55%"),
            "error should name the pressure: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the kill should land long before the 30s sleep ends"
        );
        let usage = running_action_impl
            .resource_usage()
            .expect("usage is reported for every executed action");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledMemory as i32,
            "{usage:?}"
        );
        assert!(usage.enforced, "the worker ended it: {usage:?}");
        Ok(())
    }

    /// Whether a pid is still a running process; a zombie waiting for a
    /// reaper that is not the test counts as gone.
    #[cfg(target_os = "linux")]
    fn process_running(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, rest)| !rest.trim_start().starts_with(['Z', 'X']))
        })
    }

    /// A `set -m` job in its own process group, as Bazel's test-setup.sh
    /// starts a test, under a wrapper that keeps running (`wait`) or exits
    /// after a second (`sleep 1`). Returns the action and where the job's
    /// pid lands.
    #[cfg(target_os = "linux")]
    async fn job_control_action(
        wrapper_tail: &str,
    ) -> Result<(Arc<RunningActionImpl>, PathBuf), Box<dyn core::error::Error>> {
        let pid_file = PathBuf::from(make_temp_path("job_control_pid"));
        fs::create_dir_all(pid_file.parent().expect("a temp path has a parent")).await?;
        let script = format!(
            "set -m; sleep 30 & echo $! > {}; {wrapper_tail}",
            pid_file.display()
        );
        let action =
            pressure_armed_action(vec!["bash".to_string(), "-c".to_string(), script]).await?;
        Ok((action, pid_file))
    }

    #[cfg(target_os = "linux")]
    async fn read_job_pid(pid_file: &Path) -> u32 {
        let started = std::time::Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "the job never wrote its pid"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A kill reaches a job that `set -m` moved out of the action's group:
    /// before, the kill went to the action's group alone, the job lived on
    /// with its memory, and the requeued action ran twice.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn pressure_kill_reaches_a_job_control_group() -> Result<(), Box<dyn core::error::Error>>
    {
        let (running_action_impl, pid_file) = job_control_action("wait").await?;
        let run = tokio::spawn(run_action(running_action_impl.clone()));
        let job_pid = read_job_pid(&pid_file).await;
        while running_action_impl.last_memory_kb() == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        running_action_impl.request_memory_pressure_kill(55);
        let result = run.await??;
        assert!(result.error.is_some(), "the action must fail: {result:?}");
        let started = std::time::Instant::now();
        while process_running(job_pid) && started.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let survived = process_running(job_pid);
        if survived {
            info!(job_pid, "Process survived, killing");
            // SAFETY: the job this test started.
            let res = unsafe { libc::kill(job_pid.cast_signed(), libc::SIGKILL) };
            info!(job_pid, res, "Kill result");
        }
        assert!(!survived, "the set -m job survived the kill");
        Ok(())
    }

    /// The same job after its wrapper has exited: nothing links it to the
    /// action any more but the group an earlier sample found, and the
    /// straggler sweep still ends it.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn straggler_sweep_reaches_an_orphaned_job_control_group()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_action_impl, pid_file) = job_control_action("sleep 1").await?;
        let started = std::time::Instant::now();
        drop(run_action(running_action_impl).await?);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the action should end soon after its wrapper"
        );
        let job_pid = read_job_pid(&pid_file).await;
        let survived = process_running(job_pid);
        if survived {
            info!(job_pid, "Process survived, killing");
            // SAFETY: the job this test started.
            let res = unsafe { libc::kill(job_pid.cast_signed(), libc::SIGKILL) };
            info!(job_pid, res, "Kill result");
        }
        assert!(!survived, "the orphaned set -m job survived the sweep");
        Ok(())
    }

    /// A killed action must not leave helper processes behind: the kill path
    /// signals the entire process group, so a grandchild that would survive a
    /// leader-only `SIGKILL` (it reparents to init but keeps its pgid) must
    /// also die.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn kill_reaps_entire_process_group() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                directory_cache: None,
            })?);

        // A unique sleep duration doubles as a pgrep-able marker for the
        // grandchild process.
        let marker_seconds = format!("9{}.271828", std::process::id() % 1000);
        let process_started_file = {
            let tmp_dir = make_temp_path("process_started_dir");
            fs::create_dir_all(&tmp_dir).await.unwrap();
            format!("{tmp_dir}/process_started")
        };
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("sleep {marker_seconds} & touch {process_started_file} && sleep 24h"),
            ],
            output_paths: vec![],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_action_impl = running_actions_manager
            .clone()
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;

        let run_action_fut = run_action(running_action_impl);
        tokio::pin!(run_action_fut);

        // Wait until the leader has spawned its children.
        loop {
            assert_eq!(futures::poll!(&mut run_action_fut), Poll::Pending);
            tokio::task::yield_now().await;
            match fs::metadata(&process_started_file).await {
                Ok(_) => break,
                Err(err) => {
                    assert_eq!(err.code, Code::NotFound, "Unknown error {err:?}");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }

        drop(futures::join!(run_action_fut, running_actions_manager.kill_all()).0);

        // The grandchild must be reaped by the group kill; poll briefly since
        // signal delivery is asynchronous.
        let marker = format!("sleep {marker_seconds}");
        let mut grandchild_alive = true;
        for _ in 0..300 {
            let output = tokio::process::Command::new("pgrep")
                .args(["-f", &marker])
                .output()
                .await?;
            if !output.status.success() {
                grandchild_alive = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !grandchild_alive,
            "Expected the grandchild '{marker}' to be killed with the process group"
        );
        Ok(())
    }

    /// The macOS resource-usage sampler must report both peak memory and CPU
    /// time for an action that burns CPU in a helper process.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn resource_usage_reports_cpu_and_memory() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";

        let (_, _, cas_store, ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store: cas_store.clone(),
                ac_store: Some(Store::new(ac_store.clone())),
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: false,
                directory_cache: None,
            })?);

        // Burn CPU in a helper for ~0.7s so the 250ms sampler observes it.
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "yes > /dev/null & Y=$!; sleep 0.7; kill $Y 2>/dev/null; true".to_string(),
            ],
            output_paths: vec![],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        let running_action = running_actions_manager
            .clone()
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: Some(make_system_time(1000).into()),
                    platform: action.platform.clone(),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?
            .prepare_action()
            .and_then(RunningAction::execute)
            .and_then(RunningAction::upload_results)
            .await?;

        let resource_usage = running_action
            .resource_usage()
            .expect("expected sampled resource usage on macOS");
        running_action.cleanup().await?;

        assert!(resource_usage.sampled, "usage must be marked sampled");
        assert!(
            resource_usage.peak_memory_kb > 0,
            "expected nonzero peak memory, got {resource_usage:?}"
        );
        assert!(
            (10..120_000).contains(&resource_usage.cpu_time_ms),
            "expected plausible CPU time (10ms..120s), got {resource_usage:?}"
        );
        Ok(())
    }

    /// Whether a process this test started is gone: exited (a zombie
    /// waiting for whoever adopted it counts) or reaped.
    #[cfg(target_family = "unix")]
    fn job_is_gone(pid: i32) -> bool {
        #[cfg(target_os = "linux")]
        return u32::try_from(pid).is_ok_and(|pid| process_has_terminated(pid).unwrap_or(false));
        // SAFETY: a probe with signal 0 delivers nothing.
        #[cfg(not(target_os = "linux"))]
        return unsafe { libc::kill(pid, 0) } != 0;
    }

    /// The host pid of the job running `sleep {duration}`, once it runs. On
    /// Linux it is found by that command line: the action may run in mount
    /// and PID namespaces of its own, where the pid it sees is not the
    /// host's and a file beside its directory is hidden from the host.
    /// Elsewhere it reads the pid the action wrote in its own directory.
    #[cfg(target_os = "linux")]
    fn find_job(_work_directory: &str, duration: &str) -> Option<i32> {
        let wanted = format!("sleep\0{duration}\0");
        std::fs::read_dir("/proc")
            .ok()?
            .flatten()
            .find_map(|entry| {
                let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
                let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
                (cmdline == wanted.as_bytes()).then_some(pid)
            })
    }

    #[cfg(all(target_family = "unix", not(target_os = "linux")))]
    fn find_job(work_directory: &str, _duration: &str) -> Option<i32> {
        std::fs::read_to_string(format!("{work_directory}/job.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// A kill reaches a job that `set -m` moved to a process group of its
    /// own while its parent stayed in the action's. The job is found by
    /// following parent pids, so the scan has to come before any signal:
    /// with the parent killed first, the job is reparented and missed. Six
    /// rounds, since a sample that recorded the job's group first would hide
    /// the order.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn a_kill_reaches_a_job_that_left_the_action_group()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration::default(),
        )
        .await?;
        for round in 0..6 {
            // A sleep no other process runs, so the job can be told apart.
            let duration = format!("30.{}{round}", std::process::id());
            let action_digest = upload_action(
                &cas_store,
                &Command {
                    arguments: vec![
                        "bash".to_string(),
                        "-c".to_string(),
                        format!("set -m; sleep {duration} & echo $! > job.pid; wait"),
                    ],
                    working_directory: ".".to_string(),
                    environment_variables: vec![EnvironmentVariable {
                        name: "PATH".to_string(),
                        value: env::var("PATH").unwrap(),
                    }],
                    ..Default::default()
                },
            )
            .await?;
            let action = running_actions_manager
                .create_and_add_action(
                    WORKER_ID.to_string(),
                    dispatch_with_properties(action_digest, &[]),
                )
                .await?;
            let work_directory = action.get_work_directory().clone();
            let run = nativelink_util::spawn!("job_action", run_action(action));
            let give_up = std::time::Instant::now() + Duration::from_secs(20);
            let job_pid = loop {
                if let Some(pid) = find_job(&work_directory, &duration) {
                    break pid;
                }
                assert!(
                    std::time::Instant::now() < give_up,
                    "round {round}: the job never started"
                );
                tokio::task::yield_now().await;
            };
            running_actions_manager.kill_all().await;
            drop(run.await?);
            while !job_is_gone(job_pid) {
                if std::time::Instant::now() > give_up {
                    // SAFETY: ending a process this test started.
                    unsafe { libc::kill(job_pid, libc::SIGKILL) };
                    panic!("round {round}: the job outlived the kill");
                }
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }

    /// A whole action (admitted against its disk reservation, its program
    /// resolved, forked, sampled, killed, uploaded and cleaned up) with the
    /// thread that polls every task marked: none of the worker's blocking
    /// calls (`/proc` reads, `statvfs`, the stamp, the program's path, the
    /// fork, the `/proc` scan of a kill) may run there, or it delays every
    /// other task on the worker.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn an_action_makes_no_blocking_call_on_the_runtime_thread()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: root_action_directory.clone(),
                execution_configuration: ExecutionConfiguration {
                    resource_enforcement: Some(ResourceEnforcement {
                        memory: Some(MemoryLimit {
                            property_name: "memory_kb".to_string(),
                            headroom_percent: 20,
                            largest_reservation_kb: None,
                            whole_worker_limit_kb: None,
                        }),
                        disk_property_name: Some("disk_kb".to_string()),
                        disk_soft: true,
                        disk_headroom_percent: 20,
                        pressure_kill: None,
                    }),
                    ..Default::default()
                },
                cas_store: cas_store.clone(),
                ac_store: None,
                historical_store: Store::new(cas_store.clone()),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                    ..Default::default()
                },
                max_action_timeout: Duration::MAX,
                max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
                max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
                max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
                max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
                timeout_handled_externally: false,
                active_input_leases: true,
                #[cfg(target_os = "linux")]
                readonly_input_mounts: Vec::new(),
                directory_cache: None,
                #[cfg(target_os = "linux")]
                use_namespaces: use_namespaces(),
            })?);

        // From here on: this test's runtime has one thread, this one. The
        // manager above was built before the mark because it reads the
        // cgroup once at startup, before any task depends on the thread.
        nativelink_worker::blocking::mark_async_thread();

        let started_directory = make_temp_path("started");
        fs::create_dir_all(&started_directory).await?;
        let started = format!("{started_directory}/started");
        let action_digest = upload_action(
            &cas_store,
            &Command {
                // Named by path, so the program is resolved on the filesystem.
                arguments: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    format!("touch {started} && sleep 24h"),
                ],
                working_directory: ".".to_string(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap(),
                }],
                ..Default::default()
            },
        )
        .await?;
        let action = running_actions_manager
            .create_and_add_action(
                "foo_worker_id".to_string(),
                dispatch_with_properties(
                    action_digest,
                    &[
                        ("memory_kb", "4194304".to_string()),
                        ("disk_kb", "1024".to_string()),
                    ],
                ),
            )
            .await?;
        let action = action.prepare_action().await?;
        let run = action
            .clone()
            .execute()
            .and_then(RunningAction::upload_results)
            .and_then(RunningAction::get_finished_result)
            .then(|result| async move {
                action.cleanup().await?;
                result
            });
        tokio::pin!(run);
        // Until the command runs; each look is file work, which yields.
        let give_up = std::time::Instant::now() + Duration::from_secs(30);
        while fs::metadata(&started).await.is_err() {
            assert_eq!(futures::poll!(&mut run), Poll::Pending);
            assert!(
                std::time::Instant::now() < give_up,
                "the command never started"
            );
        }
        let (result, ()) = futures::join!(run, running_actions_manager.kill_all());
        result?;

        assert_eq!(
            nativelink_worker::blocking::calls_on_this_thread(),
            0,
            "blocking calls ran on the thread that polls the worker's tasks"
        );
        Ok(())
    }

    /// Grows a 256 MiB string in user space. A `read` into a large buffer
    /// can have its allocation refused without a kill; a user-space
    /// allocation always meets the OOM killer.
    #[cfg(target_os = "linux")]
    const HOG: &str =
        "exec awk 'BEGIN { s = \"x\"; while (length(s) < 268435456) s = s s; print length(s) }'";

    /// A cgroup of its own under the root the Linux gate took over, for
    /// actions to take leaves from; `None` unless the gate says
    /// `NL_TEST_CGROUP=delegated`.
    #[cfg(target_os = "linux")]
    fn leaf_pool(
        name: &str,
        bound_bytes: Option<u64>,
    ) -> Option<Arc<nativelink_worker::cgroup_leaf::LeafPool>> {
        use std::collections::HashSet;

        use nativelink_worker::cgroup_leaf::{LeafPool, RealFs, Takeover, delegate};
        if env::var("NL_TEST_CGROUP").as_deref() != Ok("delegated") {
            eprintln!("SKIP: NL_TEST_CGROUP is not delegated");
            return None;
        }
        let root =
            PathBuf::from("/sys/fs/cgroup").join(format!("rt-{name}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        if let Some(bound_bytes) = bound_bytes {
            std::fs::write(root.join("memory.max"), bound_bytes.to_string()).unwrap();
            // A node without swap, as nodes are by default: with swap, the
            // bound holds memory and an unreserved action swaps past it.
            if root.join("memory.swap.max").exists() {
                std::fs::write(root.join("memory.swap.max"), "0").unwrap();
            }
        }
        let delegated = delegate(
            &RealFs,
            &Takeover {
                mount_root: Path::new("/sys/fs/cgroup"),
                own: &root,
                ours: &HashSet::new(),
                overhead_kb: 0,
            },
        )
        .unwrap();
        Some(Arc::new(LeafPool::new(RealFs, delegated.actions)))
    }

    /// Runs `script` under `sh -c` as an action with leaves from `pool`,
    /// reserving `memory_kb` when given, with memory enforced, in the
    /// action namespaces when `namespaced` (a cgroup namespace hides the
    /// leaf's path from the action).
    #[cfg(target_os = "linux")]
    async fn run_in_leaves(
        pool: Arc<nativelink_worker::cgroup_leaf::LeafPool>,
        script: &str,
        memory_kb: Option<&str>,
        namespaced: bool,
    ) -> Result<(ActionResult, ActionResourceUsage), Box<dyn core::error::Error>> {
        let running_action_impl = leaf_action(pool, script, memory_kb, namespaced).await?;
        let result = run_action(running_action_impl.clone()).await?;
        let usage = running_action_impl
            .resource_usage()
            .expect("usage is reported for every executed action");
        Ok((result, usage))
    }

    /// The action [`run_in_leaves`] runs, created and not yet started.
    #[cfg(target_os = "linux")]
    async fn leaf_action(
        pool: Arc<nativelink_worker::cgroup_leaf::LeafPool>,
        script: &str,
        memory_kb: Option<&str>,
        namespaced: bool,
    ) -> Result<Arc<RunningActionImpl>, Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "leaf_worker";
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("leaf_actions");
        fs::create_dir_all(&root_action_directory).await?;
        let manager = Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
            root_action_directory,
            execution_configuration: ExecutionConfiguration {
                cgroup_leaves: Some(pool),
                resource_enforcement: Some(ResourceEnforcement {
                    memory: Some(MemoryLimit {
                        property_name: "memory_kb".to_string(),
                        headroom_percent: 20,
                        largest_reservation_kb: None,
                        whole_worker_limit_kb: None,
                    }),
                    disk_property_name: None,
                    disk_soft: false,
                    disk_headroom_percent: 20,
                    pressure_kill: None,
                }),
                ..Default::default()
            },
            cas_store: cas_store.clone(),
            ac_store: None,
            historical_store: Store::new(cas_store.clone()),
            upload_action_result_config: &UploadActionResultConfig {
                upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
                ..Default::default()
            },
            max_action_timeout: Duration::MAX,
            max_upload_timeout: Duration::from_secs(DEFAULT_MAX_UPLOAD_TIMEOUT),
            max_download_timeout: Duration::from_secs(DEFAULT_MAX_DOWNLOAD_TIMEOUT),
            max_cleanup_wait: Duration::from_secs(DEFAULT_MAX_CLEANUP_WAIT),
            max_cleanup_backoff: Duration::from_millis(DEFAULT_MAX_CLEANUP_BACKOFF),
            timeout_handled_externally: false,
            active_input_leases: false,
            readonly_input_mounts: Vec::new(),
            directory_cache: None,
            use_namespaces: if namespaced {
                use_namespaces()
            } else {
                nativelink_worker::running_actions_manager::UseNamespaces::No
            },
        })?);
        let command = Command {
            arguments: vec!["sh".to_string(), "-c".to_string(), script.to_string()],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let command_digest = serialize_and_upload_message(
            &command,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory::default(),
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let action = Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(input_root_digest.into()),
            ..Default::default()
        };
        let action_digest = serialize_and_upload_message(
            &action,
            cas_store.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let properties = memory_kb
            .map(|memory_kb| Property {
                name: "memory_kb".into(),
                value: memory_kb.into(),
            })
            .into_iter()
            .collect();
        let running_action_impl = manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                StartExecute {
                    request_metadata: None,
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(action_digest.into()),
                        digest_function: ProtoDigestFunction::Sha256.into(),
                        ..Default::default()
                    }),
                    operation_id: OperationId::default().to_string(),
                    queued_timestamp: None,
                    platform: Some(Platform { properties }),
                    worker_id: WORKER_ID.to_string(),
                },
            )
            .await?;
        Ok(running_action_impl)
    }

    /// Shared memory an action's processes leave behind stays charged to
    /// its leaf after they end: an action that staged its outputs in
    /// `/dev/shm` does not say its memory is free.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn shared_memory_left_in_the_leaf_is_not_freed_memory()
    -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("shm", None) else {
            return Ok(());
        };
        let shm = format!("/dev/shm/leaf-staged-{}", std::process::id());
        let action =
            leaf_action(pool, &format!("head -c 96M /dev/zero > {shm}"), None, false).await?;
        let action = action
            .prepare_action()
            .and_then(RunningAction::execute)
            .await?;
        let ended = action.processes_ended();
        std::fs::remove_file(&shm)?;
        action.upload_results().await?.cleanup().await?;
        assert!(!ended, "96 MiB left in /dev/shm counted as freed memory");
        Ok(())
    }

    /// An action's leaf is given back emptied before `execute` returns, so
    /// the action can say every process it started has ended, a straggler
    /// left in the background included.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn an_emptied_leaf_says_the_processes_ended() -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("ended", None) else {
            return Ok(());
        };
        let action = leaf_action(pool.clone(), "sleep 600 & exit 0", None, false).await?;
        let action = action
            .prepare_action()
            .and_then(RunningAction::execute)
            .await?;
        assert!(action.processes_ended());
        assert_eq!(pool.free_len(), 1, "the leaf is back in the pool, empty");
        action.upload_results().await?.cleanup().await?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn an_action_runs_in_a_leaf_of_its_own() -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("runs", None) else {
            return Ok(());
        };
        let (result, _) = run_in_leaves(
            pool.clone(),
            "grep -q '/actions/s0$' /proc/self/cgroup && test \"$(cat /proc/self/oom_score_adj)\" = 1000",
            None,
            false,
        )
        .await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert_eq!(pool.free_len(), 1, "the leaf is back in the pool");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn the_kernel_limit_is_twice_the_soft_line() -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("limit", None) else {
            return Ok(());
        };
        // 100000 KiB reserved: the soft line is 120000 KiB, the kernel's
        // twice that.
        let (result, _) = run_in_leaves(
            pool,
            "test \"$(cat /sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)/memory.max)\" = 245760000",
            Some("100000"),
            false,
        )
        .await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn a_namespaced_action_sees_its_leaf_as_root() -> Result<(), Box<dyn core::error::Error>>
    {
        let Some(pool) = leaf_pool("cgns", None) else {
            return Ok(());
        };
        assert!(
            !matches!(
                use_namespaces(),
                nativelink_worker::running_actions_manager::UseNamespaces::No
            ),
            "a delegated cgroup comes with namespaces in the Linux gate"
        );
        let (result, _) = run_in_leaves(
            pool,
            "test \"$(sed -n 's/^0:://p' /proc/self/cgroup)\" = /",
            None,
            true,
        )
        .await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn a_reused_leaf_reports_deltas() -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("deltas", None) else {
            return Ok(());
        };
        let shm = format!("/dev/shm/leaf-delta-{}", std::process::id());
        let (_, first) = run_in_leaves(
            pool.clone(),
            &format!("head -c 8M /dev/zero > {shm}"),
            None,
            false,
        )
        .await?;
        let (_, second) = run_in_leaves(pool.clone(), "true", None, false).await?;
        std::fs::remove_file(&shm)?;
        assert_eq!(pool.free_len(), 1, "both ran in the one leaf");
        assert!(first.peak_memory_kb >= 8 * 1024, "{first:?}");
        assert!(
            second.peak_memory_kb < 4 * 1024,
            "the leftover is not the second action's: {second:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn cpu_is_counted_for_processes_that_already_exited()
    -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("cpu", None) else {
            return Ok(());
        };
        // Short busy processes one after another: most start and end between
        // two samples of the process table.
        let (_, usage) = run_in_leaves(
            pool,
            "for n in $(seq 20); do sh -c 'i=0; while [ $i -lt 30000 ]; do i=$((i+1)); done'; done",
            None,
            false,
        )
        .await?;
        assert!(
            usage.cpu_time_ms * 2 >= usage.wall_time_ms,
            "a busy action's CPU time is most of its wall time: {usage:?}"
        );
        Ok(())
    }

    /// The same without a leaf: the process sampler misses most of these
    /// processes, and the action's own figure at exit counts them.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn cpu_is_counted_for_exited_processes_without_a_leaf()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, _ac_store) = setup_stores().await?;
        let root_action_directory = make_temp_path("root_action_directory");
        fs::create_dir_all(&root_action_directory).await?;
        let manager = enforcing_manager(
            &root_action_directory,
            &cas_store,
            ExecutionConfiguration::default(),
        )
        .await?;
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                "for n in $(seq 20); do sh -c 'i=0; while [ $i -lt 30000 ]; do i=$((i+1)); done'; done"
                    .to_string(),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let action_digest = upload_action(&cas_store, &command).await?;
        let action = manager
            .create_and_add_action(
                "foo_worker_id".to_string(),
                dispatch_with_properties(action_digest, &[]),
            )
            .await?;
        let result = run_action(action.clone()).await?;
        let usage = action
            .resource_usage()
            .expect("usage is reported for every executed action");
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert!(
            usage.cpu_time_ms * 2 >= usage.wall_time_ms,
            "a busy action's CPU time is most of its wall time: {usage:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn the_kernel_kills_at_twice_the_soft_line() -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("ownkill", None) else {
            return Ok(());
        };
        // 50000 KiB reserved: the kernel's line is 120000 KiB, and a string
        // doubling to 256 MiB is past it before two samples.
        let (result, usage) = run_in_leaves(pool, HOG, Some("50000"), false).await?;
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledMemory as i32,
            "{usage:?}"
        );
        let err = result.error.expect("a kernel kill is the action's error");
        assert!(
            err.to_string().contains("memory limit of 120000 KiB"),
            "{err}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn the_soft_line_tolerates_one_sample() -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("spike", None) else {
            return Ok(());
        };
        // 80 MiB for a moment: over the 60000 KiB soft line, under the
        // kernel's 120000 KiB.
        let (result, usage) = run_in_leaves(
            pool,
            "dd if=/dev/zero of=/dev/null bs=80M count=1 2>/dev/null",
            Some("50000"),
            false,
        )
        .await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::Completed as i32,
            "{usage:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn an_unreserved_action_killed_by_the_bound_is_escalated()
    -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("bound-free", Some(100 * 1024 * 1024)) else {
            return Ok(());
        };
        let (_, usage) = run_in_leaves(pool, HOG, None, false).await?;
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledMemory as i32,
            "{usage:?}"
        );
        Ok(())
    }

    /// An action alone under the bound filled it itself, within its
    /// reservation or not: its kill there is a memory kill, which the
    /// scheduler escalates, or ends as one no worker can run.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn an_action_alone_under_the_bound_killed_there_is_a_memory_kill()
    -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("bound-alone", Some(100 * 1024 * 1024)) else {
            return Ok(());
        };
        // 200000 KiB reserved: its own lines are far above the 100 MiB bound.
        let (result, usage) = run_in_leaves(pool, HOG, Some("200000"), false).await?;
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledMemory as i32,
            "{result:?} {usage:?}"
        );
        Ok(())
    }

    /// One killed at the bound within its reservation while another action
    /// runs beside it is that one's victim: aborted, not escalated.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn an_action_within_its_reservation_killed_by_the_bound_beside_another_is_aborted()
    -> Result<(), Box<dyn core::error::Error>> {
        use nativelink_util::action_messages::BOUND_KILL_ERROR_TIP;
        let Some(pool) = leaf_pool("bound-held", Some(100 * 1024 * 1024)) else {
            return Ok(());
        };
        let started = format!("/tmp/bound-held-started-{}", std::process::id());
        let marker = format!("/tmp/bound-held-{}", std::process::id());
        // Small, and never the kernel's pick.
        let neighbour =
            format!("{UNKILLABLE}; touch {started}; while [ ! -e {marker} ]; do sleep 0.05; done");
        let beside = async {
            run_in_leaves(pool.clone(), &neighbour, None, false)
                .await
                .map(|(result, _)| result.exit_code)
                .map_err(|err| err.to_string())
        };
        let held = async {
            while !Path::new(&started).exists() {
                tokio::task::yield_now().await;
            }
            // 200000 KiB reserved: its own lines are far above the 100 MiB bound.
            let held = run_in_leaves(pool.clone(), HOG, Some("200000"), false)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string());
            std::fs::write(&marker, b"").expect("the marker is written");
            held
        };
        let (beside, held) = futures::join!(beside, held);
        drop(std::fs::remove_file(&marker));
        drop(std::fs::remove_file(&started));
        assert_eq!(beside?, 0, "the neighbour ran to its end");
        let err = held.expect_err("a bound kill within the reservation ends the attempt");
        assert!(err.contains(BOUND_KILL_ERROR_TIP), "{err}");
        Ok(())
    }

    /// An action that fails while the actions' bound refused memory, with
    /// no kill in its own leaf, ends as aborted. The kernel kills where it
    /// can, so the bound's refusal here is a hog's in another leaf, killed
    /// there; the action fails on its own meanwhile, out of the kernel's
    /// reach, as one refused an allocation would.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn a_failure_while_the_bound_refused_memory_without_a_kill_is_aborted()
    -> Result<(), Box<dyn core::error::Error>> {
        use nativelink_util::action_messages::BOUND_KILL_ERROR_TIP;
        let Some(pool) = leaf_pool("bound-refused", Some(100 * 1024 * 1024)) else {
            return Ok(());
        };
        let started = format!("/tmp/bound-refused-started-{}", std::process::id());
        let marker = format!("/tmp/bound-refused-{}", std::process::id());
        let script = format!(
            "echo -1000 > /proc/self/oom_score_adj; touch {started}; while [ ! -e {marker} ]; do sleep 0.05; done; exit 3"
        );
        // Errors as text: the joined futures hold one's while the other runs.
        let failing = async {
            run_in_leaves(pool.clone(), &script, None, false)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
        };
        let hog = async {
            // Once the other action runs in its leaf, its counters taken.
            while !Path::new(&started).exists() {
                tokio::task::yield_now().await;
            }
            let usage = run_in_leaves(pool.clone(), HOG, None, false)
                .await
                .map(|(_, usage)| usage)
                .map_err(|err| err.to_string());
            std::fs::write(&marker, b"").expect("the marker is written");
            usage
        };
        let (failed, hogged) = futures::join!(failing, hog);
        drop(std::fs::remove_file(&marker));
        drop(std::fs::remove_file(&started));
        assert_eq!(
            hogged?.outcome,
            ResourceOutcome::KilledMemory as i32,
            "the hog is killed at the bound"
        );
        let err = failed.expect_err("a failure while the bound refused memory ends the attempt");
        assert!(err.contains(BOUND_KILL_ERROR_TIP), "{err}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn a_reserved_action_over_its_line_killed_by_the_bound_is_escalated()
    -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("bound-over", Some(100 * 1024 * 1024)) else {
            return Ok(());
        };
        // 48000 KiB reserved: the soft line is 57600 KiB and the kernel's
        // 115200 KiB, above the 100 MiB bound. A dd holds 64 MiB, blocked
        // on a pipe, for one or two samples (two are the soft line's kill),
        // then a string grows past the bound.
        let (result, usage) = run_in_leaves(
            pool,
            &format!(
                "dd if=/dev/zero bs=64M count=1 2>/dev/null | {{ head -c 1 >/dev/null; sleep 0.33; {HOG}; }}"
            ),
            Some("48000"),
            false,
        )
        .await?;
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledMemory as i32,
            "{result:?} {usage:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn a_reused_leafs_leftover_is_not_the_next_actions_to_fit()
    -> Result<(), Box<dyn core::error::Error>> {
        // A bound far above both actions, for a node without swap: with
        // swap, the kernel swaps the leftover out to meet a lower limit.
        let Some(pool) = leaf_pool("carry", Some(1 << 30)) else {
            return Ok(());
        };
        let shm = format!("/dev/shm/leaf-carry-{}", std::process::id());
        run_in_leaves(
            pool.clone(),
            &format!("head -c 40M /dev/zero > {shm}"),
            None,
            false,
        )
        .await?;
        // 16384 KiB reserved: the kernel's line is 39320 KiB, less than the
        // 40 MiB the first action left in the leaf.
        let second = run_in_leaves(
            pool,
            "grep -q '/actions/s0$' /proc/self/cgroup && head -c 1M /dev/zero | wc -c",
            Some("16384"),
            false,
        )
        .await;
        std::fs::remove_file(&shm)?;
        let (result, usage) = second?;
        assert_eq!(result.exit_code, 0, "{result:?} {usage:?}");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::Completed as i32,
            "{usage:?}"
        );
        Ok(())
    }

    /// Makes the action's processes ones the kernel never kills for memory,
    /// so an allocation past a limit is refused instead.
    #[cfg(target_os = "linux")]
    const UNKILLABLE: &str = "echo -1000 > /proc/self/oom_score_adj";

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn an_action_that_fails_after_its_own_limit_refused_it_memory_is_a_memory_kill()
    -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("refused", None) else {
            return Ok(());
        };
        // 50000 KiB reserved: the kernel's line is 120000 KiB, so the read
        // of 256 MiB comes back short. The check runs once dd is gone: at
        // the line, any process in the leaf can be refused.
        let (result, usage) = run_in_leaves(
            pool,
            &format!(
                "{UNKILLABLE}; dd if=/dev/zero of=/dev/null bs=256M count=1 2>dd.err; grep -q '^268435456 bytes' dd.err"
            ),
            Some("50000"),
            false,
        )
        .await?;
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledMemory as i32,
            "{result:?} {usage:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn an_action_that_succeeds_after_its_own_limit_refused_it_memory_succeeds()
    -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("refused-ok", None) else {
            return Ok(());
        };
        let (result, usage) = run_in_leaves(
            pool,
            // Its report to a pipe could be refused too.
            &format!("{UNKILLABLE}; exec dd if=/dev/zero of=/dev/null bs=256M count=1 2>/dev/null"),
            Some("50000"),
            false,
        )
        .await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::Completed as i32,
            "{usage:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn an_action_the_leaf_check_misreads_keeps_running()
    -> Result<(), Box<dyn core::error::Error>> {
        use nativelink_worker::cgroup_leaf::{LeafPool, RealFs};
        let Some(pool) = leaf_pool("misread", None) else {
            return Ok(());
        };
        // The same cgroup under another name: the check after spawn does
        // not find that name in the action's cgroup path.
        let elsewhere = PathBuf::from(make_temp_path("misread"));
        std::fs::create_dir_all(elsewhere.parent().unwrap())?;
        std::os::unix::fs::symlink(pool.actions(), &elsewhere)?;
        let (result, _) = run_in_leaves(
            Arc::new(LeafPool::new(RealFs, elsewhere)),
            "sleep 0.5",
            None,
            false,
        )
        .await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn a_bound_kill_of_a_straggler_leaves_a_success_a_success()
    -> Result<(), Box<dyn core::error::Error>> {
        let Some(pool) = leaf_pool("bound-straggler", Some(100 * 1024 * 1024)) else {
            return Ok(());
        };
        // The shell outlives the kill and exits 0; its child is killed at
        // the bound.
        let (result, usage) = run_in_leaves(
            pool,
            &format!("{UNKILLABLE}; (echo 1000 > /proc/self/oom_score_adj; {HOG}); exit 0"),
            None,
            false,
        )
        .await?;
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::Completed as i32,
            "{usage:?}"
        );
        Ok(())
    }
}
