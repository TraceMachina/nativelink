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

// The worker's action future is a long chain of combinators; proving it
// Send for the spawn walks the whole chain, and the default limit of 128 is
// a few steps short of it on the sanitizer toolchain.
#![recursion_limit = "256"]

use core::net::SocketAddr;
use core::time::Duration;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Weak;

use async_lock::Mutex as AsyncMutex;
use axum::Router;
use axum::http::Uri;
use futures::FutureExt;
use futures::future::{BoxFuture, OptionFuture, TryFutureExt};
use hyper::StatusCode;
use hyper_util::rt::TokioTimer;
use hyper_util::rt::tokio::TokioIo;
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use nativelink_config::cas_server::{
    CasConfig, CasStoreConfig, ConfigProblem, HttpCompressionAlgorithm, ListenerConfig,
    SchedulerConfig, ServerConfig, Severity, StoreConfig, WithInstanceName, WorkerConfig,
};
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_scheduler::default_scheduler_factory::scheduler_factory;
#[cfg(test)]
use nativelink_scheduler::known_platform_property_provider::KnownPlatformPropertyProvider;
use nativelink_service::ac_server::AcServer;
use nativelink_service::bep_server::BepServer;
use nativelink_service::bytestream_server::ByteStreamServer;
use nativelink_service::capabilities_server::CapabilitiesServer;
use nativelink_service::cas_server::CasServer;
use nativelink_service::execution_server::ExecutionServer;
use nativelink_service::fetch_server::FetchServer;
use nativelink_service::health_server::{HealthServer, health_paths};
use nativelink_service::push_server::PushServer;
use nativelink_service::wire_compression::RemoteCacheCompressionInstances;
use nativelink_service::worker_api_server::WorkerApiServer;
use nativelink_store::default_store_factory::store_factory;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::health_utils::HealthRegistryBuilder;
use nativelink_util::origin_event_publisher::OriginEventPublisher;
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::task::TaskExecutor;
use nativelink_util::{background_spawn, fs, spawn};
use nativelink_worker::local_worker::{WorkerRegistration, new_local_worker};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateRevocationListDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::select;
use tokio::sync::oneshot::Sender;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::CertificateDer;
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{RootCertStore, ServerConfig as TlsServerConfig};
use tonic::codec::CompressionEncoding;
use tonic::service::Routes;
use tracing::{debug, error, error_span, info, trace_span, warn};

// Note: This must be kept in sync with the documentation in
// `OriginEventsConfig::max_event_queue_size`.
const DEFAULT_MAX_QUEUE_EVENTS: usize = 0x0001_0000;

/// If this value changes update the documentation in the config definition.
const DEFAULT_MAX_DECODING_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

/// Note: This must be kept in sync with the documentation in `AdminConfig::path`.
const DEFAULT_ADMIN_API_PATH: &str = "/admin";

/// Serves one connection until it ends, or until `go_away` resolves: then
/// the client is sent GOAWAY, so that it opens its next streams on another
/// connection, and the streams already open are served to their end.
/// Returns what serving it returned, and whether it was told to go away.
async fn serve_until_told_to_go_away<C: Future>(
    connection: C,
    graceful_shutdown: impl FnOnce(Pin<&mut C>),
    go_away: impl Future<Output = ()>,
) -> (C::Output, bool) {
    tokio::pin!(connection);
    select! {
        served = connection.as_mut() => (served, false),
        () = go_away => {
            graceful_shutdown(connection.as_mut());
            (connection.await, true)
        }
    }
}

/// Bind a [`TcpListener`] with `IP_FREEBIND` set.
fn bind_freebind(socket_addr: SocketAddr) -> Result<TcpListener, std::io::Error> {
    let socket = match socket_addr {
        SocketAddr::V4(_) => TcpSocket::new_v4(),
        SocketAddr::V6(_) => TcpSocket::new_v6(),
    }?;
    fs::set_freebind(&socket)?;
    socket.bind(socket_addr)?;
    socket.listen(1024)
}

/// Configure accepted sockets before either the TLS handshake or HTTP serving.
async fn accept_tcp_connection(
    listener: &TcpListener,
    tcp_nodelay: bool,
) -> Result<(TcpStream, SocketAddr), Error> {
    let (stream, remote_addr) = listener
        .accept()
        .await
        .err_tip(|| "Failed to accept TCP connection")?;
    stream
        .set_nodelay(tcp_nodelay)
        .err_tip(|| format!("Failed to set TCP_NODELAY to {tcp_nodelay} for {remote_addr}"))?;
    Ok((stream, remote_addr))
}

