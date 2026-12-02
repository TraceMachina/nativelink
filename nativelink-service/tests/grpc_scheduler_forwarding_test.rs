// Copyright 2025 Trace Machina, Inc. All rights reserved.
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

//! A `grpc` scheduler in front of an in-process `ExecutionServer`: Execute,
//! `WaitExecution` and `GetCapabilities` reach the upstream with the client's
//! identity and nominated headers, and the operation name Execute hands back
//! resolves again on `WaitExecution`.

use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::{Future, Stream, StreamExt, future, stream};
use hyper_util::rt::TokioIo;
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use nativelink_config::cas_server::{ExecutionConfig, WithInstanceName};
use nativelink_config::schedulers::GrpcSpec;
use nativelink_config::stores::{GrpcEndpoint, MemorySpec, Retry, StoreSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::{MetricsComponent, RootMetricsComponent};
use nativelink_proto::build::bazel::remote::execution::v2::capabilities_server::{
    Capabilities, CapabilitiesServer,
};
use nativelink_proto::build::bazel::remote::execution::v2::execution_server::{
    Execution, ExecutionServer as UpstreamExecutionServer,
};
use nativelink_proto::build::bazel::remote::execution::v2::{
    Action, Command, ExecuteRequest, ExecutionCapabilities, GetCapabilitiesRequest,
    ServerCapabilities, WaitExecutionRequest, digest_function,
};
use nativelink_proto::google::longrunning::Operation;
use nativelink_scheduler::grpc_scheduler::GrpcScheduler;
use nativelink_scheduler::known_platform_property_provider::KnownPlatformPropertyProvider;
use nativelink_service::execution_server::ExecutionServer;
use nativelink_store::ac_utils::serialize_and_upload_message;
use nativelink_store::default_store_factory::store_factory;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, ActionState, OperationId,
};
use nativelink_util::background_spawn;
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::leadership::not_leader;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ActionStateResultStream, ClientStateManager, OperationFilter,
};
use nativelink_util::origin_event::OriginMetadata;
use nativelink_util::store_trait::StoreLike;
use nativelink_util::telemetry::{ClientHeaders, OtlpLayer, init_propagator};
use opentelemetry::KeyValue;
use opentelemetry::baggage::BaggageExt;
use opentelemetry::context::{Context, FutureExt};
use opentelemetry_semantic_conventions::attribute::ENDUSER_ID;
use parking_lot::Mutex;
use tonic::{Request, Response, Status};

const INSTANCE_NAME: &str = "main";
const UPSTREAM_OPERATION_ID: &str = "op-1";
const IDENTITY: &str = "alice";
const TOKEN: &str = "Bearer token";

/// What the upstream saw on one call, read from the context the server's
/// middleware built out of the request headers.
#[derive(Debug)]
struct Seen {
    rpc: &'static str,
    identity: Option<String>,
    authorization: Option<String>,
}

fn observe(rpc: &'static str) -> Seen {
    let context = Context::current();
    Seen {
        rpc,
        identity: context
            .baggage()
            .get(ENDUSER_ID)
            .map(|value| value.as_str().to_string()),
        authorization: context
            .get::<ClientHeaders>()
            .and_then(|headers| headers.0.get("authorization").cloned()),
    }
}

/// Holds an action queued forever: the first `changed` hands out the queued
/// state, later ones never resolve, as a scheduler with no free worker. With
/// `lost` the later ones fail instead, as a scheduler that went away.
struct QueuedForever {
    state: Arc<ActionState>,
    reported: bool,
    lost: bool,
}

#[async_trait]
impl ActionStateResult for QueuedForever {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        Ok((self.state.clone(), None))
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        if !self.reported {
            self.reported = true;
            return Ok((self.state.clone(), None));
        }
        if self.lost {
            return Err(make_err!(Code::Internal, "the scheduler went away"));
        }
        future::pending().await
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        Err(make_err!(Code::Unimplemented, "not needed here"))
    }
}

/// The upstream's scheduler. It records every call with what the context
/// carried and keeps the one action it is given queued.
#[derive(Debug, Default, MetricsComponent)]
struct RecordingScheduler {
    seen: Mutex<Vec<Seen>>,
    queued: Mutex<Option<Arc<ActionState>>>,
    /// Ends every operation's stream with an error after its queued state.
    lose_after_queued: bool,
}

impl RootMetricsComponent for RecordingScheduler {}

#[async_trait]
impl ClientStateManager for RecordingScheduler {
    async fn add_action(
        &self,
        _client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
    ) -> Result<Box<dyn ActionStateResult>, Error> {
        self.seen.lock().push(observe("add_action"));
        let state = Arc::new(ActionState {
            client_operation_id: OperationId::from(UPSTREAM_OPERATION_ID),
            stage: ActionStage::Queued,
            action_digest: action_info.digest(),
            last_transition_timestamp: SystemTime::now(),
        });
        *self.queued.lock() = Some(state.clone());
        Ok(Box::new(QueuedForever {
            state,
            reported: false,
            lost: self.lose_after_queued,
        }))
    }

