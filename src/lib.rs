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
    BepSegmentsConfig, CasConfig, CasStoreConfig, ConfigProblem, HttpCompressionAlgorithm,
    ListenerConfig, OriginEventsPublisherSpec, SchedulerConfig, ServerConfig, ServicesConfig,
    Severity, StoreConfig, WithInstanceName, WorkerConfig, store_reaches_object_store,
};
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_scheduler::default_scheduler_factory::scheduler_factory;
#[cfg(test)]
use nativelink_scheduler::known_platform_property_provider::KnownPlatformPropertyProvider;
use nativelink_service::ac_server::AcServer;
use nativelink_service::bep_server::{BepServer, segment_spool};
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
use nativelink_store::deferred_store::DeferredStore;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::health_utils::HealthRegistryBuilder;
use nativelink_util::leadership::{
    Leadership, NOT_LEADER, NOT_LEADER_KEY, Role, admin_redirect, probe_answer,
};
use nativelink_util::origin_event_publisher::OriginEventPublisher;
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::store_trait::Store;
use nativelink_util::task::TaskExecutor;
use nativelink_util::telemetry_spool::{SpoolLimits, TelemetrySpool};
use nativelink_util::{background_spawn, fs, spawn};
use nativelink_worker::local_worker::{WorkerRegistration, new_local_worker};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateRevocationListDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::select;
use tokio::sync::oneshot::Sender;
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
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
/// `graceful_shutdown` is the connection's own. Returns what serving it
/// returned, and whether it was told to go away.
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

/// A connection's service: `svc`, with each answer that turns the caller
/// away as not the leader noted in `refused`.
fn noting_refusals<S, R, B>(
    svc: S,
    refused: Arc<Notify>,
) -> impl hyper::service::Service<
    hyper::Request<R>,
    Response = hyper::Response<B>,
    Error = S::Error,
    Future: Send + 'static,
>
where
    S: hyper::service::Service<hyper::Request<R>, Response = hyper::Response<B>>,
    S::Future: Send + 'static,
    S::Error: Into<Box<dyn core::error::Error + Send + Sync>> + Send,
    R: hyper::body::Body,
    B: hyper::body::Body + Send,
{
    hyper::service::service_fn(move |request| {
        let answer = svc.call(request);
        let refused = refused.clone();
        async move {
            let answer = answer.await;
            note_if_turned_away(&answer, &refused);
            answer
        }
    })
}

/// Tells `refused` when `answer` turns its caller away as not the leader,
/// for `going_away` to end the connection: the answer carries the marker
/// in its headers, as a gRPC error with no message before it does.
fn note_if_turned_away<B, E>(answer: &Result<hyper::Response<B>, E>, refused: &Notify) {
    if answer
        .as_ref()
        .is_ok_and(|response| response.headers().contains_key(NOT_LEADER_KEY))
    {
        refused.notify_one();
    }
}

/// Resolves when a connection to a listener that carries the scheduler is
/// to be told to go away: once a scheduler that led when it came stops
/// leading, or once it was turned away as not the leader. A tonic channel
/// that stayed connected would otherwise keep calling a standby.
async fn going_away(leaderships: Arc<[Arc<Leadership>]>, refused: Arc<Notify>) {
    let stopped: Vec<BoxFuture<'static, ()>> = leaderships
        .iter()
        .filter(|leadership| leadership.is_leading())
        .map(|leadership| {
            let mut roles = leadership.watch_role();
            async move {
                drop(roles.wait_for(|role| *role != Role::Leader).await);
            }
            .boxed()
        })
        .collect();
    let stopped_leading = async move {
        if stopped.is_empty() {
            core::future::pending::<()>().await;
        }
        futures::future::select_all(stopped).await;
    };
    select! {
        () = stopped_leading => {}
        () = refused.notified() => {}
    }
}

/// A standby's answer to an admin request: a 307 to the same path on the
/// leader's admin API, so the provisioner reaching it through the Service
/// lands on the leader, or 503 while the leader's address is not known: an
/// answer from here would be a wrong one, with no workers and no queue.
/// Either carries the not-leader marker, so the connection is told to go
/// away and a pooled client's next request reaches the Service afresh.
/// `None` where this process answers.
fn answer_on_standby(
    leaderships: &[Arc<Leadership>],
    path: &str,
) -> Option<axum::response::Response> {
    let marker = (NOT_LEADER_KEY, "1");
    if let Some(leader) = admin_redirect(leaderships) {
        return Some(axum::response::IntoResponse::into_response((
            StatusCode::TEMPORARY_REDIRECT,
            [
                (
                    hyper::header::LOCATION.as_str(),
                    format!("{}{path}", leader.trim_end_matches('/')),
                ),
                (marker.0, marker.1.to_string()),
            ],
        )));
    }
    leaderships
        .iter()
        .any(|leadership| !leadership.is_alone() && !leadership.is_leading())
        .then(|| {
            axum::response::IntoResponse::into_response((
                StatusCode::SERVICE_UNAVAILABLE,
                [marker],
                NOT_LEADER,
            ))
        })
}

/// Whether a listener with `services` talks to the scheduler, so that its
/// connections go away when a scheduler stops leading or turns them away.
const fn carries_the_scheduler(services: &ServicesConfig) -> bool {
    services.execution.is_some() || services.worker_api.is_some() || services.admin.is_some()
}

/// A v2 admin request to a process that holds the lease but has not opened
/// (it is replaying): `503 starting`, so the provisioner waits rather than
/// read an empty state. v1 answers as before.
fn answer_while_starting(
    leaderships: &[Arc<Leadership>],
    path: &str,
    prefix: &str,
) -> Option<axum::response::Response> {
    path.strip_prefix(prefix)?.strip_prefix("/v2/")?;
    leaderships
        .iter()
        .any(|leadership| {
            !leadership.is_alone()
                && leadership.role() == Role::Starting
                && leadership.token().is_some()
        })
        .then(|| {
            axum::response::IntoResponse::into_response((
                StatusCode::SERVICE_UNAVAILABLE,
                "starting",
            ))
        })
}

/// The status an admin API v2 error answers with.
fn admin_v2_error(err: &Error) -> (StatusCode, String) {
    let status = match err.code {
        Code::Unimplemented | Code::NotFound => StatusCode::NOT_FOUND,
        Code::InvalidArgument => StatusCode::BAD_REQUEST,
        Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, err.message_string())
}

/// `admin`, nested at `prefix`, answered by the leader's admin API while
/// this process stands by; see `answer_on_standby`.
fn admin_on_standby(
    admin: Router,
    leaderships: Arc<[Arc<Leadership>]>,
    prefix: Arc<str>,
) -> Router {
    admin.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let leaderships = leaderships.clone();
            let prefix = prefix.clone();
            async move {
                // Nested, the path has lost the admin prefix.
                let path = format!(
                    "{prefix}{}",
                    request
                        .uri()
                        .path_and_query()
                        .map_or("/", axum::http::uri::PathAndQuery::as_str)
                );
                match answer_while_starting(&leaderships, &path, &prefix)
                    .or_else(|| answer_on_standby(&leaderships, &path))
                {
                    Some(answer) => answer,
                    None => next.run(request).await,
                }
            }
        },
    ))
}

