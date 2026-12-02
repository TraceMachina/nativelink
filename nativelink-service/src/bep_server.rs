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

use core::pin::Pin;
use core::time::Duration;
use std::borrow::Cow;

use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt};
use nativelink_config::cas_server::{BepConfig, BepSegmentsConfig};
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    BepEvent, bep_event, segment_record,
};
use nativelink_proto::google::devtools::build::v1::publish_build_event_server::{
    PublishBuildEvent, PublishBuildEventServer,
};
use nativelink_proto::google::devtools::build::v1::{
    PublishBuildToolEventStreamRequest, PublishBuildToolEventStreamResponse,
    PublishLifecycleEventRequest, StreamId,
};
use nativelink_store::redis_store::segment_pointers;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::store_trait::{Store, StoreKey, StoreLike};
use nativelink_util::telemetry_spool::{Refused, Sealer, SpoolLimits, TelemetrySpool};
use opentelemetry::baggage::BaggageExt;
use opentelemetry::context::Context;
use opentelemetry_semantic_conventions::attribute::ENDUSER_ID;
use prost::Message;
use tokio::time::sleep;
use tonic::{Request, Response, Result, Status, Streaming};
use tracing::{Level, instrument, warn};

/// Bounded retries for persisting a BEP event so a transient store failure
/// (e.g. a Redis Sentinel failover) doesn't drop it — BEP events are the
/// authoritative build record, the same durability class as origin events.
const MAX_BEP_UPLOAD_ATTEMPTS: u32 = 5;
/// Store writes in flight per stream. Bazel waits for every event's ack
/// before it finishes, so a sequential write per event caps a build's
/// upload at one store round trip per event; writes overlap up to this
/// many while the acks still go out in sequence order.
const MAX_IN_FLIGHT_BEP_EVENTS: usize = 64;

/// Current version of the BEP event. This might be used in the future if
/// there is a breaking change in the BEP event format.
const BEP_EVENT_VERSION: u32 = 0;

#[allow(clippy::result_large_err, reason = "TODO Fix this. Breaks on nightly")]
fn get_identity() -> Option<String> {
    Context::current()
        .baggage()
        .get(ENDUSER_ID)
        .map(|value| value.as_str().to_string())
}

/// Makes the spool `segments` describes and the task that writes it out. A
/// process makes one, shared by every build event service in it, so that all
/// streams draw on one byte budget.
pub fn segment_spool(
    config: &BepSegmentsConfig,
    store_manager: &StoreManager,
    limits: SpoolLimits,
) -> Result<(TelemetrySpool, Sealer), Error> {
    let store = store_manager.get_store(&config.store).err_tip(|| {
        format!(
            "'segments.store': '{}' does not exist in the stores map",
            config.store
        )
    })?;
    // A filesystem store anywhere beneath it was refused with the config.
    let pointers = config
        .pointers
        .as_ref()
        .map(|name| {
            let store = store_manager.get_store(name).err_tip(|| {
                format!("'segments.pointers': '{name}' does not exist in the stores map")
            })?;
            segment_pointers(store).ok_or_else(|| {
                make_input_err!(
                    "'segments.pointers': '{name}' must be a Redis store in standard or sentinel mode"
                )
            })
        })
        .transpose()?;
    // A pod's name, where there is one.
    let pod = std::env::var("HOSTNAME").unwrap_or_default();
    let (spool, mut sealer) = TelemetrySpool::new(store, pointers, &pod, limits);
    if let Some(dir) = &config.spool_directory {
        sealer = sealer.with_directory(dir.into());
    }
    Ok((spool, sealer))
}

/// Hands an event to the spool without waiting. An event there is no room
/// for is dropped and noted, and acknowledged. Once the spool has stopped,
/// at shutdown, an event is acknowledged only when the key store takes it:
/// otherwise the client is told to send it again, which it does to another
/// server.
fn spool_event(
    spool: &TelemetrySpool,
    event: BepEvent,
    stream_id: &StreamId,
    sequence_number: i64,
    lifecycle: bool,
    with_key_store: bool,
) -> Result<(), Error> {
    match spool.try_push(segment_record::Body::Bep(event)) {
        Ok(()) => Ok(()),
        Err(Refused::Full(bytes)) => {
            spool.truncated(
                &stream_id.build_id,
                &stream_id.invocation_id,
                lifecycle,
                sequence_number,
                bytes,
            );
            Ok(())
        }
        Err(Refused::Closed) if with_key_store => Ok(()),
        Err(Refused::Closed) => Err(make_err!(
            Code::Unavailable,
            "This server is shutting down and no longer stores build events; send them again"
        )),
    }
}