    async fn filter_operations<'a>(
        &'a self,
        filter: OperationFilter,
    ) -> Result<ActionStateResultStream<'a>, Error> {
        self.seen.lock().push(observe("filter_operations"));
        let state = self.queued.lock().clone();
        let Some(state) = state.filter(|state| {
            filter.client_operation_id.as_ref() == Some(&state.client_operation_id)
        }) else {
            return Ok(stream::empty().boxed());
        };
        let result: Box<dyn ActionStateResult> = Box::new(QueuedForever {
            state,
            reported: false,
            lost: self.lose_after_queued,
        });
        Ok(stream::once(async move { result }).boxed())
    }
}

#[async_trait]
impl KnownPlatformPropertyProvider for RecordingScheduler {
    async fn get_known_properties(&self, _instance_name: &str) -> Result<Vec<String>, Error> {
        Ok(vec!["cpu_count".to_string()])
    }
}

/// A capabilities service that records the call. The real one asks its
/// scheduler at construction, not per request, so it would see no context.
#[derive(Clone)]
struct RecordingCapabilities(Arc<RecordingScheduler>);

#[tonic::async_trait]
impl Capabilities for RecordingCapabilities {
    async fn get_capabilities(
        &self,
        _request: Request<GetCapabilitiesRequest>,
    ) -> Result<Response<ServerCapabilities>, Status> {
        self.0.seen.lock().push(observe("get_capabilities"));
        Ok(Response::new(ServerCapabilities {
            execution_capabilities: Some(ExecutionCapabilities {
                supported_node_properties: vec!["cpu_count".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        }))
    }
}

#[derive(Clone)]
struct Executor;

impl<F> hyper::rt::Executor<F> for Executor
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn execute(&self, fut: F) {
        background_spawn!("test_executor", fut);
    }
}

fn make_execution_server(
    store_manager: &StoreManager,
    scheduler: Arc<dyn KnownPlatformPropertyProvider>,
) -> Result<ExecutionServer, Error> {
    ExecutionServer::new(
        &[WithInstanceName {
            instance_name: INSTANCE_NAME.to_string(),
            config: ExecutionConfig {
                experimental_buck2_invocation_isolation: false,
                execute_stream_heartbeat_s: 0,
                cas_store: "main_cas".to_string(),
                scheduler: "scheduler".to_string(),
            },
        }],
        &HashMap::from([("scheduler".to_string(), scheduler)]),
        store_manager,
    )
}

/// Serves the upstream the way the binary does: behind the OTLP middleware,
/// which turns the request headers into the context the handlers read.
async fn serve_upstream(
    store_manager: &StoreManager,
    scheduler: Arc<RecordingScheduler>,
) -> Result<u16, Error> {
    let execution_server = make_execution_server(store_manager, scheduler.clone())?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let router = tonic::service::Routes::new(execution_server.into_service())
        .add_service(CapabilitiesServer::new(RecordingCapabilities(scheduler)))
        .into_axum_router()
        .layer(OtlpLayer::new(false));
    let service = TowerToHyperService::new(router);
    background_spawn!("upstream_accept", async move {
        while let Ok((stream, _)) = listener.accept().await {
            let service = service.clone();
            background_spawn!("upstream_conn", async move {
                drop(
                    auto::Builder::new(Executor)
                        .serve_connection(TokioIo::new(stream), service)
                        .await,
                );
            });
        }
    });
    Ok(port)
}

#[nativelink_test]
async fn grpc_scheduler_forwards_the_client_and_resolves_its_operation() -> Result<(), Error> {
    init_propagator();
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "main_cas",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = serialize_and_upload_message(
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;

    let upstream = Arc::new(RecordingScheduler::default());
    let port = serve_upstream(&store_manager, upstream.clone()).await?;
    let scheduler = Arc::new(GrpcScheduler::new(&GrpcSpec {
        endpoint: GrpcEndpoint {
            address: format!("http://127.0.0.1:{port}"),
            tls_config: None,
            concurrency_limit: None,
            connect_timeout_s: 0,
            tcp_keepalive_s: 0,
            http2_keepalive_interval_s: 0,
            http2_keepalive_timeout_s: 0,
        },
        retry: Retry::default(),
        max_concurrent_requests: 0,
        connections_per_endpoint: 0,
        // Mixed case on purpose, header names are case-insensitive.
        forward_headers: vec!["Authorization".to_string()],
    })?);
    let front = make_execution_server(&store_manager, scheduler.clone())?;

    // The context the OTLP middleware would have built for the client's call.
    let client = Context::current_with_baggage(vec![KeyValue::new(ENDUSER_ID, IDENTITY)])
        .with_value(ClientHeaders(Arc::new(HashMap::from([(
            "authorization".to_string(),
            TOKEN.to_string(),
        )]))));

    let known = scheduler
        .get_known_properties(INSTANCE_NAME)
        .with_context(client.clone())
        .await?;
    assert_eq!(known, ["cpu_count"]);

    let mut execute_stream = front
        .execute(Request::new(ExecuteRequest {
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: digest_function::Value::Sha256.into(),
            skip_cache_lookup: false,
            action_digest: Some(action_digest.into()),
            execution_policy: None,
            results_cache_policy: None,
            ..Default::default()
        }))
        .with_context(client.clone())
        .await?
        .into_inner();
    let started = execute_stream
        .next()
        .await
        .expect("Execute streams the queued operation")?;
    assert_eq!(
        started.name,
        format!("{INSTANCE_NAME}/{INSTANCE_NAME}/{UPSTREAM_OPERATION_ID}"),
        "the name carries the upstream's instance inside this server's"
    );
    assert!(!started.done);

    let mut wait_stream = front
        .wait_execution(Request::new(WaitExecutionRequest {
            name: started.name.clone(),
        }))
        .with_context(client)
        .await?
        .into_inner();
    let resumed = wait_stream
        .next()
        .await
        .expect("WaitExecution streams the same operation")?;
    assert_eq!(resumed.name, started.name);
    assert!(!resumed.done);
    assert_eq!(resumed.metadata, started.metadata);

    let seen = upstream.seen.lock();
    assert_eq!(
        seen.iter().map(|call| call.rpc).collect::<Vec<_>>(),
        ["get_capabilities", "add_action", "filter_operations"]
    );
    for call in seen.iter() {
        assert_eq!(call.identity.as_deref(), Some(IDENTITY), "{call:?}");
        assert_eq!(call.authorization.as_deref(), Some(TOKEN), "{call:?}");
    }
    Ok(())
}

/// TRA-2102: when the upstream scheduler goes away mid-operation, the client
/// of the forwarding server is told `Unavailable`, which it retries, not
/// `Internal`, which it does not.
#[nativelink_test]
async fn grpc_scheduler_reports_a_lost_upstream_as_unavailable() -> Result<(), Error> {
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "main_cas",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = serialize_and_upload_message(
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;

    let upstream = Arc::new(RecordingScheduler {
        lose_after_queued: true,
        ..RecordingScheduler::default()
    });
    let port = serve_upstream(&store_manager, upstream).await?;
    let scheduler = Arc::new(
        GrpcScheduler::new(&GrpcSpec {
            endpoint: GrpcEndpoint {
                address: format!("http://127.0.0.1:{port}"),
                tls_config: None,
                concurrency_limit: None,
                connect_timeout_s: 0,
                tcp_keepalive_s: 0,
                http2_keepalive_interval_s: 0,
                http2_keepalive_timeout_s: 0,
            },
            retry: Retry::default(),
            max_concurrent_requests: 0,
            connections_per_endpoint: 0,
            forward_headers: vec![],
        })?
        // As once the window to subscribe again in has passed.
        .with_resubscribe_window(Duration::ZERO),
    );
    let front = make_execution_server(&store_manager, scheduler)?;

    let mut execute_stream = front
        .execute(Request::new(ExecuteRequest {
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: digest_function::Value::Sha256.into(),
            action_digest: Some(action_digest.into()),
            ..Default::default()
        }))
        .await?
        .into_inner();
    let queued = execute_stream
        .next()
        .await
        .expect("Execute streams the queued operation")?;
    assert!(!queued.done);

    let lost = execute_stream
        .next()
        .await
        .expect("the stream reports the loss before it ends");
    let status = lost.expect_err("the upstream went away");
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    Ok(())
}

/// How a scripted upstream ends an operation's stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    /// Sends the result, then ends the stream.
    ResultThenEnd,
    /// Sends the result and keeps the stream open.
    ResultThenHold,
    /// Ends the stream before any result.
    EndBeforeResult,
    /// Drops the connection before any result, once the client has read the
    /// operation's first message.
    ResetBeforeResult,
}

type OperationStream = Pin<Box<dyn Stream<Item = Result<Operation, Status>> + Send>>;

/// An upstream that answers Execute and `WaitExecution` alike: the operation
/// queued, then executing, then ending as `ending` says.
struct ScriptedUpstream {
    ending: Ending,
    action_digest: DigestInfo,
    /// The upstream's connections, so a reset can drop them.
    connections: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
    /// Notified when the client has read a message, for the reset.
    client_read: Arc<tokio::sync::Notify>,
    /// Answered as a scheduler standby answers, before any is served.
    refusals: Arc<core::sync::atomic::AtomicU32>,
}

impl ScriptedUpstream {
    fn operations(&self) -> OperationStream {
        let operation = |stage| {
            ActionState {
                client_operation_id: OperationId::from(UPSTREAM_OPERATION_ID),
                stage,
                action_digest: self.action_digest,
                last_transition_timestamp: SystemTime::now(),
            }
            .as_operation(OperationId::from(UPSTREAM_OPERATION_ID))
        };
        let mut operations = vec![
            operation(ActionStage::Queued),
            operation(ActionStage::Executing),
        ];
        if matches!(self.ending, Ending::ResultThenEnd | Ending::ResultThenHold) {
            operations.push(operation(ActionStage::Completed(ActionResult::default())));
        }
        let ending = self.ending;
        let connections = self.connections.clone();
        let client_read = self.client_read.clone();
        let after = stream::once(async move {
            match ending {
                Ending::ResultThenEnd | Ending::EndBeforeResult => None,
                Ending::ResultThenHold => future::pending().await,
                Ending::ResetBeforeResult => {
                    client_read.notified().await;
                    for connection in connections.lock().drain(..) {
                        connection.abort();
                    }
                    future::pending().await
                }
            }
        })
        .filter_map(future::ready);
        Box::pin(stream::iter(operations.into_iter().map(Ok)).chain(after))
    }
}

#[tonic::async_trait]
impl Execution for ScriptedUpstream {
    type ExecuteStream = OperationStream;
    type WaitExecutionStream = OperationStream;

    async fn execute(
        &self,
        _request: Request<ExecuteRequest>,
    ) -> Result<Response<Self::ExecuteStream>, Status> {
        let refused = self
            .refusals
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if refused {
            return Err(not_leader().into());
        }
        Ok(Response::new(self.operations()))
    }

    async fn wait_execution(
        &self,
        _request: Request<WaitExecutionRequest>,
    ) -> Result<Response<Self::WaitExecutionStream>, Status> {
        Ok(Response::new(self.operations()))
    }
}

/// Serves `upstream` on a port of its own, keeping each connection's task so
/// a reset can drop it.
async fn serve_scripted_upstream(upstream: ScriptedUpstream) -> Result<u16, Error> {
    let connections = upstream.connections.clone();
    serve_execution(upstream, connections).await
}

/// Serves an upstream Execution service on a port of its own, adding each
/// connection's task to `connections`.
async fn serve_execution(
    upstream: impl Execution,
    connections: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
) -> Result<u16, Error> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let router = tonic::service::Routes::new(UpstreamExecutionServer::new(upstream))
        .add_service(CapabilitiesServer::new(RecordingCapabilities(Arc::new(
            RecordingScheduler::default(),
        ))))
        .into_axum_router();
    let service = TowerToHyperService::new(router);
    background_spawn!("scripted_upstream_accept", async move {
        while let Ok((stream, _)) = listener.accept().await {
            let service = service.clone();
            let connection = background_spawn!("scripted_upstream_conn", async move {
                drop(
                    auto::Builder::new(Executor)
                        .serve_connection(TokioIo::new(stream), service)
                        .await,
                );
            });
            connections.lock().push(connection.abort_handle());
        }
    });
    Ok(port)
}

/// However the upstream scheduler ends an operation's stream, the client of
/// the forwarding server is never left waiting. A result ends the client's
/// stream, even while the upstream holds its own open; an upstream that
/// ends or drops before a result ends it with `Unavailable`, which Bazel
/// retries.
#[nativelink_test]
async fn grpc_scheduler_ends_the_client_stream_however_the_upstream_ends() -> Result<(), Error> {
    const BOUND: Duration = Duration::from_secs(10);
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "main_cas",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = serialize_and_upload_message(
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;

    for ending in [
        Ending::ResultThenEnd,
        Ending::ResultThenHold,
        Ending::EndBeforeResult,
        Ending::ResetBeforeResult,
    ] {
        for wait_execution in [false, true] {
            let case = format!("{ending:?}, wait_execution {wait_execution}");
            let client_read = Arc::new(tokio::sync::Notify::new());
            let port = serve_scripted_upstream(ScriptedUpstream {
                ending,
                action_digest,
                connections: Arc::default(),
                client_read: client_read.clone(),
                refusals: Arc::default(),
            })
            .await?;
            let scheduler = Arc::new(
                GrpcScheduler::new(&GrpcSpec {
                    endpoint: GrpcEndpoint {
                        address: format!("http://127.0.0.1:{port}"),
                        tls_config: None,
                        concurrency_limit: None,
                        connect_timeout_s: 0,
                        tcp_keepalive_s: 0,
                        http2_keepalive_interval_s: 0,
                        http2_keepalive_timeout_s: 0,
                    },
                    retry: Retry::default(),
                    max_concurrent_requests: 0,
                    connections_per_endpoint: 0,
                    forward_headers: vec![],
                })?
                // As once the window to subscribe again in has passed.
                .with_resubscribe_window(Duration::ZERO),
            );
            let front = make_execution_server(&store_manager, scheduler)?;
            let mut client_stream = if wait_execution {
                front
                    .wait_execution(Request::new(WaitExecutionRequest {
                        name: format!("{INSTANCE_NAME}/{INSTANCE_NAME}/{UPSTREAM_OPERATION_ID}"),
                    }))
                    .await?
                    .into_inner()
                    .boxed()
            } else {
                front
                    .execute(Request::new(ExecuteRequest {
                        instance_name: INSTANCE_NAME.to_string(),
                        digest_function: digest_function::Value::Sha256.into(),
                        action_digest: Some(action_digest.into()),
                        ..Default::default()
                    }))
                    .await?
                    .into_inner()
                    .boxed()
            };

            // Read the client's stream to its end, each message within the
            // bound.
            let mut done = false;
            let mut ended_with = None;
            loop {
                let next = tokio::time::timeout(BOUND, client_stream.next())
                    .await
                    .unwrap_or_else(|_| panic!("{case}: the client's stream hung"));
                match next {
                    None => break,
                    Some(Ok(operation)) => {
                        assert!(!done, "{case}: a message after the done one");
                        done = operation.done;
                        client_read.notify_one();
                    }
                    Some(Err(status)) => {
                        ended_with = Some(status.code());
                        break;
                    }
                }
            }
            if matches!(ending, Ending::ResultThenEnd | Ending::ResultThenHold) {
                assert!(done, "{case}: the client never got its result");
                assert_eq!(ended_with, None, "{case}: the stream ended with an error");
            } else {
                assert!(!done, "{case}: a result the upstream never sent");
                assert_eq!(
                    ended_with,
                    Some(Code::Unavailable),
                    "{case}: the client must be told to retry"
                );
            }
        }
    }
    Ok(())
}

/// An upstream that refuses its first calls as unavailable, as one that is
/// restarting does, then answers with an operation queued and completed.
/// The calls before those it never answers at all.
struct RefusingUpstream {
    refusals_left: AtomicUsize,
    unanswered_left: AtomicUsize,
    action_digest: DigestInfo,
}

impl RefusingUpstream {
    async fn maybe_never_answer(&self) {
        let unanswered =
            self.unanswered_left
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                });
        if unanswered.is_ok() {
            future::pending::<()>().await;
        }
    }

    fn answer(&self) -> Result<Response<OperationStream>, Status> {
        let refused = self
            .refusals_left
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            });
        if refused.is_ok() {
            return Err(Status::unavailable("the upstream is restarting"));
        }
        let operation = |stage| {
            ActionState {
                client_operation_id: OperationId::from(UPSTREAM_OPERATION_ID),
                stage,
                action_digest: self.action_digest,
                last_transition_timestamp: SystemTime::now(),
            }
            .as_operation(OperationId::from(UPSTREAM_OPERATION_ID))
        };
        Ok(Response::new(Box::pin(stream::iter(
            [
                operation(ActionStage::Queued),
                operation(ActionStage::Completed(ActionResult::default())),
            ]
            .map(Ok),
        ))))
    }
}