/// Readiness for a scheduler pod, served beside the health service: whether
/// this process leads, stands by or is starting; see `probe_answer`.
const SCHEDULER_PROBE_PATH: &str = "/scheduler";

/// The stores only `segments` blocks name. The process runs without them: a
/// build or a schedule never waits on telemetry. A store anything else also
/// names must build for the process to start, as before. Any other string in
/// the config equal to the name counts as a use, which errs on that side.
fn telemetry_only_stores(cfg: &CasConfig) -> HashSet<String> {
    fn count(value: &serde_json::Value, name: &str) -> usize {
        match value {
            serde_json::Value::String(text) => usize::from(text == name),
            serde_json::Value::Array(values) => values.iter().map(|v| count(v, name)).sum(),
            serde_json::Value::Object(fields) => fields.values().map(|v| count(v, name)).sum(),
            _ => 0,
        }
    }
    let mut by_segments: HashMap<&str, usize> = HashMap::new();
    let segments = cfg.servers.iter().filter_map(|server| {
        server
            .services
            .as_ref()?
            .experimental_bep
            .as_ref()?
            .segments
            .as_ref()
    });
    let origin = cfg
        .experimental_origin_events
        .iter()
        .filter_map(|origin| origin.publisher.segments.as_ref());
    for segments in segments.chain(origin) {
        for name in core::iter::once(&segments.store).chain(segments.pointers.as_ref()) {
            *by_segments.entry(name).or_default() += 1;
        }
    }
    let Ok(tree) = serde_json::to_value(cfg) else {
        return HashSet::new();
    };
    by_segments
        .into_iter()
        // One more for the store's own entry in `stores`.
        .filter(|(name, named)| count(&tree, name) == named + 1)
        .map(|(name, _)| name.to_string())
        .collect()
}

/// The process's one telemetry spool for `segments`, made at its first use.
/// Every `segments` block in a process must be the same: they share it.
fn process_spool(
    segments: &BepSegmentsConfig,
    made: &mut Option<(BepSegmentsConfig, TelemetrySpool)>,
    limits: SpoolLimits,
    store_manager: &StoreManager,
    shutdown_tx: &broadcast::Sender<ShutdownGuard>,
    root_futures: &mut Vec<BoxFuture<'static, Result<(), Error>>>,
) -> Result<TelemetrySpool, Error> {
    match made {
        Some((made_for, spool)) if made_for == segments => Ok(spool.clone()),
        Some(_) => Err(make_input_err!(
            "Every experimental_bep and experimental_origin_events in one process must name the same 'segments': they share one spool"
        )),
        None => {
            let (spool, sealer) = segment_spool(segments, store_manager, limits)?;
            root_futures.push(Box::pin(sealer.run(shutdown_tx).map(Ok)));
            *made = Some((segments.clone(), spool.clone()));
            Ok(spool)
        }
    }
}

/// A store built when it can be, for a telemetry store that could not be
/// built at startup.
fn deferred_store(
    name: String,
    spec: nativelink_config::stores::StoreSpec,
    store_manager: &Arc<StoreManager>,
    failed: &Error,
) -> Store {
    Store::new(DeferredStore::new(
        name,
        deferred_build(spec, store_manager),
        failed,
    ))
}

