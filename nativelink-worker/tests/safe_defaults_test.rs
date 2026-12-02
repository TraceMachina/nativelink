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

//! A worker configured with only the keys it cannot start without has every
//! protection on, and a key can only loosen one.

use core::time::Duration;
use std::collections::HashMap;
#[cfg(target_family = "unix")]
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
#[cfg(target_family = "unix")]
use std::time::Instant;
use std::time::SystemTime;

// The harness is shared with the connection tests, which use all of it.
#[allow(dead_code, reason = "this file uses part of the shared harness")]
mod utils {
    pub(crate) mod local_worker_test_utils;
    pub(crate) mod mock_running_actions_manager;
}

use nativelink_config::cas_server::{EndpointConfig, LocalWorkerConfig, WorkerProperty};
use nativelink_config::stores::{
    FastSlowSpec, FilesystemSpec, MemorySpec, StoreDirection, StoreSpec,
};
use nativelink_error::{Code, Error, make_err, make_input_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::platform::Property;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker::Update;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ConnectWorkerRequest, ConnectionResult, StartExecute, UpdateForWorker,
};
use nativelink_store::fast_slow_store::FastSlowStore;
use nativelink_store::filesystem_store::FilesystemStore;
use nativelink_store::memory_store::MemoryStore;
use nativelink_util::action_messages::{
    ActionInfo, ActionUniqueKey, ActionUniqueQualifier, OperationId,
};
use nativelink_util::common::{DigestInfo, encode_stream_proto, make_temp_path};
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::store_trait::Store;
use nativelink_worker::capacity::{ObservedCapacity, host_cores};
use nativelink_worker::local_worker::{LocalWorker, new_local_worker, unstated_defaults};
use nativelink_worker::running_actions_manager::RunningActionsManagerImpl;
use nativelink_worker::worker_api_client_wrapper::WorkerApiClientWrapper;
use pretty_assertions::assert_eq;
use prost::Message;
use utils::local_worker_test_utils::setup_local_worker_with_capacity;
use utils::mock_running_actions_manager::MockRunningAction;

const GIB_KB: u64 = 1024 * 1024;

/// A pod with 8 cores and 16 GiB.
const POD: ObservedCapacity = ObservedCapacity {
    cpu_millicores: 8000,
    memory_kb: 16 * GIB_KB,
};

/// What a worker with these typed `platform_properties` registers when its
/// cgroup allows `observed`, with the properties sorted. `config` supplies
/// everything else.
async fn registration(
    typed: &[(&str, WorkerProperty)],
    observed: Option<ObservedCapacity>,
    config: LocalWorkerConfig,
) -> ConnectWorkerRequest {
    let config = LocalWorkerConfig {
        platform_properties: typed
            .iter()
            .map(|(name, property)| ((*name).to_string(), property.clone()))
            .collect::<HashMap<_, _>>(),
        worker_api_endpoint: EndpointConfig {
            timeout: Some(10_000.),
            ..Default::default()
        },
        ..config
    };
    let mut test_context = setup_local_worker_with_capacity(config, observed).await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    let mut request = test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    request.properties.sort_by_key(Message::encode_to_vec);
    request
}

/// The properties of [`registration`] for a worker with no other key set.
async fn registered_properties(
    typed: &[(&str, WorkerProperty)],
    observed: Option<ObservedCapacity>,
) -> Vec<(String, String)> {
    registration(typed, observed, LocalWorkerConfig::default())
        .await
        .properties
        .into_iter()
        .map(|Property { name, value }| (name, value))
        .collect()
}

fn values(value: &str) -> WorkerProperty {
    WorkerProperty::Values(vec![value.to_string()])
}

fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect()
}

