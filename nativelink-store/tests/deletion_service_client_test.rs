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

use core::time::Duration;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

use async_lock::Mutex;
use futures::stream::unfold;
use futures::{Stream, StreamExt, select};
use nativelink_config::cas_server::EndpointConfig;
use nativelink_error::{Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::caches::deletion_service_server::{
    DeletionService, DeletionServiceServer,
};
use nativelink_proto::com::github::trace_machina::nativelink::caches::update_for_deletion_service::Update as ServiceUpdate;
use nativelink_proto::com::github::trace_machina::nativelink::caches::update_for_listener::Update as ListenerUpdate;
use nativelink_proto::com::github::trace_machina::nativelink::caches::{
    ConnectListenerRequest, Error as DeletionError, ErrorType, ObjectDeletion,
    UpdateForDeletionService, UpdateForListener,
};
use nativelink_store::deletion_service_client::DeletionServiceClient;
use nativelink_util::store_trait::{RemoveCallback, RemoveItemCallback};
use nativelink_util::task::JoinHandleDropGuard;
use nativelink_util::{background_spawn, spawn};
use tokio::sync::mpsc::Sender;
use tokio::time::{self, timeout};
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Code, Response, Status, async_trait};
use tracing::{Level, debug, instrument, warn};

#[derive(Debug, Clone)]
#[allow(clippy::type_complexity)]
struct FakeDeletionService {
    listeners: Arc<Mutex<HashMap<String, Sender<UpdateForListener>>>>,
    messages: Arc<Mutex<Vec<ServiceUpdate>>>,
    internal_listener: Arc<Mutex<Option<JoinHandleDropGuard<Result<(), Error>>>>>,
}