/// How a deferred store is built. The manager is held strongly: the
/// caller's handle is gone once the server is built, and the store is built
/// long after that. The cycle through the manager lasts as long as the
/// process does anyway.
fn deferred_build(
    spec: nativelink_config::stores::StoreSpec,
    store_manager: &Arc<StoreManager>,
) -> nativelink_store::deferred_store::BuildStore {
    let store_manager = Arc::clone(store_manager);
    Box::new(move || {
        let (spec, store_manager) = (spec.clone(), Arc::clone(&store_manager));
        Box::pin(async move { store_factory(&spec, &store_manager, None).await })
    })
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
    let object_store_backed: HashSet<String> = cfg
        .stores
        .iter()
        .map(|store| store.name.clone())
        .filter(|name| store_reaches_object_store(&cfg.stores, name))
        .collect();
    let telemetry_only = telemetry_only_stores(&cfg);
    let cache_tiers = cfg.cache_tier_stores();
    {
        let mut health_registry_lock = health_registry_builder.lock().await;

        for StoreConfig { name, spec } in cfg.stores {
            let health_component_name = format!("stores/{name}");
            let mut health_register_store = if cache_tiers.contains(&name) {
                health_registry_lock.advisory_sub_builder(&health_component_name)
            } else {
                health_registry_lock.sub_builder(&health_component_name)
            };
            let store = match store_factory(&spec, &store_manager, Some(&mut health_register_store))
                .await
            {
                Ok(store) => store,
                Err(err) if telemetry_only.contains(&name) => {
                    error!(
                        store = %name,
                        ?err,
                        "A telemetry store could not be built; the process starts without it and builds it when it can, and its telemetry is held, then dropped and counted, meanwhile"
                    );
                    deferred_store(name.clone(), spec, &store_manager, &err)
                }
                Err(err) => return Err(err).err_tip(|| format!("Failed to create store '{name}'")),
            };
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
    let (single_use_complete_tx, single_use_complete_rx) = oneshot::channel();
    let mut single_use_complete_tx = Some(single_use_complete_tx);
    let single_use_enabled = cfg.workers.as_ref().is_some_and(|workers| {
        workers.iter().any(|worker| match worker {
            WorkerConfig::Local(worker) => worker.single_use,
        })
    });

    // The process's one telemetry spool, with the config it was made for:
    // every build event stream and the origin events draw on one budget.
    let mut spool: Option<(BepSegmentsConfig, TelemetrySpool)> = None;
    let serves_build_event_segments = cfg.servers.iter().any(|server| {
        server
            .services
            .as_ref()
            .and_then(|services| services.experimental_bep.as_ref())
            .is_some_and(|bep| bep.segments.is_some())
    });
    let spool_limits = if serves_build_event_segments {
        SpoolLimits::default()
    } else {
        SpoolLimits::without_build_events()
    };
    let maybe_origin_event_tx = cfg
        .experimental_origin_events
        .as_ref()
        .map(|origin_events_cfg| {
            let mut max_queued_events = origin_events_cfg.max_event_queue_size;
            if max_queued_events == 0 {
                max_queued_events = DEFAULT_MAX_QUEUE_EVENTS;
            }
            let (tx, rx) = mpsc::channel(max_queued_events);
            let publisher = match &origin_events_cfg.publisher {
                OriginEventsPublisherSpec {
                    store: Some(store_name),
                    segments: None,
                } => {
                    let store = store_manager.get_store(store_name).err_tip(|| {
                        format!("Could not get store {store_name} for origin event publisher")
                    })?;
                    OriginEventPublisher::new(store, rx, shutdown_tx.clone())
                }
                OriginEventsPublisherSpec {
                    store: None,
                    segments: Some(segments),
                } => OriginEventPublisher::with_spool(
                    process_spool(
                        segments,
                        &mut spool,
                        spool_limits,
                        &store_manager,
                        &shutdown_tx,
                        &mut root_futures,
                    )?,
                    rx,
                    shutdown_tx.clone(),
                ),
                _ => {
                    return Err(make_input_err!(
                        "experimental_origin_events.publisher needs exactly one of 'store' and 'segments'"
                    ));
                }
            };
            root_futures.push(Box::pin(publisher.run().map(Ok)));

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

    for server_cfg in server_cfgs {
        let services = server_cfg
            .services
            .err_tip(|| "'services' must be configured")?;

        // Currently we only support http as our socket type.
        let ListenerConfig::Http(http_config) = server_cfg.listener;
        // A build event client must not be sent back here while the process
        // stops: this listener closes at shutdown and its connections are told
        // to go away. Not one that also serves workers, which report their
        // last results while they drain. Subscribed now so a shutdown before
        // the first poll counts.
        let shutdown_rx = (services.experimental_bep.is_some() && services.worker_api.is_none())
            .then(|| shutdown_tx.subscribe());

        // The leasing schedulers a connection here talks to, when this
        // listener carries the scheduler's services or its admin API.
        let scheduler_leaderships: Option<Arc<[Arc<Leadership>]>> =
            carries_the_scheduler(&services)
                .then(|| {
                    worker_schedulers
                        .values()
                        .filter_map(|scheduler| scheduler.leadership())
                        .filter(|leadership| !leadership.is_alone())
                        .collect::<Arc<[_]>>()
                })
                .filter(|leaderships| !leaderships.is_empty());

        let execution_server = services
            .execution
            .as_ref()
            .map(|cfg| ExecutionServer::new(cfg, &action_schedulers, &store_manager))
            .transpose()
            .err_tip(|| "Could not create Execution service")?;

        let bep_server = services
            .experimental_bep
            .as_ref()
            .map(|cfg| {
                let spool = cfg
                    .segments
                    .as_ref()
                    .map(|segments| {
                        process_spool(
                            segments,
                            &mut spool,
                            spool_limits,
                            &store_manager,
                            &shutdown_tx,
                            &mut root_futures,
                        )
                    })
                    .transpose()?;
                BepServer::new(cfg, &store_manager, spool)
            })
            .transpose()
            .err_tip(|| "Could not create BEP service")?;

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
                            .map(|v| {
                                v.with_object_store_backed(|cas_store| {
                                    object_store_backed.contains(cas_store)
                                })
                            })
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
                    .map_or(Ok(None), |cfg| {
                        FetchServer::new(&cfg, &store_manager)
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
                        .map(|v| {
                            v.with_object_store_backed(|cas_store| {
                                object_store_backed.contains(cas_store)
                            })
                        })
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
                bep_server.map(|v| service_setup!(v.into_service(), http_config)),
            );

        let health_registry = health_registry_builder.lock().await.build();

        let mut svc =
            tonic_services
                .into_axum_router()
                .layer(nativelink_util::telemetry::OtlpLayer::new(
                    server_cfg.experimental_identity_header.required,
                ));

        if let Some(health_cfg) = services.health {
            let leaderships: Arc<[Arc<Leadership>]> = worker_schedulers
                .values()
                .filter_map(|scheduler| scheduler.leadership())
                .collect();
            svc = svc.route(
                SCHEDULER_PROBE_PATH,
                axum::routing::get(move || async move {
                    let (code, role) = probe_answer(&leaderships);
                    (
                        StatusCode::from_u16(code).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
                        role,
                    )
                }),
            );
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
                );
            // Admin API v2: the leader's view in one read, the drain of a
            // worker pod that covers its later registrations, and the
            // removal of a retired worker shape from the census.
            let view_schedulers = worker_schedulers.clone();
            let drain_schedulers = worker_schedulers.clone();
            let census_schedulers = worker_schedulers.clone();
            let admin_router = admin_router
                .route(
                    "/v2/scheduler/{instance_name}/view",
                    axum::routing::get(move |params: axum::extract::Path<String>| async move {
                        let instance_name = params.0;
                        let Some(scheduler) = view_schedulers.get(&instance_name) else {
                            return Err((
                                StatusCode::NOT_FOUND,
                                format!("No scheduler named '{instance_name}'"),
                            ));
                        };
                        scheduler
                            .admin_view()
                            .await
                            .map(|body| {
                                (
                                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                                    body,
                                )
                            })
                            .map_err(|err| admin_v2_error(&err))
                    }),
                )
                .route(
                    "/v2/scheduler/{instance_name}/drain",
                    axum::routing::post(
                        move |params: axum::extract::Path<String>, body: axum::body::Bytes| async move {
                            let instance_name = params.0;
                            let Some(scheduler) = drain_schedulers.get(&instance_name) else {
                                return Err((
                                    StatusCode::NOT_FOUND,
                                    format!("No scheduler named '{instance_name}'"),
                                ));
                            };
                            let (pod, draining) =
                                nativelink_scheduler::admin::parse_drain_request(&body)
                                    .map_err(|err| admin_v2_error(&err))?;
                            scheduler
                                .admin_drain_pod(&pod, draining)
                                .await
                                .map(json_response)
                                .map_err(|err| admin_v2_error(&err))
                        },
                    ),
                )
                .route(
                    "/v2/scheduler/{instance_name}/census/remove",
                    axum::routing::post(
                        move |params: axum::extract::Path<String>, body: axum::body::Bytes| async move {
                            let instance_name = params.0;
                            let Some(census) = census_schedulers
                                .get(&instance_name)
                                .and_then(|scheduler| scheduler.census())
                            else {
                                return Err((
                                    StatusCode::NOT_FOUND,
                                    format!("No scheduler named '{instance_name}' keeps a census"),
                                ));
                            };
                            nativelink_scheduler::admin::remove_census_shape(&census, &body)
                                .map(json_response)
                                .map_err(|err| admin_v2_error(&err))
                        },
                    ),
                );
            let admin_prefix: Arc<str> = Arc::from(path.trim_end_matches('/'));
            let admin_leaderships: Arc<[Arc<Leadership>]> = worker_schedulers
                .values()
                .filter_map(|scheduler| scheduler.leadership())
                .collect();
            let admin_router = admin_router.route(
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
                                .admin_set_drain_worker(&worker_id.clone().into(), is_draining)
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
            );
            svc = svc.nest_service(
                path,
                admin_on_standby(admin_router, admin_leaderships, admin_prefix),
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
        let mut http = auto::Builder::new(TaskExecutor::default());
        http.http2().timer(TokioTimer::new());

        let tcp_nodelay = http_config.tcp_nodelay;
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
        info!("Ready, listening on {socket_addr}",);
        // Dropped to tell every connection of this listener to go away.
        let (go_away_tx, go_away_rx) = watch::channel(());
        root_futures.push(Box::pin(async move {
            let shutdown = async move {
                let Some(mut shutdown_rx) = shutdown_rx else {
                    return core::future::pending().await;
                };
                match shutdown_rx.recv().await {
                    // The guard is not held: the flush, not this, keeps the process alive.
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => core::future::pending().await,
                }
            };
            tokio::pin!(shutdown);
            loop {
                select! {
                    () = &mut shutdown => break,
                    accept_result = accept_tcp_connection(&tcp_listener, tcp_nodelay) => {
                        match accept_result {
                            Ok((tcp_stream, remote_addr)) => {
                                info!(
                                    target: "nativelink::services",
                                    ?remote_addr,
                                    ?socket_addr,
                                    "Client connected"
                                );

                                let (http, svc, maybe_tls_acceptor, leaderships) = (
                                    http.clone(),
                                    svc.clone(),
                                    maybe_tls_acceptor.clone(),
                                    scheduler_leaderships.clone(),
                                );
                                let mut go_away_rx = go_away_rx.clone();

                                background_spawn!(
                                    name: "http_connection",
                                    fut: error_span!(
                                        "http_connection",
                                        remote_addr = %remote_addr,
                                        socket_addr = %socket_addr,
                                    ).in_scope(|| async move {
                                        let connected_at = std::time::Instant::now();
                                        let svc = TowerToHyperService::new(svc);
                                        let refused = Arc::new(Notify::new());
                                        // Served until it ends or, once the listener shuts down or a scheduler
                                        // that stops leading or turned it away, until GOAWAY has drained it.
                                        let go_away = {
                                            let refused = refused.clone();
                                            async move {
                                                let not_leading = async move {
                                                    match leaderships {
                                                        Some(leaderships) => going_away(leaderships, refused).await,
                                                        None => core::future::pending().await,
                                                    }
                                                };
                                                select! {
                                                    _ = go_away_rx.changed() => {}
                                                    () = not_leading => {}
                                                }
                                            }
                                        };
                                        let (served, went_away) = if let Some(tls_acceptor) = maybe_tls_acceptor {
                                            match tls_acceptor.accept(tcp_stream).await {
                                                Ok(tls_stream) => serve_until_told_to_go_away(
                                                    http.serve_connection(TokioIo::new(tls_stream), noting_refusals(svc, refused)),
                                                    |connection| connection.graceful_shutdown(),
                                                    go_away,
                                                ).await,
                                                Err(err) => {
                                                    error!(?err, "Failed to accept tls stream");
                                                    return;
                                                }
                                            }
                                        } else {
                                            serve_until_told_to_go_away(
                                                http.serve_connection(TokioIo::new(tcp_stream), noting_refusals(svc, refused)),
                                                |connection| connection.graceful_shutdown(),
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
                                    ?socket_addr,
                                );
                            },
                            Err(err) => {
                                error!(?err, "Failed to initialize TCP connection");
                            }
                        }
                    },
                }
            }
            // Closed before the connections are told, so a client told to go
            // away cannot reconnect here.
            drop(tcp_listener);
            drop(go_away_tx);
            info!(%socket_addr, "Stopped listening for shutdown");
            // The exit ends this, not a return: with every root future done,
            // main returns and drops the runtime under the signal handler
            // while it is still flushing.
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
    root_futures.push(Box::pin(async move {
        if let Ok(shutdown_guard) = shutdown_rx.recv().await {
            let _ = scheduler_shutdown_tx.send(());
            for (_name, scheduler) in worker_schedulers {
                scheduler.shutdown(shutdown_guard.clone()).await;
            }
        }
        drop(action_schedulers);
        Ok(())
    }));
    Ok(Server {
        root_futures,
        single_use_enabled,
        single_use_complete_rx,
        #[cfg(test)]
        action_schedulers: action_scheduler_refs,
    })
}

#[cfg(test)]
mod tests {
    use futures::future::try_join_all;
    use nativelink_config::cas_server::HttpListener;
    use nativelink_macro::nativelink_test;
    use tokio::time::timeout;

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
    fn get_ephemeral_port() -> Result<u16, Error> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .err_tip(|| "Binding an ephemeral port for test server")?;
        Ok(listener
            .local_addr()
            .err_tip(|| "Getting ephemeral port for test server")?
            .port())
    }

    /// A standby answers an admin request with a 307 to the same path and
    /// query on the leader's admin API; a leader answers it itself.
    #[nativelink_test]
    async fn a_standby_redirects_admin_requests_to_the_leader() -> Result<(), Error> {
        let standby = Leadership::shared();
        standby.set_role(Role::Standby);
        standby.observe(Some(Arc::from("pod-b/1 3 http://10.0.0.7:9091/")));
        let path = "/admin/scheduler/main/hints?limit=5";
        let redirect =
            answer_on_standby(core::slice::from_ref(&standby), path).expect("a standby redirects");
        assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            redirect.headers()[hyper::header::LOCATION],
            "http://10.0.0.7:9091/admin/scheduler/main/hints?limit=5"
        );
        standby.set_role(Role::Leader);
        assert!(answer_on_standby(&[standby], path).is_none());

        // Not knowing where the leader is, it answers not the leader.
        let lost = Leadership::shared();
        lost.set_role(Role::Standby);
        let refused = answer_on_standby(&[lost], path).expect("a standby answers");
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        Ok(())
    }

    /// Through a connection's service: a standby's not-leader answer, as
    /// the server sends it, turns the connection away; any other error, or
    /// a success, does not.
    #[nativelink_test]
    async fn a_not_leader_answer_turns_the_connection_away() -> Result<(), Error> {
        let answering = |status: Option<tonic::Status>| {
            hyper::service::service_fn(move |_request: hyper::Request<String>| {
                let status = status.clone();
                async move {
                    Ok::<_, core::convert::Infallible>(match status {
                        Some(status) => status.into_http::<String>(),
                        None => hyper::Response::new(String::new()),
                    })
                }
            })
        };
        let refused = Arc::new(Notify::new());
        for status in [None, Some(tonic::Status::unavailable("Connection refused"))] {
            let svc = noting_refusals(answering(status), refused.clone());
            drop(hyper::service::Service::call(&svc, hyper::Request::new(String::new())).await);
        }
        assert!(
            futures::poll!(Box::pin(refused.notified())).is_pending(),
            "an answer that was not a refusal turned the connection away"
        );
        let svc = noting_refusals(
            answering(Some(nativelink_util::leadership::not_leader().into())),
            refused.clone(),
        );
        drop(hyper::service::Service::call(&svc, hyper::Request::new(String::new())).await);
        assert!(futures::poll!(Box::pin(refused.notified())).is_ready());
        Ok(())
    }

    /// A v2 read of a process that holds the lease and is still replaying
    /// is answered `503 starting`; v1 answers as a standby, and so does a
    /// process starting without the lease.
    #[nativelink_test]
    async fn starting_is_answered_on_v2_only_and_only_with_the_lease() -> Result<(), Error> {
        let ask = |leadership: Arc<Leadership>, path: &'static str| async move {
            let router = Router::new().nest_service(
                "/admin",
                admin_on_standby(
                    Router::new()
                        .route(
                            "/scheduler/main/workers",
                            axum::routing::get(|| async { "workers" }),
                        )
                        .route(
                            "/v2/scheduler/main/view",
                            axum::routing::get(|| async { "view" }),
                        ),
                    Arc::from([leadership]),
                    Arc::from("/admin"),
                ),
            );
            let request = hyper::Request::get(path)
                .body(axum::body::Body::empty())
                .expect("a request");
            let answer = hyper::service::Service::call(&TowerToHyperService::new(router), request)
                .await
                .expect("the router answers");
            let status = answer.status();
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
                .await
                .expect("a body");
            (status, String::from_utf8_lossy(&body).to_string())
        };
        let replaying = Leadership::shared();
        assert!(replaying.extend(
            &Arc::from("pod-a/1 7 http://10.0.0.5:9091/"),
            replaying.gate(),
            tokio::time::Instant::now() + Duration::from_secs(60)
        ));
        replaying.set_role(Role::Starting);
        assert_eq!(
            ask(replaying.clone(), "/admin/v2/scheduler/main/view").await,
            (StatusCode::SERVICE_UNAVAILABLE, "starting".to_string())
        );
        assert_eq!(
            ask(replaying, "/admin/scheduler/main/workers").await,
            (StatusCode::SERVICE_UNAVAILABLE, NOT_LEADER.to_string())
        );
        // Starting without the lease is not this process's state to serve.
        let unleased = Leadership::shared();
        assert_eq!(
            ask(unleased, "/admin/v2/scheduler/main/view").await,
            (StatusCode::SERVICE_UNAVAILABLE, NOT_LEADER.to_string())
        );
        let leader = Leadership::shared();
        leader.set_role(Role::Leader);
        assert_eq!(
            ask(leader, "/admin/v2/scheduler/main/view").await,
            (StatusCode::OK, "view".to_string())
        );
        Ok(())
    }

    /// Through the admin router as the server nests it: a standby's 307,
    /// and its 503 while the leader is not known, turn the connection away,
    /// so a pooled client's next request opens a new connection through
    /// the Service. The leader's own answer does not, and the admin API's
    /// listener is one whose connections are told to go away.
    #[nativelink_test]
    async fn a_standby_admin_answer_turns_the_connection_away() -> Result<(), Error> {
        let ask = |leadership: Arc<Leadership>| async move {
            let router = Router::new().nest_service(
                "/admin",
                admin_on_standby(
                    Router::new().route(
                        "/scheduler/main/workers",
                        axum::routing::get(|| async { "workers" }),
                    ),
                    Arc::from([leadership]),
                    Arc::from("/admin"),
                ),
            );
            let refused = Arc::new(Notify::new());
            let svc = noting_refusals(TowerToHyperService::new(router), refused.clone());
            let request = hyper::Request::get("/admin/scheduler/main/workers")
                .body(axum::body::Body::empty())
                .expect("a request");
            let status = hyper::service::Service::call(&svc, request)
                .await
                .expect("the router answers")
                .status();
            let turned_away = futures::poll!(Box::pin(refused.notified())).is_ready();
            (status, turned_away)
        };
        let leader = Leadership::shared();
        leader.set_role(Role::Leader);
        assert_eq!(ask(leader).await, (StatusCode::OK, false));
        let standby = Leadership::shared();
        standby.set_role(Role::Standby);
        standby.observe(Some(Arc::from("pod-b/1 3 http://10.0.0.7:9091/")));
        assert_eq!(ask(standby).await, (StatusCode::TEMPORARY_REDIRECT, true));
        let lost = Leadership::shared();
        lost.set_role(Role::Standby);
        assert_eq!(ask(lost).await, (StatusCode::SERVICE_UNAVAILABLE, true));

        let config = CasConfig::try_from_json5_str(
            r#"{ stores: [], servers: [{ listener: { http: { socket_address: "0.0.0.0:0" } },
                services: { admin: {} } }] }"#,
        )?;
        let admin_only = config.servers[0].services.as_ref().expect("services");
        assert!(carries_the_scheduler(admin_only));
        Ok(())
    }

    /// A connection from while this process led is told to go away once
    /// it stops leading, and not before.
    #[nativelink_test]
    async fn a_connection_goes_away_when_its_scheduler_stops_leading() -> Result<(), Error> {
        let leadership = Leadership::shared();
        leadership.set_role(Role::Leader);
        let leaderships: Arc<[Arc<Leadership>]> = Arc::from([leadership.clone()]);
        let mut away = Box::pin(going_away(leaderships, Arc::new(Notify::new())));
        assert!(futures::poll!(away.as_mut()).is_pending());
        leadership.set_role(Role::Starting);
        assert!(futures::poll!(away.as_mut()).is_ready());
        Ok(())
    }

    /// A standby's connection is told to go away once it has been turned
    /// away as not the leader; a role that never was leading changes
    /// nothing.
    #[nativelink_test]
    async fn a_connection_goes_away_once_it_was_turned_away() -> Result<(), Error> {
        let standby = Leadership::shared();
        standby.set_role(Role::Standby);
        let refused = Arc::new(Notify::new());
        let mut away = Box::pin(going_away(Arc::from([standby.clone()]), refused.clone()));
        standby.set_role(Role::Starting);
        assert!(futures::poll!(away.as_mut()).is_pending());
        refused.notify_one();
        assert!(futures::poll!(away.as_mut()).is_ready());
        Ok(())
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
        let port = get_ephemeral_port()?;
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{ stores: [], servers: [
        {{
            name: "test_server",
            listener: {{
                http: {{
                    socket_address: "0.0.0.0:{port}",
                }},
            }},
            services: {{
                health: {{}},
            }},
        }},
        ] }}"#
        ))
        .unwrap();
        let server = build_server(config, shutdown_tx, scheduler_shutdown_tx).await?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;

        // Both requests run inside the branch: once a branch is chosen the
        // server's futures are dropped, and its connections told to go away.
        let requests = async {
            let ok_res = client
                .get(format!("http://localhost:{port}/status"))
                .send()
                .await?;
            assert_eq!(ok_res.status(), 200);
            assert_eq!(ok_res.text().await?, "[]");
            let probe = client
                .get(format!("http://localhost:{port}/scheduler"))
                .send()
                .await?;
            assert_eq!(probe.status(), 200);
            assert_eq!(probe.text().await?, "leader");
            Ok::<(), Error>(())
        };
        select! {
            result = try_join_all(server.root_futures) => result.map(|_| ()),
            result = requests => result,
        }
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

    /// A Redis that is only a cache tier, the fast side of a `fast_slow`
    /// over a durable store, is reported as a warning when it fails, and the
    /// process stays healthy and ready. The same Redis as a CAS's only store
    /// still makes the process unhealthy.
    #[nativelink_test]
    async fn a_failing_cache_tier_leaves_the_process_ready() -> Result<(), Error> {
        use nativelink_redis_tester::{FakeRedisBackend, Fault};
        use nativelink_store::redis_store::RedisSubscriptionManager;

        let fake: FakeRedisBackend<RedisSubscriptionManager> = FakeRedisBackend::new();
        let redis = fake.clone().run().await;
        let dir = nativelink_util::common::make_temp_path("cache_tier");
        let health_of = |cas_store: &'static str, paths: &'static [&'static str]| {
            let fake = fake.clone();
            let dir = dir.clone();
            async move {
                fake.clear_faults();
                let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
                let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
                let port = get_ephemeral_port()?;
                let config = CasConfig::try_from_json5_str(&format!(
                    r#"{{
                        experimental_tree: true,
                        stores: [
                            {{ name: "CACHE", redis_store: {{ addresses: ["redis://127.0.0.1:{redis}/"] }} }},
                            {{ name: "CAS", fast_slow: {{
                                fast: {{ ref_store: {{ name: "CACHE" }} }},
                                slow: {{ filesystem: {{ content_path: "{dir}/content", temp_path: "{dir}/tmp" }} }},
                            }} }},
                        ],
                        servers: [ {{
                            listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                            services: {{ cas: [ {{ cas_store: "{cas_store}" }} ], health: {{}} }},
                        }} ],
                    }}"#
                ))?;
                let server = build_server(config, shutdown_tx, scheduler_shutdown_tx).await?;
                fake.fail_commands("PING", None, Fault::Error("cache down".into()), None);
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()?;
                let requests = async {
                    let mut answers = Vec::new();
                    for path in paths {
                        let answer = client
                            .get(format!("http://localhost:{port}{path}"))
                            .send()
                            .await?;
                        answers.push((answer.status().as_u16(), answer.text().await?));
                    }
                    Ok::<_, Error>(answers)
                };
                select! {
                    result = try_join_all(server.root_futures) => {
                        result.and_then(|_| Err(make_err!(Code::Internal, "the server stopped")))
                    }
                    result = requests => result,
                }
            }
        };

        for (status, body) in health_of("CAS", &["/status", "/ready"]).await? {
            assert_eq!(status, 200, "{body}");
            assert!(
                body.contains("Warning") && body.contains("cache down"),
                "{body}"
            );
        }
        let [(status, body)] = &health_of("CACHE", &["/status"]).await?[..] else {
            panic!("one answer");
        };
        assert_eq!(*status, 503, "{body}");
        assert!(
            body.contains("Failed") && body.contains("cache down"),
            "{body}"
        );
        Ok(())
    }

    /// The admin API removes a census shape by its properties on the
    /// scheduler it names, and answers whether the census had it.
    #[nativelink_test]
    async fn the_admin_api_removes_a_census_shape() -> Result<(), Error> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let port = get_ephemeral_port()?;
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [],
                schedulers: [ {{ name: "main", simple: {{}} }} ],
                servers: [ {{
                    name: "admin",
                    listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    services: {{ admin: {{}} }},
                }} ],
            }}"#
        ))
        .unwrap();
        let server = build_server(config, shutdown_tx, scheduler_shutdown_tx).await?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;
        let requests = async {
            let remove = |instance: &str| {
                client
                    .post(format!(
                        "http://localhost:{port}/admin/v2/scheduler/{instance}/census/remove"
                    ))
                    .body(r#"{"pool": "gpu"}"#)
                    .send()
            };
            let answer = remove("main").await?;
            assert_eq!(answer.status(), 200);
            assert_eq!(answer.text().await?, r#"{"removed":false}"#);
            assert_eq!(remove("other").await?.status(), 404);
            let malformed = client
                .post(format!(
                    "http://localhost:{port}/admin/v2/scheduler/main/census/remove"
                ))
                .body("pool=gpu")
                .send()
                .await?;
            assert_eq!(malformed.status(), 400);
            Ok::<(), Error>(())
        };
        select! {
            result = try_join_all(server.root_futures) => result.map(|_| ()),
            result = requests => result,
        }
    }

    /// The scheduler a config builds serves the admin API v2 view and
    /// drain over HTTP, not only the scheduler the tests build by hand.
    #[nativelink_test]
    async fn the_admin_api_serves_the_v2_view_and_drain() -> Result<(), Error> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let port = get_ephemeral_port()?;
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [],
                schedulers: [ {{ name: "main", simple: {{}} }} ],
                servers: [ {{
                    name: "admin",
                    listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    services: {{ admin: {{}} }},
                }} ],
            }}"#
        ))
        .unwrap();
        let server = build_server(config, shutdown_tx, scheduler_shutdown_tx).await?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;
        let requests = async {
            let view = |instance: &str| {
                client
                    .get(format!(
                        "http://localhost:{port}/admin/v2/scheduler/{instance}/view"
                    ))
                    .send()
            };
            let answer = view("main").await?;
            let status = answer.status();
            let text = answer.text().await?;
            assert_eq!(status, 200, "{text}");
            assert!(text.starts_with(r#"{"api_version":2,"#), "{text}");
            assert!(text.contains(r#""workers":["#), "{text}");
            assert_eq!(view("other").await?.status(), 404);

            let drain = |body: &'static str| {
                client
                    .post(format!(
                        "http://localhost:{port}/admin/v2/scheduler/main/drain"
                    ))
                    .body(body)
                    .send()
            };
            let answer = drain(r#"{"pod": "workers-1", "draining": true}"#).await?;
            let status = answer.status();
            let text = answer.text().await?;
            assert_eq!(status, 200, "{text}");
            assert!(
                text.contains(r#""pod":"workers-1","draining":true,"#),
                "{text}"
            );
            assert_eq!(drain("pod=workers-1").await?.status(), 400);
            Ok::<(), Error>(())
        };
        select! {
            result = try_join_all(server.root_futures) => result.map(|_| ()),
            result = requests => result,
        }
    }

    /// A server with two listeners, each serving build events as `bep`
    /// says for it.
    async fn build_server_with_bep(first: &str, second: &str) -> Result<Server, Error> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let listener = |name: &str, bep: &str| -> Result<String, Error> {
            Ok(format!(
                r#"{{
                    name: "{name}",
                    listener: {{ http: {{ socket_address: "127.0.0.1:{}" }} }},
                    services: {{ experimental_bep: {bep} }},
                }}"#,
                get_ephemeral_port()?
            ))
        };
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [
                    {{ name: "KEYS", memory: {{}} }},
                    {{ name: "SEGMENTS", memory: {{}} }},
                    {{ name: "OTHER_SEGMENTS", memory: {{}} }},
                ],
                servers: [ {}, {} ],
            }}"#,
            listener("first", first)?,
            listener("second", second)?,
        ))
        .unwrap();
        build_server(config, shutdown_tx, scheduler_shutdown_tx).await
    }

    // Two listeners serving build events into segments share the process's
    // one spool: one task drains it, so there is one byte budget.
    #[nativelink_test]
    async fn bep_listeners_share_one_spool() -> Result<(), Error> {
        let keys = r#"{ store: "KEYS" }"#;
        let segments = r#"{ segments: { store: "SEGMENTS" } }"#;
        let without = build_server_with_bep(keys, keys).await?.root_futures.len();
        let one = build_server_with_bep(keys, segments)
            .await?
            .root_futures
            .len();
        let two = build_server_with_bep(segments, segments)
            .await?
            .root_futures
            .len();
        assert_eq!(one, without + 1, "a spool is drained by one task");
        assert_eq!(
            two,
            without + 1,
            "a second listener did not start a second spool"
        );
        Ok(())
    }

    // A listener serving build events closes at shutdown and tells its
    // connections to go away, so a client opens its next stream on another
    // server while this one writes what it holds. A stream already open is
    // served to its end.
    #[nativelink_test]
    async fn a_build_event_listener_sends_its_clients_away_at_shutdown()
    -> Result<(), Box<dyn core::error::Error>> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let port = get_ephemeral_port()?;
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [ {{ name: "SEGMENTS", memory: {{}} }} ],
                servers: [{{
                    name: "bep",
                    listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    services: {{ experimental_bep: {{ segments: {{ store: "SEGMENTS" }} }} }},
                }}],
            }}"#
        ))?;
        let server = build_server(config, shutdown_tx.clone(), scheduler_shutdown_tx).await?;
        let _serving = background_spawn!("server", try_join_all(server.root_futures));

        let (client, mut connection) =
            h2::client::handshake(TcpStream::connect(("127.0.0.1", port)).await?).await?;
        let mut ping_pong = connection.ping_pong().ok_or("the ping handle was taken")?;
        let (closed_tx, closed_rx) = oneshot::channel();
        let _connection = background_spawn!("client_connection", async move {
            drop(closed_tx.send(connection.await));
        });
        let stream_request = || {
            hyper::Request::post(format!(
                "http://127.0.0.1:{port}/google.devtools.build.v1.PublishBuildEvent/PublishBuildToolEventStream"
            ))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(())
        };
        let (response, mut open) = client
            .clone()
            .ready()
            .await?
            .send_request(stream_request()?, false)?;
        let response = response.await?;
        assert_eq!(response.status(), StatusCode::OK);

        shutdown_tx.send(ShutdownGuard::default())?;
        // Each round trip gives the server a turn; bounded so that a server
        // that never sends GOAWAY fails here instead of hanging.
        let refused = timeout(Duration::from_secs(10), async {
            loop {
                ping_pong.ping(h2::Ping::opaque()).await?;
                let opened = match client.clone().ready().await {
                    Ok(mut ready) => ready.send_request(stream_request().unwrap(), true),
                    Err(err) => Err(err),
                };
                if let Err(err) = opened {
                    return Ok::<_, h2::Error>(err);
                }
            }
        })
        .await
        .map_err(|_| "the connection was not told to go away")??;
        assert!(refused.is_go_away() && refused.is_remote(), "{refused:?}");

        open.send_data(Default::default(), true)?;
        let mut body = response.into_body();
        while let Some(data) = body.data().await {
            data?;
        }
        let trailers = body.trailers().await?.ok_or("no trailers")?;
        assert_eq!(
            trailers.get("grpc-status").map(|status| status.as_bytes()),
            Some(&b"0"[..])
        );
        // With its last stream done the connection closes, and the listener
        // takes no new one.
        let _closed = timeout(Duration::from_secs(10), closed_rx).await??;
        let refused = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect_err("a new connection was taken after shutdown");
        assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
        Ok(())
    }

    // A process that serves only build events, the shape of a gateway, still
    // runs once its listener has gone away and its spool is written, so the
    // signal handler can export the metrics and exit the process itself.
    #[nativelink_test]
    async fn a_build_event_only_server_runs_until_the_process_exits()
    -> Result<(), Box<dyn core::error::Error>> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let port = get_ephemeral_port()?;
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [ {{ name: "SEGMENTS", memory: {{}} }} ],
                servers: [{{
                    name: "bep",
                    listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    services: {{ experimental_bep: {{ segments: {{ store: "SEGMENTS" }} }} }},
                }}],
            }}"#
        ))?;
        let server = build_server(config, shutdown_tx.clone(), scheduler_shutdown_tx).await?;
        let serving = background_spawn!("server", try_join_all(server.root_futures));

        // As the binary does on SIGTERM, up to where it exports the metrics.
        let mut binary_guard = ShutdownGuard::default();
        shutdown_tx.send(binary_guard.clone())?;
        binary_guard
            .wait_for(nativelink_util::shutdown_guard::Priority::P0)
            .await;
        timeout(Duration::from_secs(10), async {
            while TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "the listener did not close")?;
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        assert!(
            !serving.is_finished(),
            "the server's futures all ended, which lets main drop the runtime before the exit"
        );
        Ok(())
    }

    // A listener that serves workers as well as build events stays open at
    // shutdown: a draining worker may need a new connection to report back.
    // A listener of build events alone, beside it, closes.
    #[nativelink_test]
    async fn a_build_event_listener_that_also_serves_workers_stays_open_at_shutdown()
    -> Result<(), Box<dyn core::error::Error>> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let (shared, alone) = (get_ephemeral_port()?, get_ephemeral_port()?);
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [ {{ name: "KEYS", memory: {{}} }} ],
                schedulers: [ {{ name: "MAIN", simple: {{}} }} ],
                servers: [
                    {{
                        name: "shared",
                        listener: {{ http: {{ socket_address: "127.0.0.1:{shared}" }} }},
                        services: {{
                            experimental_bep: {{ store: "KEYS" }},
                            worker_api: {{ scheduler: "MAIN" }},
                        }},
                    }},
                    {{
                        name: "alone",
                        listener: {{ http: {{ socket_address: "127.0.0.1:{alone}" }} }},
                        services: {{ experimental_bep: {{ store: "KEYS" }} }},
                    }},
                ],
            }}"#
        ))?;
        let server = build_server(config, shutdown_tx.clone(), scheduler_shutdown_tx).await?;
        let _serving = background_spawn!("server", try_join_all(server.root_futures));

        shutdown_tx.send(ShutdownGuard::default())?;
        timeout(Duration::from_secs(10), async {
            while TcpStream::connect(("127.0.0.1", alone)).await.is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "the build event listener did not close")?;
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        // Still accepting, and still serving what it accepts.
        let (client, connection) =
            h2::client::handshake(TcpStream::connect(("127.0.0.1", shared)).await?).await?;
        let _connection = background_spawn!("client_connection", connection);
        let (response, _body) = client.ready().await?.send_request(
            hyper::Request::post(format!(
                "http://127.0.0.1:{shared}/google.devtools.build.v1.PublishBuildEvent/PublishBuildToolEventStream"
            ))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(())?,
            false,
        )?;
        assert_eq!(response.await?.status(), StatusCode::OK);
        Ok(())
    }

    // A connection that has sent nothing yet when its listener goes away is
    // cancelled by the go-away. That is the go-away working, not a failure.
    #[nativelink_test]
    async fn a_connection_cancelled_by_the_go_away_is_not_an_error()
    -> Result<(), Box<dyn core::error::Error>> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let port = get_ephemeral_port()?;
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [ {{ name: "SEGMENTS", memory: {{}} }} ],
                servers: [{{
                    name: "bep",
                    listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    services: {{ experimental_bep: {{ segments: {{ store: "SEGMENTS" }} }} }},
                }}],
            }}"#
        ))?;
        let server = build_server(config, shutdown_tx.clone(), scheduler_shutdown_tx).await?;
        let _serving = background_spawn!("server", try_join_all(server.root_futures));

        let _silent = TcpStream::connect(("127.0.0.1", port)).await?;
        timeout(Duration::from_secs(10), async {
            while !logs_contain("Client connected") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "the connection was not accepted")?;
        shutdown_tx.send(ShutdownGuard::default())?;
        timeout(Duration::from_secs(10), async {
            while !logs_contain("before its first request")
                && !logs_contain("Failed running service")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "the connection was not closed")?;
        assert!(!logs_contain("Failed running service"));
        Ok(())
    }

    /// A server with `store` as `STORE` and a memory store as `MEMORY`,
    /// serving `services`.
    async fn build_server_with(store: &str, services: &str) -> Result<Server, Error> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let port = get_ephemeral_port()?;
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [ {{ name: "STORE", {store} }}, {{ name: "MEMORY", memory: {{}} }} ],
                servers: [{{
                    name: "main",
                    listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    services: {services},
                }}],
            }}"#
        ))?;
        build_server(config, shutdown_tx, scheduler_shutdown_tx).await
    }

    // A store only telemetry uses that cannot be built (Azure with workload
    // identity and no federated environment) does not stop the process: the
    // builds it serves never wait on telemetry. A store anything else uses
    // still has to build.
    #[nativelink_test]
    async fn only_a_telemetry_store_that_cannot_be_built_lets_the_process_start() {
        let azure = r#"experimental_cloud_object_store: {
            provider: "azure", account_name: "telemetry", container: "segments"
        }"#;
        build_server_with(
            azure,
            r#"{ experimental_bep: { segments: { store: "STORE" } } }"#,
        )
        .await
        .expect("the process did not start without its telemetry store");

        let Err(err) = build_server_with(
            azure,
            r#"{ experimental_bep: { store: "STORE", segments: { store: "STORE" } } }"#,
        )
        .await
        else {
            panic!("a store build events are written to before the acknowledgement was deferred");
        };
        assert!(
            err.to_string().contains("Failed to create store 'STORE'"),
            "{err}"
        );

        // A name that only contains the telemetry store's name is another
        // store: the comparison is of whole names.
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let port = get_ephemeral_port().unwrap();
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [ {{ name: "STORE", {azure} }}, {{ name: "STORE_KEYS", memory: {{}} }} ],
                servers: [{{
                    name: "main",
                    listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    services: {{ experimental_bep: {{ store: "STORE_KEYS", segments: {{ store: "STORE" }} }} }},
                }}],
            }}"#
        ))
        .unwrap();
        build_server(config, shutdown_tx, scheduler_shutdown_tx)
            .await
            .expect("a longer name holding the store's name counted as a use of it");

        // A pointer store that cannot be built leaves the segments unannounced.
        build_server_with(
            azure,
            r#"{ experimental_bep: { segments: { store: "MEMORY", pointers: "STORE" } } }"#,
        )
        .await
        .expect("the process did not start without its pointer store");
    }

    /// A server publishing origin events as `origin` says and serving build
    /// events as `bep` says.
    async fn build_server_with_origin(origin: &str, bep: &str) -> Result<Server, Error> {
        let (scheduler_shutdown_tx, _scheduler_shutdown_rx) = oneshot::channel();
        let (shutdown_tx, _) = broadcast::channel::<ShutdownGuard>(1);
        let port = get_ephemeral_port()?;
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [
                    {{ name: "KEYS", memory: {{}} }},
                    {{ name: "SEGMENTS", memory: {{}} }},
                    {{ name: "OTHER_SEGMENTS", memory: {{}} }},
                ],
                experimental_origin_events: {{ publisher: {origin} }},
                servers: [{{
                    name: "bep",
                    listener: {{ http: {{ socket_address: "127.0.0.1:{port}" }} }},
                    services: {{ experimental_bep: {bep} }},
                }}],
            }}"#
        ))?;
        build_server(config, shutdown_tx, scheduler_shutdown_tx).await
    }

    // Origin events sealed into segments share the process's one spool with
    // the build events: one task drains both, from one byte budget.
    #[nativelink_test]
    async fn origin_events_and_build_events_share_one_spool() -> Result<(), Error> {
        let keys = r#"{ store: "KEYS" }"#;
        let segments = r#"{ segments: { store: "SEGMENTS" } }"#;
        let without = build_server_with_origin(keys, keys)
            .await?
            .root_futures
            .len();
        let both = build_server_with_origin(segments, segments)
            .await?
            .root_futures
            .len();
        assert_eq!(both, without + 1, "one sealer for both");

        let other = r#"{ segments: { store: "OTHER_SEGMENTS" } }"#;
        let Err(err) = build_server_with_origin(other, segments).await else {
            panic!("two spools in one process were accepted");
        };
        assert!(
            err.to_string().contains("must name the same 'segments'"),
            "{err}"
        );

        for publisher in [
            "{}",
            r#"{ store: "KEYS", segments: { store: "SEGMENTS" } }"#,
        ] {
            let Err(err) = build_server_with_origin(publisher, keys).await else {
                panic!("{publisher} was accepted");
            };
            assert!(
                err.to_string()
                    .contains("exactly one of 'store' and 'segments'"),
                "{err}"
            );
        }
        Ok(())
    }

    // The deferred store is built after the server is: the caller's handle
    // on the store manager is gone by then, and the build still happens.
    #[nativelink_test]
    async fn a_deferred_store_is_built_after_its_callers_manager_is_gone() -> Result<(), Error> {
        let store_manager = Arc::new(StoreManager::new());
        let build = deferred_build(
            nativelink_config::stores::StoreSpec::Memory(Default::default()),
            &store_manager,
        );
        drop(store_manager);
        build().await?;
        Ok(())
    }

    #[nativelink_test]
    async fn bep_listeners_naming_different_segments_are_refused() {
        let Err(err) = build_server_with_bep(
            r#"{ segments: { store: "SEGMENTS" } }"#,
            r#"{ segments: { store: "OTHER_SEGMENTS" } }"#,
        )
        .await
        else {
            panic!("two spools in one process were accepted");
        };
        assert_eq!(err.code, Code::InvalidArgument);
        assert!(
            err.to_string().contains("must name the same 'segments'"),
            "{err}"
        );
    }
}