/// A worker configuration as an operator writes it: the required keys and
/// `extra`, through the same parser the server uses, so the defaults under
/// test are the ones a configuration file gets.
fn config_with(extra: &str) -> LocalWorkerConfig {
    serde_json5::from_str(&format!(
        r#"{{
            worker_api_endpoint: {{ uri: "grpc://127.0.0.1:50061" }},
            cas_fast_slow_store: "WORKER_FAST_SLOW_STORE",
            work_directory: "/tmp/nativelink/work",
            platform_properties: {{}},
            {extra}
        }}"#
    ))
    .expect("the worker configuration parses")
}

/// The manager of the worker the server builds from `written`: what each
/// default is checked against is what actions are run with, not a helper
/// that computes it.
async fn manager_of(written: &str) -> Result<Arc<RunningActionsManagerImpl>, Error> {
    let config = LocalWorkerConfig {
        work_directory: make_temp_path("work"),
        ..config_with(written)
    };
    Ok(real_worker(config).await?.running_actions_manager().clone())
}

#[nativelink_test]
async fn a_worker_with_no_enforcement_block_enforces_memory() -> Result<(), Error> {
    let manager = manager_of("").await?;
    let enforcement = manager
        .execution_configuration()
        .resource_enforcement
        .as_ref()
        .expect("enforcement is on with no block");
    let memory = enforcement.memory.as_ref().expect("memory is enforced");
    assert_eq!(memory.property_name, "memory_kb");
    assert_eq!(memory.headroom_percent, 20);
    Ok(())
}

