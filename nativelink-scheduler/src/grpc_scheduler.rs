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

use core::future::Future;
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::unfold;
use futures::{StreamExt, TryFutureExt};
use nativelink_config::schedulers::GrpcSpec;
use nativelink_error::{Code, Error, ResultExt, error_if, make_err};
use nativelink_metric::{MetricsComponent, RootMetricsComponent};
use nativelink_proto::build::bazel::remote::execution::v2::capabilities_client::CapabilitiesClient;
use nativelink_proto::build::bazel::remote::execution::v2::execution_client::ExecutionClient;
use nativelink_proto::build::bazel::remote::execution::v2::{
    ExecuteRequest, ExecutionPolicy, GetCapabilitiesRequest, WaitExecutionRequest,
};
use nativelink_proto::google::longrunning::Operation;
use nativelink_util::action_messages::{
    ActionInfo, ActionState, ActionUniqueQualifier, DEFAULT_EXECUTION_PRIORITY, OperationId,
};
use nativelink_util::connection_manager::ConnectionManager;
use nativelink_util::leadership::is_not_leader;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ActionStateResultStream, ClientStateManager, OperationFilter,
};
use nativelink_util::origin_event::OriginMetadata;
use nativelink_util::retry::{Retrier, RetryResult};
use nativelink_util::telemetry::{forward_client_headers, inject_context};
use nativelink_util::{background_spawn, tls_utils};
use parking_lot::Mutex;
use tokio::select;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tonic::{Request, Streaming};
use tracing::{error, info, warn};

use crate::awaited_action_db::CLIENT_KEEPALIVE_DURATION;
use crate::known_platform_property_provider::KnownPlatformPropertyProvider;
use crate::worker::ADOPTION_WINDOW;

struct GrpcActionStateResult {
    client_operation_id: OperationId,
    rx: watch::Receiver<Arc<ActionState>>,
    /// Why the upstream's stream ended, when it ended with an error.
    ended_by: Arc<Mutex<Option<Error>>>,
}

#[async_trait]
impl ActionStateResult for GrpcActionStateResult {
    async fn as_state(&self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        let mut action_state = self.rx.borrow().clone();
        Arc::make_mut(&mut action_state).client_operation_id = self.client_operation_id.clone();
        // TODO(palfrey) We currently don't support OriginMetadata in this implementation, but
        // we should.
        Ok((action_state, None))
    }

    async fn changed(&mut self) -> Result<(Arc<ActionState>, Option<OriginMetadata>), Error> {
        // The channel closes when the upstream's stream ends, which before
        // the operation finishes means the upstream scheduler went away. That
        // is `Unavailable`, so the client retries; `Internal` it would not.
        // An upstream that no longer knows the operation, as a leader after a
        // failover that lost it, says `NotFound`, on which the client
        // executes again.
        if self.rx.changed().await.is_err() {
            let upstream = self.ended_by.lock().take();
            if let Some(lost) = upstream.as_ref().filter(|err| err.code == Code::NotFound) {
                return Err(lost.clone());
            }
            let err = make_err!(
                Code::Unavailable,
                "The upstream scheduler's stream ended before the operation finished"
            );
            return Err(match upstream {
                Some(upstream) => err.append(format!(
                    "upstream: {:?}: {}",
                    upstream.code,
                    upstream.message_string()
                )),
                None => err,
            });
        }
        let mut action_state = self.rx.borrow().clone();
        Arc::make_mut(&mut action_state).client_operation_id = self.client_operation_id.clone();
        // TODO(palfrey) We currently don't support OriginMetadata in this implementation, but
        // we should.
        Ok((action_state, None))
    }

    async fn as_action_info(&self) -> Result<(Arc<ActionInfo>, Option<OriginMetadata>), Error> {
        // TODO(palfrey) We should probably remove as_action_info()
        // or implement it properly.
        return Err(make_err!(
            Code::Unimplemented,
            "as_action_info not implemented for GrpcActionStateResult::as_action_info"
        ));
    }
}