#[tonic::async_trait]
impl Execution for RefusingUpstream {
    type ExecuteStream = OperationStream;
    type WaitExecutionStream = OperationStream;

    async fn execute(
        &self,
        _request: Request<ExecuteRequest>,
    ) -> Result<Response<Self::ExecuteStream>, Status> {
        self.maybe_never_answer().await;
        self.answer()
    }

    async fn wait_execution(
        &self,
        _request: Request<WaitExecutionRequest>,
    ) -> Result<Response<Self::WaitExecutionStream>, Status> {
        self.maybe_never_answer().await;
        self.answer()
    }
}

/// An upstream scheduler that refuses a call is asked again, up to the
/// configured retries, and the client never hears of it. Past them the
/// client is told something it acts on: an Execute fails as unavailable,
/// which it retries, and a `WaitExecution` finds no operation, which sends
/// it back to Execute.
#[nativelink_test]
async fn grpc_scheduler_asks_an_upstream_that_refused_again_within_its_retries() -> Result<(), Error>
{
    const RETRIES: usize = 3;
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "main_cas",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = serialize_and_upload_message(
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;

    for wait_execution in [false, true] {
        // One client meets every refusal; sixteen at once share them.
        for (refusals, clients) in [
            (0, 1),
            (RETRIES - 1, 1),
            (RETRIES, 1),
            (RETRIES, 16),
            (RETRIES + 1, 1),
        ] {
            let case =
                format!("wait_execution {wait_execution}, {refusals} refusals, {clients} clients");
            let port = serve_execution(
                RefusingUpstream {
                    refusals_left: AtomicUsize::new(refusals),
                    unanswered_left: AtomicUsize::new(0),
                    action_digest,
                },
                Arc::default(),
            )
            .await?;
            let scheduler = Arc::new(GrpcScheduler::new_with_jitter(
                &GrpcSpec {
                    endpoint: GrpcEndpoint {
                        address: format!("http://127.0.0.1:{port}"),
                        tls_config: None,
                        concurrency_limit: None,
                        connect_timeout_s: 0,
                        tcp_keepalive_s: 0,
                        http2_keepalive_interval_s: 0,
                        http2_keepalive_timeout_s: 0,
                    },
                    // No wait between attempts.
                    retry: Retry {
                        max_retries: RETRIES,
                        delay: 0.0,
                        ..Retry::default()
                    },
                    max_concurrent_requests: 0,
                    connections_per_endpoint: 0,
                    forward_headers: vec![],
                },
                Arc::new(|delay| delay),
            )?);
            let front = make_execution_server(&store_manager, scheduler)?;

            let one_client = || async {
                let mut operations = if wait_execution {
                    front
                        .wait_execution(Request::new(WaitExecutionRequest {
                            name: format!(
                                "{INSTANCE_NAME}/{INSTANCE_NAME}/{UPSTREAM_OPERATION_ID}"
                            ),
                        }))
                        .await?
                        .into_inner()
                        .boxed()
                } else {
                    front
                        .execute(Request::new(ExecuteRequest {
                            instance_name: INSTANCE_NAME.to_string(),
                            digest_function: digest_function::Value::Sha256.into(),
                            action_digest: Some(action_digest.into()),
                            ..Default::default()
                        }))
                        .await?
                        .into_inner()
                        .boxed()
                };
                let mut done = false;
                while let Some(operation) = operations.next().await {
                    done = operation?.done;
                }
                Ok::<_, Status>(done)
            };
            let outcomes = tokio::time::timeout(
                Duration::from_secs(30),
                future::join_all((0..clients).map(|_| one_client())),
            )
            .await
            .unwrap_or_else(|_| panic!("{case}: a client was left waiting"));
            for outcome in outcomes {
                if refusals <= RETRIES {
                    assert_eq!(outcome.map_err(|status| status.code()), Ok(true), "{case}");
                } else {
                    let expected = if wait_execution {
                        Code::NotFound
                    } else {
                        Code::Unavailable
                    };
                    assert_eq!(
                        outcome.map_err(|status| status.code()),
                        Err(expected),
                        "{case}"
                    );
                }
            }
        }
    }
    Ok(())
}

/// The upstream never answers the first call, as one stuck on its way in a
/// failover. The forwarding scheduler gives it up and calls again, so the
/// client's Execute, or its own `WaitExecution`, is answered and not left
/// waiting for good.
#[nativelink_test]
async fn a_call_the_upstream_never_answers_is_made_again() -> Result<(), Error> {
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "main_cas",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = serialize_and_upload_message(
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;

    for wait_execution in [false, true] {
        let port = serve_execution(
            RefusingUpstream {
                refusals_left: AtomicUsize::new(0),
                unanswered_left: AtomicUsize::new(1),
                action_digest,
            },
            Arc::default(),
        )
        .await?;
        let scheduler = Arc::new(
            GrpcScheduler::new_with_jitter(
                &GrpcSpec {
                    endpoint: GrpcEndpoint {
                        address: format!("http://127.0.0.1:{port}"),
                        tls_config: None,
                        concurrency_limit: None,
                        connect_timeout_s: 0,
                        tcp_keepalive_s: 0,
                        http2_keepalive_interval_s: 0,
                        http2_keepalive_timeout_s: 0,
                    },
                    retry: Retry {
                        max_retries: 1,
                        delay: 0.0,
                        ..Retry::default()
                    },
                    max_concurrent_requests: 0,
                    connections_per_endpoint: 0,
                    forward_headers: vec![],
                },
                Arc::new(|delay| delay),
            )?
            .with_answer_bound(Duration::from_millis(500)),
        );
        let front = make_execution_server(&store_manager, scheduler)?;
        let answered = tokio::time::timeout(Duration::from_secs(10), async {
            let mut operations = if wait_execution {
                front
                    .wait_execution(Request::new(WaitExecutionRequest {
                        name: format!("{INSTANCE_NAME}/{INSTANCE_NAME}/{UPSTREAM_OPERATION_ID}"),
                    }))
                    .await?
                    .into_inner()
                    .boxed()
            } else {
                front
                    .execute(Request::new(ExecuteRequest {
                        instance_name: INSTANCE_NAME.to_string(),
                        digest_function: digest_function::Value::Sha256.into(),
                        action_digest: Some(action_digest.into()),
                        ..Default::default()
                    }))
                    .await?
                    .into_inner()
                    .boxed()
            };
            let mut done = false;
            while let Some(operation) = operations.next().await {
                done = operation?.done;
            }
            Ok::<_, Status>(done)
        })
        .await
        .map_err(|_| {
            make_err!(
                Code::DeadlineExceeded,
                "wait_execution {wait_execution}: the client was left waiting"
            )
        })?;
        assert_eq!(
            answered.map_err(|status| status.code()),
            Ok(true),
            "wait_execution {wait_execution}"
        );
    }
    Ok(())
}

/// The upstream's first answers are a scheduler standby's. Each drops the
/// connection it came on, and the next try goes out at once on a new one:
/// a connection that stayed would reach the standby again, and the
/// configured retry delay, a minute here, would hold up every Execute.
#[nativelink_test]
async fn a_standby_answer_is_retried_at_once_on_a_new_connection() -> Result<(), Error> {
    const REFUSALS: u32 = 3;
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "main_cas",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = serialize_and_upload_message(
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let connections = Arc::new(Mutex::new(Vec::new()));
    let port = serve_scripted_upstream(ScriptedUpstream {
        ending: Ending::ResultThenEnd,
        action_digest,
        connections: connections.clone(),
        client_read: Arc::default(),
        refusals: Arc::new(core::sync::atomic::AtomicU32::new(REFUSALS)),
    })
    .await?;
    let scheduler = Arc::new(GrpcScheduler::new(&GrpcSpec {
        endpoint: GrpcEndpoint {
            address: format!("http://127.0.0.1:{port}"),
            tls_config: None,
            concurrency_limit: None,
            connect_timeout_s: 0,
            tcp_keepalive_s: 0,
            http2_keepalive_interval_s: 0,
            http2_keepalive_timeout_s: 0,
        },
        retry: Retry {
            max_retries: 1,
            delay: 60.0,
            ..Retry::default()
        },
        max_concurrent_requests: 0,
        connections_per_endpoint: 1,
        forward_headers: vec![],
    })?);
    let front = make_execution_server(&store_manager, scheduler)?;
    let executed = tokio::time::timeout(Duration::from_secs(10), async {
        let mut stream = front
            .execute(Request::new(ExecuteRequest {
                instance_name: INSTANCE_NAME.to_string(),
                digest_function: digest_function::Value::Sha256.into(),
                action_digest: Some(action_digest.into()),
                ..Default::default()
            }))
            .await?
            .into_inner();
        while let Some(operation) = stream.next().await {
            if operation?.done {
                return Ok::<_, Error>(true);
            }
        }
        Ok(false)
    })
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the retry waited out its delay"))??;
    assert!(executed, "the client never got its result");
    assert!(
        connections.lock().len() > REFUSALS as usize,
        "a standby's connection was kept: {} connections",
        connections.lock().len()
    );
    Ok(())
}

/// How the new leader answers `WaitExecution` once it leads.
#[derive(Clone, Copy)]
enum NewLeader {
    /// With the operation's end.
    Knows,
    /// It does not know the operation, as after a partition whose side
    /// kept it is resynced away.
    Lost,
    /// Its first call is never answered, as one stuck on the way during the
    /// failover's storm of reconnects; the calls after it are answered.
    MissesFirstCall,
}

/// An upstream that fails over mid-operation: its `Execute` stream ends as
/// not the leader once the operation executes, every call is answered not
/// the leader until `leader_from`, as through a crash failover, and then
/// the new leader answers `WaitExecution` as `new_leader` says.
struct FailoverUpstream {
    action_digest: DigestInfo,
    leader_from: tokio::time::Instant,
    waits: Arc<core::sync::atomic::AtomicU32>,
    new_leader: NewLeader,
    /// Calls the new leader has had.
    led: core::sync::atomic::AtomicU32,
}

impl FailoverUpstream {
    fn operation(&self, stage: ActionStage) -> Operation {
        ActionState {
            client_operation_id: OperationId::from(UPSTREAM_OPERATION_ID),
            stage,
            action_digest: self.action_digest,
            last_transition_timestamp: SystemTime::now(),
        }
        .as_operation(OperationId::from(UPSTREAM_OPERATION_ID))
    }
}

#[tonic::async_trait]
impl Execution for FailoverUpstream {
    type ExecuteStream = OperationStream;
    type WaitExecutionStream = OperationStream;

    async fn execute(
        &self,
        _request: Request<ExecuteRequest>,
    ) -> Result<Response<Self::ExecuteStream>, Status> {
        let operations = vec![
            Ok(self.operation(ActionStage::Queued)),
            Ok(self.operation(ActionStage::Executing)),
            Err(not_leader().into()),
        ];
        Ok(Response::new(Box::pin(stream::iter(operations))))
    }

    async fn wait_execution(
        &self,
        request: Request<WaitExecutionRequest>,
    ) -> Result<Response<Self::WaitExecutionStream>, Status> {
        self.waits.fetch_add(1, Ordering::AcqRel);
        assert_eq!(request.into_inner().name, UPSTREAM_OPERATION_ID);
        if tokio::time::Instant::now() < self.leader_from {
            return Err(not_leader().into());
        }
        let first = self.led.fetch_add(1, Ordering::AcqRel) == 0;
        match self.new_leader {
            NewLeader::Lost => return Err(Status::not_found("No such operation")),
            NewLeader::MissesFirstCall if first => future::pending().await,
            _ => {}
        }
        let operations = vec![
            Ok(self.operation(ActionStage::Executing)),
            Ok(self.operation(ActionStage::Completed(ActionResult::default()))),
        ];
        Ok(Response::new(Box::pin(stream::iter(operations))))
    }
}

/// The operation's end on a client stream that a failover cuts, after
/// `LEADERLESS` with no leader, and how many times the forwarding
/// scheduler asked the upstream for it again.
async fn through_a_failover(new_leader: NewLeader) -> Result<(Result<bool, Status>, u32), Error> {
    const LEADERLESS: Duration = Duration::from_millis(300);
    const WINDOW: Duration = Duration::from_secs(6);
    let store_manager = Arc::new(StoreManager::new());
    store_manager.add_store(
        "main_cas",
        store_factory(
            &StoreSpec::Memory(MemorySpec::default()),
            &store_manager,
            None,
        )
        .await?,
    )?;
    let cas_store = store_manager.get_store("main_cas").unwrap();
    let command_digest = serialize_and_upload_message(
        &Command::default(),
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let action_digest = serialize_and_upload_message(
        &Action {
            command_digest: Some(command_digest.into()),
            input_root_digest: Some(command_digest.into()),
            ..Default::default()
        },
        cas_store.as_pin(),
        &mut DigestHasherFunc::Sha256.hasher(),
    )
    .await?;
    let waits = Arc::new(core::sync::atomic::AtomicU32::new(0));
    let upstream = FailoverUpstream {
        action_digest,
        leader_from: tokio::time::Instant::now() + LEADERLESS,
        waits: waits.clone(),
        new_leader,
        led: core::sync::atomic::AtomicU32::new(0),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let service = TowerToHyperService::new(
        tonic::service::Routes::new(UpstreamExecutionServer::new(upstream)).into_axum_router(),
    );
    background_spawn!("failover_upstream_accept", async move {
        while let Ok((stream, _)) = listener.accept().await {
            let service = service.clone();
            background_spawn!("failover_upstream_conn", async move {
                drop(
                    auto::Builder::new(Executor)
                        .serve_connection(TokioIo::new(stream), service)
                        .await,
                );
            });
        }
    });
    let scheduler = Arc::new(
        GrpcScheduler::new(&GrpcSpec {
            endpoint: GrpcEndpoint {
                address: format!("http://127.0.0.1:{port}"),
                tls_config: None,
                concurrency_limit: None,
                connect_timeout_s: 0,
                tcp_keepalive_s: 0,
                http2_keepalive_interval_s: 0,
                http2_keepalive_timeout_s: 0,
            },
            retry: Retry::default(),
            max_concurrent_requests: 0,
            connections_per_endpoint: 0,
            forward_headers: vec![],
        })?
        .with_resubscribe_window(WINDOW),
    );
    let front = make_execution_server(&store_manager, scheduler)?;
    let mut client_stream = front
        .execute(Request::new(ExecuteRequest {
            instance_name: INSTANCE_NAME.to_string(),
            digest_function: digest_function::Value::Sha256.into(),
            action_digest: Some(action_digest.into()),
            ..Default::default()
        }))
        .await?
        .into_inner();
    let read = tokio::time::timeout(WINDOW * 2, async {
        let mut done = false;
        while let Some(operation) = client_stream.next().await {
            done = operation?.done;
        }
        Ok::<_, Status>(done)
    })
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "the client was left waiting"))?;
    Ok((read, waits.load(Ordering::Acquire)))
}

/// The upstream's stream ends with a step-down while the operation runs,
/// and no upstream leads for a while: every call is answered not the
/// leader, so the quick retries run out and the forwarding scheduler waits
/// between tries. It subscribes again by the operation's name until the new
/// leader answers, inside its window, and the client's one stream gets the
/// result. Real time, kept short: paused, tokio would skip ahead to the
/// connections' own timers while a call is in flight.
#[nativelink_test]
async fn a_stream_cut_by_a_failover_still_delivers_the_result() -> Result<(), Error> {
    let (done, waits) = through_a_failover(NewLeader::Knows).await?;
    assert_eq!(
        done.map_err(|status| status.code()),
        Ok(true),
        "the client never got its result"
    );
    assert!(
        waits > 1,
        "the forwarding scheduler never waited out the failover"
    );
    Ok(())
}

/// The new leader does not know the operation, as when the side of a
/// partition that took it is resynced away: the client's stream ends
/// `NotFound`, on which Bazel executes the action again, not `Unavailable`,
/// on which it would only wait for the lost operation once more.
#[nativelink_test]
async fn an_operation_the_new_leader_lost_ends_the_stream_not_found() -> Result<(), Error> {
    let (done, _) = through_a_failover(NewLeader::Lost).await?;
    assert_eq!(done.map_err(|status| status.code()), Err(Code::NotFound));
    Ok(())
}

/// The first call to subscribe again on the new leader is never answered.
/// The forwarding scheduler gives up on it and calls again: left waiting,
/// it would never reach the leader, which retires the operation as one no
/// client watches while the client still waits for it.
#[nativelink_test]
async fn a_resubscription_never_answered_is_made_again() -> Result<(), Error> {
    let (done, _) = through_a_failover(NewLeader::MissesFirstCall).await?;
    assert_eq!(
        done.map_err(|status| status.code()),
        Ok(true),
        "the client never got its result"
    );
    Ok(())
}