#[nativelink_test]
async fn enforcement_can_still_be_loosened() -> Result<(), Error> {
    let manager = manager_of(r#"resource_enforcement: { memory: "none", disk: "none" }"#).await?;
    assert!(
        manager
            .execution_configuration()
            .resource_enforcement
            .is_none()
    );
    Ok(())
}

#[nativelink_test]
async fn the_disk_guard_is_on_by_default() -> Result<(), Error> {
    for written in ["", "resource_enforcement: {}"] {
        let manager = manager_of(written).await?;
        let enforcement = manager
            .execution_configuration()
            .resource_enforcement
            .as_ref()
            .expect("enforcement is on");
        assert_eq!(
            enforcement.disk_property_name.as_deref(),
            Some("disk_kb"),
            "with `{written}`"
        );
        // The guard refuses; only `soft` kills.
        assert!(!enforcement.disk_soft, "with `{written}`");
    }
    let manager = manager_of(r#"resource_enforcement: { disk: "none" }"#).await?;
    let enforcement = manager
        .execution_configuration()
        .resource_enforcement
        .as_ref()
        .expect("memory is still enforced");
    assert_eq!(enforcement.disk_property_name, None);
    Ok(())
}

#[nativelink_test]
async fn the_pressure_kill_is_on_by_default() -> Result<(), Error> {
    for written in ["", "resource_enforcement: {}"] {
        let manager = manager_of(written).await?;
        let pressure_kill = manager
            .execution_configuration()
            .resource_enforcement
            .as_ref()
            .and_then(|enforcement| enforcement.pressure_kill)
            .unwrap_or_else(|| panic!("with `{written}` the pressure kill is armed"));
        assert_eq!(pressure_kill.full_avg10_percent, 50, "with `{written}`");
        assert_eq!(
            pressure_kill.after,
            Duration::from_secs(10),
            "with `{written}`"
        );
    }
    let manager = manager_of("resource_enforcement: { memory_pressure_kill_percent: 0 }").await?;
    let enforcement = manager
        .execution_configuration()
        .resource_enforcement
        .as_ref()
        .expect("memory is still enforced");
    assert!(enforcement.pressure_kill.is_none());
    Ok(())
}

/// With nothing set the worker shares one bounded pool of input fetches
/// and keeps a bounded part of each output stream in memory.
#[nativelink_test]
async fn a_worker_with_no_keys_bounds_fetches_and_captured_output() -> Result<(), Error> {
    let manager = manager_of("").await?;
    assert_eq!(manager.free_input_downloads(), 64);
    assert_eq!(
        manager.execution_configuration().max_captured_output_bytes,
        4 * 1024 * 1024
    );
    Ok(())
}

/// With no capacity block the registration never claims more memory than
/// the cgroup allows: a typed value above it is lowered, and one a query
/// command produced is lowered the same way. The default enforcement
/// headroom of 20 percent divides the memory. CPU is sent as typed.
#[cfg(target_family = "unix")]
#[nativelink_test]
async fn registration_is_capped_at_the_observed_capacity() -> Result<(), Error> {
    let ceiling_kb = (14 * GIB_KB * 100 / 120).to_string();
    let typed_kb = (32 * GIB_KB).to_string();
    assert_eq!(
        registered_properties(
            &[
                ("cpu_count", values("16")),
                ("memory_kb", values(&typed_kb))
            ],
            Some(POD)
        )
        .await,
        pairs(&[("cpu_count", "16"), ("memory_kb", &ceiling_kb)])
    );
    assert_eq!(
        registered_properties(
            &[(
                "memory_kb",
                WorkerProperty::QueryCmd(format!("printf {typed_kb}"))
            )],
            Some(POD)
        )
        .await,
        pairs(&[("memory_kb", &ceiling_kb)])
    );
    Ok(())
}

/// The cap only lowers what the worker advertises. A worker that typed
/// neither CPU nor memory registers neither: added, they would stop actions
/// that ask for `cpu_count=2` from matching it, and a scheduler older than
/// v1.6.6 would reject the registration.
#[nativelink_test]
async fn registration_adds_no_property_that_was_not_typed() -> Result<(), Error> {
    assert_eq!(registered_properties(&[], Some(POD)).await, pairs(&[]));
    assert_eq!(
        registered_properties(&[("pool", values("large"))], Some(POD)).await,
        pairs(&[("pool", "large")])
    );
    Ok(())
}

/// A fleet that overcommits on purpose says so, and its typed figures are
/// sent as written.
#[nativelink_test]
async fn the_cap_can_be_turned_off() -> Result<(), Error> {
    let typed_kb = (32 * GIB_KB).to_string();
    let request = registration(
        &[("memory_kb", values(&typed_kb))],
        Some(POD),
        LocalWorkerConfig {
            advertise_above_cgroup_limits: true,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        request.properties,
        vec![Property {
            name: "memory_kb".to_string(),
            value: typed_kb,
        }]
    );
    Ok(())
}

/// Outside a cgroup (bare metal, macOS) there is nothing to cap against:
/// the worker registers what was typed, adds nothing, and does not refuse
/// to start for a property it was never given.
#[nativelink_test]
async fn without_a_cgroup_the_typed_properties_stand() -> Result<(), Error> {
    assert_eq!(
        registered_properties(&[("cpu_count", values("16"))], None).await,
        pairs(&[("cpu_count", "16")])
    );
    assert_eq!(registered_properties(&[], None).await, pairs(&[]));
    Ok(())
}

/// A worker that sets no `max_inflight_tasks` registers a limit derived
/// from what it advertises, never zero, which a scheduler reads as no
/// limit. A number that is set stands.
#[nativelink_test]
async fn an_unset_max_inflight_tasks_registers_the_derived_limit() -> Result<(), Error> {
    let unset = LocalWorkerConfig::default;
    // Nothing typed: one action per core the cgroup allows.
    assert_eq!(
        registration(&[], Some(POD), unset())
            .await
            .max_inflight_tasks,
        8
    );
    // A worker that offers 2 of them takes 2 at a time.
    let typed = [("cpu_count", values("2"))];
    assert_eq!(
        registration(&typed, Some(POD), unset())
            .await
            .max_inflight_tasks,
        2
    );
    // Memory binds where there is less than 1 GiB per core: 8 GiB typed is
    // advertised as 5 GiB.
    let thin = ObservedCapacity {
        cpu_millicores: 32_000,
        memory_kb: 8 * GIB_KB,
    };
    let typed_memory = [("memory_kb", values(&(8 * GIB_KB).to_string()))];
    assert_eq!(
        registration(&typed_memory, Some(thin), unset())
            .await
            .max_inflight_tasks,
        5
    );
    // A `cpu_count` of 1000 typed to switch CPU packing off is a thousand
    // cores, as advertised, bounded by the advertised memory.
    let unpacked = [
        ("cpu_count", values("1000")),
        ("memory_kb", values(&(16 * GIB_KB).to_string())),
    ];
    assert_eq!(
        registration(&unpacked, Some(POD), unset())
            .await
            .max_inflight_tasks,
        11
    );
    // No cgroup and nothing typed: the cores the worker can see.
    assert_eq!(
        registration(&[], None, unset()).await.max_inflight_tasks,
        host_cores()
    );
    let configured = || LocalWorkerConfig {
        max_inflight_tasks: 40,
        ..Default::default()
    };
    assert_eq!(
        registration(&[], Some(POD), configured())
            .await
            .max_inflight_tasks,
        40
    );
    Ok(())
}

/// The worker the server builds from `config`, over a filesystem store of
/// its own.
async fn real_worker(
    config: LocalWorkerConfig,
) -> Result<LocalWorker<WorkerApiClientWrapper, RunningActionsManagerImpl>, Error> {
    let cas_store = Store::new(FastSlowStore::new(
        &FastSlowSpec {
            fast: StoreSpec::Memory(MemorySpec::default()),
            slow: StoreSpec::Memory(MemorySpec::default()),
            fast_direction: StoreDirection::default(),
            slow_direction: StoreDirection::default(),
            bypass_dedup_threshold_bytes: 0,
            has_slow_write_wait_timeout_s: 0,
            leader_inactivity_timeout_s: 0,
        },
        Store::new(
            <FilesystemStore>::new(&FilesystemSpec {
                content_path: make_temp_path("content_path"),
                temp_path: make_temp_path("temp_path"),
                ..Default::default()
            })
            .await?,
        ),
        Store::new(MemoryStore::new(&MemorySpec::default())),
    ));
    let ac_store = Store::new(MemoryStore::new(&MemorySpec::default()));
    new_local_worker(
        Arc::new(config),
        cas_store.clone(),
        Some(ac_store),
        cas_store,
    )
    .await
}

/// Whether one of `notes` starts with `prefix`.
fn noted(notes: &[String], prefix: &str) -> bool {
    notes.iter().any(|note| note.starts_with(prefix))
}

/// A configuration that still carries a key the worker no longer reads
/// loads, and the startup warning says what the key asked for and what the
/// worker does instead, which is not "what it turned on" for a key set to
/// false or 0.
#[test]
fn removed_keys_load_and_are_named() {
    let notes = |written: &str| unstated_defaults(&config_with(written), None);
    for key in [
        "drain_on_shutdown",
        "experimental_active_input_leases",
        "orphan_sweep_interval_s",
    ] {
        assert!(!noted(&notes(""), key), "{key} named without being set");
    }
    let off = notes("drain_on_shutdown: false, experimental_active_input_leases: false");
    assert!(noted(
        &off,
        "drain_on_shutdown: false asked to finish the running actions before telling the scheduler; the worker tells it at once"
    ));
    assert!(noted(
        &off,
        "experimental_active_input_leases: false asked for no input leases; the worker leases"
    ));
    assert!(noted(
        &notes("orphan_sweep_interval_s: 0"),
        "orphan_sweep_interval_s: 0 asked for no periodic sweep; the worker sweeps every 5 minutes"
    ));
    assert!(noted(
        &notes(r#"orphan_sweep_interval_s: "300""#),
        "orphan_sweep_interval_s: 300 asked for a sweep every 300 s"
    ));
    assert!(noted(
        &notes("drain_on_shutdown: true"),
        "drain_on_shutdown is no longer read; the worker always drains"
    ));
}

/// A worker that names only its required keys says, in its one startup
/// warning, every protection it now runs with and every key whose 0
/// changed meaning, with the key that changes each.
#[test]
fn the_startup_warning_names_every_unstated_default() {
    let typed_kb = 32 * GIB_KB;
    let config = LocalWorkerConfig {
        platform_properties: HashMap::from([(
            "memory_kb".to_string(),
            values(&typed_kb.to_string()),
        )]),
        ..config_with("")
    };
    let notes = unstated_defaults(&config, Some(POD));
    let ceiling_kb = 14 * GIB_KB * 100 / 120;
    for prefix in [
        "resource_enforcement is unset: an action is held to its memory_kb reservation plus 20 percent",
        "the disk guard is on",
        "the memory pressure kill is on at 50 percent full avg10 for 10 s",
        // 8 cores, 11 GiB advertised.
        "max_inflight_tasks is unset or 0: at most 8 actions at once",
        "max_concurrent_input_downloads is unset or 0: the actions share 64 input fetches; 0 no longer means",
        "max_captured_output_bytes is unset or 0: 4 MiB of each output stream",
        "persistent workers are off",
        &format!("memory_kb is advertised as {ceiling_kb} KiB, not the {typed_kb} typed"),
    ] {
        assert!(noted(&notes, prefix), "no `{prefix}` in {notes:#?}");
    }
    assert_eq!(notes.len(), 8, "{notes:#?}");
    let why = notes.last().unwrap();
    assert!(
        why.contains(&format!(
            "an action reserving more than {ceiling_kb} KiB matches no worker of this size"
        )),
        "{why}"
    );
}

/// Each note goes away once the configuration states what it says.
#[test]
fn a_configuration_that_states_everything_gets_no_warning() {
    let config = LocalWorkerConfig {
        platform_properties: HashMap::from([("memory_kb".to_string(), values("33554432"))]),
        ..config_with(
            r#"resource_enforcement: { disk: "none", memory_pressure_kill_percent: 0 },
               max_inflight_tasks: 8,
               max_concurrent_input_downloads: 64,
               max_captured_output_bytes: 4194304,
               persistent_workers: { enabled: true },
               advertise_above_cgroup_limits: true"#,
        )
    };
    assert_eq!(unstated_defaults(&config, Some(POD)), Vec::<String>::new());
}

/// The warning is one line at startup, from the worker the server builds.
#[nativelink_test]
async fn the_startup_warning_is_logged_once() -> Result<(), Error> {
    let _worker = real_worker(LocalWorkerConfig {
        work_directory: make_temp_path("work"),
        ..Default::default()
    })
    .await?;
    assert!(logs_contain(
        "This worker runs with defaults its configuration does not state"
    ));
    assert!(logs_contain("persistent workers are off"));
    logs_assert(|lines: &[&str]| {
        match lines
            .iter()
            .filter(|line| line.contains("does not state"))
            .count()
        {
            1 => Ok(()),
            n => Err(format!("{n} startup warnings")),
        }
    });
    Ok(())
}

/// A directory a failed cleanup left behind is removed by the periodic
/// sweep on a worker that configured nothing, where it used to stay until
/// the next restart.
#[cfg(target_family = "unix")]
#[nativelink_test(start_paused = true)]
async fn the_orphan_sweep_runs_with_nothing_configured() -> Result<(), Error> {
    let work_directory = make_temp_path("work");
    let _worker = real_worker(LocalWorkerConfig {
        work_directory: work_directory.clone(),
        ..Default::default()
    })
    .await?;
    let orphan = Path::new(&work_directory).join(OperationId::default().to_string());
    // As old, but not named for an operation: not the sweep's to remove.
    let foreign = Path::new(&work_directory).join("operator-files");
    for directory in [&orphan, &foreign] {
        std::fs::create_dir(directory)?;
        // Old enough that no starting action could still own it.
        std::fs::File::open(directory)?.set_modified(SystemTime::UNIX_EPOCH)?;
    }

    // Paused time runs straight to the sweep's five minute grid.
    tokio::time::sleep(Duration::from_mins(5) + Duration::from_secs(1)).await;
    // The removal itself is real file work; give it the runtime.
    let give_up = Instant::now() + Duration::from_secs(20);
    while orphan.exists() {
        if Instant::now() > give_up {
            return Err(make_err!(
                Code::DeadlineExceeded,
                "{} was not swept",
                orphan.display()
            ));
        }
        tokio::task::yield_now().await;
    }
    assert!(foreign.exists(), "the sweep removed a foreign directory");
    Ok(())
}

/// A worker told to shut down says so to the scheduler at once, as a
/// drain, while its action is still running, so nothing more is sent to it;
/// it used to say nothing until the action had finished unless a key asked.
#[nativelink_test]
async fn shutdown_always_drains() -> Result<(), Error> {
    let mut test_context = setup_local_worker_with_capacity(
        LocalWorkerConfig {
            worker_api_endpoint: EndpointConfig {
                timeout: Some(10_000.),
                ..Default::default()
            },
            ..Default::default()
        },
        None,
    )
    .await;
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    let send = |update: Update| {
        let frame = hyper::body::Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(update),
            })
            .unwrap(),
        );
        let tx_stream = tx_stream.clone();
        async move {
            tx_stream
                .send(frame)
                .await
                .map_err(|e| make_input_err!("Could not send : {:?}", e))
        }
    };
    send(Update::ConnectionResult(ConnectionResult {
        worker_id: "foobar".to_string(),
        dispatch_ack: false,
        memory_property: String::new(),
        adopts: false,
        adoption_window_s: 0,
        silence_timeout_s: 0,
        disk_property: String::new(),
    }))
    .await?;

    // One action, held in the manager for the rest of the test.
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: "foo".to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: DigestInfo::new([3u8; 32], 10),
        }),
    };
    send(Update::StartAction(StartExecute {
        execute_request: Some((&action_info).into()),
        operation_id: "running".to_string(),
        worker_id: "foobar".to_string(),
        ..Default::default()
    }))
    .await?;
    let running_action = Arc::new(MockRunningAction::new());
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(running_action.clone()))
        .await;

    test_context
        .shutdown_tx
        .send(ShutdownGuard::default())
        .map_err(|_| make_input_err!("The worker is not listening for shutdown"))?;
    let going_away = &test_context.client.going_away_count;
    let mut turns = 0;
    while going_away.load(Ordering::Relaxed) == 0 {
        turns += 1;
        if turns > 10_000 {
            return Err(make_err!(
                Code::DeadlineExceeded,
                "Nothing was said to the scheduler while the action runs"
            ));
        }
        tokio::task::yield_now().await;
    }
    assert!(
        test_context.client.going_away_drain.load(Ordering::Relaxed),
        "the worker announces a drain, not a departure"
    );
    assert_eq!(going_away.load(Ordering::Relaxed), 1);
    Ok(())
}

/// The worker leases the inputs of its running actions against eviction
/// from its own store without being asked to.
#[nativelink_test]
async fn inputs_are_leased_by_default() -> Result<(), Error> {
    let worker = real_worker(LocalWorkerConfig {
        work_directory: make_temp_path("work"),
        ..Default::default()
    })
    .await?;
    assert!(worker.running_actions_manager().leases_active_inputs());
    Ok(())
}

/// An action that asks for a persistent worker runs one-shot unless the
/// operator turned the pool on; sizing the pool does not turn it on.
#[nativelink_test]
async fn persistent_workers_are_off_by_default() -> Result<(), Error> {
    let enabled = async |written: &str| {
        Ok::<_, Error>(
            manager_of(written)
                .await?
                .execution_configuration()
                .persistent_workers
                .enabled,
        )
    };
    assert!(!enabled("").await?);
    assert!(!enabled("persistent_workers: {}").await?);
    assert!(!enabled("persistent_workers: { max_workers_per_key: 8 }").await?);
    assert!(enabled("persistent_workers: { enabled: true }").await?);
    Ok(())
}
