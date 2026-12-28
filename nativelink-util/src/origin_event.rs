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

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use base64::Engine;
use base64::prelude::BASE64_STANDARD_NO_PAD;
use nativelink_error::Error;
use nativelink_proto::build::bazel::remote::execution::v2::RequestMetadata;
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    Event, OriginEvent, event, request_event, response_event, stream_event,
};
use prost::Message;
use rand::RngCore;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tracing::{info, warn};

use crate::metrics::record_origin_events_dropped;

static NODE_ID: OnceLock<[u8; 6]> = OnceLock::new();

/// Custom OpenTelemetry baggage key used to carry Bazel `RequestMetadata`.
pub const BAZEL_METADATA_KEY: &str = "bazel.metadata";

#[must_use]
pub fn request_metadata_to_baggage(metadata: &RequestMetadata) -> String {
    BASE64_STANDARD_NO_PAD.encode(metadata.encode_to_vec())
}

pub fn request_metadata_from_baggage(value: &str) -> Result<RequestMetadata, Error> {
    let decoded = BASE64_STANDARD_NO_PAD
        .decode(value.as_bytes())
        .map_err(Error::from)?;
    RequestMetadata::decode(&*decoded).map_err(Error::from)
}

/// Returns a unique ID for the given event.
/// This ID is used to identify the event type.
/// The max value that could be output is 0x0FFF,
/// meaning you may use the first nibble for other
/// purposes.
#[inline]
pub const fn get_id_for_event(event: &Event) -> [u8; 2] {
    match &event.event {
        None => [0x00, 0x00],
        Some(event::Event::Request(req)) => match req.event {
            None => [0x01, 0x00],
            Some(request_event::Event::GetCapabilitiesRequest(_)) => [0x01, 0x01],
            Some(request_event::Event::GetActionResultRequest(_)) => [0x01, 0x02],
            Some(request_event::Event::UpdateActionResultRequest(_)) => [0x01, 0x03],
            Some(request_event::Event::FindMissingBlobsRequest(_)) => [0x01, 0x04],
            Some(request_event::Event::BatchReadBlobsRequest(_)) => [0x01, 0x05],
            Some(request_event::Event::BatchUpdateBlobsRequest(_)) => [0x01, 0x06],
            Some(request_event::Event::GetTreeRequest(_)) => [0x01, 0x07],
            Some(request_event::Event::ReadRequest(_)) => [0x01, 0x08],
            Some(request_event::Event::WriteRequest(())) => [0x01, 0x09],
            Some(request_event::Event::QueryWriteStatusRequest(_)) => [0x01, 0x0A],
            Some(request_event::Event::ExecuteRequest(_)) => [0x01, 0x0B],
            Some(request_event::Event::WaitExecutionRequest(_)) => [0x01, 0x0C],
            Some(request_event::Event::SchedulerStartExecute(_)) => [0x01, 0x0D],
            Some(request_event::Event::FetchBlobRequest(_)) => [0x01, 0x0E],
            Some(request_event::Event::PushBlobRequest(_)) => [0x01, 0x0F],
        },
        Some(event::Event::Response(res)) => match res.event {
            None => [0x02, 0x00],
            Some(response_event::Event::Error(_)) => [0x02, 0x01],
            Some(response_event::Event::ServerCapabilities(_)) => [0x02, 0x02],
            Some(response_event::Event::ActionResult(_)) => [0x02, 0x03],
            Some(response_event::Event::FindMissingBlobsResponse(_)) => [0x02, 0x04],
            Some(response_event::Event::BatchReadBlobsResponse(_)) => [0x02, 0x05],
            Some(response_event::Event::BatchUpdateBlobsResponse(_)) => [0x02, 0x06],
            Some(response_event::Event::WriteResponse(_)) => [0x02, 0x07],
            Some(response_event::Event::QueryWriteStatusResponse(_)) => [0x02, 0x08],
            Some(response_event::Event::Empty(())) => [0x02, 0x09],
            Some(response_event::Event::FetchBlobResponse(_)) => [0x02, 0x0A],
            Some(response_event::Event::PushBlobResponse(_)) => [0x02, 0x0B],
            Some(response_event::Event::ActionResourceUsage(_)) => [0x02, 0x0C],
            Some(response_event::Event::ActionAttemptEnded(_)) => [0x02, 0x0D],
        },
        Some(event::Event::Stream(stream)) => match stream.event {
            None => [0x03, 0x00],
            Some(stream_event::Event::Error(_)) => [0x03, 0x01],
            Some(stream_event::Event::GetTreeResponse(_)) => [0x03, 0x02],
            Some(stream_event::Event::DataLength(_)) => [0x03, 0x03],
            Some(stream_event::Event::WriteRequest(_)) => [0x03, 0x04],
            Some(stream_event::Event::Operation(_)) => [0x03, 0x05],
            Some(stream_event::Event::Closed(())) => [0x03, 0x06], // Special case when stream has terminated.
        },
    }
}

