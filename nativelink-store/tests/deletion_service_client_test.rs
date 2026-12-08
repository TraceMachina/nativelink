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

use std::pin::Pin;
use std::sync::{Arc, Mutex};

use futures::stream::unfold;
use futures::{Stream, StreamExt};
use nativelink_config::cas_server::EndpointConfig;
use nativelink_error::{Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::caches::deletion_service_server::{
    DeletionService, DeletionServiceServer,
};
use nativelink_proto::com::github::trace_machina::nativelink::caches::update_for_deletion_service::Update as ServiceUpdate;
use nativelink_proto::com::github::trace_machina::nativelink::caches::update_for_listener::Update as ListenerUpdate;
use nativelink_proto::com::github::trace_machina::nativelink::caches::{
    ConnectListenerRequest, UpdateForDeletionService, UpdateForListener,
};
use nativelink_store::deletion_service_client::DeletionServiceClient;
use nativelink_util::background_spawn;
use tokio::sync::mpsc::Sender;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Code, Response, Status, async_trait};
use tracing::{Level, debug, instrument, warn};

#[derive(Debug, Clone)]
struct FakeDeletionService {
    messages: Arc<Mutex<Vec<ServiceUpdate>>>,
}

impl FakeDeletionService {
    fn new() -> Self {
        Self {
            messages: Arc::new(Mutex::new(vec![])),
        }
    }

    async fn inner_connect_listener(
        &self,
        mut update_stream: impl Stream<Item = Result<UpdateForDeletionService, Status>>
        + Unpin
        + Send
        + 'static,
    ) -> Result<Response<ConnectListenerStream>, Error> {
        let first_message = update_stream
            .next()
            .await
            .err_tip(|| "Missing first message for connect_listener")?
            .err_tip(|| "Error reading first message for connect_listener")?;

        let connect_listener_request = if let Some(update_message) = first_message.update {
            self.messages.lock().unwrap().push(update_message.clone());
            if let ServiceUpdate::ListenerRequest(listener_request) = update_message {
                listener_request
            } else {
                return Err(make_err!(
                    Code::Internal,
                    "First message was not a ListenerRequest"
                ));
            }
        } else {
            return Err(make_err!(
                Code::Internal,
                "No first message (expected ListenerRequest)"
            ));
        };
        let listener_id = connect_listener_request.listener_id;
        let (tx, rx): (Sender<UpdateForListener>, _) = tokio::sync::mpsc::channel(1);

        tx.send(UpdateForListener {
            update: Some(ListenerUpdate::KeepAlive(())),
        })
        .await
        .unwrap();

        Ok(Response::new(Box::pin(unfold(
            (rx, listener_id),
            move |state| async move {
                let (mut rx, listener_id) = state;
                if let Some(update_for_listener) = rx.recv().await {
                    return Some((Ok(update_for_listener), (rx, listener_id)));
                }
                warn!(
                    ?listener_id,
                    "UpdateForListener channel was closed, thus closing connection to listener node",
                );

                None
            },
        ))))
    }
}

pub type ConnectListenerStream =
    Pin<Box<dyn Stream<Item = Result<UpdateForListener, Status>> + Send + Sync + 'static>>;

#[async_trait]
impl DeletionService for FakeDeletionService {
    type ConnectListenerStream = ConnectListenerStream;

    #[instrument(
        err,
        level = Level::ERROR,
        skip_all,
        fields(request = ?grpc_request.get_ref())
    )]
    async fn connect_listener(
        &self,
        grpc_request: tonic::Request<tonic::Streaming<UpdateForDeletionService>>,
    ) -> Result<Response<Self::ConnectListenerStream>, Status> {
        let resp = self
            .inner_connect_listener(grpc_request.into_inner())
            .await
            .map_err(Into::into);
        if resp.is_ok() {
            debug!(return = "Ok(<stream>)");
        }
        resp
    }
}

async fn spawn_deletion_server(
    fake_deletion_service: FakeDeletionService,
) -> (FakeDeletionService, u16) {
    let server = DeletionServiceServer::new(fake_deletion_service.clone());
    let listener = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = listener.local_addr().unwrap().port();

    background_spawn!("server", async move {
        Server::builder()
            .add_service(server)
            .serve_with_incoming(listener)
            .await
            .unwrap();
    });

    (fake_deletion_service, port)
}

#[nativelink_test]
async fn boot_client() -> Result<(), Error> {
    let inner: FakeDeletionService = FakeDeletionService::new();
    let (_server, port) = spawn_deletion_server(inner.clone()).await;
    let endpoint = EndpointConfig {
        uri: format!("http://127.0.0.1:{port}"),
        tls_config: None,
        tcp_keepalive_s: 0,
        http2_keepalive_interval_s: 0,
        http2_keepalive_timeout_s: 0,
        timeout: Some(2.0),
    };
    let _client = DeletionServiceClient::new(&endpoint, "dummy", "a bucket").await?;
    let messages = inner.messages.lock().unwrap().clone();
    let listener_id = if let Some(ServiceUpdate::ListenerRequest(ConnectListenerRequest {
        listener_id,
        ..
    })) = messages.first()
    {
        listener_id.clone()
    } else {
        panic!("Bad messages: {messages:?}");
    };
    assert_eq!(
        messages,
        vec![ServiceUpdate::ListenerRequest(ConnectListenerRequest {
            listener_id,
            store_kind: String::from("dummy"),
            store_key: String::from("a bucket"),
        })]
    );
    Ok(())
}