impl FakeDeletionService {
    fn new() -> Self {
        Self {
            listeners: Arc::new(Mutex::new(HashMap::new())),
            messages: Arc::new(Mutex::new(vec![])),
            internal_listener: Arc::new(Mutex::new(None)),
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
            self.messages.lock().await.push(update_message.clone());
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

        self.listeners.lock().await.insert(listener_id.clone(), tx);

        let local_messages = self.messages.clone();
        let run = || async move {
            let mut update_stream_fused = update_stream.fuse();
            loop {
                select! {
                    maybe_update = update_stream_fused.next() => if maybe_update.is_some() {
                    local_messages
                        .lock()
                        .await
                        .push(maybe_update.err_tip(|| "UpdateForListener stream closed early")?
                            .err_tip(|| "Got error in UpdateForListener stream")?
                            .update
                            .err_tip(|| "Expected update to exist in UpdateForListener")?);
                    }
                }
            }
            #[allow(unreachable_code)] // mostly here for type checking
            Ok::<(), Error>(())
        };

        let listener = spawn!("deletion_test_server", async {
            run().await?;
            Ok::<(), Error>(())
        });
        self.internal_listener.lock().await.replace(listener);

        Ok(Response::new(Box::pin(unfold(
            (rx, listener_id),
            move |state| async move {
                let (mut rx, listener_id) = state;
                if let Some(update_for_listener) = rx.recv().await {
                    debug!(?update_for_listener, "update for listener");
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

struct ClientResult {
    listener_id: String,
    service_updates: Arc<Mutex<Vec<ServiceUpdate>>>,
    record_callback: Arc<RecordCallback>,

    // Kept to avoid drop
    #[allow(dead_code)]
    server: FakeDeletionService,
    #[allow(dead_code)]
    client: DeletionServiceClient,
    #[allow(dead_code)]
    callbacks: Arc<parking_lot::Mutex<Vec<RemoveCallback>>>,
}

#[derive(Debug)]
struct RecordCallback {
    deleted_keys: Arc<Mutex<Vec<String>>>,
}

impl RecordCallback {
    fn new() -> Self {
        Self {
            deleted_keys: Arc::new(Mutex::new(vec![])),
        }
    }
}

impl RemoveItemCallback for RecordCallback {
    fn callback<'a>(
        &'a self,
        store_key: nativelink_util::store_trait::StoreKey<'a>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.deleted_keys
                .lock()
                .await
                .push(store_key.as_str().to_string());
        })
    }
}

async fn run_client(listener_updates: Vec<ListenerUpdate>) -> Result<ClientResult, Error> {
    let inner: FakeDeletionService = FakeDeletionService::new();
    let (server, port) = spawn_deletion_server(inner.clone()).await;
    let endpoint = EndpointConfig {
        uri: format!("http://127.0.0.1:{port}"),
        tls_config: None,
        tcp_keepalive_s: 0,
        http2_keepalive_interval_s: 0,
        http2_keepalive_timeout_s: 0,
        timeout: Some(2.0),
    };
    let record_callback = Arc::new(RecordCallback::new());
    let callback: RemoveCallback = record_callback.clone();
    let callbacks = Arc::new(parking_lot::Mutex::new(vec![callback.clone()]));
    let client =
        DeletionServiceClient::new(&endpoint, "dummy", "a bucket", Arc::downgrade(&callbacks))
            .await?;
    let messages = inner.messages.lock().await.clone();
    let listener_id = if let Some(ServiceUpdate::ListenerRequest(ConnectListenerRequest {
        listener_id,
        ..
    })) = messages.first()
    {
        listener_id.clone()
    } else {
        panic!("Bad messages: {messages:?}");
    };

    let listeners = server.listeners.lock().await;
    let tx = listeners.get(&listener_id).unwrap();
    for update in listener_updates {
        tx.send(UpdateForListener {
            update: Some(update),
        })
        .await
        .unwrap();
    }
    drop(listeners);
    Ok(ClientResult {
        listener_id,
        service_updates: inner.messages.clone(),
        record_callback,
        server,
        client,
        callbacks,
    })
}

#[nativelink_test]
async fn boot_client() -> Result<(), Error> {
    let client_result = run_client(vec![]).await?;
    assert_eq!(
        *client_result.service_updates.lock().await,
        vec![ServiceUpdate::ListenerRequest(ConnectListenerRequest {
            listener_id: client_result.listener_id,
            store_kind: String::from("dummy"),
            store_key: String::from("a bucket"),
        })]
    );
    Ok(())
}

#[nativelink_test]
async fn send_update() -> Result<(), Error> {
    let client_result = run_client(vec![ListenerUpdate::Deleted(ObjectDeletion {
        store_kind: "dummy".to_string(),
        store_key: "a bucket".to_string(),
        item_key: "foobar".to_string(),
    })])
    .await?;

    timeout(Duration::from_secs(2), async {
        loop {
            if !client_result
                .record_callback
                .deleted_keys
                .lock()
                .await
                .is_empty()
            {
                break;
            }
            time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *client_result.service_updates.lock().await,
        vec![ServiceUpdate::ListenerRequest(ConnectListenerRequest {
            listener_id: client_result.listener_id,
            store_kind: String::from("dummy"),
            store_key: String::from("a bucket"),
        })]
    );
    assert_eq!(
        *client_result.record_callback.deleted_keys.lock().await,
        vec!["foobar"]
    );

    Ok(())
}

#[nativelink_test]
async fn send_bad_update() -> Result<(), Error> {
    let client_result = run_client(vec![
        ListenerUpdate::Deleted(ObjectDeletion {
            store_kind: "something else".to_string(),
            store_key: "a bucket".to_string(),
            item_key: "foobar".to_string(),
        }),
        ListenerUpdate::Deleted(ObjectDeletion {
            store_kind: "dummy".to_string(),
            store_key: "not a bucket".to_string(),
            item_key: "foobar".to_string(),
        }),
    ])
    .await?;

    timeout(Duration::from_secs(2), async {
        loop {
            if client_result.service_updates.lock().await.len() > 1 {
                break;
            }
            time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *client_result.service_updates.lock().await,
        vec![
            ServiceUpdate::ListenerRequest(ConnectListenerRequest {
                listener_id: client_result.listener_id,
                store_kind: String::from("dummy"),
                store_key: String::from("a bucket"),
            }),
            ServiceUpdate::Error(DeletionError {
                r#type: ErrorType::UnknownStore.into(),
                problem: "Non-matching store kind. 'dummy' != 'something else'".to_string()
            }),
            ServiceUpdate::Error(DeletionError {
                r#type: ErrorType::UnknownStore.into(),
                problem: "Non-matching store key. 'a bucket' != 'not a bucket'".to_string()
            })
        ]
    );
    assert_eq!(
        *client_result.record_callback.deleted_keys.lock().await,
        Vec::<String>::new()
    );

    Ok(())
}

#[nativelink_test]
async fn send_others() -> Result<(), Error> {
    let client_result = run_client(vec![
        ListenerUpdate::KeepAlive(()),
        ListenerUpdate::Error(DeletionError {
            r#type: ErrorType::Other.into(),
            problem: "some issue".to_string(),
        }),
    ])
    .await?;

    timeout(Duration::from_secs(2), async {
        loop {
            if logs_contain(
                "Error from deletion server err=Error { r#type: Other, problem: \"some issue\" }",
            ) {
                break;
            }
            time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    drop(client_result);
    Ok(())
}
