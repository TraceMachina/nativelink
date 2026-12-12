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

use std::sync::Weak;

use futures::stream::unfold;
use futures::{StreamExt, select};
use nativelink_config::cas_server::EndpointConfig;
use nativelink_error::{Error, ResultExt};
use nativelink_proto::com::github::trace_machina::nativelink::caches::deletion_service_client::DeletionServiceClient as ProtoDeletionServiceClient;
use nativelink_proto::com::github::trace_machina::nativelink::caches::update_for_deletion_service::Update as ServiceUpdate;
use nativelink_proto::com::github::trace_machina::nativelink::caches::update_for_listener::Update as ListenerUpdate;
use nativelink_proto::com::github::trace_machina::nativelink::caches::{
    ConnectListenerRequest, Error as DeletionError, ErrorType, UpdateForDeletionService,
};
use nativelink_util::endpoint::connect_endpoint;
use nativelink_util::spawn;
use nativelink_util::store_trait::RemoveCallback;
use nativelink_util::task::JoinHandleDropGuard;
use parking_lot::Mutex;
use tonic::Status;
use tonic::transport::Channel;
use tracing::{error, warn};

#[derive(Debug)]
#[allow(dead_code)] // items are here to avoid dropping them
pub struct DeletionServiceClient {
    client: ProtoDeletionServiceClient<Channel>,
    listener: JoinHandleDropGuard<Result<(), Error>>,
}

impl DeletionServiceClient {
    pub async fn new(
        cfg: &EndpointConfig,
        store_kind: &str,
        store_key: &str,
        callbacks: Weak<Mutex<Vec<RemoveCallback>>>,
    ) -> Result<Self, Error> {
        let transport = connect_endpoint(cfg).await?;
        let mut client = ProtoDeletionServiceClient::new(transport);
        let connect_listener_request = ConnectListenerRequest {
            listener_id: uuid::Uuid::new_v4().to_string(),
            store_kind: store_kind.to_string(),
            store_key: store_key.to_string(),
        };
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        if tx
            .send(ServiceUpdate::ListenerRequest(connect_listener_request))
            .await
            .is_err()
        {
            return Err(Status::data_loss("Unable to push to newly created channel").into());
        }
        let update_for_listener_stream = client
            .connect_listener(unfold(rx, |mut rx| async move {
                let update = rx.recv().await?;
                Some((
                    UpdateForDeletionService {
                        update: Some(update),
                    },
                    rx,
                ))
            }))
            .await
            .err_tip(|| "Could not call connect_listener() in store")?
            .into_inner();

        let local_store_kind = store_kind.to_string();
        let local_store_key = store_key.to_string();
        let local_tx = tx.clone();
        let run = || async move {
            let mut update_for_listener_stream_fused = update_for_listener_stream.fuse();
            loop {
                select! {
                    maybe_update = update_for_listener_stream_fused.next() => if maybe_update.is_some() {
                        match maybe_update.err_tip(|| "UpdateForListener stream closed early")?
                            .err_tip(|| "Got error in UpdateForListener stream")?
                            .update
                            .err_tip(|| "Expected update to exist in UpdateForListener")? {
                                ListenerUpdate::KeepAlive(()) => {},
                                ListenerUpdate::Deleted(item) => {
                                    if item.store_kind != local_store_kind {
                                        warn!(store_kind = local_store_kind, item.store_kind, "Non-matching store kind");
                                        local_tx.send(ServiceUpdate::Error(DeletionError{
                                            r#type: ErrorType::UnknownStore.into(),
                                            problem: format!("Non-matching store kind. '{}' != '{}'", local_store_kind, item.store_kind)
                                        })).await?;
                                        continue;
                                    }
                                    if item.store_key != local_store_key {
                                        warn!(store_key = local_store_key, item.store_key, "Non-matching store key");
                                        local_tx.send(ServiceUpdate::Error(DeletionError{
                                            r#type: ErrorType::UnknownStore.into(),
                                            problem: format!("Non-matching store key. '{}' != '{}'", local_store_key, item.store_key)
                                        })).await?;
                                        continue;
                                    }
                                    let local_callbacks = match callbacks.upgrade() {
                                        None => {
                                            warn!("Can't upgrade deletion callbacks, assuming server disconnect");
                                            return Ok::<(), Error>(());
                                        }
                                        Some(c) => c
                                    }.lock().clone();
                                    for callback in &local_callbacks {
                                        callback.callback(item.item_key.clone().into()).await;
                                    }
                                }
                                ListenerUpdate::Error(err) => {
                                    error!(?err, "Error from deletion server");
                                }
                        }
                    }
                }
            }
        };

        let listener = spawn!("deletion_client", async {
            run().await?;
            Ok::<(), Error>(())
        });

        Ok(Self { client, listener })
    }
}