#[derive(Debug)]
pub struct BepServer {
    /// One key per event, written before the acknowledgement.
    store: Option<Store>,
    /// Events are acknowledged from here when there is no `store`.
    spool: Option<TelemetrySpool>,
}

impl BepServer {
    /// `spool` is the process's spool from [`segment_spool`], given exactly
    /// when `config.segments` is set.
    pub fn new(
        config: &BepConfig,
        store_manager: &StoreManager,
        spool: Option<TelemetrySpool>,
    ) -> Result<Self, Error> {
        let store = config
            .store
            .as_ref()
            .map(|name| {
                store_manager
                    .get_store(name)
                    .err_tip(|| format!("Expected store {name} to exist in store manager"))
            })
            .transpose()?;
        if store.is_none() && config.segments.is_none() {
            return Err(make_input_err!(
                "experimental_bep needs 'store', 'segments' or both: there is nowhere to put build events"
            ));
        }
        if config.segments.is_some() != spool.is_some() {
            return Err(make_err!(
                Code::Internal,
                "The build event service was given a spool without 'segments' configured, or the reverse"
            ));
        }

        Ok(Self { store, spool })
    }

    pub fn into_service(self) -> PublishBuildEventServer<Self> {
        PublishBuildEventServer::new(self)
    }

    async fn inner_publish_lifecycle_event(
        &self,
        request: PublishLifecycleEventRequest,
        identity: Option<String>,
    ) -> Result<Response<()>, Error> {
        let build_event = request
            .build_event
            .as_ref()
            .err_tip(|| "Expected build_event to be set")?;
        let stream_id = build_event
            .stream_id
            .as_ref()
            .err_tip(|| "Expected stream_id to be set")?;

        let sequence_number = build_event.sequence_number;

        let store_key = StoreKey::Str(Cow::Owned(format!(
            "BepEvent:le:{}:{}:{}",
            stream_id.build_id, stream_id.invocation_id, sequence_number,
        )));

        let stream_id = stream_id.clone();
        let bep_event = BepEvent {
            version: BEP_EVENT_VERSION,
            identity: identity.unwrap_or_default(),
            event: Some(bep_event::Event::LifecycleEvent(request)),
        };
        let Some(store) = self.store.as_ref() else {
            // Acknowledged from the spool: nothing below this is on the
            // client's path.
            if let Some(spool) = self.spool.as_ref() {
                spool_event(spool, bep_event, &stream_id, sequence_number, true, false)?;
            }
            return Ok(Response::new(()));
        };
        let mut buf = BytesMut::new();
        bep_event
            .encode(&mut buf)
            .err_tip(|| "Could not encode PublishLifecycleEventRequest proto")?;
        if let Some(spool) = self.spool.as_ref() {
            spool_event(spool, bep_event, &stream_id, sequence_number, true, true)?;
        }

        let data = buf.freeze();
        for attempt in 1..=MAX_BEP_UPLOAD_ATTEMPTS {
            match store.update_oneshot(store_key.borrow(), data.clone()).await {
                Ok(()) => break,
                Err(err) if attempt < MAX_BEP_UPLOAD_ATTEMPTS => {
                    warn!(
                        attempt,
                        max = MAX_BEP_UPLOAD_ATTEMPTS,
                        ?err,
                        %store_key,
                        "Failed to store BEP lifecycle event, retrying"
                    );
                    sleep(Duration::from_secs_f32(0.1 * attempt as f32)).await;
                }
                Err(err) => {
                    return Err(err).err_tip(|| {
                        format!(
                            "Failed to store PublishLifecycleEventRequest for {store_key} after retries"
                        )
                    });
                }
            }
        }

        Ok(Response::new(()))
    }