/// Retries at once on another connection after a scheduler standby's
/// answer, before the configured retry takes over: with two replicas each
/// try reaches the leader with even odds.
const NOT_LEADER_RETRIES: u32 = 8;

#[derive(Debug, MetricsComponent)]
pub struct GrpcScheduler {
    #[metric(group = "property_managers")]
    supported_props: Mutex<HashMap<String, Vec<String>>>,
    retrier: Retrier,
    connection_manager: Arc<ConnectionManager>,
    forward_headers: Vec<String>,
    /// How long a stream that ended before its operation did is subscribed
    /// to again by the operation's name; see `Resubscribe`.
    resubscribe_for: Duration,
    /// How long one call to the upstream may go unanswered before it is
    /// given up and tried again.
    answer_within: Duration,
}

/// Room for what an Execute's answer waits on (reads from the CAS, a journal
/// write of up to the lease's renewal), yet half the default client timeout,
/// so the next try still reaches the operation before it is retired.
const ANSWER_WITHIN: Duration = Duration::from_secs(30);

/// What subscribes again to an operation whose upstream stream ended before
/// the operation did, as a scheduler that steps down or fails over ends it:
/// `WaitExecution` by its name, for up to the adoption window, on a new
/// connection each try, so the client's stream stays open through a
/// failover rather than ending as `Unavailable` after Bazel's few seconds
/// of retries.
struct Resubscribe {
    connection_manager: Arc<ConnectionManager>,
    /// The original request's headers, trace and baggage.
    metadata: tonic::metadata::MetadataMap,
    within: Duration,
}

impl Resubscribe {
    /// A new stream of `name`; the upstream's `NotFound` when it no longer
    /// knows the operation; `None` once the window has passed or the client
    /// has gone.
    async fn stream(
        &self,
        name: &str,
        client: &watch::Sender<Arc<ActionState>>,
    ) -> Option<Result<Streaming<Operation>, Error>> {
        let deadline = tokio::time::Instant::now() + self.within;
        // An unanswered try must not hold the client past its lease on the new
        // leader: one keepalive per try, and at most half the window.
        let answer_within = CLIENT_KEEPALIVE_DURATION.min(self.within / 2);
        let mut not_leader = 0;
        while tokio::time::Instant::now() < deadline && !client.is_closed() {
            let attempt = timeout(answer_within, async {
                let channel = self
                    .connection_manager
                    .connection(format!("resubscribe: {name}"))
                    .await?;
                let mut request = Request::new(WaitExecutionRequest {
                    name: name.to_string(),
                });
                *request.metadata_mut() = self.metadata.clone();
                ExecutionClient::new(channel)
                    .wait_execution(request)
                    .await
                    .map(tonic::Response::into_inner)
                    .map_err(Error::from)
            })
            .await
            .unwrap_or_else(|_| {
                Err(make_err!(
                    Code::DeadlineExceeded,
                    "No answer to WaitExecution within {answer_within:?}"
                ))
            });
            match attempt {
                Ok(stream) => {
                    info!(name, "Subscribed again to an upstream operation");
                    return Some(Ok(stream));
                }
                Err(err) if err.code == Code::NotFound => return Some(Err(err)),
                // A standby: the next connection may reach the leader.
                Err(err) if is_not_leader(&err) && not_leader < NOT_LEADER_RETRIES => {
                    not_leader += 1;
                }
                Err(err) => {
                    not_leader = 0;
                    info!(?err, name, "Subscribing again to an upstream operation");
                    sleep(RESUBSCRIBE_DELAY).await;
                }
            }
        }
        None
    }
}

/// Between tries to subscribe again while no upstream scheduler leads.
const RESUBSCRIBE_DELAY: Duration = Duration::from_secs(1);

