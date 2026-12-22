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
    use std::path::Path;
    #[cfg(target_family = "unix")]
    use std::path::PathBuf;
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
        VerifySpec,
    };
    #[cfg(any(target_family = "unix", target_os = "windows"))]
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
    use nativelink_store::ac_utils::{get_and_decode_digest, serialize_and_upload_message};
    use nativelink_store::fast_slow_store::FastSlowStore;
    use nativelink_store::filesystem_store::FilesystemStore;
    use nativelink_store::memory_store::MemoryStore;
    use nativelink_store::verify_store::VerifyStore;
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
    use nativelink_worker::persistent_worker::PoolConfig;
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
    #[cfg(target_family = "unix")]
    use nativelink_worker::running_actions_manager::{disk_capacity_kb, free_disk_kb};
    use pretty_assertions::assert_eq;
    use prost::Message;
    #[cfg(target_family = "unix")]
    use tokio::sync::watch;
    use tokio::sync::{Semaphore, oneshot};
    #[cfg(target_os = "linux")]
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
        readonly_inputs(&[], true).await
    }

    /// A persistent worker tool's action keeps its input mounts when the
    /// worker does not pool processes; only a pooled run goes without them.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn readonly_inputs_for_a_worker_tool_with_the_pool_off() -> Result<(), Error> {
        readonly_inputs(&[("persistentWorkerKey", "tool-v1")], false).await
    }

    /// With the pool on, a worker tool's action that will run one-shot
    /// anyway (its command names no flagfile) keeps its input mounts.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn readonly_inputs_for_a_worker_tool_that_runs_one_shot() -> Result<(), Error> {
        readonly_inputs(&[("persistentWorkerKey", "tool-v1")], true).await
    }

    /// Runs the read-only input mount cases with `properties` on each
    /// action's platform and the pool on or off.
    #[cfg(target_os = "linux")]
    async fn readonly_inputs(properties: &[(&str, &str)], pool: bool) -> Result<(), Error> {
        let platform = Platform {
            properties: properties
                .iter()
                .map(|(name, value)| Property {
                    name: (*name).to_string(),
                    value: (*value).to_string(),
                })
                .collect(),
        };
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
            execution_configuration: ExecutionConfiguration {
                persistent_workers: PersistentWorkersSettings {
                    enabled: pool,
                    ..Default::default()
                },
                ..Default::default()
            },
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
                    platform: Some(platform.clone()),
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
                        platform: Some(platform.clone()),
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

    /// A directory selected by pattern is one symlink into the sealed cache,
    /// so its files keep the inode and change time macOS keys its exec-time
    /// assessment on. A selected directory the action writes into is
    /// materialized privately, without giving up the action's other matches.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn readonly_input_symlinks_keep_inodes_and_fall_back_per_directory() -> Result<(), Error>
    {
        use std::os::unix::fs::MetadataExt;

        let (_fast, _slow, cas, _ac) = setup_stores().await?;
        let root = make_temp_path("symlinked_actions");
        fs::create_dir_all(&root).await?;
        let cache_root = PathBuf::from(&root).join("readonly_inputs");
        let cache = Arc::new(
            DirectoryCache::new_sealed(
                DirectoryCacheConfig {
                    cache_root: cache_root.clone(),
                    ..Default::default()
                },
                cas.clone(),
            )
            .await?,
        );
        let manager = Arc::new(
            RunningActionsManagerImpl::new(RunningActionsManagerArgs {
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
                directory_cache: None,
            })?
            .with_readonly_input_symlinks(&["**/*.runfiles/sdk".into()], cache.clone())?,
        );
        let tool = Bytes::from_static(
            b"#!/bin/sh\nif [ $# -gt 0 ]; then printf sdk-content > \"$1\"; else printf sdk-content; fi",
        );
        let tool_digest = compute_buf_digest(&tool, &mut DigestHasherFunc::Sha256.hasher());
        cas.as_ref().update_oneshot(tool_digest, tool).await?;
        let data = Bytes::from_static(b"sdk-data");
        let data_digest = compute_buf_digest(&data, &mut DigestHasherFunc::Sha256.hasher());
        cas.as_ref().update_oneshot(data_digest, data).await?;
        let sdk_digest = serialize_and_upload_message(
            &Directory {
                files: vec![
                    FileNode {
                        name: "data".into(),
                        digest: Some(data_digest.into()),
                        ..Default::default()
                    },
                    FileNode {
                        name: "tool".into(),
                        digest: Some(tool_digest.into()),
                        is_executable: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let runfiles_digest = serialize_and_upload_message(
            &Directory {
                directories: vec![DirectoryNode {
                    name: "sdk".into(),
                    digest: Some(sdk_digest.into()),
                }],
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let cache_root = fs::canonicalize(&cache_root).await?;
        // Each file's identity as macOS sees it: (inode, ctime seconds, ctime nanos).
        let mut identities = None;
        for i in 0..6 {
            // Every action has the SDK twice, under a different test's
            // runfiles each time, as Bazel lays out a toolchain.
            let runfiles = |name: String| DirectoryNode {
                name,
                digest: Some(runfiles_digest.into()),
            };
            let bin_digest = serialize_and_upload_message(
                &Directory {
                    directories: vec![
                        runfiles(format!("a{i}.runfiles")),
                        runfiles(format!("b{i}.runfiles")),
                    ],
                    ..Default::default()
                },
                cas.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let input_digest = serialize_and_upload_message(
                &Directory {
                    directories: vec![DirectoryNode {
                        name: "bin".into(),
                        digest: Some(bin_digest.into()),
                    }],
                    ..Default::default()
                },
                cas.as_pin(),
                &mut DigestHasherFunc::Sha256.hasher(),
            )
            .await?;
            let a = format!("bin/a{i}.runfiles/sdk");
            let b = format!("bin/b{i}.runfiles/sdk");
            // Action 2 declares an output inside `a`, and action 3 works
            // inside it: `a` is then private, and `b` is still a symlink.
            let a_is_private = i == 2 || i == 3;
            let output_path = if i == 2 {
                format!("{a}/result")
            } else {
                "result".to_owned()
            };
            let command_digest = serialize_and_upload_message(
                &Command {
                    arguments: match i {
                        // The sealed directory refuses both new files and
                        // touching existing read-only files (UF_IMMUTABLE),
                        // and both copies of the tool still run.
                        0 => vec![
                            "/bin/sh".into(),
                            "-c".into(),
                            format!(
                                "! touch {a}/forbidden && ! touch {a}/data && ./{a}/tool > /dev/null && ./{b}/tool > result"
                            ),
                        ],
                        2 => vec![
                            "/bin/sh".into(),
                            "-c".into(),
                            format!("./{b}/tool > {a}/result"),
                        ],
                        3 => vec!["./tool".into(), "result".into()],
                        // Execute the linked tool directly, also from a nested cwd.
                        4 => vec![format!("./{a}/tool"), "result".into()],
                        5 => vec![format!("../{a}/tool"), "result".into()],
                        _ => vec![
                            "/bin/sh".into(),
                            "-c".into(),
                            format!("./{a}/tool > result"),
                        ],
                    },
                    working_directory: match i {
                        3 => a.clone(),
                        5 => "bin".into(),
                        _ => String::new(),
                    },
                    environment_variables: vec![EnvironmentVariable {
                        name: "PATH".into(),
                        value: env::var("PATH").unwrap(),
                    }],
                    output_paths: vec![output_path],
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
            let work_directory = PathBuf::from(action.get_work_directory());
            for (sdk, private) in [(&a, a_is_private), (&b, false)] {
                let sdk = work_directory.join(sdk);
                let is_symlink = fs::symlink_metadata(&sdk).await?.file_type().is_symlink();
                assert_eq!(is_symlink, !private, "action {i}: {}", sdk.display());
                if private {
                    continue;
                }
                assert!(
                    fs::read_link(&sdk).await?.starts_with(&cache_root),
                    "the symlink must point into the sealed cache"
                );
                let mut identity = Vec::new();
                for file in ["tool", "data"] {
                    let metadata = fs::metadata(sdk.join(file)).await?;
                    assert_eq!(metadata.nlink(), 1, "{file} must not share an inode");
                    identity.push((metadata.ino(), metadata.ctime(), metadata.ctime_nsec()));
                }
                assert_eq!(
                    *identities.get_or_insert_with(|| identity.clone()),
                    identity,
                    "action {i}: files must keep their inode and change time"
                );
            }
            assert_eq!(
                cache.stats().await.entries,
                1,
                "every match shares one entry"
            );
            assert_eq!(cache.stats().await.in_use_entries, 1);
            let result = action
                .clone()
                .execute()
                .await?
                .upload_results()
                .await?
                .get_finished_result()
                .await?;
            assert_eq!(result.exit_code, 0, "action {i}");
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
        // Every later action saw the first one's inodes, so no cleanup
        // followed a symlink into the cache entry.
        assert!(identities.is_some());
        fs::remove_dir_all(root).await?;
        Ok(())
    }

    /// When every pattern match is excluded by the command, input setup stays on
    /// the ordinary `directory_cache` path. And when an action copies a symlinked
    /// input directory verbatim into an output directory (`cp -R`), upload
    /// dereferences that nested external symlink into a `DirectoryNode` instead
    /// of leaking the worker-local cache path as a `SymlinkNode`.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn readonly_input_symlinks_excluded_fallback_and_copied_symlink_upload()
    -> Result<(), Error> {
        let (_fast, _slow, cas, _ac) = setup_stores().await?;
        let root = make_temp_path("symlinked_actions_edge_cases");
        fs::create_dir_all(&root).await?;
        let sealed_cache_root = PathBuf::from(&root).join("readonly_inputs");
        let sealed_cache = Arc::new(
            DirectoryCache::new_sealed(
                DirectoryCacheConfig {
                    cache_root: sealed_cache_root,
                    ..Default::default()
                },
                cas.clone(),
            )
            .await?,
        );
        let dir_cache_root = PathBuf::from(&root).join("dir_cache");
        let dir_cache = Arc::new(
            DirectoryCache::new(
                DirectoryCacheConfig {
                    cache_root: dir_cache_root,
                    ..Default::default()
                },
                cas.clone(),
            )
            .await?,
        );
        let manager = Arc::new(
            RunningActionsManagerImpl::new(RunningActionsManagerArgs {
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
                directory_cache: Some(dir_cache.clone()),
            })?
            .with_readonly_input_symlinks(&["**/*.runfiles/sdk".into()], sealed_cache.clone())?,
        );

        let tool = Bytes::from_static(b"#!/bin/sh\nprintf sdk-content");
        let tool_digest = compute_buf_digest(&tool, &mut DigestHasherFunc::Sha256.hasher());
        cas.as_ref().update_oneshot(tool_digest, tool).await?;
        let data = Bytes::from_static(b"sdk-data");
        let data_digest = compute_buf_digest(&data, &mut DigestHasherFunc::Sha256.hasher());
        cas.as_ref().update_oneshot(data_digest, data).await?;
        let sdk_digest = serialize_and_upload_message(
            &Directory {
                files: vec![
                    FileNode {
                        name: "data".into(),
                        digest: Some(data_digest.into()),
                        ..Default::default()
                    },
                    FileNode {
                        name: "tool".into(),
                        digest: Some(tool_digest.into()),
                        is_executable: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let runfiles_digest = serialize_and_upload_message(
            &Directory {
                directories: vec![DirectoryNode {
                    name: "sdk".into(),
                    digest: Some(sdk_digest.into()),
                }],
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let bin_digest = serialize_and_upload_message(
            &Directory {
                directories: vec![DirectoryNode {
                    name: "only.runfiles".into(),
                    digest: Some(runfiles_digest.into()),
                }],
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let input_digest = serialize_and_upload_message(
            &Directory {
                directories: vec![DirectoryNode {
                    name: "bin".into(),
                    digest: Some(bin_digest.into()),
                }],
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;

        // Case 1: Only match is the command's working_directory, so every match
        // is excluded and the action must stay on the ordinary directory_cache.
        let excluded_cmd_digest = serialize_and_upload_message(
            &Command {
                arguments: vec!["/bin/sh".into(), "-c".into(), "./tool > result".into()],
                working_directory: "bin/only.runfiles/sdk".into(),
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".into(),
                    value: env::var("PATH").unwrap(),
                }],
                output_paths: vec!["result".into()],
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let excluded_action_digest = serialize_and_upload_message(
            &Action {
                command_digest: Some(excluded_cmd_digest.into()),
                input_root_digest: Some(input_digest.into()),
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let excluded_action = manager
            .create_and_add_action(
                "test-worker".into(),
                StartExecute {
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(excluded_action_digest.into()),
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
        let excluded_work_dir = PathBuf::from(excluded_action.get_work_directory());
        assert!(
            !fs::symlink_metadata(excluded_work_dir.join("bin/only.runfiles/sdk"))
                .await?
                .file_type()
                .is_symlink(),
            "excluded match must be materialized privately"
        );
        assert_eq!(
            sealed_cache.stats().await.entries,
            0,
            "excluded action must not populate sealed cache"
        );
        assert_eq!(
            dir_cache.stats().await.entries,
            1,
            "excluded action must stay on the ordinary directory_cache path"
        );
        let excluded_result = excluded_action
            .clone()
            .execute()
            .await?
            .upload_results()
            .await?
            .get_finished_result()
            .await?;
        assert_eq!(excluded_result.exit_code, 0);
        excluded_action.cleanup().await?;

        // Case 2: Action runs `cp -R` on the symlinked input directory into an
        // output directory. Upload must dereference the nested external symlink
        // into a DirectoryNode rather than recording a worker-local SymlinkNode,
        // while keeping relative symlinks intact.
        let copy_cmd_digest = serialize_and_upload_message(
            &Command {
                arguments: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "mkdir -p out && cp -R ./bin/only.runfiles/sdk out/copied_sdk && ln -s copied_sdk/data out/rel_link && ln -s /bin out/host_link".into(),
                ],
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".into(),
                    value: env::var("PATH").unwrap(),
                }],
                output_paths: vec!["out".into()],
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let copy_action_digest = serialize_and_upload_message(
            &Action {
                command_digest: Some(copy_cmd_digest.into()),
                input_root_digest: Some(input_digest.into()),
                ..Default::default()
            },
            cas.as_pin(),
            &mut DigestHasherFunc::Sha256.hasher(),
        )
        .await?;
        let copy_action = manager
            .create_and_add_action(
                "test-worker".into(),
                StartExecute {
                    execute_request: Some(ExecuteRequest {
                        action_digest: Some(copy_action_digest.into()),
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
        let copy_work_dir = PathBuf::from(copy_action.get_work_directory());
        assert!(
            fs::symlink_metadata(copy_work_dir.join("bin/only.runfiles/sdk"))
                .await?
                .file_type()
                .is_symlink(),
            "input directory must be symlinked into sealed cache"
        );
        let copy_result = copy_action
            .clone()
            .execute()
            .await?
            .upload_results()
            .await?
            .get_finished_result()
            .await?;
        assert_eq!(copy_result.exit_code, 0);
        assert_eq!(copy_result.output_folders.len(), 1);
        let tree = get_and_decode_digest::<Tree>(
            cas.as_ref(),
            copy_result.output_folders[0].tree_digest.into(),
        )
        .await?;
        let out_root = tree.root.expect("uploaded output tree must have a root");
        assert_eq!(
            out_root.symlinks,
            vec![
                SymlinkNode {
                    name: "host_link".into(),
                    target: "/bin".into(),
                    node_properties: None,
                },
                SymlinkNode {
                    name: "rel_link".into(),
                    target: "copied_sdk/data".into(),
                    node_properties: None,
                },
            ],
            "only sealed-cache symlinks must be uploaded as directories; other symlinks stay symlinks"
        );
        assert_eq!(out_root.directories.len(), 1);
        assert_eq!(out_root.directories[0].name, "copied_sdk");
        let copied_sdk_digest: DigestInfo = out_root.directories[0]
            .digest
            .clone()
            .expect("copied_sdk directory node must carry a digest")
            .try_into()?;
        let copied_sdk_dir =
            get_and_decode_digest::<Directory>(cas.as_ref(), copied_sdk_digest.into()).await?;
        let copied_files: Vec<&str> = copied_sdk_dir
            .files
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(copied_files, vec!["data", "tool"]);
        assert!(
            tree.children.contains(&copied_sdk_dir),
            "Tree.children must include the dereferenced copied_sdk directory"
        );
        copy_action.cleanup().await?;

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
        let root = DigestInfo::new([11u8; 32], 32);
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

    /// The start of a thin 64-bit Mach-O file of `filetype`.
    #[cfg(target_os = "macos")]
    fn mach_o(filetype: u32) -> Bytes {
        let mut file: Vec<u8> = [0xfeed_facf_u32, 0x0100_000c, 0, filetype]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        file.resize(64, 0);
        file.into()
    }

    #[cfg(target_os = "macos")]
    const MH_EXECUTE: u32 = 0x2;
    #[cfg(target_os = "macos")]
    const MH_DYLIB: u32 = 0x6;

    /// dyld resolves `@executable_path` through whichever name the kernel last
    /// gave the main executable's inode, so two actions sharing that inode can
    /// load each other's libraries, or none. Each action gets the main
    /// executable as an inode of its own, while a library, and a header that
    /// clang must see as one file through every path to it, stay shared; all
    /// three arrive marked executable, as Bazel marks every input.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn download_to_directory_gives_main_executables_a_private_inode()
    -> Result<(), Box<dyn core::error::Error>> {
        const HEADER: &str = "#import <Foundation/Foundation.h>\n";

        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let mut files = Vec::new();
        for (index, (name, content)) in [
            ("tool", mach_o(MH_EXECUTE)),
            ("libtool.dylib", mach_o(MH_DYLIB)),
            ("tool.h", Bytes::from(HEADER)),
        ]
        .into_iter()
        .enumerate()
        {
            let digest = DigestInfo::new([36 + u8::try_from(index)?; 32], content.len() as u64);
            slow_store.as_ref().update_oneshot(digest, content).await?;
            files.push(FileNode {
                name: name.to_string(),
                digest: Some(digest.into()),
                is_executable: true,
                ..Default::default()
            });
        }

        let first = stage_tree(&slow_store, &cas_store, &fast_store, files.clone()).await?;
        let second = stage_tree(&slow_store, &cas_store, &fast_store, files).await?;

        let (tool1, tool2) = (
            std::fs::metadata(format!("{first}/tool"))?,
            std::fs::metadata(format!("{second}/tool"))?,
        );
        assert_ne!(tool1.ino(), tool2.ino(), "each action has its own tool");
        assert_eq!(tool1.nlink(), 1, "the tool must be no other file's link");
        assert_eq!(tool2.nlink(), 1, "the tool must be no other file's link");
        assert_eq!(tool1.mode() & 0o777, 0o555);
        assert_eq!(std::fs::read(format!("{second}/tool"))?, mach_o(MH_EXECUTE));
        for name in ["libtool.dylib", "tool.h"] {
            assert_eq!(
                std::fs::metadata(format!("{first}/{name}"))?.ino(),
                std::fs::metadata(format!("{second}/{name}"))?.ino(),
                "{name} must stay shared"
            );
        }
        Ok(())
    }

    /// A main executable whose variant is deleted before the batch reaches it
    /// is cloned again from a fresh fetch, never hardlinked: the private copy
    /// fetched after it evicts it from a store that holds one blob.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn download_to_directory_clones_a_relinked_main_executable()
    -> Result<(), Box<dyn core::error::Error>> {
        const STAMPED_CONTENT: &str = "stamped";

        let (fast_store, slow_store, cas_store, _ac_store) =
            setup_stores_with_eviction_policy(Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }))
            .await?;
        let tool_digest = DigestInfo::new([39u8; 32], 64);
        slow_store
            .as_ref()
            .update_oneshot(tool_digest, mach_o(MH_EXECUTE))
            .await?;
        let stamped_digest = DigestInfo::new([40u8; 32], STAMPED_CONTENT.len() as u64);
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
                    digest: Some(tool_digest.into()),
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
            ],
        )
        .await?;

        let tool_path = format!("{download_dir}/tool");
        assert_eq!(std::fs::read(&tool_path)?, mach_o(MH_EXECUTE));
        let tool = std::fs::metadata(&tool_path)?;
        assert_eq!(
            tool.nlink(),
            1,
            "a relinked tool must still be its own inode"
        );
        assert_eq!(tool.mode() & 0o777, 0o555);
        Ok(())
    }

    /// Uploads a one-level input tree and stages it into a fresh directory,
    /// giving the libraries named in `libraries` an inode of their own.
    #[cfg(target_family = "unix")]
    async fn stage_tree_with_libraries(
        slow_store: &Arc<MemoryStore>,
        cas_store: &Arc<FastSlowStore>,
        fast_store: &Arc<FilesystemStore>,
        files: Vec<FileNode>,
        libraries: &[String],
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
        let downloads = Semaphore::new(Semaphore::MAX_PERMITS);
        download_to_directory_bounded(
            cas_store.as_ref(),
            fast_store.as_pin(),
            &root_digest,
            &download_dir,
            &downloads,
            libraries,
        )
        .await?;
        Ok(download_dir)
    }

    /// One blob under two names, `libjvm.dylib` and `libjava.dylib`, so that
    /// the name alone tells which of them a worker clones.
    #[cfg(target_family = "unix")]
    fn library_nodes(digest: DigestInfo, is_executable: bool) -> Vec<FileNode> {
        ["libjvm.dylib", "libjava.dylib"]
            .into_iter()
            .map(|name| FileNode {
                name: name.to_string(),
                digest: Some(digest.into()),
                is_executable,
                ..Default::default()
            })
            .collect()
    }

    /// `dladdr` answers with the name the kernel last gave a library's inode,
    /// as `dyld` does for `@executable_path`, so a library that acts on the
    /// answer, as the JVM does with `libjvm.dylib`, needs an inode of its own.
    /// Only the library the worker is told to clone gets one: the same blob
    /// under another name stays shared. Both arrive marked executable, as
    /// Bazel marks every input.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn download_to_directory_gives_listed_libraries_a_private_inode()
    -> Result<(), Box<dyn core::error::Error>> {
        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let digest = DigestInfo::new([41u8; 32], 64);
        slow_store
            .as_ref()
            .update_oneshot(digest, mach_o(MH_DYLIB))
            .await?;
        let libraries = vec!["libjvm.dylib".to_string()];
        let files = library_nodes(digest, true);

        let first = stage_tree_with_libraries(
            &slow_store,
            &cas_store,
            &fast_store,
            files.clone(),
            &libraries,
        )
        .await?;
        let second =
            stage_tree_with_libraries(&slow_store, &cas_store, &fast_store, files, &libraries)
                .await?;

        let (jvm1, jvm2) = (
            std::fs::metadata(format!("{first}/libjvm.dylib"))?,
            std::fs::metadata(format!("{second}/libjvm.dylib"))?,
        );
        assert_ne!(jvm1.ino(), jvm2.ino(), "each action has its own libjvm");
        assert_eq!(jvm1.nlink(), 1, "libjvm must be no other file's link");
        assert_eq!(jvm2.nlink(), 1, "libjvm must be no other file's link");
        assert_eq!(jvm1.mode() & 0o777, 0o555);
        assert_eq!(
            std::fs::read(format!("{second}/libjvm.dylib"))?,
            mach_o(MH_DYLIB)
        );
        assert_eq!(
            std::fs::metadata(format!("{first}/libjava.dylib"))?.ino(),
            std::fs::metadata(format!("{second}/libjava.dylib"))?.ino(),
            "a library the list does not name must stay shared"
        );
        Ok(())
    }

    /// A client that does not mark its inputs executable has the library
    /// staged from the CAS blob itself, and it still gets an inode of its own.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn download_to_directory_gives_an_unmarked_listed_library_a_private_inode()
    -> Result<(), Box<dyn core::error::Error>> {
        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let digest = DigestInfo::new([42u8; 32], 64);
        slow_store
            .as_ref()
            .update_oneshot(digest, mach_o(MH_DYLIB))
            .await?;
        let libraries = vec!["libjvm.dylib".to_string()];
        let files = library_nodes(digest, false);

        let first = stage_tree_with_libraries(
            &slow_store,
            &cas_store,
            &fast_store,
            files.clone(),
            &libraries,
        )
        .await?;
        let second =
            stage_tree_with_libraries(&slow_store, &cas_store, &fast_store, files, &libraries)
                .await?;

        let (jvm1, jvm2) = (
            std::fs::metadata(format!("{first}/libjvm.dylib"))?,
            std::fs::metadata(format!("{second}/libjvm.dylib"))?,
        );
        assert_ne!(jvm1.ino(), jvm2.ino(), "each action has its own libjvm");
        assert_eq!(jvm1.nlink(), 1, "libjvm must be no other file's link");
        assert_eq!(jvm2.nlink(), 1, "libjvm must be no other file's link");
        assert_eq!(
            std::fs::read(format!("{first}/libjvm.dylib"))?,
            mach_o(MH_DYLIB)
        );
        assert_eq!(
            std::fs::metadata(format!("{first}/libjava.dylib"))?.ino(),
            std::fs::metadata(format!("{second}/libjava.dylib"))?.ino(),
            "a library the list does not name must stay shared"
        );
        Ok(())
    }

    /// A listed library whose variant is deleted before the batch reaches it
    /// is cloned again from a fresh fetch, never hardlinked: the private copy
    /// fetched after it evicts it from a store that holds one blob.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn download_to_directory_clones_a_relinked_listed_library()
    -> Result<(), Box<dyn core::error::Error>> {
        const STAMPED_CONTENT: &str = "stamped";

        let (fast_store, slow_store, cas_store, _ac_store) =
            setup_stores_with_eviction_policy(Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }))
            .await?;
        let library_digest = DigestInfo::new([44u8; 32], 64);
        slow_store
            .as_ref()
            .update_oneshot(library_digest, mach_o(MH_DYLIB))
            .await?;
        let stamped_digest = DigestInfo::new([45u8; 32], STAMPED_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(stamped_digest, STAMPED_CONTENT.into())
            .await?;

        let download_dir = stage_tree_with_libraries(
            &slow_store,
            &cas_store,
            &fast_store,
            vec![
                FileNode {
                    name: "libjvm.dylib".to_string(),
                    digest: Some(library_digest.into()),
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
            ],
            &["libjvm.dylib".to_string()],
        )
        .await?;

        let library_path = format!("{download_dir}/libjvm.dylib");
        assert_eq!(std::fs::read(&library_path)?, mach_o(MH_DYLIB));
        let library = std::fs::metadata(&library_path)?;
        assert_eq!(
            library.nlink(),
            1,
            "a relinked library must still be its own inode"
        );
        assert_eq!(library.mode() & 0o777, 0o555);
        Ok(())
    }

    /// The same when the library is not marked executable: its blob is
    /// evicted while the tree is staged, and the link made again from a fresh
    /// fetch is a clone.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn download_to_directory_clones_a_relinked_unmarked_listed_library()
    -> Result<(), Box<dyn core::error::Error>> {
        const EXEC_CONTENT: &str = "#!/bin/sh\nexit 0\n";

        let (fast_store, slow_store, cas_store, _ac_store) =
            setup_stores_with_eviction_policy(Some(EvictionPolicy {
                max_count: 1,
                ..Default::default()
            }))
            .await?;
        let library_digest = DigestInfo::new([46u8; 32], 64);
        slow_store
            .as_ref()
            .update_oneshot(library_digest, mach_o(MH_DYLIB))
            .await?;
        let exec_digest = DigestInfo::new([47u8; 32], EXEC_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(exec_digest, EXEC_CONTENT.into())
            .await?;

        let download_dir = stage_tree_with_libraries(
            &slow_store,
            &cas_store,
            &fast_store,
            vec![
                FileNode {
                    name: "libjvm.dylib".to_string(),
                    digest: Some(library_digest.into()),
                    ..Default::default()
                },
                FileNode {
                    name: "tool".to_string(),
                    digest: Some(exec_digest.into()),
                    is_executable: true,
                    ..Default::default()
                },
            ],
            &["libjvm.dylib".to_string()],
        )
        .await?;

        let library_path = format!("{download_dir}/libjvm.dylib");
        assert_eq!(std::fs::read(&library_path)?, mach_o(MH_DYLIB));
        assert_eq!(
            std::fs::metadata(&library_path)?.nlink(),
            1,
            "a relinked library must still be its own inode"
        );
        assert_eq!(
            from_utf8(&std::fs::read(format!("{download_dir}/tool"))?)?,
            EXEC_CONTENT
        );
        Ok(())
    }

    /// The libraries `private_inode_libraries` names reach the staging of an
    /// action's inputs through the manager, not only through the helper that
    /// the tests above call.
    #[cfg(target_os = "macos")]
    #[nativelink_test]
    async fn prepared_action_stages_the_configured_libraries_as_private_inodes()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let library_digest = DigestInfo::new([49u8; 32], 64);
        slow_store
            .as_ref()
            .update_oneshot(library_digest, mach_o(MH_DYLIB))
            .await?;
        let input_root_digest = serialize_and_upload_message(
            &Directory {
                files: library_nodes(library_digest, true),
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
        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory,
                execution_configuration: ExecutionConfiguration {
                    private_inode_libraries: vec!["libjvm.dylib".to_string()],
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
                directory_cache: None,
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

        let work_directory = action.get_work_directory();
        let jvm = std::fs::metadata(format!("{work_directory}/libjvm.dylib"))?;
        let java = std::fs::metadata(format!("{work_directory}/libjava.dylib"))?;
        assert_eq!(jvm.nlink(), 1, "the named library must be its own inode");
        assert!(
            java.nlink() > 1,
            "a library the list does not name must stay a link"
        );
        action.cleanup().await?;
        Ok(())
    }

    /// Only dyld reads the names of an inode, so off macOS a listed library is
    /// linked like any other input.
    #[cfg(all(target_family = "unix", not(target_os = "macos")))]
    #[nativelink_test]
    async fn download_to_directory_links_listed_libraries_off_macos()
    -> Result<(), Box<dyn core::error::Error>> {
        const LIBRARY_CONTENT: &str = "library";

        let (fast_store, slow_store, cas_store, _ac_store) = setup_stores().await?;
        let digest = DigestInfo::new([48u8; 32], LIBRARY_CONTENT.len() as u64);
        slow_store
            .as_ref()
            .update_oneshot(digest, LIBRARY_CONTENT.into())
            .await?;
        let libraries = vec!["libjvm.dylib".to_string()];
        let files = library_nodes(digest, true);

        let first = stage_tree_with_libraries(
            &slow_store,
            &cas_store,
            &fast_store,
            files.clone(),
            &libraries,
        )
        .await?;
        let second =
            stage_tree_with_libraries(&slow_store, &cas_store, &fast_store, files, &libraries)
                .await?;

        assert_eq!(
            std::fs::metadata(format!("{first}/libjvm.dylib"))?.ino(),
            std::fs::metadata(format!("{second}/libjvm.dylib"))?.ino(),
            "a listed library is a hardlink off macOS"
        );
        Ok(())
    }

    /// `private_inode_libraries` names files. An entry that is a path, or
    /// empty, could never match one, so the worker refuses to start with it.
    #[nativelink_test]
    async fn running_actions_manager_refuses_a_path_in_private_inode_libraries()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_fast_store, _slow_store, cas_store, ac_store) = setup_stores().await?;
        for entry in ["jdk/lib/server/libjvm.dylib", ""] {
            let error = RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: make_temp_path("root"),
                execution_configuration: ExecutionConfiguration {
                    private_inode_libraries: vec![entry.to_string()],
                    ..Default::default()
                },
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
            })
            .unwrap_err();
            assert_eq!(error.code, Code::InvalidArgument);
            assert!(
                error.to_string().contains("file names, not paths"),
                "{error}"
            );
        }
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
        let nested_dir_digest = DigestInfo::new([9u8; 32], 96);
        let nested_dir = Directory {
            files: vec![FileNode {
                name: NESTED_EMPTY_FILE_NAME.to_string(),
                digest: Some(zero_digest.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        slow_store
            .as_ref()
            .update_oneshot(nested_dir_digest, nested_dir.encode_to_vec().into())
            .await?;

        let root_directory_digest = DigestInfo::new([8u8; 32], 64);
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
        let leaf_digest = DigestInfo::new([24u8; 32], 128);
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
        slow_store
            .as_ref()
            .update_oneshot(leaf_digest, leaf.encode_to_vec().into())
            .await?;

        let middle_digest = DigestInfo::new([25u8; 32], 96);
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
        slow_store
            .as_ref()
            .update_oneshot(middle_digest, middle.encode_to_vec().into())
            .await?;

        // A sibling of `middle`, so the batch creates directories that are not
        // on a single root-to-leaf path.
        let sibling_digest = DigestInfo::new([26u8; 32], 64);
        let sibling = Directory {
            files: vec![FileNode {
                name: "sibling.txt".to_string(),
                digest: Some(plain_digest.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        slow_store
            .as_ref()
            .update_oneshot(sibling_digest, sibling.encode_to_vec().into())
            .await?;

        let root_digest = DigestInfo::new([27u8; 32], 128);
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
                    max_concurrent_input_downloads: 0,
                    private_inode_libraries: Vec::new(),
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 0,
                    resource_enforcement: None,
                    kill_grace: Duration::ZERO,
                    set_tmpdir: false,
                    buck2_file_capture: None,
                    entrypoint: Some(test_wrapper_script.into_string().unwrap()),
                    additional_environment: None,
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
                    max_concurrent_input_downloads: 0,
                    private_inode_libraries: Vec::new(),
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
        let free_kb = free_disk_kb(&root_action_directory).expect("statvfs on unix");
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

    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn action_reserving_more_disk_than_is_free_is_refused_as_backpressure()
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
        // More than any test disk holds.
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

        // Alone on a disk with less free than an empty one would have: a
        // full disk, which must still send the action to a worker with room.
        let capacity_kb = disk_capacity_kb(&root_action_directory).expect("statvfs on unix");
        let full_disk = running_actions_manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                dispatch_with_properties(action_digest, &[("disk_kb", capacity_kb.to_string())]),
            )
            .await?;
        let err = run_action(full_disk)
            .await
            .expect_err("alone on a full disk it must still be refused");
        assert_eq!(err.code, Code::ResourceExhausted, "{err}");

        let alone = running_actions_manager
            .create_and_add_action(WORKER_ID.to_string(), too_large())
            .await?;
        let result = run_action(alone).await?;
        assert_eq!(result.exit_code, 0, "alone, more than the disk holds runs");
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
        let root_digest = DigestInfo::new(digest_bytes(tree, 0xEE), 32);
        let root = Directory {
            files: nodes,
            ..Default::default()
        };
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
            &[],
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
                &[],
            ),
            download_to_directory_bounded(
                cas_store.as_ref(),
                fast_store.as_pin(),
                &root_b,
                &dir_b,
                &downloads,
                &[],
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

    /// `max_concurrent_input_downloads` of 0, the default, shares no pool:
    /// each action fetches on its own, as before the setting existed. Any
    /// other value is the size of the pool every action shares.
    #[nativelink_test]
    async fn input_download_pool_is_unbounded_unless_configured()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, _) = setup_stores().await?;
        for (configured, expected) in [(0, Semaphore::MAX_PERMITS), (7, 7)] {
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
        code: Code,
        reads: AtomicU64,
        /// Uploads of the flaky digest still to refuse, with `code`. A
        /// refused upload takes the first chunk and gives up, so what it
        /// read is gone.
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
                if read <= self.failures {
                    return Err(make_err!(self.code, "flaky store refused read {read}"));
                }
            }
            self.inner
                .as_store_driver_pin()
                .get_part(key, writer, offset, length)
                .await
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

    /// An output the CAS took part of and then refused with `Unavailable`
    /// is sent again whole from the file, and the action completes once
    /// instead of failing to the scheduler to be run again.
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
        // A stall is a sign of an overloaded store too.
        assert!(logs_contain(INPUT_POOL_HINT));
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

    /// The advice `max_concurrent_input_downloads` logs, in part.
    #[cfg(target_family = "unix")]
    const INPUT_POOL_HINT: &str = "Consider setting max_concurrent_input_downloads to 64";

    /// How many log lines carry the advice.
    #[cfg(target_family = "unix")]
    fn input_pool_hints(lines: &[&str]) -> usize {
        lines
            .iter()
            .filter(|line| line.contains(INPUT_POOL_HINT))
            .count()
    }

    /// A worker without a shared input pool whose fetches fail the way an
    /// overloaded store fails them suggests `max_concurrent_input_downloads`,
    /// once for the two failures rather than once per failure.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn prepare_action_suggests_a_shared_input_pool_once()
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
        let action = action.prepare_action().await?;
        assert_eq!(store.reads(), 3, "two refused reads, then the one served");
        logs_assert(|lines: &[&str]| match input_pool_hints(lines) {
            1 => Ok(()),
            n => Err(format!("{n} pool suggestions for two failed fetches")),
        });
        action.cleanup().await?;
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    /// A read that fails with `DataLoss` is retried like any transient
    /// failure, but it means a bad stored copy rather than an overloaded
    /// store, so a worker without a pool is not told to set one.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn prepare_action_with_data_loss_suggests_nothing()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, store) =
            fetch_setup(Duration::from_mins(10), |inner, digest| {
                FlakyStore::new(inner, digest, 2, Code::DataLoss)
            })
            .await?;
        let operation_id = OperationId::default();
        let action = running_actions_manager
            .create_and_add_action(
                "test-worker".to_string(),
                start_execute_for(action_digest, &operation_id.to_string()),
            )
            .await?;
        let action = action.prepare_action().await?;
        assert_eq!(store.reads(), 3, "two corrupt reads, then the one served");
        logs_assert(|lines: &[&str]| match input_pool_hints(lines) {
            0 => Ok(()),
            n => Err(format!("{n} pool suggestions for corrupt reads")),
        });
        action.cleanup().await?;
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
        Ok(())
    }

    /// A worker that already shares a pool is not told to set one.
    #[cfg(target_family = "unix")]
    #[nativelink_test(start_paused = true)]
    async fn prepare_action_with_a_shared_input_pool_suggests_nothing()
    -> Result<(), Box<dyn core::error::Error>> {
        let (running_actions_manager, action_digest, store) = fetch_setup_tree(
            Duration::from_mins(10),
            None,
            false,
            ExecutionConfiguration {
                max_concurrent_input_downloads: 64,
                ..Default::default()
            },
            |inner, digest| FlakyStore::new(inner, digest, 2, Code::Unavailable),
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
        assert_eq!(store.reads(), 3, "two refused reads, then the one served");
        logs_assert(|lines: &[&str]| match input_pool_hints(lines) {
            0 => Ok(()),
            n => Err(format!("{n} pool suggestions with a pool configured")),
        });
        action.cleanup().await?;
        tokio::time::timeout(Duration::from_secs(5), running_actions_manager.kill_all())
            .await
            .expect("an entry was left behind");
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

    /// The bound on open output files holds across the whole tree, not per
    /// directory: eight directories of thirty-two files each are uploaded
    /// through one gate, and never more than the bound (plus stdout and
    /// stderr, which hold no file) are in flight at once. Per-directory
    /// bounds would have all 256 open together.
    #[cfg(target_family = "unix")]
    #[nativelink_test]
    async fn output_uploads_share_one_open_file_bound() -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        const DIRS: u64 = 8;
        const FILES_PER_DIR: u64 = 32;
        const BOUND: u64 = 64;
        // The gate is the slow store: the manager insists on a filesystem
        // fast store, and an upload is not done until both sides have it.
        let fast_config = FilesystemSpec {
            content_path: make_temp_path("content_path"),
            temp_path: make_temp_path("temp_path"),
            eviction_policy: None,
            ..Default::default()
        };
        let fast_store: Arc<FilesystemStore> = FilesystemStore::new(&fast_config).await?;
        let gated = GatedStore::new(MemoryStore::new(&MemorySpec::default()));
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
            Store::new(gated.clone()),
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
        // Every file's content is unique, so none is skipped as a duplicate.
        let command = Command {
            arguments: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "for d in $(seq {DIRS}); do mkdir -p out/d$d; for f in $(seq {FILES_PER_DIR}); do echo $d-$f > out/d$d/f$f; done; done"
                ),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            output_paths: vec!["out".to_string()],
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

        // Inputs are fetched and the command runs with the gate open; the
        // uploads then pile up against it.
        let running_action_impl = running_action_impl
            .clone()
            .prepare_action()
            .and_then(RunningAction::execute)
            .await?;
        gated.set_open(false);
        let upload = tokio::spawn(running_action_impl.upload_results());
        let filled = async {
            while gated.in_flight() < BOUND {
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
        let running_action_impl = upload.await??;
        let result = running_action_impl.clone().get_finished_result().await?;
        running_action_impl.cleanup().await?;
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.output_folders.len(), 1);

        // stdout and stderr are the two uploads that hold no file.
        assert!(
            peak_at_gate <= BOUND + 2 && gated.max_in_flight() <= BOUND + 2,
            "{} at the gate, {} at most: more files open than the bound",
            peak_at_gate,
            gated.max_in_flight()
        );
        assert!(
            gated.max_in_flight() >= BOUND,
            "{} in flight at most: the bound was never reached",
            gated.max_in_flight()
        );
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
    fn directory_private_kb_counts_only_files_newer_than_the_start() {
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
        let kb =
            nativelink_worker::running_actions_manager::directory_private_kb(dir.path(), since);
        assert!(
            (90..=100).contains(&kb),
            "own 64 KiB plus deep 32 KiB, not the inputs: {kb} KiB"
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[nativelink_test]
    async fn a_fault_of_the_actions_own_is_its_exit_not_a_kill()
    -> Result<(), Box<dyn core::error::Error>> {
        use nativelink_worker::running_actions_manager::signal_exit_code;

        const SIGKILL: i32 = 9;
        const SIGSEGV: i32 = 11;
        assert_eq!(
            classify_outcome(None, Some(SIGSEGV), 1000, Some(1000)),
            (ResourceOutcome::Completed, false)
        );
        assert_eq!(signal_exit_code(None, Some(SIGSEGV)), 139);
        assert_eq!(
            classify_outcome(Some(KillReason::Timeout), Some(SIGSEGV), 0, None),
            (ResourceOutcome::KilledTimeout, false)
        );
        assert_eq!(
            signal_exit_code(Some(KillReason::Timeout), Some(SIGSEGV)),
            9
        );
        assert_eq!(signal_exit_code(None, Some(SIGKILL)), 9);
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
        let operation_id = OperationId::from("mid-cleanup");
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
        let stray = format!("{root_action_directory}/left-behind-by-a-failed-cleanup");
        fs::create_dir_all(&stray).await?;
        let stray_file = format!("{root_action_directory}/not-a-directory");
        tokio::fs::write(&stray_file, b"x").await?;

        assert_eq!(
            running_actions_manager.sweep_orphaned_directories().await?,
            1
        );
        assert!(!Path::new(&stray).exists(), "the orphan should be gone");
        assert!(
            Path::new(&stray_file).exists(),
            "files are not the sweep's business"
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
        let orphan = format!("{root_action_directory}/b-orphan");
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

    /// One sample over the ceiling is not a kill while the worker has room,
    /// so a spike passes; with the worker's cgroup near its limit it is.
    /// Two samples over it, or one at twice it, always are.
    #[test]
    fn a_first_sample_over_the_ceiling_kills_only_near_the_pod_limit() {
        use nativelink_worker::running_actions_manager::{
            memory_ceiling_breached, pod_near_memory_limit,
        };
        assert!(!memory_ceiling_breached(1001, 1000, 1, false));
        assert!(memory_ceiling_breached(1001, 1000, 1, true));
        assert!(!memory_ceiling_breached(1000, 1000, 0, true));
        assert!(memory_ceiling_breached(1001, 1000, 2, false));
        assert!(memory_ceiling_breached(2000, 1000, 1, false));
        assert!(pod_near_memory_limit(99, 1000));
        assert!(!pod_near_memory_limit(100, 1000));
        // Packed to its advertisement with 20% headroom, reservations are
        // the limit over 1.2; actions using them must not be near.
        assert!(!pod_near_memory_limit(1000 - 1000 * 100 / 120, 1000));
    }

    /// The failure this guards against, on a real kernel: the test process
    /// in a cgroup limited to 2 GiB with `memory.oom.group` set, as
    /// Kubernetes sets a container's, so a kernel OOM kill takes all of it.
    /// One action holds 500 MiB inside its reservation; a second, reserving
    /// 850 MiB, allocates 1.8 GiB at once, from its ceiling to the limit in
    /// less than one sampler interval. The second must end as a memory kill,
    /// the first must finish, and the kernel must kill nothing.
    #[cfg(target_os = "linux")]
    #[nativelink_test(flavor = "multi_thread")]
    #[ignore = "moves the test process into a new cgroup: needs root and a writable cgroup v2 mount (a privileged container); run alone with --ignored"]
    async fn an_overrun_near_the_pod_limit_is_killed_before_the_kernel_kills_the_worker()
    -> Result<(), Box<dyn core::error::Error>> {
        const WORKER_ID: &str = "foo_worker_id";
        let root = Path::new("/sys/fs/cgroup");
        // A cgroup with processes in it cannot give its children controllers.
        let init = root.join("init");
        std::fs::create_dir_all(&init)?;
        for pid in std::fs::read_to_string(root.join("cgroup.procs"))?.lines() {
            drop(std::fs::write(init.join("cgroup.procs"), pid));
        }
        std::fs::write(root.join("cgroup.subtree_control"), "+memory")?;
        let pod = root.join(format!("pod-{}", std::process::id()));
        std::fs::create_dir_all(&pod)?;
        std::fs::write(pod.join("memory.max"), (2u64 << 30).to_string())?;
        drop(std::fs::write(pod.join("memory.swap.max"), "0"));
        std::fs::write(pod.join("memory.oom.group"), "1")?;
        std::fs::write(pod.join("cgroup.procs"), std::process::id().to_string())?;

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
        // Grows a string to `mib` in one zero fill and holds it.
        let hog = |mib: u64, hold_s: u64| Command {
            arguments: vec![
                "perl".to_string(),
                "-e".to_string(),
                format!("vec($x, {mib} * 1024 * 1024 - 1, 8) = 1; sleep {hold_s}"),
            ],
            working_directory: ".".to_string(),
            environment_variables: vec![EnvironmentVariable {
                name: "PATH".to_string(),
                value: env::var("PATH").unwrap(),
            }],
            ..Default::default()
        };
        let within = manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                dispatch_with_properties(
                    upload_action(&cas_store, &hog(500, 4)).await?,
                    &[("memory_kb", (600 * 1024).to_string())],
                ),
            )
            .await?;
        let over = manager
            .create_and_add_action(
                WORKER_ID.to_string(),
                dispatch_with_properties(
                    upload_action(&cas_store, &hog(1800, 10)).await?,
                    &[("memory_kb", (850 * 1024).to_string())],
                ),
            )
            .await?;
        // Boxed: two actions' futures side by side overflow the test's stack.
        let (within_result, over_result) =
            tokio::join!(Box::pin(run_action(within.clone())), async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Box::pin(run_action(over.clone())).await
            });

        let events = std::fs::read_to_string(pod.join("memory.events"))?;
        std::fs::write(init.join("cgroup.procs"), std::process::id().to_string())?;
        drop(std::fs::remove_dir(&pod));
        assert!(
            events.lines().any(|line| line == "oom_kill 0"),
            "the kernel killed in the pod: {events}"
        );
        assert_eq!(within_result?.exit_code, 0);
        let err = over_result?
            .error
            .expect("the overrunning action must fail with an error");
        assert!(err.to_string().contains("memory reservation"), "{err}");
        let usage = over.resource_usage().expect("usage is reported");
        assert_eq!(
            usage.outcome,
            ResourceOutcome::KilledMemory as i32,
            "{usage:?}"
        );
        assert!(usage.enforced, "{usage:?}");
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
                    max_concurrent_input_downloads: 0,
                    private_inode_libraries: Vec::new(),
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
                    max_concurrent_input_downloads: 0,
                    private_inode_libraries: Vec::new(),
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
            get_and_decode_digest::<ProtoActionResult>(ac_store.as_ref(), action_digest.into())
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
            get_and_decode_digest::<ProtoActionResult>(ac_store.as_ref(), action_digest.into())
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

    // The caller's context does not name the action's digest function, as on
    // the worker's save task, so the store must still hash with the one given.
    #[nativelink_test]
    async fn blake3_failure_uploads_historical_results_to_a_verifying_cas()
    -> Result<(), Box<dyn core::error::Error>> {
        let (_, _, cas_store, _) = setup_stores().await?;
        let historical = MemoryStore::new(&MemorySpec::default());
        let verifying = VerifyStore::new(
            &VerifySpec {
                backend: StoreSpec::Memory(MemorySpec::default()),
                verify_size: true,
                verify_hash: true,
            },
            Store::new(historical.clone()),
        );

        let running_actions_manager =
            Arc::new(RunningActionsManagerImpl::new(RunningActionsManagerArgs {
                root_action_directory: String::new(),
                execution_configuration: ExecutionConfiguration::default(),
                cas_store,
                ac_store: None,
                historical_store: Store::new(verifying),
                upload_action_result_config: &UploadActionResultConfig {
                    upload_ac_results_strategy: UploadCacheResultsStrategy::Never,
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
                DigestHasherFunc::Blake3,
                false,
            )
            .await?;

        let (historical_results_hash, historical_results_size) = action_result
            .message
            .split_once('-')
            .expect("Message should be in format {hash}-{size}");
        let historical_digest = DigestInfo::try_new(
            historical_results_hash,
            historical_results_size.parse::<i64>()?,
        )?;
        let retrieved_result = get_and_decode_digest::<HistoricalExecuteResponse>(
            historical.as_ref(),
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

        let retrieved_result = get_and_decode_digest::<ProtoActionResult>(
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

    /// A JSON persistent worker in sh. Started with `--persistent_worker`
    /// it counts the requests it serves; run once (one-shot) it writes
    /// `oneshot`. Either way into `count.txt` relative to its working
    /// directory, as a Bazel worker writes its outputs. `PERSISTENT_EXIT`
    /// replaced by `exit 3` makes a tool that is not a worker at all.
    #[cfg(target_family = "unix")]
    const COUNTING_WORKER: &str = r#"#!/bin/sh
case " $* " in
  *" --persistent_worker "*) ;;
  *) printf oneshot > count.txt; exit 0 ;;
esac
PERSISTENT_EXIT
count=0
while IFS= read -r request; do
  count=$((count + 1))
  i=0
  while [ "$i" -lt 100000 ]; do i=$((i + 1)); done
  case "$request" in
    *'"arguments":["count.txt"]'*) ;;
    *) printf '{"exitCode":9,"output":"flagfile not expanded: %s"}\n' "$request"; continue ;;
  esac
  printf '%s' "$count" > count.txt
  printf '{"exitCode":0,"output":"count=%s"}\n' "$count"
done
"#;

    #[cfg(target_family = "unix")]
    struct PersistentWorkerHarness {
        manager: Arc<RunningActionsManagerImpl>,
        slow_store: Arc<MemoryStore>,
        cas_store: Arc<FastSlowStore>,
        operations: AtomicU64,
    }

    #[cfg(target_family = "unix")]
    impl PersistentWorkerHarness {
        async fn new() -> Result<Self, Error> {
            Self::with_pool(PoolConfig::default()).await
        }

        async fn with_pool(pool: PoolConfig) -> Result<Self, Error> {
            fn test_monotonic_clock() -> SystemTime {
                static CLOCK: AtomicU64 = AtomicU64::new(0);
                monotonic_clock(&CLOCK)
            }
            let (_, slow_store, cas_store, ac_store) = setup_stores().await?;
            let root_action_directory = make_temp_path("root_action_directory");
            fs::create_dir_all(&root_action_directory).await?;
            let manager = Arc::new(RunningActionsManagerImpl::new_with_callbacks(
                RunningActionsManagerArgs {
                    root_action_directory,
                    execution_configuration: ExecutionConfiguration {
                        persistent_workers: PersistentWorkersSettings {
                            enabled: true,
                            pool,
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
            Ok(Self {
                manager,
                slow_store,
                cas_store,
                operations: AtomicU64::new(0),
            })
        }

        async fn upload(&self, bytes: &str) -> Result<DigestInfo, Error> {
            let bytes = Bytes::copy_from_slice(bytes.as_bytes());
            let digest = compute_buf_digest(&bytes, &mut DigestHasherFunc::Sha256.hasher());
            self.cas_store.update_oneshot(digest, bytes).await?;
            Ok(digest)
        }

        /// Run `./worker.sh @args.txt` (args.txt naming `count.txt`) with
        /// `worker` as the tool and `properties` on its platform; returns
        /// what it wrote to count.txt and its exit code.
        async fn run(
            &self,
            worker: &str,
            properties: &[(&str, &str)],
        ) -> Result<(String, i32), Error> {
            self.run_with_timeout(worker, properties, None).await
        }

        async fn run_with_timeout(
            &self,
            worker: &str,
            properties: &[(&str, &str)],
            timeout: Option<Duration>,
        ) -> Result<(String, i32), Error> {
            // Boxed: an action's future is large, and a test that awaits
            // several inline holds them on the test thread's stack.
            Box::pin(self.run_boxed(worker, properties, timeout)).await
        }

        async fn run_boxed(
            &self,
            worker: &str,
            properties: &[(&str, &str)],
            timeout: Option<Duration>,
        ) -> Result<(String, i32), Error> {
            let (result, _) = self.run_full(worker, properties, timeout).await?;
            let Some(output) = result.output_files.first() else {
                return Ok((String::new(), result.exit_code));
            };
            let content = self
                .slow_store
                .as_ref()
                .get_part_unchunked(output.digest, 0, None)
                .await?;
            Ok((
                String::from_utf8_lossy(&content).into_owned(),
                result.exit_code,
            ))
        }

        /// The whole result, and the usage the action reported.
        async fn run_full(
            &self,
            worker: &str,
            properties: &[(&str, &str)],
            timeout: Option<Duration>,
        ) -> Result<(ActionResult, Option<ActionResourceUsage>), Error> {
            let platform = Platform {
                properties: properties
                    .iter()
                    .map(|(name, value)| Property {
                        name: (*name).to_string(),
                        value: (*value).to_string(),
                    })
                    .collect(),
            };
            let command = Command {
                arguments: vec!["./worker.sh".to_string(), "@args.txt".to_string()],
                // The worker process gets the action's environment and no
                // more, as Bazel sends it; the script needs PATH.
                environment_variables: vec![EnvironmentVariable {
                    name: "PATH".to_string(),
                    value: env::var("PATH").unwrap_or_default(),
                }],
                output_paths: vec!["count.txt".to_string()],
                platform: Some(platform.clone()),
                ..Default::default()
            };
            let hasher = || DigestHasherFunc::Sha256.hasher();
            let command_digest =
                serialize_and_upload_message(&command, self.cas_store.as_pin(), &mut hasher())
                    .await?;
            let input_root_digest = serialize_and_upload_message(
                &Directory {
                    files: vec![
                        FileNode {
                            name: "args.txt".to_string(),
                            digest: Some(self.upload("count.txt\n").await?.into()),
                            is_executable: false,
                            node_properties: None,
                        },
                        FileNode {
                            name: "worker.sh".to_string(),
                            digest: Some(self.upload(worker).await?.into()),
                            is_executable: true,
                            node_properties: None,
                        },
                    ],
                    ..Default::default()
                },
                self.cas_store.as_pin(),
                &mut hasher(),
            )
            .await?;
            let action = Action {
                command_digest: Some(command_digest.into()),
                input_root_digest: Some(input_root_digest.into()),
                platform: Some(platform),
                timeout: timeout.map(|timeout| prost_types::Duration {
                    seconds: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
                    nanos: 0,
                }),
                ..Default::default()
            };
            let action_digest =
                serialize_and_upload_message(&action, self.cas_store.as_pin(), &mut hasher())
                    .await?;
            let operation = self.operations.fetch_add(1, Ordering::Relaxed);
            let running_action = self
                .manager
                .create_and_add_action(
                    "foo_worker_id".to_string(),
                    StartExecute {
                        request_metadata: None,
                        execute_request: Some(ExecuteRequest {
                            action_digest: Some(action_digest.into()),
                            digest_function: ProtoDigestFunction::Sha256.into(),
                            ..Default::default()
                        }),
                        operation_id: format!("persistent_worker_{operation}"),
                        queued_timestamp: None,
                        platform: action.platform.clone(),
                        worker_id: "foo_worker_id".to_string(),
                    },
                )
                .await?;
            let result = run_action(running_action.clone()).await?;
            Ok((result, running_action.resource_usage()))
        }
    }

    #[cfg(target_family = "unix")]
    const WORKER_PROPERTIES: [(&str, &str); 3] = [
        ("supports-workers", "1"),
        ("requires-worker-protocol", "json"),
        ("persistentWorkerKey", "tool-v1"),
    ];

    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn persistent_worker_reuses_json_worker_between_actions()
    -> Result<(), Box<dyn core::error::Error>> {
        let harness = PersistentWorkerHarness::new().await?;
        let worker = COUNTING_WORKER.replace("PERSISTENT_EXIT", "");
        // The output is written relative to the process's working
        // directory, which is its exec root, and still reaches the action's
        // results; the request carries args.txt's lines, not `@args.txt`.
        assert_eq!(
            harness.run(&worker, &WORKER_PROPERTIES).await?,
            ("1".into(), 0)
        );
        assert_eq!(
            harness.run(&worker, &WORKER_PROPERTIES).await?,
            ("2".into(), 0),
            "second action must reuse the already-running persistent worker"
        );
        Ok(())
    }

    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn persistent_worker_changed_tool_gets_a_new_process()
    -> Result<(), Box<dyn core::error::Error>> {
        let harness = PersistentWorkerHarness::new().await?;
        let worker = COUNTING_WORKER.replace("PERSISTENT_EXIT", "");
        assert_eq!(
            harness.run(&worker, &WORKER_PROPERTIES).await?,
            ("1".into(), 0)
        );
        // Same path, same arguments: only Bazel's persistentWorkerKey says
        // the tool behind them changed. The warm process must not serve it.
        let changed = [
            ("supports-workers", "1"),
            ("requires-worker-protocol", "json"),
            ("persistentWorkerKey", "tool-v2"),
        ];
        assert_eq!(harness.run(&worker, &changed).await?, ("1".into(), 0));
        assert_eq!(harness.run(&worker, &changed).await?, ("2".into(), 0));
        Ok(())
    }

    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn persistent_worker_needs_persistent_worker_key()
    -> Result<(), Box<dyn core::error::Error>> {
        let harness = PersistentWorkerHarness::new().await?;
        let worker = COUNTING_WORKER.replace("PERSISTENT_EXIT", "");
        // supports-workers=1 set on a whole execution platform reaches
        // genrules and tests too. Without the key Bazel adds only to worker
        // spawns, the action runs once, the ordinary way.
        let platform_wide = [
            ("supports-workers", "1"),
            ("requires-worker-protocol", "proto"),
        ];
        assert_eq!(
            harness.run(&worker, &platform_wide).await?,
            ("oneshot".into(), 0)
        );
        // An explicit opt-out wins over the key.
        let opted_out = [
            ("supports-workers", "0"),
            ("persistentWorkerKey", "tool-v1"),
        ];
        assert_eq!(
            harness.run(&worker, &opted_out).await?,
            ("oneshot".into(), 0)
        );
        Ok(())
    }

    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn persistent_worker_tool_that_is_not_a_worker_runs_one_shot()
    -> Result<(), Box<dyn core::error::Error>> {
        let harness = PersistentWorkerHarness::new().await?;
        let not_a_worker = COUNTING_WORKER.replace("PERSISTENT_EXIT", "exit 3");
        // Marked worker-capable (Bazel copies a platform's supports-workers
        // into every action's execution info), but the tool exits when
        // started as a worker. The action still succeeds, one-shot, and so
        // does the next one for the same tool without another try.
        for _ in 0..2 {
            assert_eq!(
                harness.run(&not_a_worker, &WORKER_PROPERTIES).await?,
                ("oneshot".into(), 0)
            );
        }
        Ok(())
    }

    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn persistent_worker_killed_on_its_first_request_is_not_judged()
    -> Result<(), Box<dyn core::error::Error>> {
        let harness = PersistentWorkerHarness::new().await?;
        // The first process is SIGKILLed (as the OOM killer would) while it
        // serves its first request. That action runs one-shot; the tool is
        // still a worker, so the next action gets a new process.
        let marker = make_temp_path("killed_once");
        fs::create_dir_all(Path::new(&marker).parent().expect("temp path has a parent")).await?;
        let crashes_once = COUNTING_WORKER.replace(
            "PERSISTENT_EXIT",
            &format!(
                "if [ ! -e '{marker}' ]; then : > '{marker}'; IFS= read -r request; kill -9 $$; fi"
            ),
        );
        assert_eq!(
            harness.run(&crashes_once, &WORKER_PROPERTIES).await?,
            ("oneshot".into(), 0)
        );
        assert_eq!(
            harness.run(&crashes_once, &WORKER_PROPERTIES).await?,
            ("1".into(), 0)
        );
        Ok(())
    }

    /// The pool's acquire timeout bounds only a wait at a key's cap: a
    /// process that takes longer than it to start and stage still serves
    /// the action, which the action's own timeout bounds.
    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn spawn_not_bounded_by_acquire_timeout() -> Result<(), Box<dyn core::error::Error>> {
        let harness = PersistentWorkerHarness::with_pool(PoolConfig {
            acquire_timeout: Duration::ZERO,
            ..PoolConfig::default()
        })
        .await?;
        let worker = COUNTING_WORKER.replace("PERSISTENT_EXIT", "");
        assert_eq!(
            harness.run(&worker, &WORKER_PROPERTIES).await?,
            ("1".into(), 0)
        );
        Ok(())
    }

    /// Bazel 10 names the wire format `persistentWorkerProtocol`, Bazel 9
    /// `requires-worker-protocol`; the newer key wins when both are sent.
    /// The worker speaks JSON only, and every action below is pooled on it.
    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn protocol_key_precedence() -> Result<(), Box<dyn core::error::Error>> {
        let harness = PersistentWorkerHarness::new().await?;
        let worker = COUNTING_WORKER.replace("PERSISTENT_EXIT", "");
        let timeout = Some(Duration::from_secs(5));
        let runs: [&[(&str, &str)]; 3] = [
            &[
                ("persistentWorkerProtocol", "json"),
                ("persistentWorkerKey", "tool-v1"),
            ],
            &[
                ("persistentWorkerProtocol", "json"),
                ("requires-worker-protocol", "proto"),
                ("persistentWorkerKey", "tool-v1"),
            ],
            &[
                ("requires-worker-protocol", "json"),
                ("persistentWorkerKey", "tool-v1"),
            ],
        ];
        for (count, properties) in (1..).zip(runs) {
            assert_eq!(
                harness
                    .run_with_timeout(&worker, properties, timeout)
                    .await?,
                (count.to_string(), 0),
                "{properties:?}"
            );
        }
        Ok(())
    }

    /// A pooled action that runs out of time ends the way a one-shot one
    /// does: a completed attempt that carries `DeadlineExceeded`, which the
    /// scheduler reports instead of retrying. A hang is no proof the tool is
    /// not a worker, so the next action is pooled again.
    #[nativelink_test]
    #[cfg(target_family = "unix")]
    async fn pooled_timeout_is_a_result() -> Result<(), Box<dyn core::error::Error>> {
        let harness = PersistentWorkerHarness::new().await?;
        let hangs = COUNTING_WORKER.replace("PERSISTENT_EXIT", "exec sleep 600");
        let timeout = Some(Duration::from_secs(1));
        for _ in 0..2 {
            let (result, usage) = Box::pin(harness.run_full(&hangs, &WORKER_PROPERTIES, timeout))
                .await
                .expect("a timeout is a result, not a failed attempt");
            let err = result
                .error
                .as_ref()
                .expect("the result carries the timeout");
            assert_eq!(err.code, Code::DeadlineExceeded, "{err}");
            assert!(err.to_string().contains("timed out"), "{err}");
            // Not run one-shot, which would have exited 0.
            assert_eq!(result.exit_code, 9, "{result:?}");
            let usage = usage.expect("a timed-out pooled action reports its usage");
            assert_eq!(
                usage.outcome,
                ResourceOutcome::KilledTimeout as i32,
                "{usage:?}"
            );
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
                    max_concurrent_input_downloads: 0,
                    private_inode_libraries: Vec::new(),
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 0,
                    resource_enforcement: None,
                    kill_grace: Duration::ZERO,
                    set_tmpdir: false,
                    buck2_file_capture: None,
                    entrypoint: None,
                    additional_environment: None,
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
                    max_concurrent_input_downloads: 0,
                    private_inode_libraries: Vec::new(),
                    persistent_workers: PersistentWorkersSettings::default(),
                    max_captured_output_bytes: 0,
                    resource_enforcement: None,
                    kill_grace: Duration::ZERO,
                    set_tmpdir: false,
                    buck2_file_capture: None,
                    entrypoint: None,
                    additional_environment: None,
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
        let file_content_digest = DigestInfo::new([2u8; 32], 32);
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

        // Homebrew's bash is `bin/bash` -> `../Cellar/bash/<version>/bin/bash`.
        // Canonicalizing that relative target from the process cwd fails even
        // though the file exists beside the link. The path passed to
        // `canonicalise_path` is the link, resolved from the layout root.
        let layout = make_temp_path("canonical_bash_layout");
        let real_bash = Path::new(&layout).join("opt/homebrew/Cellar/bash/5.3.20/bin/bash");
        fs::create_dir_all(real_bash.parent().unwrap()).await?;
        tokio::fs::write(&real_bash, b"").await?;
        let link_dir = Path::new(&layout).join("opt/homebrew/bin");
        fs::create_dir_all(&link_dir).await?;
        let link = link_dir.join("bash");
        #[cfg(unix)]
        std::os::unix::fs::symlink("../Cellar/bash/5.3.20/bin/bash", &link)
            .err_tip(|| format!("Creating symlink {}", link.display()))?;
        #[cfg(not(unix))]
        tokio::fs::write(&link, b"").await?;

        let canonical_path = running_action_impl
            .canonicalise_path(std::ffi::OsStr::new("opt/homebrew/bin/bash"), &layout)
            .err_tip(|| "Canonicalising opt/homebrew/bin/bash")?;
        let expected = std::fs::canonicalize(&link)
            .err_tip(|| format!("Canonicalising {}", link.display()))?;
        // `canonicalise_path` uses `dunce::canonicalize` on Windows, which drops
        // the `\\?\` prefix that `std::fs::canonicalize` keeps.
        #[cfg(target_os = "windows")]
        let expected = std::path::PathBuf::from({
            let text = expected.to_str().ok_or_else(|| {
                make_err!(
                    Code::Internal,
                    "Canonical path {} is not utf-8",
                    expected.display()
                )
            })?;
            text.strip_prefix(r"\\?\").unwrap_or(text)
        });
        assert_eq!(canonical_path, expected);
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

    /// On macOS the exact figure sits above the footprint it is gated on,
    /// by the pages the footprint does not charge: a reused figure keeps
    /// them, never falls below the footprint, and near the ceiling is read
    /// again though the footprint is far from it.
    #[test]
    fn exact_memory_above_its_counter_is_kept_and_judged() {
        use nativelink_worker::running_actions_manager::ExactMemoryGate;
        use tokio::time::Instant;
        let t0 = Instant::now();
        let at = |millis| t0 + Duration::from_millis(millis);

        let mut gate = ExactMemoryGate::new(Some(10_000));
        gate.record(1_000, 5_000, at(0));
        assert_eq!(gate.reuse(1_050, at(250)), Some(5_000));
        assert_eq!(gate.reuse(800, at(250)), None, "the footprint fell 20%");

        gate.record(5_000, 5_200, at(0));
        assert_eq!(
            gate.reuse(5_400, at(250)),
            Some(5_400),
            "never below the footprint"
        );

        gate.record(1_000, 8_950, at(0));
        assert_eq!(gate.reuse(1_000, at(250)), Some(8_950), "under 90%");
        gate.record(1_000, 9_000, at(0));
        assert_eq!(
            gate.reuse(1_000, at(250)),
            None,
            "at 90% of the ceiling though the footprint is at 10%"
        );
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
                        }),
                        disk_property_name: None,
                        disk_soft: false,
                        disk_headroom_percent: 20,
                        // Armed, but a threshold the host never reaches: the
                        // test asks for the kill itself.
                        pressure_kill: Some(PressureKill {
                            full_avg10_percent: 100,
                            after: Duration::from_hours(1),
                            largest_reservation_kb: None,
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

    /// The kill chosen from `memory.events` on a kernel without PSI ends the
    /// action the same way, as a memory kill the scheduler requeues larger,
    /// and its error says what the worker saw instead of a stall figure.
    #[cfg(target_os = "linux")]
    #[nativelink_test]
    async fn action_killed_at_the_memory_limit_without_psi_is_a_memory_kill()
    -> Result<(), Box<dyn core::error::Error>> {
        let running_action_impl =
            pressure_armed_action(vec!["sleep".to_string(), "30".to_string()]).await?;

        let started = std::time::Instant::now();
        let run = tokio::spawn(run_action(running_action_impl.clone()));
        while running_action_impl.last_memory_kb() == 0 {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "the sampler never reported the sleeping action's memory"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        running_action_impl.request_memory_limit_kill(93);
        let result = run.await??;
        let err = result
            .error
            .expect("a pressure-killed action must fail with an error");
        assert_eq!(err.code, Code::FailedPrecondition, "{err}");
        let text = err.to_string();
        assert!(
            text.contains("memory pressure")
                && text.contains("93% of that limit")
                && text.contains("no memory.pressure")
                && !text.contains("stalled"),
            "error should name the limit, not a stall: {err}"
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
}