    async fn inner_publish_build_tool_event_stream(
        &self,
        stream: Streaming<PublishBuildToolEventStreamRequest>,
        identity: Option<String>,
    ) -> Result<Response<PublishBuildToolEventStreamStream>, Error> {
        /// What is left to do for one event once it has been looked at in
        /// arrival order: its acknowledgement, and its key write if the key
        /// store is configured.
        type Prepared = (
            PublishBuildToolEventStreamResponse,
            Option<(StoreKey<'static>, Bytes)>,
        );

        fn prepare(
            spool: Option<&TelemetrySpool>,
            with_key_write: bool,
            request: PublishBuildToolEventStreamRequest,
            identity: String,
        ) -> Result<Prepared, Status> {
            let ordered_build_event = request
                .ordered_build_event
                .as_ref()
                .err_tip(|| "Expected ordered_build_event to be set")?;
            let stream_id = ordered_build_event
                .stream_id
                .as_ref()
                .err_tip(|| "Expected stream_id to be set")?
                .clone();

            let sequence_number = ordered_build_event.sequence_number;

            let bep_event = BepEvent {
                version: BEP_EVENT_VERSION,
                identity,
                event: Some(bep_event::Event::BuildToolEvent(request)),
            };
            let key_write = if with_key_write {
                let mut buf = BytesMut::new();
                bep_event
                    .encode(&mut buf)
                    .err_tip(|| "Could not encode PublishBuildToolEventStreamRequest proto")?;
                let store_key = StoreKey::Str(Cow::Owned(format!(
                    "BepEvent:be:{}:{}:{}",
                    stream_id.build_id, stream_id.invocation_id, sequence_number,
                )));
                Some((store_key, buf.freeze()))
            } else {
                None
            };
            if let Some(spool) = spool {
                spool_event(
                    spool,
                    bep_event,
                    &stream_id,
                    sequence_number,
                    false,
                    with_key_write,
                )?;
            }

            Ok((
                PublishBuildToolEventStreamResponse {
                    stream_id: Some(stream_id),
                    sequence_number,
                },
                key_write,
            ))
        }

        async fn write_key(
            store: &Store,
            store_key: StoreKey<'static>,
            data: Bytes,
        ) -> Result<(), Status> {
            for attempt in 1..=MAX_BEP_UPLOAD_ATTEMPTS {
                match store.update_oneshot(store_key.borrow(), data.clone()).await {
                    Ok(()) => break,
                    Err(err) if attempt < MAX_BEP_UPLOAD_ATTEMPTS => {
                        warn!(
                            attempt,
                            max = MAX_BEP_UPLOAD_ATTEMPTS,
                            ?err,
                            %store_key,
                            "Failed to store BEP build-tool event, retrying"
                        );
                        sleep(Duration::from_secs_f32(0.1 * attempt as f32)).await;
                    }
                    Err(err) => {
                        return Err(err).err_tip(
                            || "Failed to store PublishBuildToolEventStreamRequest after retries",
                        )?;
                    }
                }
            }
            Ok(())
        }

        let store = self.store.clone();
        let spool = self.spool.clone();
        let identity = identity.unwrap_or_default();
        let response_stream = stream
            .map(move |request| {
                // Here, in arrival order and before any write of this stream
                // is in flight, so its events reach the spool in the order
                // the client sent them.
                let prepared = request
                    .err_tip(|| "While receiving message in publish_build_tool_event_stream")
                    .map_err(Status::from)
                    .and_then(|request| {
                        prepare(spool.as_ref(), store.is_some(), request, identity.clone())
                    });
                let store = store.clone();
                async move {
                    let (response, key_write) = prepared?;
                    if let (Some(store), Some((store_key, data))) = (store, key_write) {
                        write_key(&store, store_key, data).await?;
                    }
                    Ok(response)
                }
            })
            .buffered(MAX_IN_FLIGHT_BEP_EVENTS);
        Ok(Response::new(Box::pin(response_stream)))
    }
}

type PublishBuildToolEventStreamStream = Pin<
    Box<dyn Stream<Item = Result<PublishBuildToolEventStreamResponse, Status>> + Send + 'static>,
>;

#[tonic::async_trait]
impl PublishBuildEvent for BepServer {
    type PublishBuildToolEventStreamStream = PublishBuildToolEventStreamStream;

    #[instrument(
        err,
        ret(level = Level::INFO),
        level = Level::ERROR,
        skip_all,
        fields(request = ?grpc_request.get_ref())
    )]
    async fn publish_lifecycle_event(
        &self,
        grpc_request: Request<PublishLifecycleEventRequest>,
    ) -> Result<Response<()>, Status> {
        self.inner_publish_lifecycle_event(grpc_request.into_inner(), get_identity())
            .await
            .map_err(Error::into)
    }

    #[instrument(
      err,
      level = Level::ERROR,
      skip_all,
      fields(request = ?grpc_request.get_ref())
    )]
    async fn publish_build_tool_event_stream(
        &self,
        grpc_request: Request<Streaming<PublishBuildToolEventStreamRequest>>,
    ) -> Result<Response<Self::PublishBuildToolEventStreamStream>, Status> {
        self.inner_publish_build_tool_event_stream(grpc_request.into_inner(), get_identity())
            .await
            .map_err(Error::into)
    }
}