impl GrpcScheduler {
    pub fn new(spec: &GrpcSpec) -> Result<Self, Error> {
        Self::new_with_jitter(spec, spec.retry.make_jitter_fn())
    }

    pub fn new_with_jitter(
        spec: &GrpcSpec,
        jitter_fn: Arc<dyn Fn(Duration) -> Duration + Send + Sync>,
    ) -> Result<Self, Error> {
        let endpoint = tls_utils::endpoint(&spec.endpoint)?;
        Ok(Self {
            supported_props: Mutex::new(HashMap::new()),
            retrier: Retrier::new(
                Arc::new(|duration| Box::pin(sleep(duration))),
                jitter_fn.clone(),
                spec.retry.clone(),
            )
            .with_client("grpc_scheduler"),
            connection_manager: Arc::new(ConnectionManager::new(
                core::iter::once(endpoint),
                spec.connections_per_endpoint,
                spec.max_concurrent_requests,
                spec.retry.clone(),
                jitter_fn,
            )),
            forward_headers: spec
                .forward_headers
                .iter()
                .map(|name| name.to_lowercase())
                .collect(),
            resubscribe_for: ADOPTION_WINDOW,
            answer_within: ANSWER_WITHIN,
        })
    }

    /// Gives up a call the upstream has not answered within `bound` rather
    /// than `ANSWER_WITHIN`.
    #[must_use]
    pub const fn with_answer_bound(mut self, bound: Duration) -> Self {
        self.answer_within = bound;
        self
    }

    /// Subscribes again for `within` rather than the adoption window; zero
    /// ends a client's stream when the upstream's does, as before.
    #[must_use]
    pub const fn with_resubscribe_window(mut self, within: Duration) -> Self {
        self.resubscribe_for = within;
        self
    }