/// Returns a unique node ID for this process.
pub fn get_node_id(event: Option<&Event>) -> [u8; 6] {
    let mut node_id = *NODE_ID.get_or_init(|| {
        let mut out = [0; 6];
        rand::rng().fill_bytes(&mut out);
        out
    });
    let Some(event) = event else {
        return node_id;
    };
    let event_id = get_id_for_event(event);
    node_id[0] = (node_id[0] & 0xF0) | event_id[0];
    node_id[1] = event_id[1];
    node_id
}

/// The kind of a scheduler start event, as [`origin_event_kind`] names it.
pub const KIND_SCHEDULER_START_EXECUTE: &str = "scheduler_start_execute";

/// The kind of an origin event as a metric attribute. The scheduler emits
/// three kinds; every other event shares one value, so the attribute stays
/// bounded.
pub const fn origin_event_kind(event: Option<&Event>) -> &'static str {
    let Some(event) = event else {
        return "other";
    };
    match &event.event {
        Some(event::Event::Request(request)) => match request.event {
            Some(request_event::Event::SchedulerStartExecute(_)) => KIND_SCHEDULER_START_EXECUTE,
            _ => "other",
        },
        Some(event::Event::Response(response)) => match response.event {
            Some(response_event::Event::ActionResourceUsage(_)) => "action_resource_usage",
            Some(response_event::Event::ActionAttemptEnded(_)) => "action_attempt_ended",
            _ => "other",
        },
        _ => "other",
    }
}

/// One line per run of drops, not one per event.
static DROPPING: AtomicBool = AtomicBool::new(false);

fn note_queued() {
    if DROPPING.load(Ordering::Relaxed) && DROPPING.swap(false, Ordering::Relaxed) {
        info!("Origin events are being queued again");
    }
}

fn note_dropped(reason: &'static str, kind: &'static str) {
    record_origin_events_dropped(reason, kind, 1);
    if !DROPPING.swap(true, Ordering::Relaxed) {
        warn!(
            reason,
            kind, "Dropping origin events; telemetry.origin_events.dropped counts them"
        );
    }
}

/// Hands an event to the publisher without waiting and says whether it was
/// queued. Origin events are telemetry: a queue that is full because the
/// event store is slow must not hold the scheduler, so the event is dropped
/// and counted instead.
pub fn publish_origin_event(tx: &mpsc::Sender<OriginEvent>, origin_event: OriginEvent) -> bool {
    let kind = origin_event_kind(origin_event.event.as_ref());
    match tx.try_send(origin_event) {
        Ok(()) => {
            note_queued();
            true
        }
        Err(err) => {
            note_dropped(
                match err {
                    TrySendError::Full(_) => "full",
                    TrySendError::Closed(_) => "closed",
                },
                kind,
            );
            false
        }
    }
}

/// Takes an event's place in the publisher's queue before the work the
/// event reports, without waiting. With the place in hand the event cannot
/// be dropped afterwards, so its id can be given out as the parent of later
/// events. `None`, counted as a dropped event of `kind`, when the queue has
/// no room.
pub fn reserve_origin_event<'a>(
    tx: &'a mpsc::Sender<OriginEvent>,
    kind: &'static str,
) -> Option<mpsc::Permit<'a, OriginEvent>> {
    match tx.try_reserve() {
        Ok(place) => {
            note_queued();
            Some(place)
        }
        Err(err) => {
            note_dropped(
                match err {
                    TrySendError::Full(()) => "full",
                    TrySendError::Closed(()) => "closed",
                },
                kind,
            );
            None
        }
    }
}

fn serialize_request_metadata<S>(
    value: &Option<RequestMetadata>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        Some(msg) => serializer.serialize_some(&BASE64_STANDARD_NO_PAD.encode(msg.encode_to_vec())),
        None => serializer.serialize_none(),
    }
}

fn deserialize_request_metadata<'de, D>(
    deserializer: D,
) -> Result<Option<RequestMetadata>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt {
        Some(s) => {
            let decoded = BASE64_STANDARD_NO_PAD
                .decode(s.as_bytes())
                .map_err(serde::de::Error::custom)?;
            RequestMetadata::decode(&*decoded)
                .map_err(serde::de::Error::custom)
                .map(Some)
        }
        None => Ok(None),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginMetadata {
    pub identity: String,
    #[serde(
        serialize_with = "serialize_request_metadata",
        deserialize_with = "deserialize_request_metadata"
    )]
    pub bazel_metadata: Option<RequestMetadata>,
}
