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

use crate::known_platform_property_provider::KnownPlatformPropertyProvider;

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
        if self.rx.changed().await.is_err() {
            let err = make_err!(
                Code::Unavailable,
                "The upstream scheduler's stream ended before the operation finished"
            );
            let upstream = self.ended_by.lock().take();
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

#[derive(Debug, MetricsComponent)]
pub struct GrpcScheduler {
    #[metric(group = "property_managers")]
    supported_props: Mutex<HashMap<String, Vec<String>>>,
    retrier: Retrier,
    connection_manager: ConnectionManager,
    forward_headers: Vec<String>,
    /// How long one call to the upstream may go unanswered before it is
    /// given up.
    answer_within: Duration,
}

/// Room for what an Execute's answer waits on, yet well inside a client's
/// own timeout.
const ANSWER_WITHIN: Duration = Duration::from_secs(30);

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
            connection_manager: ConnectionManager::new(
                core::iter::once(endpoint),
                spec.connections_per_endpoint,
                spec.max_concurrent_requests,
                spec.retry.clone(),
                jitter_fn,
            ),
            forward_headers: spec
                .forward_headers
                .iter()
                .map(|name| name.to_lowercase())
                .collect(),
            answer_within: if spec.answer_timeout_s == 0 {
                ANSWER_WITHIN
            } else {
                Duration::from_secs(spec.answer_timeout_s)
            },
        })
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

    async fn perform_request<F, Fut, R, I>(
        &self,
        input: I,
        retry_unanswered: bool,
        mut request: F,
    ) -> Result<R, Error>
    where
        F: FnMut(I) -> Fut + Send + Copy,
        Fut: Future<Output = Result<R, Error>> + Send,
        R: Send,
        I: Send + Clone,
    {
        // A call never answered would hold its client for good.
        let answer_within = self.answer_within;
        self.retrier
            .retry(unfold(input, move |input| async move {
                let input_clone = input.clone();
                let result = if let Ok(result) = timeout(answer_within, request(input_clone)).await
                {
                    result.map_or_else(RetryResult::Retry, RetryResult::Ok)
                } else {
                    let err = make_err!(
                        Code::DeadlineExceeded,
                        "No answer from the upstream scheduler within {answer_within:?}"
                    );
                    if retry_unanswered {
                        RetryResult::Retry(err)
                    } else {
                        RetryResult::Err(err)
                    }
                };
                Some((result, input))
            }))
            .await
    }

    async fn stream_state(
        mut result_stream: Streaming<Operation>,
    ) -> Result<Box<dyn ActionStateResult>, Error> {
        if let Some(initial_response) = result_stream
            .message()
            .await
            .err_tip(|| "Receiving response from upstream scheduler")?
        {
            let client_operation_id = OperationId::from(initial_response.name.as_str());
            // Our operation_id is not needed here is just a place holder to recycle existing object.
            // The only thing that actually matters is the operation_id.
            let operation_id = OperationId::default();
            let action_state =
                ActionState::try_from_operation(initial_response, operation_id.clone())
                    .err_tip(|| "In GrpcScheduler::stream_state")?;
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
                            // When the upstream closes the channel, close the
                            // downstream too, saying why if it said.
                            let response = match response {
                                Ok(Some(response)) => response,
                                Ok(None) => return,
                                Err(status) => {
                                    *stream_ended_by.lock() = Some(status.into());
                                    return;
                                }
                            };
                            let maybe_action_state = ActionState::try_from_operation(response, operation_id.clone());
                            match maybe_action_state {
                                Ok(response) => {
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

        self.perform_request(instance_name, true, |instance_name| async move {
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
        // Not sent again once unanswered: the upstream may have queued it,
        // and an uncacheable action is never merged, so it would run twice.
        let result_stream = self
            .perform_request(request, false, |request| async move {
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
        Self::stream_state(result_stream).await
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
            .perform_request(request, true, |request| async move {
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
            .and_then(|result_stream| Self::stream_state(result_stream.into_inner()))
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