/// A JSON body with its content type, for the admin API's listings.
const fn json_response(
    body: String,
) -> ([(axum::http::header::HeaderName, &'static str); 1], String) {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

fn admin_error_response(err: Error) -> (StatusCode, String) {
    let status = match err.code {
        Code::InvalidArgument => StatusCode::BAD_REQUEST,
        Code::NotFound => StatusCode::NOT_FOUND,
        Code::PermissionDenied => StatusCode::FORBIDDEN,
        Code::Unimplemented => StatusCode::NOT_IMPLEMENTED,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, format!("Error: {err:?}"))
}

macro_rules! service_setup {
    ($service: expr, $http_config: ident) => {{
        let mut service = $service;
        let max_decoding_message_size = if $http_config.max_decoding_message_size == 0 {
            DEFAULT_MAX_DECODING_MESSAGE_SIZE
        } else {
            $http_config.max_decoding_message_size
        };
        service = service.max_decoding_message_size(max_decoding_message_size);
        let send_algo = &$http_config.compression.send_compression_algorithm;
        if let Some(encoding) = into_encoding(send_algo.unwrap_or(HttpCompressionAlgorithm::None)) {
            service = service.send_compressed(encoding);
        }
        for encoding in $http_config
            .compression
            .accepted_compression_algorithms
            .iter()
            // Filter None values.
            .filter_map(|from: &HttpCompressionAlgorithm| into_encoding(*from))
        {
            service = service.accept_compressed(encoding);
        }
        service
    }};
}

trait RoutesExt {
    fn add_optional_service<S>(self, svc: Option<S>) -> Self
    where
        S: tower::Service<
                axum::http::Request<tonic::body::Body>,
                Error = core::convert::Infallible,
            > + tonic::server::NamedService
            + Clone
            + Send
            + Sync
            + 'static,
        S::Response: axum::response::IntoResponse,
        S::Future: Send + 'static;
}

impl RoutesExt for Routes {
    fn add_optional_service<S>(mut self, svc: Option<S>) -> Self
    where
        S: tower::Service<
                axum::http::Request<tonic::body::Body>,
                Error = core::convert::Infallible,
            > + tonic::server::NamedService
            + Clone
            + Send
            + Sync
            + 'static,
        S::Response: axum::response::IntoResponse,
        S::Future: Send + 'static,
    {
        if let Some(svc) = svc {
            self = self.add_service(svc);
        }
        self
    }
}

const fn into_encoding(from: HttpCompressionAlgorithm) -> Option<CompressionEncoding> {
    match from {
        HttpCompressionAlgorithm::Gzip => Some(CompressionEncoding::Gzip),
        HttpCompressionAlgorithm::None => None,
    }
}

pub struct Server {
    #[allow(clippy::type_complexity)]
    pub root_futures: Vec<Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>>,
    pub single_use_enabled: bool,
    pub single_use_complete_rx: oneshot::Receiver<()>,
    /// The address each listener bound, in configuration order. A configured
    /// port of `0` is the port the OS assigned, and that socket stays open.
    pub bound_addresses: Vec<SocketAddr>,
    #[cfg(test)]
    action_schedulers: Vec<Weak<dyn KnownPlatformPropertyProvider>>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        f.debug_struct("Server")
            .field("single_use_enabled", &self.single_use_enabled)
            .field("single_use_complete_rx", &self.single_use_complete_rx)
            .finish_non_exhaustive()
    }
}

pub async fn build_server(
    cfg: CasConfig,
    shutdown_tx: broadcast::Sender<ShutdownGuard>,
    scheduler_shutdown_tx: Sender<()>,
) -> Result<Server, Error> {
    // Same check as `nativelink --check`, run before any store is constructed
    // so a dangling reference is reported as one error listing every problem
    // with its config path, instead of surfacing one at a time from whichever
    // factory happens to resolve it first.
    cfg.validate_references()?;
    for problem in config_warnings(&cfg) {
        warn!(%problem, "Configuration starts, but is probably wrong");
    }
    construct_server(cfg, shutdown_tx, scheduler_shutdown_tx).await
}

/// The warning-severity problems in `cfg`: things startup accepts but that
/// are probably a mistake.
fn config_warnings(cfg: &CasConfig) -> impl Iterator<Item = ConfigProblem> {
    cfg.problems()
        .into_iter()
        .filter(|problem| problem.severity == Severity::Warning)
}

/// Formats `count` with `noun`, adding an `s` unless `count` is one.
fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Runs `nativelink --check` on `config_file` and returns the process exit
/// code: 0 when the config parses and every reference resolves, 1 otherwise.
///
/// A parse failure and a reference failure are reported the same way: a
/// `FAIL:` line and one line per problem on `stderr`. A config that starts
/// but is probably wrong gets `WARN:` lines on `stderr` and still exits 0.
/// The success summary goes to `stdout`, so CI can keep it apart from the
/// diagnostics.
///
/// The parser logs its own warnings through `tracing`, so the caller should
/// install a subscriber first.
///
/// # Errors
///
/// Returns an error only if writing to `stdout` or `stderr` fails.
pub fn check_config(
    config_file: &str,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
) -> std::io::Result<i32> {
    let result = CasConfig::try_from_json5_file(config_file)
        .and_then(|cfg| cfg.validate_references().map(|()| cfg));
    match result {
        Ok(cfg) => {
            for problem in config_warnings(&cfg) {
                writeln!(stderr, "WARN: {problem}")?;
            }
            writeln!(
                stdout,
                "OK: {config_file} — {}, {}, {}, all references resolve",
                plural(cfg.stores.len(), "store"),
                plural(cfg.schedulers.as_ref().map_or(0, Vec::len), "scheduler"),
                plural(cfg.servers.len(), "server"),
            )?;
            Ok(0)
        }
        Err(err) => {
            writeln!(stderr, "FAIL: {config_file}")?;
            for message in &err.messages {
                writeln!(stderr, "{message}")?;
            }
            Ok(1)
        }
    }
}

/// Builds the server without [`CasConfig::validate_references`]. Kept
/// separate so the tests can show that construction rejects every config
/// `validate_references` rejects.
async fn construct_server(
    cfg: CasConfig,
    shutdown_tx: broadcast::Sender<ShutdownGuard>,
    scheduler_shutdown_tx: Sender<()>,
) -> Result<Server, Error> {
    if cfg.shares_workers_with_writable_action_cache() {
        warn!(
            "Workers are shared across jobs and the action cache accepts client writes. \
             If this instance runs untrusted pull requests, see \
             https://docs.nativelink.com/operate/security-hardening"
        );
    }

    // Mirror each instance's Action Cache `read_only` flag so the capabilities
    // service can report `update_enabled` per instance. Computed up front,
    // before `cfg` is consumed below.
    let ac_read_only_for_instance = cfg.action_cache_read_only_by_instance();

    let health_registry_builder =
        Arc::new(AsyncMutex::new(HealthRegistryBuilder::new("nativelink")));
    let mut worker_registrations: Vec<Arc<WorkerRegistration>> = Vec::new();

    let store_manager = Arc::new(StoreManager::new());
    {
        let mut health_registry_lock = health_registry_builder.lock().await;

        for StoreConfig { name, spec } in cfg.stores {
            let health_component_name = format!("stores/{name}");
            let mut health_register_store =
                health_registry_lock.sub_builder(&health_component_name);
            let store = store_factory(&spec, &store_manager, Some(&mut health_register_store))
                .await
                .err_tip(|| format!("Failed to create store '{name}'"))?;
            store_manager
                .add_store(&name, store)
                .err_tip(|| format!("Failed to add store '{name}'"))?;
        }
        store_manager.run_post_init().await?;

        // Workers start after the listeners are up, but the health registry
        // is built with the listeners, so their registration flags are
        // made and registered here and handed to the workers later.
        let mut workers_health = health_registry_lock.sub_builder("workers");
        for (i, worker_cfg) in cfg.workers.iter().flatten().enumerate() {
            let WorkerConfig::Local(local_worker_cfg) = worker_cfg;
            let name = if local_worker_cfg.name.is_empty() {
                format!("worker_{i}")
            } else {
                local_worker_cfg.name.clone()
            };
            let registration = WorkerRegistration::new(&name);
            workers_health
                .sub_builder(&name)
                .register_indicator(registration.clone());
            worker_registrations.push(registration);
        }
    }

    let mut root_futures: Vec<BoxFuture<Result<(), Error>>> = Vec::new();
    let mut bound_addresses: Vec<SocketAddr> = Vec::new();
    let (single_use_complete_tx, single_use_complete_rx) = oneshot::channel();
    let mut single_use_complete_tx = Some(single_use_complete_tx);
    let single_use_enabled = cfg.workers.as_ref().is_some_and(|workers| {
        workers.iter().any(|worker| match worker {
            WorkerConfig::Local(worker) => worker.single_use,
        })
    });

    let maybe_origin_event_tx = cfg
        .experimental_origin_events
        .as_ref()
        .map(|origin_events_cfg| {
            let mut max_queued_events = origin_events_cfg.max_event_queue_size;
            if max_queued_events == 0 {
                max_queued_events = DEFAULT_MAX_QUEUE_EVENTS;
            }
            let (tx, rx) = mpsc::channel(max_queued_events);
            let store_name = origin_events_cfg.publisher.store.as_str();
            let store = store_manager.get_store(store_name).err_tip(|| {
                format!("Could not get store {store_name} for origin event publisher")
            })?;

            root_futures.push(Box::pin(
                OriginEventPublisher::new(store, rx, shutdown_tx.clone())
                    .run()
                    .map(Ok),
            ));

            Ok::<_, Error>(tx)
        })
        .transpose()?;

    let mut action_schedulers = HashMap::new();
    let mut worker_schedulers = HashMap::new();
    let mut resource_sketches = HashMap::new();
    for SchedulerConfig { name, spec } in cfg.schedulers.iter().flatten() {
        let (maybe_action_scheduler, maybe_worker_scheduler, maybe_resource_sketch) =
            scheduler_factory(spec, &store_manager, maybe_origin_event_tx.as_ref())
                .await
                .err_tip(|| format!("Failed to create scheduler '{name}'"))?;
        if let Some(action_scheduler) = maybe_action_scheduler {
            action_schedulers.insert(name.clone(), action_scheduler.clone());
        }
        if let Some(worker_scheduler) = maybe_worker_scheduler {
            worker_schedulers.insert(name.clone(), worker_scheduler.clone());
        }
        if let Some(resource_sketch) = maybe_resource_sketch {
            resource_sketches.insert(name.clone(), resource_sketch);
        }
    }

    let server_cfgs: Vec<ServerConfig> = cfg.servers.into_iter().collect();

    // The capabilities service advertises chunking support for CAS instances
    // that may be served from a different server block (e.g. behind an L7
    // router), so collect the CAS configs across all blocks.
    let all_cas_configs: Vec<WithInstanceName<CasStoreConfig>> = server_cfgs
        .iter()
        .filter_map(|server_cfg| server_cfg.services.as_ref())
        .filter_map(|services| services.cas.as_deref())
        .flatten()
        .cloned()
        .collect();

    // Collect Remote Asset fetch configs across all server blocks so an admin
    // API mounted on a dedicated internal listener can still sweep expired
    // Remote Asset records for instances served on another listener.
    let all_fetch_stores: HashMap<String, (String, Option<String>)> = server_cfgs
        .iter()
        .filter_map(|server_cfg| server_cfg.services.as_ref())
        .filter_map(|services| services.fetch.as_deref())
        .flatten()
        .map(|entry| {
            (
                entry.instance_name.clone(),
                (
                    entry.config.fetch_store.clone(),
                    entry
                        .config
                        .downloader
                        .as_ref()
                        .map(|downloader| downloader.cas_store.clone()),
                ),
            )
        })
        .collect();

    for server_cfg in server_cfgs {
        let services = server_cfg
            .services
            .err_tip(|| "'services' must be configured")?;

        // Currently we only support http as our socket type.
        let ListenerConfig::Http(http_config) = server_cfg.listener;
        // Closed and drained at shutdown, unless it serves workers: they report
        // their last results here while they drain. Subscribed now so a
        // shutdown before the first poll counts.
        let shutdown_rx = services
            .worker_api
            .is_none()
            .then(|| shutdown_tx.subscribe());

        let execution_server = services
            .execution
            .as_ref()
            .map(|cfg| ExecutionServer::new(cfg, &action_schedulers, &store_manager))
            .transpose()
            .err_tip(|| "Could not create Execution service")?;

        let capabilities_configs = services.capabilities.as_deref().unwrap_or_default();
        let remote_cache_compression_instances =
            RemoteCacheCompressionInstances::from_capabilities_configs(capabilities_configs);

        let tonic_services = Routes::builder()
            .routes()
            .add_optional_service(
                services
                    .ac
                    .map_or(Ok(None), |cfg| {
                        AcServer::new(&cfg, &store_manager)
                            .map(|v| Some(service_setup!(v.into_service(), http_config)))
                    })
                    .err_tip(|| "Could not create AC service")?,
            )
            .add_optional_service(
                services
                    .cas
                    .as_deref()
                    .map_or(Ok(None), |cfg| {
                        CasServer::new(cfg, &store_manager, &remote_cache_compression_instances)
                            .map(|v| Some(service_setup!(v.into_service(), http_config)))
                    })
                    .err_tip(|| "Could not create CAS service")?,
            )
            .add_optional_service(
                execution_server
                    .clone()
                    .map(|v| service_setup!(v.into_service(), http_config)),
            )
            .add_optional_service(
                execution_server.map(|v| service_setup!(v.into_operations_service(), http_config)),
            )
            .add_optional_service(
                services
                    .fetch
                    .as_deref()
                    .map_or(Ok(None), |cfg| {
                        FetchServer::new(cfg, &store_manager)
                            .map(|v| Some(service_setup!(v.into_service(), http_config)))
                    })
                    .err_tip(|| "Could not create Fetch service")?,
            )
            .add_optional_service(
                services
                    .push
                    .map_or(Ok(None), |cfg| {
                        PushServer::new(&cfg, &store_manager)
                            .map(|v| Some(service_setup!(v.into_service(), http_config)))
                    })
                    .err_tip(|| "Could not create Push service")?,
            )
            .add_optional_service(
                services
                    .bytestream
                    .map_or(Ok(None), |cfg| {
                        ByteStreamServer::new(
                            &cfg,
                            &store_manager,
                            &remote_cache_compression_instances,
                        )
                        .map(|v| Some(service_setup!(v.into_service(), http_config)))
                    })
                    .err_tip(|| "Could not create ByteStream service")?,
            )
            .add_optional_service(
                OptionFuture::from(services.capabilities.as_ref().map(|cfg| {
                    CapabilitiesServer::new(
                        cfg,
                        &action_schedulers,
                        &remote_cache_compression_instances,
                        &all_cas_configs,
                        &ac_read_only_for_instance,
                    )
                }))
                .await
                .map_or(Ok::<Option<CapabilitiesServer>, Error>(None), |server| {
                    Ok(Some(server?))
                })
                .err_tip(|| "Could not create Capabilities service")?
                .map(|v| service_setup!(v.into_service(), http_config)),
            )
            .add_optional_service(
                services
                    .worker_api
                    .map_or(Ok(None), |cfg| {
                        WorkerApiServer::new(&cfg, &worker_schedulers)
                            .map(|v| Some(service_setup!(v.into_service(), http_config)))
                    })
                    .err_tip(|| "Could not create WorkerApi service")?,
            )
            .add_optional_service(
                services
                    .experimental_bep
                    .map_or(Ok(None), |cfg| {
                        BepServer::new(&cfg, &store_manager)
                            .map(|v| Some(service_setup!(v.into_service(), http_config)))
                    })
                    .err_tip(|| "Could not create BEP service")?,
            );

        let health_registry = health_registry_builder.lock().await.build();

        let mut svc =
            tonic_services
                .into_axum_router()
                .layer(nativelink_util::telemetry::OtlpLayer::new(
                    server_cfg.experimental_identity_header.required,
                ));

        if let Some(health_cfg) = services.health {
            let (path, readiness_path) = health_paths(&health_cfg)?;
            svc = svc.route_service(
                &path,
                HealthServer::new(health_registry.clone(), &health_cfg),
            );
            svc = svc.route_service(
                &readiness_path,
                HealthServer::readiness(health_registry, &health_cfg),
            );
        }

        if let Some(admin_config) = services.admin {
            let path = if admin_config.path.is_empty() {
                DEFAULT_ADMIN_API_PATH
            } else {
                &admin_config.path
            };
            let worker_schedulers = Arc::new(worker_schedulers.clone());
            let listing_worker_schedulers = worker_schedulers.clone();
            let listing_action_schedulers = Arc::new(action_schedulers.clone());
            let listing_resource_sketches = Arc::new(resource_sketches.clone());
            let remove_store_manager = store_manager.clone();
            let dedup_store_manager = store_manager.clone();
            let sweep_store_manager = store_manager.clone();

            let mut server_fetch_stores = all_fetch_stores.clone();
            if let Some(fetch_cfgs) = services.fetch.as_deref() {
                for entry in fetch_cfgs {
                    server_fetch_stores.insert(
                        entry.instance_name.clone(),
                        (
                            entry.config.fetch_store.clone(),
                            entry
                                .config
                                .downloader
                                .as_ref()
                                .map(|downloader| downloader.cas_store.clone()),
                        ),
                    );
                }
            }
            let admin_fetch_stores = Arc::new(server_fetch_stores);

            let mut server_cas_stores: HashMap<String, String> = all_cas_configs
                .iter()
                .map(|entry| (entry.instance_name.clone(), entry.config.cas_store.clone()))
                .collect();
            if let Some(cas_cfgs) = services.cas.as_deref() {
                for entry in cas_cfgs {
                    server_cas_stores
                        .insert(entry.instance_name.clone(), entry.config.cas_store.clone());
                }
            }
            let admin_cas_stores = Arc::new(server_cas_stores);
            // Read-only views for the provisioner and operators: what the
            // scheduler has connected and what it has queued, with the
            // reservations the queued actions carry.
            let admin_router = Router::new()
                .route(
                    "/scheduler/{instance_name}/workers",
                    axum::routing::get(move |params: axum::extract::Path<String>| async move {
                        let instance_name = params.0;
                        let Some(scheduler) = listing_worker_schedulers.get(&instance_name) else {
                            return Err((
                                StatusCode::NOT_FOUND,
                                format!("No scheduler named '{instance_name}'"),
                            ));
                        };
                        let workers = scheduler.worker_snapshot().await;
                        nativelink_scheduler::admin::workers_json(&workers)
                            .map(json_response)
                            .map_err(|e| {
                                (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:?}"))
                            })
                    }),
                )
                .route(
                    "/scheduler/{instance_name}/demand",
                    axum::routing::get(move |params: axum::extract::Path<String>| async move {
                        let instance_name = params.0;
                        let Some(scheduler) = listing_action_schedulers.get(&instance_name) else {
                            return Err((
                                StatusCode::NOT_FOUND,
                                format!("No scheduler named '{instance_name}'"),
                            ));
                        };
                        nativelink_scheduler::admin::queued_demand_json(scheduler.as_ref())
                            .await
                            .map(json_response)
                            .map_err(|e| {
                                (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:?}"))
                            })
                    }),
                )
                // What the scheduler reserves for each kind of action it has
                // measured, in the hints-file shape, so the UI shows what the
                // scheduler uses and a new fleet can be seeded from an old one.
                // `family=target|mnemonic|command` and `limit=N` narrow it.
                .route(
                    "/scheduler/{instance_name}/hints",
                    axum::routing::get(
                        move |params: axum::extract::Path<String>,
                              axum::extract::RawQuery(query): axum::extract::RawQuery| async move {
                            let instance_name = params.0;
                            // Two plain parameters; no need for the query feature.
                            let param = |name: &str| -> Option<String> {
                                query.as_deref()?.split('&').find_map(|pair| {
                                    let (key, value) = pair.split_once('=')?;
                                    (key == name).then(|| value.to_string())
                                })
                            };
                            let Some(sketch) = listing_resource_sketches.get(&instance_name)
                            else {
                                return Err((
                                    StatusCode::NOT_FOUND,
                                    format!("No historical_resource scheduler named '{instance_name}'"),
                                ));
                            };
                            nativelink_scheduler::admin::hints_json(
                                sketch,
                                param("family").as_deref(),
                                param("limit").and_then(|limit| limit.parse().ok()),
                            )
                            .map(json_response)
                            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Error: {e:?}")))
                        },
                    ),
                )
                .route(
                    "/store/{store_name}/remove",
                    axum::routing::post(
                        move |params: axum::extract::Path<String>, body: String| {
                            let store_manager = remove_store_manager.clone();
                            async move {
                                let store_name = params.0;
                                let Some(store) = store_manager.get_store(&store_name) else {
                                    return Err((
                                        StatusCode::NOT_FOUND,
                                        format!("No store named '{store_name}'"),
                                    ));
                                };
                                nativelink_service::admin::remove_store_digests_json(
                                    &store_name,
                                    &store,
                                    &body,
                                )
                                .await
                                .map(json_response)
                                .map_err(admin_error_response)
                            }
                        },
                    ),
                )
                .route(
                    "/store/{store_name}/gc_dedup",
                    axum::routing::post(
                        move |params: axum::extract::Path<String>, body: String| {
                            let store_manager = dedup_store_manager.clone();
                            async move {
                                let store_name = params.0;
                                let Some(store) = store_manager.get_store(&store_name) else {
                                    return Err((
                                        StatusCode::NOT_FOUND,
                                        format!("No store named '{store_name}'"),
                                    ));
                                };
                                nativelink_service::admin::gc_store_dedup_json(
                                    &store_name,
                                    &store,
                                    &body,
                                )
                                .await
                                .map(json_response)
                                .map_err(admin_error_response)
                            }
                        },
                    ),
                )
                .route(
                    "/fetch/{instance_name}/sweep_expired",
                    axum::routing::post(
                        move |params: axum::extract::Path<String>, body: String| {
                            let store_manager = sweep_store_manager.clone();
                            let fetch_stores = admin_fetch_stores.clone();
                            let cas_stores = admin_cas_stores.clone();
                            async move {
                                let instance_name = params.0;
                                let Some((fetch_store_name, downloader_cas_name)) =
                                    fetch_stores.get(&instance_name)
                                else {
                                    return Err((
                                        StatusCode::NOT_FOUND,
                                        format!(
                                            "No fetch instance named '{instance_name}'"
                                        ),
                                    ));
                                };
                                let Some(asset_store) = store_manager.get_store(fetch_store_name)
                                else {
                                    return Err((
                                        StatusCode::NOT_FOUND,
                                        format!(
                                            "Configured fetch_store '{fetch_store_name}' not found"
                                        ),
                                    ));
                                };
                                let default_cas_store = cas_stores
                                    .get(&instance_name)
                                    .or(downloader_cas_name.as_ref())
                                    .and_then(|name| store_manager.get_store(name));
                                nativelink_service::admin::sweep_expired_remote_assets_json(
                                    &store_manager,
                                    &asset_store,
                                    default_cas_store.as_ref(),
                                    &body,
                                )
                                .await
                                .map(json_response)
                                .map_err(admin_error_response)
                            }
                        },
                    ),
                );
            svc = svc.nest_service(
                path,
                admin_router.route(
                    "/scheduler/{instance_name}/set_drain_worker/{worker_id}/{is_draining}",
                    axum::routing::post(
                        move |params: axum::extract::Path<(String, String, String)>| async move {
                            let (instance_name, worker_id, is_draining) = params.0;
                            (async move {
                                let is_draining = match is_draining.as_str() {
                                    "0" => false,
                                    "1" => true,
                                    _ => {
                                        return Err(make_err!(
                                            Code::Internal,
                                            "{} is neither 0 nor 1",
                                            is_draining
                                        ));
                                    }
                                };
                                worker_schedulers
                                    .get(&instance_name)
                                    .err_tip(|| {
                                        format!(
                                            "Can not get an instance with the name of '{instance_name}'",
                                        )
                                    })?
                                    .clone()
                                    .set_drain_worker(&worker_id.clone().into(), is_draining)
                                    .await?;
                                Ok::<_, Error>(format!("Draining worker {worker_id}"))
                            })
                            .await
                            .map_err(|e| {
                                Err::<String, _>((
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    format!("Error: {e:?}"),
                                ))
                            })
                        },
                    ),
                ),
            );
        }

        // This is the default service that executes if no other endpoint matches.
        svc = svc.fallback(|uri: Uri| async move {
            warn!("No route for {uri}");
            (StatusCode::NOT_FOUND, format!("No route for {uri}"))
        });

        // Configure our TLS acceptor if we have TLS configured.
        let maybe_tls_acceptor = http_config.tls.map_or(Ok(None), |tls_config| {
            fn read_cert(cert_file: &str) -> Result<Vec<CertificateDer<'static>>, Error> {
                let mut cert_reader = std::io::BufReader::new(
                    std::fs::File::open(cert_file)
                        .err_tip(|| format!("Could not open cert file {cert_file}"))?,
                );
                let certs = CertificateDer::pem_reader_iter(&mut cert_reader)
                    .collect::<Result<Vec<CertificateDer<'_>>, _>>()
                    .err_tip(|| format!("Could not extract certs from file {cert_file}"))?;
                Ok(certs)
            }
            let certs = read_cert(&tls_config.cert_file)?;
            let mut key_reader = std::io::BufReader::new(
                std::fs::File::open(&tls_config.key_file)
                    .err_tip(|| format!("Could not open key file {}", tls_config.key_file))?,
            );
            let key = match PrivateKeyDer::from_pem_reader(&mut key_reader)
                .err_tip(|| format!("Could not extract key(s) from file {}", tls_config.key_file))?
            {
                PrivateKeyDer::Pkcs8(key) => key.into(),
                PrivateKeyDer::Sec1(key) => key.into(),
                PrivateKeyDer::Pkcs1(key) => key.into(),
                _ => {
                    return Err(make_err!(
                        Code::Internal,
                        "No keys found in file {}",
                        tls_config.key_file
                    ));
                }
            };
            if PrivateKeyDer::from_pem_reader(&mut key_reader).is_ok() {
                return Err(make_err!(
                    Code::InvalidArgument,
                    "Expected 1 key in file {}",
                    tls_config.key_file
                ));
            }
            let verifier = if let Some(client_ca_file) = &tls_config.client_ca_file {
                let mut client_auth_roots = RootCertStore::empty();
                for cert in read_cert(client_ca_file)? {
                    client_auth_roots.add(cert).map_err(|e| {
                        Error::from_std_err(Code::Internal, &e).append("Could not read client CA")
                    })?;
                }
                let crls = if let Some(client_crl_file) = &tls_config.client_crl_file {
                    let mut crl_reader = std::io::BufReader::new(
                        std::fs::File::open(client_crl_file)
                            .err_tip(|| format!("Could not open CRL file {client_crl_file}"))?,
                    );
                    CertificateRevocationListDer::pem_reader_iter(&mut crl_reader)
                        .collect::<Result<_, _>>()
                        .err_tip(|| format!("Could not extract CRLs from file {client_crl_file}"))?
                } else {
                    Vec::new()
                };
                WebPkiClientVerifier::builder(Arc::new(client_auth_roots))
                    .with_crls(crls)
                    .build()
                    .map_err(|e| {
                        Error::from_std_err(Code::Internal, &e)
                            .append("Could not create WebPkiClientVerifier")
                    })?
            } else {
                WebPkiClientVerifier::no_client_auth()
            };
            let mut config = TlsServerConfig::builder()
                .with_client_cert_verifier(verifier)
                .with_single_cert(certs, key)
                .map_err(|e| {
                    Error::from_std_err(Code::Internal, &e)
                        .append("Could not create TlsServerConfig")
                })?;

            config.alpn_protocols.push("h2".into());
            Ok(Some(TlsAcceptor::from(Arc::new(config))))
        })?;

        let socket_addr = http_config
            .socket_address
            .parse::<SocketAddr>()
            .map_err(|e| {
                Error::from_std_err(Code::InvalidArgument, &e)
                    .append(format!("Invalid address '{}'", http_config.socket_address))
            })?;
        let tcp_listener = if http_config.freebind {
            bind_freebind(socket_addr)
        } else {
            TcpListener::bind(&socket_addr).await
        }
        .map_err(|e| match e.kind() {
            ErrorKind::AddrInUse => make_err!(
                Code::AlreadyExists,
                "Address '{socket_addr}' is already in use by another process.",
            ),
            ErrorKind::PermissionDenied => make_err!(
                Code::PermissionDenied,
                "Permission denied. You may need root privileges to bind to address '{socket_addr}'.",
            ),
            ErrorKind::InvalidInput => {
                make_input_err!("The provided address '{socket_addr}' is invalid.")
            }
            _ => Error::from_std_err(Code::Internal, &e)
                .append(format!("Failed to bind to socket address '{socket_addr}'")),
        })?;
        // `socket_addr` is still port 0 when that is what the config asked
        // for. The assigned port is the one the listener holds.
        let bound_addr = tcp_listener.local_addr().err_tip(|| {
            format!(
                "Getting the address bound for '{}'",
                http_config.socket_address
            )
        })?;
        bound_addresses.push(bound_addr);
        let mut http = auto::Builder::new(TaskExecutor::default());
        http.http2().timer(TokioTimer::new());

        let tcp_nodelay = http_config.tcp_nodelay;
        let drain_timeout = Duration::from_secs(http_config.shutdown_drain_timeout_s);
        let http_config = &http_config.advanced_http;
        if let Some(value) = http_config.http2_keep_alive_interval {
            http.http2()
                .keep_alive_interval(Duration::from_secs(u64::from(value)));
        }

        if let Some(value) = http_config.experimental_http2_max_pending_accept_reset_streams {
            http.http2()
                .max_pending_accept_reset_streams(usize::try_from(value).err_tip(
                    || "Could not convert experimental_http2_max_pending_accept_reset_streams",
                )?);
        }
        if let Some(value) = http_config.experimental_http2_initial_stream_window_size {
            http.http2().initial_stream_window_size(value);
        }
        if let Some(value) = http_config.experimental_http2_initial_connection_window_size {
            http.http2().initial_connection_window_size(value);
        }
        if let Some(value) = http_config.experimental_http2_adaptive_window {
            http.http2().adaptive_window(value);
        }
        if let Some(value) = http_config.experimental_http2_max_frame_size {
            http.http2().max_frame_size(value);
        }
        if let Some(value) = http_config.experimental_http2_max_concurrent_streams {
            http.http2().max_concurrent_streams(value);
        }
        if let Some(value) = http_config.experimental_http2_keep_alive_timeout_s {
            http.http2()
                .keep_alive_timeout(Duration::from_secs(u64::from(value)));
        }
        if let Some(value) = http_config.experimental_http2_max_send_buf_size {
            http.http2().max_send_buf_size(
                usize::try_from(value).err_tip(|| "Could not convert http2_max_send_buf_size")?,
            );
        }
        if http_config.experimental_http2_enable_connect_protocol == Some(true) {
            http.http2().enable_connect_protocol();
        }
        if let Some(value) = http_config.experimental_http2_max_header_list_size {
            http.http2().max_header_list_size(value);
        }
        info!("Ready, listening on {bound_addr}",);
        // Changed to tell every connection to go away; closed once all of
        // them have ended.
        let (go_away_tx, go_away_rx) = watch::channel(());
        root_futures.push(Box::pin(async move {
            let shutdown = async move {
                let Some(mut shutdown_rx) = shutdown_rx else {
                    return core::future::pending().await;
                };
                match shutdown_rx.recv().await {
                    Ok(shutdown_guard) => Some(shutdown_guard),
                    Err(broadcast::error::RecvError::Lagged(_)) => None,
                    Err(broadcast::error::RecvError::Closed) => core::future::pending().await,
                }
            };
            tokio::pin!(shutdown);
            let shutdown_guard = loop {
                select! {
                    shutdown_guard = &mut shutdown => break shutdown_guard,
                    accept_result = accept_tcp_connection(&tcp_listener, tcp_nodelay) => {
                        match accept_result {
                            Ok((tcp_stream, remote_addr)) => {
                                info!(
                                    target: "nativelink::services",
                                    ?remote_addr,
                                    ?bound_addr,
                                    "Client connected"
                                );

                                let (http, svc, maybe_tls_acceptor) =
                                    (http.clone(), svc.clone(), maybe_tls_acceptor.clone());
                                // Held until the connection ends: the listener's drain waits on it.
                                let mut go_away_rx = go_away_rx.clone();

                                background_spawn!(
                                    name: "http_connection",
                                    fut: error_span!(
                                        "http_connection",
                                        remote_addr = %remote_addr,
                                        socket_addr = %bound_addr,
                                    ).in_scope(|| async move {
                                        let connected_at = std::time::Instant::now();
                                        let go_away = async { drop(go_away_rx.changed().await) };
                                        let (served, went_away) = if let Some(tls_acceptor) = maybe_tls_acceptor {
                                            match tls_acceptor.accept(tcp_stream).await {
                                                Ok(tls_stream) => serve_until_told_to_go_away(
                                                    http.serve_connection(TokioIo::new(tls_stream), TowerToHyperService::new(svc)),
                                                    auto::Connection::graceful_shutdown,
                                                    go_away,
                                                ).await,
                                                Err(err) => {
                                                    error!(?err, "Failed to accept tls stream");
                                                    return;
                                                }
                                            }
                                        } else {
                                            serve_until_told_to_go_away(
                                                http.serve_connection(TokioIo::new(tcp_stream), TowerToHyperService::new(svc)),
                                                auto::Connection::graceful_shutdown,
                                                go_away,
                                            ).await
                                        };

                                        if let Err(err) = served {
                                            // Told to go away before its first bytes, a
                                            // connection is cancelled; nothing was served on it.
                                            let interrupted = err
                                                .downcast_ref::<std::io::Error>()
                                                .is_some_and(|err| err.kind() == ErrorKind::Interrupted);
                                            if went_away && interrupted {
                                                debug!(
                                                    target: "nativelink::services",
                                                    ?err,
                                                    "Connection closed for shutdown before its first request"
                                                );
                                                return;
                                            }
                                            // The HTTP/2 layer closes a connection with
                                            // ENHANCE_YOUR_CALM when one of its internal
                                            // limits trips, taking every multiplexed
                                            // stream with it. The connection's age tells
                                            // a load-shaped limit (any age, during load)
                                            // from a lifetime cap (old connections), which
                                            // the GOAWAY's debug data alone cannot.
                                            let local_err: &(dyn core::error::Error + 'static) = err.as_ref();
                                            let enhance_your_calm = core::iter::successors(
                                                Some(local_err),
                                                |err| err.source(),
                                            )
                                            .filter_map(|err| err.downcast_ref::<h2::Error>())
                                            .any(|err| {
                                                err.is_go_away()
                                                    && err.reason() == Some(h2::Reason::ENHANCE_YOUR_CALM)
                                            });
                                            if enhance_your_calm {
                                                warn!(
                                                    target: "nativelink::services",
                                                    ?err,
                                                    %remote_addr,
                                                    connection_age_s = connected_at.elapsed().as_secs(),
                                                    "Connection closed with an ENHANCE_YOUR_CALM GOAWAY"
                                                );
                                            }
                                            error!(
                                                target: "nativelink::services",
                                                ?err,
                                                "Failed running service"
                                            );
                                        }
                                    }),
                                    target: "nativelink::services",
                                    ?remote_addr,
                                    ?bound_addr,
                                );
                            },
                            Err(err) => {
                                error!(?err, "Failed to initialize TCP connection");
                            }
                        }
                    },
                }
            };
            // Closed before the connections are told, so a client told to go
            // away cannot reconnect here.
            drop(tcp_listener);
            go_away_tx.send_replace(());
            drop(go_away_rx);
            info!(%bound_addr, "Stopped listening for shutdown, draining connections");
            if timeout(drain_timeout, go_away_tx.closed()).await.is_err() {
                warn!(%bound_addr, ?drain_timeout, "Connections still open at the shutdown drain deadline");
            }
            drop(shutdown_guard);
            // The exit ends this, not a return: with every root future done,
            // main returns and drops the runtime under the signal handler.
            core::future::pending().await
        }));
    }

    {
        // We start workers after our TcpListener is setup so if our worker connects to one
        // of these services it will be able to connect.
        let worker_cfgs = cfg.workers.unwrap_or_default();
        let mut worker_names = HashSet::with_capacity(worker_cfgs.len());
        for (i, worker_cfg) in worker_cfgs.into_iter().enumerate() {
            let spawn_fut = match worker_cfg {
                WorkerConfig::Local(local_worker_cfg) => {
                    let completion_tx = if local_worker_cfg.single_use {
                        single_use_complete_tx.take()
                    } else {
                        None
                    };
                    let fast_slow_store = store_manager
                        .get_store(&local_worker_cfg.cas_fast_slow_store)
                        .err_tip(|| {
                            format!(
                                "Failed to find store for cas_store_ref in worker config : {}",
                                local_worker_cfg.cas_fast_slow_store
                            )
                        })?;

                    let maybe_ac_store = if let Some(ac_store_ref) =
                        &local_worker_cfg.upload_action_result.ac_store
                    {
                        Some(store_manager.get_store(ac_store_ref).err_tip(|| {
                            format!("Failed to find store for ac_store in worker config : {ac_store_ref}")
                        })?)
                    } else {
                        None
                    };
                    // Note: Defaults to fast_slow_store if not specified. If this ever changes it must
                    // be updated in config documentation for the `historical_results_store` the field.
                    let historical_store = if let Some(cas_store_ref) = &local_worker_cfg
                        .upload_action_result
                        .historical_results_store
                    {
                        store_manager.get_store(cas_store_ref).err_tip(|| {
                                format!(
                                "Failed to find store for historical_results_store in worker config : {cas_store_ref}"
                            )
                            })?
                    } else {
                        fast_slow_store.clone()
                    };
                    let local_worker = new_local_worker(
                        Arc::new(local_worker_cfg),
                        fast_slow_store,
                        maybe_ac_store,
                        historical_store,
                    )
                    .await
                    .err_tip(|| "Could not make LocalWorker")?
                    .with_registration(worker_registrations[i].clone());

                    let name = if local_worker.name().is_empty() {
                        format!("worker_{i}")
                    } else {
                        local_worker.name().clone()
                    };

                    if worker_names.contains(&name) {
                        Err(make_input_err!(
                            "Duplicate worker name '{}' found in config",
                            name
                        ))?;
                    }
                    worker_names.insert(name.clone());
                    let shutdown_rx = shutdown_tx.subscribe();
                    let fut = trace_span!("worker_ctx", worker_name = %name)
                        .in_scope(|| local_worker.run(shutdown_rx));
                    spawn!(
                        "worker",
                        async move {
                            fut.await?;
                            if let Some(completion_tx) = completion_tx {
                                let _ = completion_tx.send(());
                            }
                            Ok::<(), Error>(())
                        },
                        ?name
                    )
                }
            };
            root_futures.push(Box::pin(spawn_fut.map_ok_or_else(|e| Err(e.into()), |v| v)));
        }
    }

    #[cfg(test)]
    let action_scheduler_refs = action_schedulers.values().map(Arc::downgrade).collect();

    // The action schedulers own the matching tasks. A Worker API-only listener
    // holds only the worker scheduler, so keep the action schedulers alive here.
    let mut shutdown_rx = shutdown_tx.subscribe();
    let shutdown_store_manager = store_manager.clone();
    root_futures.push(Box::pin(async move {
        if let Ok(mut shutdown_guard) = shutdown_rx.recv().await {
            let _ = scheduler_shutdown_tx.send(());
            for (_name, scheduler) in worker_schedulers {
                scheduler.shutdown(shutdown_guard.clone()).await;
            }
            // Promote to P1 so store drain runs strictly after all
            // LeastImportant listeners, workers, and schedulers AND P2
            // origin-event publishers have finished, while strictly preceding
            // `main` exit at P0.
            shutdown_guard
                .wait_for(nativelink_util::shutdown_guard::Priority::P1)
                .await;
            if let Err(err) = shutdown_store_manager.shutdown().await {
                error!(?err, "Error while shutting down stores");
            }
        }
        drop(action_schedulers);
        Ok(())
    }));
    Ok(Server {
        root_futures,
        single_use_enabled,
        single_use_complete_rx,
        bound_addresses,
        #[cfg(test)]
        action_schedulers: action_scheduler_refs,
    })
}

#[cfg(test)]
mod tests {
    use futures::future::try_join_all;
    use nativelink_config::cas_server::HttpListener;
    use nativelink_macro::nativelink_test;
    use nativelink_proto::google::bytestream::byte_stream_client::ByteStreamClient;
    use nativelink_proto::google::bytestream::{
        QueryWriteStatusRequest, ReadRequest, WriteRequest, WriteResponse,
    };
    use nativelink_util::shutdown_guard::Priority;

    use super::*;

    #[nativelink_test]
    async fn accepted_connections_honor_tcp_nodelay() -> Result<(), Error> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        for (config, expected) in [
            (HttpListener::default(), false),
            (
                HttpListener {
                    tcp_nodelay: false,
                    ..Default::default()
                },
                false,
            ),
            (
                HttpListener {
                    tcp_nodelay: true,
                    ..Default::default()
                },
                true,
            ),
        ] {
            // Every accepted connection must receive the configured socket option.
            for _ in 0..2 {
                let (_client, (server, _)) = tokio::try_join!(
                    TcpStream::connect(listener.local_addr()?).map_err(Error::from),
                    accept_tcp_connection(&listener, config.tcp_nodelay),
                )?;
                assert_eq!(server.nodelay()?, expected);
            }
        }
        Ok(())
    }

    /// Ask the OS for a currently-free TCP port.
    ///
    /// The socket is closed before this returns, so the port may be taken
    /// before a later bind. A test that starts a listener configures port `0`
    /// and reads [`Server::bound_addresses`].
    fn get_ephemeral_port() -> Result<u16, Error> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .err_tip(|| "Binding an ephemeral port for test server")?;
        Ok(listener
            .local_addr()
            .err_tip(|| "Getting ephemeral port for test server")?
            .port())
    }

    #[nativelink_test]
    async fn worker_api_only_server_keeps_action_scheduler_alive() -> Result<(), Error> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let config = CasConfig::try_from_json5_str(
            r#"{
                stores: [],
                schedulers: [{ name: "worker_scheduler", simple: {} }],
                servers: [{
                    name: "worker_api",
                    listener: { http: { socket_address: "127.0.0.1:0" } },
                    services: { worker_api: { scheduler: "worker_scheduler" } },
                }],
            }"#,
        )?;
        let server = build_server(config, shutdown_tx, scheduler_shutdown_tx).await?;
        let [action_scheduler] = server.action_schedulers.as_slice() else {
            panic!("expected exactly one action scheduler");
        };
        assert!(action_scheduler.upgrade().is_some());
        let action_scheduler = action_scheduler.clone();
        drop(server);
        assert!(action_scheduler.upgrade().is_none());
        Ok(())
    }

    #[nativelink_test]
    async fn build_server_boots() -> Result<(), Error> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let config = CasConfig::try_from_json5_str(
            r#"{ stores: [], servers: [
        {
            name: "test_server",
            listener: {
                http: {
                    socket_address: "0.0.0.0:0",
                },
            },
            services: {
                health: {},
            },
        },
        ] }"#,
        )
        .unwrap();
        let server = build_server(config, shutdown_tx, scheduler_shutdown_tx).await?;
        let port = server.bound_addresses[0].port();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;

        drop(select! {
            result = try_join_all(server.root_futures) => result.map(|_| ()),
            result = client.get(format!("http://localhost:{port}/status")).send() => {
                let ok_res = result?;
                assert_eq!(ok_res.status(), 200);
                assert_eq!(ok_res.text().await?, "[]");
                Ok(())
            },
        });

        Ok(())
    }

    /// A CAS serving `ByteStream` in the background, its connections drained
    /// for at most `drain_s` seconds at shutdown. The port is the one the
    /// listener bound.
    async fn serve_bytestream(
        drain_s: u64,
        shutdown_tx: &broadcast::Sender<ShutdownGuard>,
    ) -> Result<(u16, ByteStreamClient<tonic::transport::Channel>), Box<dyn core::error::Error>>
    {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [ {{ name: "CAS", memory: {{}} }} ],
                servers: [{{
                    listener: {{ http: {{
                        socket_address: "127.0.0.1:0",
                        shutdown_drain_timeout_s: {drain_s},
                    }} }},
                    services: {{ bytestream: [ {{ instance_name: "", cas_store: "CAS" }} ] }},
                }}],
            }}"#
        ))?;
        let server = build_server(config, shutdown_tx.clone(), scheduler_shutdown_tx).await?;
        let port = server.bound_addresses[0].port();
        drop(background_spawn!(
            "server",
            try_join_all(server.root_futures)
        ));
        let channel = tonic::transport::Endpoint::try_from(format!("http://127.0.0.1:{port}"))?
            .connect()
            .await?;
        Ok((port, ByteStreamClient::new(channel)))
    }

    /// Waits until a connection to `port` is refused.
    async fn refused(port: u16) -> Result<(), Box<dyn core::error::Error>> {
        timeout(Duration::from_secs(10), async {
            // A connect racing the close can be reset instead; only a refusal counts.
            while !TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err_and(|err| err.kind() == ErrorKind::ConnectionRefused)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "the listener still accepts after shutdown")?;
        Ok(())
    }

    /// Starts a write of `size` bytes and returns once the server holds its
    /// first half: the sender for the rest and the write's answer.
    async fn half_written(
        client: &ByteStreamClient<tonic::transport::Channel>,
        resource_name: &str,
        size: usize,
    ) -> Result<
        (
            mpsc::UnboundedSender<WriteRequest>,
            tokio::task::JoinHandle<Result<tonic::Response<WriteResponse>, tonic::Status>>,
        ),
        Box<dyn core::error::Error>,
    > {
        let (chunks_tx, mut chunks_rx) = mpsc::unbounded_channel();
        let mut writer = client.clone();
        let write = background_spawn!("write", async move {
            writer
                .write(futures::stream::poll_fn(move |cx| chunks_rx.poll_recv(cx)))
                .await
        });
        chunks_tx.send(WriteRequest {
            resource_name: resource_name.to_string(),
            write_offset: 0,
            finish_write: false,
            data: vec![1u8; size / 2].into(),
        })?;
        let half = i64::try_from(size / 2)?;
        timeout(Duration::from_secs(10), async {
            loop {
                let status = client
                    .clone()
                    .query_write_status(QueryWriteStatusRequest {
                        resource_name: resource_name.to_string(),
                    })
                    .await;
                if status.is_ok_and(|status| status.into_inner().committed_size == half) {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "the first half of the write never arrived")?;
        Ok((chunks_tx, write))
    }

    // A connection open at shutdown has its streams served to their end and
    // holds the process until then, while the listener takes no new one.
    #[nativelink_test]
    async fn shutdown_drains_open_streams_and_refuses_new_connections()
    -> Result<(), Box<dyn core::error::Error>> {
        const SIZE: usize = 16 * 1024 * 1024;
        const WRITE_SIZE: usize = 1024 * 1024;
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let (port, mut client) = serve_bytestream(60, &shutdown_tx).await?;

        let stored = format!("blobs/{}/{SIZE}", "bb".repeat(32));
        let upload_name = format!("uploads/5c3d4e6f-1389-4ab5-b188-4a59f22ceb4b/{stored}");
        let chunks = (0..16).map(move |i| WriteRequest {
            resource_name: upload_name.clone(),
            write_offset: i * 1024 * 1024,
            finish_write: i == 15,
            data: vec![2u8; 1024 * 1024].into(),
        });
        client.write(futures::stream::iter(chunks)).await?;
        // Far bigger than the flow-control windows, so the server is still
        // sending it when the shutdown comes.
        let mut read = client
            .read(ReadRequest {
                resource_name: stored,
                read_offset: 0,
                read_limit: 0,
            })
            .await?
            .into_inner();
        let mut read_bytes = read.message().await?.ok_or("empty read")?.data.len();
        let upload = format!(
            "uploads/4dcec57e-1389-4ab5-b188-4a59f22ceb4b/blobs/{}/{WRITE_SIZE}",
            "aa".repeat(32)
        );
        let (chunks_tx, write) = half_written(&client, &upload, WRITE_SIZE).await?;

        // As the binary does on SIGTERM, up to where it exits.
        let mut binary_guard = ShutdownGuard::default();
        shutdown_tx.send(binary_guard.clone())?;
        let exit = background_spawn!(
            "exit",
            async move { binary_guard.wait_for(Priority::P0).await }
        );
        refused(port).await?;
        assert!(
            !exit.is_finished(),
            "the process would exit with streams open"
        );

        while let Some(response) = read.message().await? {
            read_bytes += response.data.len();
        }
        assert_eq!(read_bytes, SIZE);
        chunks_tx.send(WriteRequest {
            resource_name: upload,
            write_offset: i64::try_from(WRITE_SIZE / 2)?,
            finish_write: true,
            data: vec![1u8; WRITE_SIZE / 2].into(),
        })?;
        assert_eq!(
            write.await??.into_inner().committed_size,
            i64::try_from(WRITE_SIZE)?
        );
        timeout(Duration::from_secs(10), exit)
            .await
            .map_err(|_| "the process still waits with every stream done")??;
        Ok(())
    }

    // A stream that outlasts the drain deadline does not hold the process
    // past it.
    #[nativelink_test]
    async fn shutdown_waits_no_longer_than_the_drain_deadline()
    -> Result<(), Box<dyn core::error::Error>> {
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let (_port, client) = serve_bytestream(1, &shutdown_tx).await?;
        let upload = format!(
            "uploads/4dcec57e-1389-4ab5-b188-4a59f22ceb4b/blobs/{}/1024",
            "aa".repeat(32)
        );
        let (_never_finished, _write) = half_written(&client, &upload, 1024).await?;

        let started = std::time::Instant::now();
        let mut binary_guard = ShutdownGuard::default();
        shutdown_tx.send(binary_guard.clone())?;
        timeout(Duration::from_secs(5), binary_guard.wait_for(Priority::P0))
            .await
            .map_err(|_| "the process waited past the drain deadline")?;
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(900),
            "the process did not wait for the open stream: {waited:?}"
        );
        Ok(())
    }

    // A drain timeout of 0 does not hold the process for an open stream.
    #[nativelink_test]
    async fn shutdown_does_not_wait_with_a_drain_timeout_of_0()
    -> Result<(), Box<dyn core::error::Error>> {
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let (_port, client) = serve_bytestream(0, &shutdown_tx).await?;
        let upload = format!(
            "uploads/4dcec57e-1389-4ab5-b188-4a59f22ceb4b/blobs/{}/1024",
            "aa".repeat(32)
        );
        let (_never_finished, _write) = half_written(&client, &upload, 1024).await?;

        let mut binary_guard = ShutdownGuard::default();
        shutdown_tx.send(binary_guard.clone())?;
        timeout(Duration::from_secs(5), binary_guard.wait_for(Priority::P0))
            .await
            .map_err(|_| "the process waited for the open stream")?;
        Ok(())
    }

    // A listener that serves workers stays open at shutdown: a draining
    // worker reports its last results there.
    #[nativelink_test]
    async fn a_worker_api_listener_stays_open_at_shutdown()
    -> Result<(), Box<dyn core::error::Error>> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let config = CasConfig::try_from_json5_str(
            r#"{
                stores: [ { name: "CAS", memory: {} } ],
                schedulers: [ { name: "MAIN", simple: {} } ],
                servers: [
                    {
                        listener: { http: { socket_address: "127.0.0.1:0" } },
                        services: { worker_api: { scheduler: "MAIN" } },
                    },
                    {
                        listener: { http: { socket_address: "127.0.0.1:0" } },
                        services: { bytestream: [ { instance_name: "", cas_store: "CAS" } ] },
                    },
                ],
            }"#,
        )?;
        let server = build_server(config, shutdown_tx.clone(), scheduler_shutdown_tx).await?;
        let [workers, cas] = server.bound_addresses.as_slice() else {
            return Err("expected a worker listener and a CAS listener".into());
        };
        let workers = *workers;
        let cas = cas.port();
        drop(background_spawn!(
            "server",
            try_join_all(server.root_futures)
        ));

        shutdown_tx.send(ShutdownGuard::default())?;
        refused(cas).await?;
        TcpStream::connect(workers).await?;
        Ok(())
    }

    /// A one-server config listening on `port` with the given `services`.
    fn server_config(port: u16, top_level: &str, services: &str) -> String {
        format!(
            r#"{{
                {top_level}
                servers: [{{
                    listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    services: {{ {services} }},
                }}],
            }}"#
        )
    }

    /// Broken configs, each with the reason startup rejects it. Every store
    /// is a memory store so construction needs no network or disk.
    fn broken_configs(port: u16) -> Vec<(&'static str, String)> {
        // One local worker whose CAS store is `store`, with extra fields.
        let local_worker = |store: &str, extra: &str| {
            format!(
                r#"{{ local: {{
                    worker_api_endpoint: {{ uri: "grpc://127.0.0.1:1" }},
                    cas_fast_slow_store: "{store}",
                    work_directory: "/tmp/nativelink-validate-test",
                    platform_properties: {{}},
                    {extra}
                }} }}"#
            )
        };
        // A `workers` list holding one such worker.
        let worker =
            |store: &str, extra: &str| format!("workers: [{}],", local_worker(store, extra));
        vec![
            (
                "service store missing with an empty store list",
                server_config(port, "stores: [],", r#"cas: [{ cas_store: "MISSING" }]"#),
            ),
            (
                "two workers with the same name",
                format!(
                    r#"{{ stores: [{{ name: "CAS", memory: {{}} }}], workers: [{}, {}], servers: [] }}"#,
                    local_worker("CAS", r#"name: "w","#),
                    local_worker("CAS", r#"name: "w","#),
                ),
            ),
            (
                "two servers on the same address",
                format!(
                    r#"{{ stores: [], servers: [
                        {{ listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }}, services: {{ health: {{}} }} }},
                        {{ listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }}, services: {{ health: {{}} }} }},
                    ] }}"#
                ),
            ),
            (
                "listener address that does not parse",
                server_config(port, "stores: [],", "health: {}")
                    .replace(&format!("127.0.0.1:{port}"), "not-an-address"),
            ),
            (
                "worker_api served from a grpc scheduler",
                server_config(
                    port,
                    r#"stores: [], schedulers: [{ name: "REMOTE", grpc: {
                        endpoint: { address: "grpc://127.0.0.1:1" },
                    } }],"#,
                    r#"worker_api: { scheduler: "REMOTE" }"#,
                ),
            ),
            (
                "worker_api scheduler missing with no schedulers",
                server_config(
                    port,
                    "stores: [],",
                    r#"worker_api: { scheduler: "MISSING" }"#,
                ),
            ),
            (
                "unused store with a ref_store to a missing store",
                r#"{ stores: [{ name: "UNUSED", ref_store: { name: "MISSING" } }], servers: [] }"#
                    .to_string(),
            ),
            (
                "nested ref_store typo in a store a service uses",
                server_config(
                    port,
                    r#"stores: [
                        { name: "CAS", memory: {} },
                        { name: "WRAPPED", fast_slow: {
                            fast: { ref_store: { name: "CAS_TYPO" } },
                            slow: { noop: {} },
                        } },
                    ],"#,
                    r#"cas: [{ cas_store: "WRAPPED" }]"#,
                ),
            ),
            (
                "duplicate store name",
                r#"{ stores: [{ name: "CAS", memory: {} }, { name: "CAS", memory: {} }], servers: [] }"#
                    .to_string(),
            ),
            (
                "ac store missing",
                server_config(
                    port,
                    r#"stores: [{ name: "CAS", memory: {} }],"#,
                    r#"ac: [{ ac_store: "MISSING" }]"#,
                ),
            ),
            (
                "execution scheduler missing",
                server_config(
                    port,
                    r#"stores: [{ name: "CAS", memory: {} }], schedulers: [{ name: "SCHED", simple: {} }],"#,
                    r#"execution: [{ cas_store: "CAS", scheduler: "SCHED_TYPO" }]"#,
                ),
            ),
            (
                "capabilities scheduler missing",
                server_config(
                    port,
                    "stores: [],",
                    r#"capabilities: [{ remote_execution: { scheduler: "MISSING" } }]"#,
                ),
            ),
            (
                "bytestream store missing",
                server_config(port, "stores: [],", r#"bytestream: [{ cas_store: "MISSING" }]"#),
            ),
            (
                "fetch store missing",
                server_config(port, "stores: [],", r#"fetch: [{ fetch_store: "MISSING" }]"#),
            ),
            (
                "push store missing",
                server_config(port, "stores: [],", r#"push: [{ push_store: "MISSING" }]"#),
            ),
            (
                "bep store missing",
                server_config(port, "stores: [],", r#"experimental_bep: { store: "MISSING" }"#),
            ),
            (
                "chunking index store missing",
                server_config(
                    port,
                    r#"stores: [{ name: "CAS", memory: {} }],"#,
                    r#"cas: [{ cas_store: "CAS", experimental_chunking: { index_store: "MISSING" } }]"#,
                ),
            ),
            (
                "scheduler redis store missing",
                r#"{
                    stores: [],
                    schedulers: [{ name: "SCHED", simple: {
                        experimental_backend: { redis: { redis_store: "MISSING" } },
                    } }],
                    servers: [],
                }"#
                .to_string(),
            ),
            (
                "cache_lookup ac store missing inside property_modifier",
                r#"{
                    stores: [],
                    schedulers: [{ name: "SCHED", property_modifier: {
                        modifications: [],
                        scheduler: { cache_lookup: { ac_store: "MISSING", scheduler: { simple: {} } } },
                    } }],
                    servers: [],
                }"#
                .to_string(),
            ),
            (
                "origin events store missing",
                r#"{
                    stores: [],
                    experimental_origin_events: { publisher: { store: "MISSING" } },
                    servers: [],
                }"#
                .to_string(),
            ),
            (
                "worker store missing",
                format!("{{ stores: [], {} servers: [] }}", worker("MISSING", "")),
            ),
            (
                "worker action cache store missing",
                format!(
                    r#"{{ stores: [{{ name: "CAS", memory: {{}} }}], {} servers: [] }}"#,
                    worker("CAS", r#"upload_action_result: { ac_store: "MISSING" },"#)
                ),
            ),
            (
                "worker historical results store missing",
                format!(
                    r#"{{ stores: [{{ name: "CAS", memory: {{}} }}], {} servers: [] }}"#,
                    worker(
                        "CAS",
                        r#"upload_action_result: { historical_results_store: "MISSING" },"#
                    )
                ),
            ),
            (
                "server without services",
                format!(
                    r#"{{ stores: [], servers: [{{
                        listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    }}] }}"#
                ),
            ),
        ]
    }

    /// `validate_references` and construction must agree: every config
    /// `validate_references` rejects, construction rejects on its own too,
    /// for the same name, so `--check` never rejects a config that would
    /// have started.
    #[nativelink_test]
    async fn validate_rejects_only_what_construction_rejects() -> Result<(), Error> {
        for (reason, json) in broken_configs(get_ephemeral_port()?) {
            let config = CasConfig::try_from_json5_str(&json)
                .unwrap_or_else(|e| panic!("{reason}: fixture does not parse: {e:?}"));
            let Err(err) = config.validate_references() else {
                panic!("{reason}: validate_references accepted it:\n{json}");
            };
            // The first problem, and the name it complains about, such as
            // 'MISSING'. The last quoted name is the one that does not
            // resolve; an earlier one can be the store that holds it.
            let problems = err.messages.join("\n");
            let problem = problems
                .split("\n  - ")
                .nth(1)
                .unwrap_or_else(|| panic!("{reason}: no problem listed in {problems}"));
            let quoted = problem
                .rsplit('\'')
                .nth(1)
                .unwrap_or_else(|| panic!("{reason}: no quoted name in {problem}"));

            let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
            let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
            let err = match construct_server(config, shutdown_tx, scheduler_shutdown_tx).await {
                Err(err) => err,
                Ok(server) => panic!(
                    "{reason}: construction accepted it, so validate_references is stricter than startup: {server:?}\n{json}"
                ),
            };
            let constructed = err.messages.join(": ");
            assert!(
                constructed.contains(quoted),
                "{reason}: construction failed for another reason: {constructed}"
            );
        }
        Ok(())
    }

    /// Writes `json` to a temporary file named after `test`, runs
    /// `check_config` on it and removes the file. Returns the exit code,
    /// stdout and stderr, with the file's path replaced by `<config>`.
    fn run_check(test: &str, json: &str) -> (i32, String, String) {
        let path = std::env::temp_dir().join(format!(
            "nativelink-check-{test}-{}.json5",
            std::process::id()
        ));
        std::fs::write(&path, json).expect("write the config fixture");
        let (code, stdout, stderr) = run_check_path(path.to_str().expect("temp path is UTF-8"));
        drop(std::fs::remove_file(&path));
        (code, stdout, stderr)
    }

    /// Runs `check_config` on `path`, returning the exit code, stdout and
    /// stderr, with `path` replaced by `<config>`.
    fn run_check_path(path: &str) -> (i32, String, String) {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let code = check_config(path, &mut stdout, &mut stderr).expect("write to a Vec");
        let output = |bytes: Vec<u8>| {
            String::from_utf8(bytes)
                .expect("check_config writes UTF-8")
                .replace(path, "<config>")
        };
        (code, output(stdout), output(stderr))
    }

    #[test]
    fn plural_adds_s_unless_one() {
        assert_eq!(plural(0, "store"), "0 stores");
        assert_eq!(plural(1, "store"), "1 store");
        assert_eq!(plural(2, "store"), "2 stores");
    }

    #[test]
    fn check_config_reports_ok_on_stdout() {
        let (code, stdout, stderr) = run_check(
            "ok",
            r#"{ stores: [{ name: "CAS", memory: {} }], servers: [] }"#,
        );
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(
            stdout,
            "OK: <config> — 1 store, 0 schedulers, 0 servers, all references resolve\n"
        );
        assert_eq!(stderr, "");
    }

    #[test]
    fn check_config_reports_every_problem_on_stderr() {
        let (code, stdout, stderr) = run_check(
            "problems",
            &server_config(
                1,
                "stores: [],",
                r#"cas: [{ cas_store: "BAD_CAS" }], ac: [{ ac_store: "BAD_AC" }]"#,
            ),
        );
        assert_eq!(code, 1);
        assert_eq!(stdout, "");
        assert!(
            stderr.starts_with("FAIL: <config>\n2 configuration problems:\n"),
            "{stderr}"
        );
        assert!(stderr.contains("'BAD_CAS'"), "{stderr}");
        assert!(stderr.contains("'BAD_AC'"), "{stderr}");
    }

    #[test]
    fn check_config_warns_on_duplicate_scheduler_and_passes() {
        let (code, stdout, stderr) = run_check(
            "duplicate-scheduler",
            r#"{ stores: [], schedulers: [
                { name: "MAIN", simple: {} },
                { name: "MAIN", simple: {} },
            ], servers: [] }"#,
        );
        assert_eq!(code, 0, "{stderr}");
        assert!(
            stdout.starts_with("OK: <config> — 0 stores, 2 schedulers"),
            "{stdout}"
        );
        assert_eq!(
            stderr,
            "WARN: scheduler name 'MAIN' is declared more than once; later definitions replace earlier ones\n"
        );
    }

    #[test]
    fn check_config_warns_on_unknown_service_field_and_passes() {
        let (code, _stdout, stderr) = run_check(
            "unknown-field",
            r#"{ stores: [{ name: "CAS", memory: {} }], servers: [{
                listener: { http: { socket_address: "127.0.0.1:0" } },
                services: { cas: [{ instance_name: "main", cas_store: "CAS", typo: 1 }] },
            }] }"#,
        );
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(
            stderr,
            "WARN: servers[0].services.cas[main] unknown field `typo`: ignored currently, will \
             be an error in the future\n"
        );
    }

    #[test]
    fn check_config_reports_parse_failure_like_a_problem() {
        let (code, stdout, stderr) = run_check("unparsable", "{ stores: [");
        assert_eq!(code, 1);
        assert_eq!(stdout, "");
        let mut lines = stderr.lines();
        assert_eq!(lines.next(), Some("FAIL: <config>"), "{stderr}");
        assert!(
            lines.next().is_some(),
            "no parse error after FAIL: {stderr}"
        );
    }

    #[test]
    fn check_config_reports_missing_file_like_a_problem() {
        let path = std::env::temp_dir().join("nativelink-check-does-not-exist.json5");
        let (code, stdout, stderr) = run_check_path(path.to_str().expect("temp path is UTF-8"));
        assert_eq!(code, 1);
        assert_eq!(stdout, "");
        let mut lines = stderr.lines();
        assert_eq!(lines.next(), Some("FAIL: <config>"), "{stderr}");
        assert!(lines.next().is_some(), "no error after FAIL: {stderr}");
    }

    #[nativelink_test]
    async fn build_server_reports_every_config_problem() -> Result<(), Error> {
        let json = server_config(
            get_ephemeral_port()?,
            "stores: [],",
            r#"cas: [{ cas_store: "BAD_CAS" }], ac: [{ ac_store: "BAD_AC" }]"#,
        );
        let config = CasConfig::try_from_json5_str(&json)?;
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let err = match build_server(config, shutdown_tx, scheduler_shutdown_tx).await {
            Err(err) => err,
            Ok(server) => {
                panic!("build_server accepted a config with two missing stores: {server:?}\n{json}")
            }
        };
        assert_eq!(err.code, Code::InvalidArgument);
        let message = err.messages.join("\n");
        assert!(message.contains("BAD_CAS"), "{message}");
        assert!(message.contains("BAD_AC"), "{message}");
        Ok(())
    }

    /// A listener with a client CA serves a client only when it presents a
    /// current certificate that CA issued and its CRL does not list.
    mod mtls {
        use std::path::PathBuf;

        use nativelink_config::stores::ClientTlsConfig;
        use nativelink_proto::build::bazel::remote::execution::v2::GetCapabilitiesRequest;
        use nativelink_proto::build::bazel::remote::execution::v2::capabilities_client::CapabilitiesClient;
        use nativelink_util::task::JoinHandleDropGuard;
        use nativelink_util::tls_utils::{endpoint_from, load_client_config};
        use rcgen::{
            BasicConstraints, CertificateParams, CertificateRevocationListParams, CertifiedIssuer,
            DnType, ExtendedKeyUsagePurpose, IsCa, KeyIdMethod, KeyPair, RevokedCertParams,
            SerialNumber, date_time_ymd,
        };
        use tokio::time::timeout;

        use super::*;

        type Ca = CertifiedIssuer<'static, KeyPair>;
        type Running = JoinHandleDropGuard<Result<Vec<()>, Error>>;

        /// `der` as PEM. rcgen writes PEM only with its `pem` feature, which
        /// this workspace does not enable.
        fn pem(label: &str, der: &[u8]) -> String {
            const ALPHABET: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut body = String::new();
            for (i, chunk) in der.chunks(3).enumerate() {
                if i > 0 && i % 16 == 0 {
                    body.push('\n');
                }
                let bits = chunk.iter().enumerate().fold(0usize, |bits, (j, byte)| {
                    bits | (usize::from(*byte) << (16 - 8 * j))
                });
                for j in 0..4 {
                    body.push(if j <= chunk.len() {
                        char::from(ALPHABET[(bits >> (18 - 6 * j)) & 63])
                    } else {
                        '='
                    });
                }
            }
            format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n")
        }

        fn ca(name: &str, parent: Option<&Ca>) -> Ca {
            let mut params = CertificateParams::default();
            params.distinguished_name.push(DnType::CommonName, name);
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let key = KeyPair::generate().unwrap();
            match parent {
                None => CertifiedIssuer::self_signed(params, key),
                Some(parent) => CertifiedIssuer::signed_by(params, key, parent),
            }
            .unwrap()
        }

        fn client_params(serial: u64) -> CertificateParams {
            let mut params = CertificateParams::default();
            params.distinguished_name.push(DnType::CommonName, "client");
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
            params.serial_number = Some(SerialNumber::from(serial));
            params
        }

        fn server_params() -> CertificateParams {
            let mut params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            params
        }

        /// The CAs of one deployment and the files they are written to.
        /// Clients trust `root`; the listener trusts `workers`, an issuing
        /// CA under `root`, and nothing else.
        struct Pki {
            dir: PathBuf,
            root: Ca,
            workers: Ca,
        }

        impl Pki {
            fn new(test: &str) -> Self {
                // As the binary does at startup.
                drop(tokio_rustls::rustls::crypto::ring::default_provider().install_default());
                let dir = std::env::temp_dir()
                    .join(format!("nativelink-mtls-{test}-{}", std::process::id()));
                std::fs::create_dir_all(&dir).unwrap();
                let root = ca("root", None);
                let workers = ca("workers", Some(&root));
                Self { dir, root, workers }
            }

            fn write(&self, name: &str, contents: &str) -> String {
                let path = self.dir.join(name);
                std::fs::write(&path, contents).unwrap();
                path.to_str().unwrap().to_string()
            }

            /// A certificate and key from `issuer`, written as `name`. The
            /// certificate file carries the issuer after the leaf.
            fn issue(
                &self,
                name: &str,
                issuer: &Ca,
                params: &CertificateParams,
            ) -> (String, String) {
                let key = KeyPair::generate().unwrap();
                let cert = params.signed_by(&key, issuer).unwrap();
                (
                    self.write(
                        &format!("{name}.crt"),
                        &(pem("CERTIFICATE", cert.der()) + &pem("CERTIFICATE", issuer.der())),
                    ),
                    self.write(
                        &format!("{name}.key"),
                        &pem("PRIVATE KEY", &key.serialize_der()),
                    ),
                )
            }

            fn root_file(&self) -> String {
                self.write("root.crt", &pem("CERTIFICATE", self.root.der()))
            }

            /// Starts a listener serving capabilities over TLS with
            /// `server`'s certificate, requiring a client certificate from
            /// `workers`, checked against `crl` when given.
            async fn serve(
                &self,
                server: &(String, String),
                crl: Option<&[u8]>,
            ) -> Result<(u16, Running), Error> {
                let client_ca = self.write("workers.crt", &pem("CERTIFICATE", self.workers.der()));
                let crl = crl.map_or_else(String::new, |crl| {
                    format!(
                        "client_crl_file: {:?},",
                        self.write("workers.crl", &pem("X509 CRL", crl))
                    )
                });
                let (cert, key) = server;
                let config = CasConfig::try_from_json5_str(&format!(
                    r#"{{
                        stores: [],
                        servers: [{{
                            listener: {{ http: {{
                                socket_address: "127.0.0.1:0",
                                tls: {{
                                    cert_file: {cert:?},
                                    key_file: {key:?},
                                    client_ca_file: {client_ca:?},
                                    {crl}
                                }},
                            }} }},
                            services: {{ capabilities: [{{ instance_name: "main" }}] }},
                        }}],
                    }}"#
                ))?;
                let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
                let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
                let server = build_server(config, shutdown_tx, scheduler_shutdown_tx).await?;
                let port = server.bound_addresses[0].port();
                Ok((
                    port,
                    spawn!("mtls_test_server", try_join_all(server.root_futures)),
                ))
            }
        }

        impl Drop for Pki {
            fn drop(&mut self) {
                drop(std::fs::remove_dir_all(&self.dir));
            }
        }

        /// One `GetCapabilities` call to `port` from a client that trusts
        /// `ca_file` and presents `identity` when given.
        async fn call(
            port: u16,
            ca_file: &str,
            identity: Option<&(String, String)>,
        ) -> Result<(), Error> {
            call_with(
                port,
                ClientTlsConfig {
                    ca_file: Some(ca_file.to_string()),
                    cert_file: identity.map(|(cert, _)| cert.clone()),
                    key_file: identity.map(|(_, key)| key.clone()),
                    use_native_roots: None,
                },
            )
            .await
        }

        async fn call_with(port: u16, config: ClientTlsConfig) -> Result<(), Error> {
            let tls = load_client_config(&Some(config))?;
            let endpoint = endpoint_from(&format!("grpcs://127.0.0.1:{port}"), tls)?;
            let call = async {
                let channel = endpoint
                    .connect()
                    .await
                    .map_err(|e| make_err!(Code::Unavailable, "{e:?}"))?;
                CapabilitiesClient::new(channel)
                    .get_capabilities(GetCapabilitiesRequest {
                        instance_name: "main".to_string(),
                    })
                    .await?;
                Ok(())
            };
            timeout(Duration::from_secs(10), call)
                .await
                .map_err(|_| make_err!(Code::DeadlineExceeded, "call to port {port} hung"))?
        }

        #[nativelink_test]
        async fn mtls_listener_refuses_a_client_without_a_certificate() -> Result<(), Error> {
            let pki = Pki::new("no-cert");
            let server = pki.issue("server", &pki.root, &server_params());
            let worker = pki.issue("worker", &pki.workers, &client_params(1));
            let (port, _running) = pki.serve(&server, None).await?;
            let root = pki.root_file();
            call(port, &root, Some(&worker)).await?;
            assert!(call(port, &root, None).await.is_err());
            Ok(())
        }

        /// A client that trusts native roots presents its certificate too.
        /// Native roots come from `SSL_CERT_FILE`, which is read for the
        /// whole process, so the calls run in a child copy of this test
        /// binary with it set there; this process's environment is never
        /// changed.
        #[nativelink_test]
        async fn mtls_listener_serves_a_client_that_trusts_native_roots() -> Result<(), Error> {
            let pki = Pki::new("native-roots");
            let server = pki.issue("server", &pki.root, &server_params());
            let (cert, key) = pki.issue("worker", &pki.workers, &client_params(1));
            let (port, _running) = pki.serve(&server, None).await?;
            let root = pki.root_file();
            // Test names are module paths without the crate name.
            let test = format!(
                "{}::native_roots_calls",
                module_path!().split_once("::").map_or("", |(_, path)| path)
            );
            let output = nativelink_util::spawn_blocking!("native_roots_child", move || {
                std::process::Command::new(std::env::current_exe()?)
                    .args([test.as_str(), "--exact", "--ignored"])
                    .env("SSL_CERT_FILE", root)
                    .env_remove("SSL_CERT_DIR")
                    .env("NL_MTLS_PORT", port.to_string())
                    .env("NL_MTLS_CERT", cert)
                    .env("NL_MTLS_KEY", key)
                    .output()
            })
            .await
            .map_err(|e| make_err!(Code::Internal, "{e:?}"))??;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        }

        /// Run only by `mtls_listener_serves_a_client_that_trusts_native_roots`,
        /// in a child process whose `SSL_CERT_FILE` names the test root.
        #[nativelink_test]
        #[ignore = "run in a child process by mtls_listener_serves_a_client_that_trusts_native_roots"]
        async fn native_roots_calls() -> Result<(), Error> {
            drop(tokio_rustls::rustls::crypto::ring::default_provider().install_default());
            let var = |name: &str| {
                std::env::var(name).map_err(|e| make_err!(Code::Internal, "{name}: {e}"))
            };
            let port = var("NL_MTLS_PORT")?
                .parse()
                .map_err(|e| make_err!(Code::Internal, "NL_MTLS_PORT: {e}"))?;
            let native = |identity: Option<(String, String)>| ClientTlsConfig {
                ca_file: None,
                cert_file: identity.as_ref().map(|(cert, _)| cert.clone()),
                key_file: identity.map(|(_, key)| key),
                use_native_roots: Some(true),
            };
            call_with(
                port,
                native(Some((var("NL_MTLS_CERT")?, var("NL_MTLS_KEY")?))),
            )
            .await?;
            assert!(call_with(port, native(None)).await.is_err());
            Ok(())
        }

        #[nativelink_test]
        async fn mtls_listener_refuses_a_certificate_from_another_ca() -> Result<(), Error> {
            let pki = Pki::new("other-ca");
            let server = pki.issue("server", &pki.root, &server_params());
            let worker = pki.issue("worker", &pki.workers, &client_params(1));
            let other = pki.issue("other", &ca("other", None), &client_params(1));
            let (port, _running) = pki.serve(&server, None).await?;
            let root = pki.root_file();
            call(port, &root, Some(&worker)).await?;
            assert!(call(port, &root, Some(&other)).await.is_err());
            Ok(())
        }

        /// The listener trusts an issuing CA, not the root above it, so a
        /// certificate from a sibling issuing CA under the same root is
        /// refused.
        #[nativelink_test]
        async fn mtls_listener_refuses_a_certificate_from_a_sibling_issuing_ca() -> Result<(), Error>
        {
            let pki = Pki::new("sibling-ca");
            let server = pki.issue("server", &pki.root, &server_params());
            let worker = pki.issue("worker", &pki.workers, &client_params(1));
            let sibling = ca("provisioners", Some(&pki.root));
            let provisioner = pki.issue("provisioner", &sibling, &client_params(2));
            let (port, _running) = pki.serve(&server, None).await?;
            let root = pki.root_file();
            call(port, &root, Some(&worker)).await?;
            assert!(call(port, &root, Some(&provisioner)).await.is_err());
            Ok(())
        }

        #[nativelink_test]
        async fn mtls_listener_refuses_a_certificate_in_the_crl() -> Result<(), Error> {
            let pki = Pki::new("crl");
            let server = pki.issue("server", &pki.root, &server_params());
            let worker = pki.issue("worker", &pki.workers, &client_params(1));
            let revoked = pki.issue("revoked", &pki.workers, &client_params(2));
            let crl = CertificateRevocationListParams {
                this_update: date_time_ymd(2020, 1, 1),
                next_update: date_time_ymd(2100, 1, 1),
                crl_number: SerialNumber::from(1u64),
                issuing_distribution_point: None,
                revoked_certs: vec![RevokedCertParams {
                    serial_number: SerialNumber::from(2u64),
                    revocation_time: date_time_ymd(2020, 1, 1),
                    reason_code: None,
                    invalidity_date: None,
                }],
                key_identifier_method: KeyIdMethod::Sha256,
            }
            .signed_by(&pki.workers)
            .unwrap();
            let (port, _running) = pki.serve(&server, Some(crl.der())).await?;
            let root = pki.root_file();
            call(port, &root, Some(&worker)).await?;
            assert!(call(port, &root, Some(&revoked)).await.is_err());
            Ok(())
        }

        #[nativelink_test]
        async fn mtls_listener_refuses_an_expired_certificate() -> Result<(), Error> {
            let pki = Pki::new("expired");
            let server = pki.issue("server", &pki.root, &server_params());
            let worker = pki.issue("worker", &pki.workers, &client_params(1));
            let mut params = client_params(2);
            params.not_before = date_time_ymd(2000, 1, 1);
            params.not_after = date_time_ymd(2001, 1, 1);
            let expired = pki.issue("expired", &pki.workers, &params);
            let (port, _running) = pki.serve(&server, None).await?;
            let root = pki.root_file();
            call(port, &root, Some(&worker)).await?;
            assert!(call(port, &root, Some(&expired)).await.is_err());
            Ok(())
        }

        /// A server certificate reissued under the same root, with a new
        /// key, is accepted by an unchanged client; one from another root
        /// is not.
        #[nativelink_test]
        async fn client_accepts_a_reissued_server_certificate_from_the_same_root()
        -> Result<(), Error> {
            let pki = Pki::new("reissued");
            let worker = pki.issue("worker", &pki.workers, &client_params(1));
            let root = pki.root_file();
            for (name, issuer, accepted) in [
                ("server", &pki.root, true),
                ("reissued", &pki.root, true),
                ("foreign", &ca("other", None), false),
            ] {
                let server = pki.issue(name, issuer, &server_params());
                let (port, _running) = pki.serve(&server, None).await?;
                assert_eq!(
                    call(port, &root, Some(&worker)).await.is_ok(),
                    accepted,
                    "{name}"
                );
            }
            Ok(())
        }
    }

    #[nativelink_test]
    async fn admin_store_gc_and_asset_sweep_endpoints_work_end_to_end() -> Result<(), Error> {
        let config = CasConfig::try_from_json5_str(
            r#"{
                stores: [
                    {
                        name: "CAS_ARTIFACTS_STORE",
                        verify: {
                            verify_size: true,
                            verify_hash: false,
                            backend: {
                                dedup: {
                                    min_size: 4096,
                                    normal_size: 8192,
                                    max_size: 16384,
                                    index_store: { memory: {} },
                                    content_store: { memory: {} },
                                },
                            },
                        },
                    },
                    {
                        name: "ASSET_ARTIFACTS_STORE",
                        memory: {},
                    },
                ],
                servers: [
                    {
                        listener: { http: { socket_address: "127.0.0.1:0" } },
                        services: {
                            cas: [{ instance_name: "artifacts", cas_store: "CAS_ARTIFACTS_STORE" }],
                            bytestream: [{ instance_name: "artifacts", cas_store: "CAS_ARTIFACTS_STORE" }],
                            fetch: [{ instance_name: "artifacts", fetch_store: "ASSET_ARTIFACTS_STORE" }],
                            push: [{ instance_name: "artifacts", push_store: "ASSET_ARTIFACTS_STORE" }],
                            admin: {},
                        },
                    },
                ],
            }"#,
        )?;

        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let server = build_server(config, shutdown_tx, scheduler_shutdown_tx).await?;
        let port = server.bound_addresses[0].port();
        let _running = spawn!("admin_gc_test_server", try_join_all(server.root_futures));

        let client = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}/admin");

        // Unknown store returns 404.
        let resp = client
            .post(format!("{base}/store/DOES_NOT_EXIST/gc_dedup"))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

        // Non-dedup store returns 400.
        let resp = client
            .post(format!("{base}/store/ASSET_ARTIFACTS_STORE/gc_dedup"))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

        // Empty-body dedup GC succeeds on `CAS_ARTIFACTS_STORE`.
        let resp = client
            .post(format!("{base}/store/CAS_ARTIFACTS_STORE/gc_dedup"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let text = resp.text().await.unwrap();
        assert!(text.contains("\"scanned_indexes\":0"), "body: {text}");

        // Store remove validates digests and returns JSON report.
        let bad = client
            .post(format!("{base}/store/CAS_ARTIFACTS_STORE/remove"))
            .body(r#"{"digests":[{"hash":"bad","size_bytes":1}]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);

        let remove_resp = client
            .post(format!("{base}/store/CAS_ARTIFACTS_STORE/remove"))
            .body(r#"{"digests":[{"hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size_bytes":10}]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(remove_resp.status(), reqwest::StatusCode::OK);
        let remove_text = remove_resp.text().await.unwrap();
        assert!(
            remove_text.contains("\"not_found\":1"),
            "body: {remove_text}"
        );

        // Unknown fetch instance returns 404; configured `artifacts` returns 200.
        let missing_fetch = client
            .post(format!("{base}/fetch/missing/sweep_expired"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_fetch.status(), reqwest::StatusCode::NOT_FOUND);

        let sweep_resp = client
            .post(format!("{base}/fetch/artifacts/sweep_expired"))
            .body(r#"{"remove_dangling_blobs":true}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(sweep_resp.status(), reqwest::StatusCode::OK);
        let sweep_text = sweep_resp.text().await.unwrap();
        assert!(
            sweep_text.contains("\"scanned_records\":0"),
            "body: {sweep_text}"
        );

        Ok(())
    }
}