    /// Wraps a message for the upstream with what this server was handed: the
    /// client's nominated headers, the trace and the baggage. The upstream
    /// reads the identity and the build metadata from the baggage as this
    /// server did; a bare request would leave its origin events anonymous and
    /// its buck2 isolation off.
    fn enrich_request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        forward_client_headers(&mut request, &self.forward_headers);
        inject_context(&mut request);
        request
    }

    async fn perform_request<F, Fut, R, I>(&self, input: I, mut request: F) -> Result<R, Error>
    where
        F: FnMut(I) -> Fut + Send + Copy,
        Fut: Future<Output = Result<R, Error>> + Send,
        R: Send,
        I: Send + Clone,
    {
        // A call never answered would hold its client for good.
        let answer_within = self.answer_within;
        let request = move |input| async move {
            timeout(answer_within, request(input))
                .await
                .unwrap_or_else(|_| {
                    Err(make_err!(
                        Code::DeadlineExceeded,
                        "No answer from the upstream scheduler within {answer_within:?}"
                    ))
                })
        };
        self.retrier
            .retry(unfold(input, move |input| async move {
                let mut result = request(input.clone()).await;
                // A standby's answer dropped its connection: the next may
                // reach the leader, so it is tried at once, a few times.
                for _ in 0..NOT_LEADER_RETRIES {
                    if !result.as_ref().is_err_and(is_not_leader) {
                        break;
                    }
                    result = request(input.clone()).await;
                }
                Some((
                    result.map_or_else(RetryResult::Retry, RetryResult::Ok),
                    input,
                ))
            }))
            .await
    }

    async fn stream_state(
        &self,
        mut result_stream: Streaming<Operation>,
    ) -> Result<Box<dyn ActionStateResult>, Error> {
        let resubscribe = Resubscribe {
            connection_manager: self.connection_manager.clone(),
            metadata: self.enrich_request(()).into_parts().0,
            within: self.resubscribe_for,
        };
        if let Some(initial_response) = result_stream
            .message()
            .await
            .err_tip(|| "Receiving response from upstream scheduler")?
        {
            let client_operation_id = OperationId::from(initial_response.name.as_str());
            let name = initial_response.name.clone();
            // Our operation_id is not needed here is just a place holder to recycle existing object.
            // The only thing that actually matters is the operation_id.
            let operation_id = OperationId::default();
            let action_state =
                ActionState::try_from_operation(initial_response, operation_id.clone())
                    .err_tip(|| "In GrpcScheduler::stream_state")?;
            let mut finished = action_state.stage.is_finished();
            let (tx, mut rx) = watch::channel(Arc::new(action_state));
            rx.mark_changed();
            let ended_by = Arc::new(Mutex::new(None));
            let stream_ended_by = ended_by.clone();
            background_spawn!("grpc_scheduler_stream_state", async move {
                loop {
                    select!(
                        () = tx.closed() => {
                            info!(
                                "Client disconnected in GrpcScheduler"
                            );
                            return;
                        }
                        response = result_stream.message() => {
                            let ended = match response {
                                Ok(Some(response)) => Ok(response),
                                Ok(None) => Err(None),
                                Err(status) => Err(Some(Error::from(status))),
                            };
                            let response = match ended {
                                Ok(response) => response,
                                // Ended before the operation did: subscribed
                                // again by name, or the downstream is closed
                                // too, saying why if the upstream said.
                                Err(ended) => {
                                    let again = if finished {
                                        None
                                    } else {
                                        resubscribe.stream(&name, &tx).await
                                    };
                                    match again {
                                        Some(Ok(stream)) => {
                                            result_stream = stream;
                                            continue;
                                        }
                                        Some(Err(lost)) => *stream_ended_by.lock() = Some(lost),
                                        None => *stream_ended_by.lock() = ended,
                                    }
                                    return;
                                }
                            };
                            let maybe_action_state = ActionState::try_from_operation(response, operation_id.clone());
                            match maybe_action_state {
                                Ok(response) => {
                                    finished = response.stage.is_finished();
                                    if let Err(err) = tx.send(Arc::new(response)) {
                                        info!(
                                            ?err,
                                            "Client error in GrpcScheduler"
                                        );
                                        return;
                                    }
                                }
                                Err(err) => {
                                    error!(
                                        ?err,
                                        "Error converting response to ActionState in GrpcScheduler"
                                    );
                                },
                            }
                        }
                    );
                }
            });

            return Ok(Box::new(GrpcActionStateResult {
                client_operation_id,
                rx,
                ended_by,
            }));
        }
        // Closed before its first message: the upstream went away.
        Err(make_err!(
            Code::Unavailable,
            "Upstream scheduler closed the stream before answering"
        ))
    }

    async fn inner_get_known_properties(&self, instance_name: &str) -> Result<Vec<String>, Error> {
        if let Some(supported_props) = self.supported_props.lock().get(instance_name) {
            return Ok(supported_props.clone());
        }

        self.perform_request(instance_name, |instance_name| async move {
            // Not in the cache, lookup the capabilities with the upstream.
            let channel = self
                .connection_manager
                .connection("get_known_properties".into())
                .await
                .err_tip(|| "in get_platform_property_manager()")?;
            let capabilities_result = CapabilitiesClient::new(channel)
                .get_capabilities(self.enrich_request(GetCapabilitiesRequest {
                    instance_name: instance_name.to_string(),
                }))
                .await
                .err_tip(|| "Retrieving upstream GrpcScheduler capabilities");
            let capabilities = capabilities_result?.into_inner();
            let supported_props = capabilities
                .execution_capabilities
                .err_tip(|| "Unable to get execution properties in GrpcScheduler")?
                .supported_node_properties
                .into_iter()
                .collect::<Vec<String>>();

            self.supported_props
                .lock()
                .insert(instance_name.to_string(), supported_props.clone());
            Ok(supported_props)
        })
        .await
    }

    async fn inner_add_action(
        &self,
        _client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
    ) -> Result<Box<dyn ActionStateResult>, Error> {
        let execution_policy = if action_info.priority == DEFAULT_EXECUTION_PRIORITY {
            None
        } else {
            Some(ExecutionPolicy {
                priority: action_info.priority,
            })
        };
        let skip_cache_lookup = match action_info.unique_qualifier {
            ActionUniqueQualifier::Cacheable(_) => false,
            ActionUniqueQualifier::Uncacheable(_) => true,
        };
        let request = ExecuteRequest {
            instance_name: action_info.instance_name().clone(),
            skip_cache_lookup,
            action_digest: Some(action_info.digest().into()),
            execution_policy,
            // TODO: Get me from the original request, not very important as we ignore it.
            results_cache_policy: None,
            digest_function: action_info
                .unique_qualifier
                .digest_function()
                .proto_digest_func()
                .into(),
            // Hints only (REAPI v2.9), and not carried in `ActionInfo`, so a
            // forwarded request does not ask the upstream to inline outputs.
            inline_stdout: false,
            inline_stderr: false,
            inline_output_files: Vec::new(),
        };
        let result_stream = self
            .perform_request(request, |request| async move {
                let channel = self
                    .connection_manager
                    .connection(format!("add_action: {:?}", request.action_digest))
                    .await
                    .err_tip(|| "in add_action()")?;
                ExecutionClient::new(channel)
                    .execute(self.enrich_request(request))
                    .await
                    .err_tip(|| "Sending action to upstream scheduler")
            })
            .await?
            .into_inner();
        self.stream_state(result_stream).await
    }

    async fn inner_filter_operations(
        &self,
        filter: OperationFilter,
    ) -> Result<ActionStateResultStream<'_>, Error> {
        error_if!(
            filter
                != OperationFilter {
                    client_operation_id: filter.client_operation_id.clone(),
                    ..Default::default()
                },
            "Unsupported filter in GrpcScheduler::filter_operations. Only client_operation_id is supported - {filter:?}"
        );
        let client_operation_id = filter.client_operation_id.ok_or_else(|| {
            make_err!(Code::InvalidArgument, "`client_operation_id` is the only supported filter in GrpcScheduler::filter_operations")
        })?;
        let request = WaitExecutionRequest {
            name: client_operation_id.to_string(),
        };
        let result_stream = self
            .perform_request(request, |request| async move {
                let channel = self
                    .connection_manager
                    .connection(format!("filter_operations: {}", request.name))
                    .await
                    .err_tip(|| "in find_by_client_operation_id()")?;
                ExecutionClient::new(channel)
                    .wait_execution(self.enrich_request(request))
                    .await
                    .err_tip(|| "While getting wait_execution stream")
            })
            .and_then(|result_stream| self.stream_state(result_stream.into_inner()))
            .await;
        match result_stream {
            Ok(result_stream) => Ok(unfold(
                Some(result_stream),
                |maybe_result_stream| async move { maybe_result_stream.map(|v| (v, None)) },
            )
            .boxed()),
            Err(err) => {
                warn!(?err, "Error looking up action with upstream scheduler");
                Ok(futures::stream::empty().boxed())
            }
        }
    }
}

#[async_trait]
impl ClientStateManager for GrpcScheduler {
    async fn add_action(
        &self,
        client_operation_id: OperationId,
        action_info: Arc<ActionInfo>,
    ) -> Result<Box<dyn ActionStateResult>, Error> {
        self.inner_add_action(client_operation_id, action_info)
            .await
    }

    async fn filter_operations<'a>(
        &'a self,
        filter: OperationFilter,
    ) -> Result<ActionStateResultStream<'a>, Error> {
        self.inner_filter_operations(filter).await
    }
}

#[async_trait]
impl KnownPlatformPropertyProvider for GrpcScheduler {
    async fn get_known_properties(&self, instance_name: &str) -> Result<Vec<String>, Error> {
        self.inner_get_known_properties(instance_name).await
    }
}

impl RootMetricsComponent for GrpcScheduler {}
