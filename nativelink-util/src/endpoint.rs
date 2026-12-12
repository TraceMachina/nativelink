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

use nativelink_config::cas_server::EndpointConfig;
use nativelink_error::{Code, Error, ResultExt};
use tonic::transport::Channel;

use crate::tls_utils;

/// Default endpoint timeout. If this value gets modified the documentation in
/// `cas_server.rs` must also be updated.
pub const DEFAULT_ENDPOINT_TIMEOUT_S: f32 = 5.;

/// Keepalive defaults for the scheduler connection, the same as a store's
/// gRPC endpoint (`tls_utils::endpoint`).
pub const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(30);
pub const DEFAULT_HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
pub const DEFAULT_HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// A configured number of seconds, or the default when unset (0).
const fn seconds_or(configured: u64, default: Duration) -> Duration {
    if configured > 0 {
        Duration::from_secs(configured)
    } else {
        default
    }
}

pub async fn connect_endpoint(endpoint: &EndpointConfig) -> Result<Channel, Error> {
    let timeout = endpoint.timeout.unwrap_or(DEFAULT_ENDPOINT_TIMEOUT_S);
    let timeout_duration = Duration::from_secs_f32(timeout);
    let tls_config = tls_utils::load_client_config(&endpoint.tls_config)
        .err_tip(|| "Parsing local worker TLS configuration")?;
    let channel = tls_utils::endpoint_from(&endpoint.uri, tls_config)
        .map_err(|e| {
            Error::from_std_err(Code::InvalidArgument, &e).append("Invalid URI for worker endpoint")
        })?
        .connect_timeout(timeout_duration)
        .timeout(timeout_duration)
        // Probes under and between the messages, so a
        // connection that has gone dead underneath fails
        // here instead of hanging every message on it.
        .tcp_keepalive(Some(seconds_or(
            endpoint.tcp_keepalive_s,
            DEFAULT_TCP_KEEPALIVE,
        )))
        .http2_keep_alive_interval(seconds_or(
            endpoint.http2_keepalive_interval_s,
            DEFAULT_HTTP2_KEEPALIVE_INTERVAL,
        ))
        .keep_alive_timeout(seconds_or(
            endpoint.http2_keepalive_timeout_s,
            DEFAULT_HTTP2_KEEPALIVE_TIMEOUT,
        ))
        .keep_alive_while_idle(true);

    channel.connect().await.map_err(|e| {
        Error::from_std_err(Code::Internal, &e)
            .append(format!("Could not connect to endpoint {}", endpoint.uri))
    })
}
