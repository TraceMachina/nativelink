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

//! Reads object-store blobs through an HTTP read proxy, such as a node-local
//! or peer-to-peer cache, instead of straight from the bucket.
//!
//! A store opts in by implementing [`PresignedGetUrl`] and calling
//! [`HttpReadProxy::get_part`] from its own `get_part`. The store keeps
//! uploads and existence checks; the proxy only ever serves reads. Presigned
//! URLs carry credentials, so they never appear in errors, logs or `Debug`
//! output.

use core::fmt;
use core::time::Duration;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::unfold;
use http::StatusCode;
use http::header::{CONTENT_RANGE, RANGE};
use nativelink_config::stores::{CommonObjectSpec, ReadProxyFallback, ReadProxySpec, Retry};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_util::buf_channel::DropCloserWriteHalf;
use nativelink_util::retry::{Retrier, RetryResult};
use nativelink_util::store_trait::StoreKey;
use tokio::time::sleep;

use crate::common_s3_utils::install_default_rustls_crypto_provider;

/// The one thing a store provides to read through the proxy: a URL that
/// fetches the object from its origin without further credentials.
#[async_trait]
pub trait PresignedGetUrl: Send + Sync {
    /// A `GET` URL for `key`, valid for at least `expires_in`.
    async fn presigned_get_url(
        &self,
        key: &StoreKey<'_>,
        expires_in: Duration,
    ) -> Result<String, Error>;
}

/// The HTTP client and settings for reading through a proxy. Built once per
/// store from its [`ReadProxySpec`].
pub struct HttpReadProxy {
    client: reqwest::Client,
    url_prefix: String,
    presign_expiry: Duration,
    min_size_bytes: u64,
    fallback: ReadProxyFallback,
    retrier: Retrier,
}

impl fmt::Debug for HttpReadProxy {
    // The prefix is the proxy's own address and carries no credentials; the
    // presigned origin URLs never live on this struct.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpReadProxy")
            .field("url_prefix", &self.url_prefix)
            .field("min_size_bytes", &self.min_size_bytes)
            .field("fallback", &self.fallback)
            .finish_non_exhaustive()
    }
}

impl HttpReadProxy {
    /// Builds the proxy with a default HTTP client: rustls with the webpki
    /// roots, like the other object stores.
    pub fn new(spec: &ReadProxySpec, retry: &Retry) -> Result<Self, Error> {
        install_default_rustls_crypto_provider();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self::with_client_builder(
            spec,
            retry,
            reqwest::Client::builder().use_preconfigured_tls(tls_config),
        )
    }

    /// Builds the proxy on a caller's client builder, so a store can reuse
    /// its own TLS, DNS resolver and connection-pool settings. The spec's
    /// connect and read timeouts are applied on top.
    pub fn with_client_builder(
        spec: &ReadProxySpec,
        retry: &Retry,
        builder: reqwest::ClientBuilder,
    ) -> Result<Self, Error> {
        let client = builder
            .connect_timeout(Duration::from_secs(spec.connect_timeout_s))
            .read_timeout(Duration::from_secs(spec.read_timeout_s))
            .build()
            .map_err(|e| {
                make_err!(
                    Code::InvalidArgument,
                    "Failed to build the read proxy HTTP client: {}",
                    e.without_url()
                )
            })?;
        Ok(Self {
            client,
            url_prefix: spec.url_prefix.clone(),
            presign_expiry: Duration::from_secs(spec.presign_expiry_s),
            min_size_bytes: spec.min_size_bytes,
            fallback: spec.fallback,
            retrier: Retrier::new(
                Arc::new(|duration| Box::pin(sleep(duration))),
                retry.make_jitter_fn(),
                retry.clone(),
            )
            .with_client("http_read_proxy"),
        })
    }

    pub const fn fallback(&self) -> ReadProxyFallback {
        self.fallback
    }

    /// Whether a read of `key` should go through the proxy: only
    /// content-addressed blobs of at least `min_size_bytes`. Smaller blobs
    /// are cheaper to read straight from the bucket, and a key that is not a
    /// digest names mutable data the proxy must not cache, so it stays on
    /// the bucket.
    pub const fn should_proxy(&self, key: &StoreKey<'_>) -> bool {
        match key {
            StoreKey::Digest(digest) => digest.size_bytes() >= self.min_size_bytes,
            StoreKey::Str(_) => false,
        }
    }

    /// Reads `length` bytes of `key` from `offset` into `writer` through the
    /// proxy, then sends EOF. A failed attempt is retried from the first
    /// byte not yet sent, so the writer never sees a byte twice.
    pub async fn get_part(
        &self,
        source: &dyn PresignedGetUrl,
        key: &StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        let end_inclusive = match length {
            Some(0) => {
                return writer
                    .send_eof()
                    .err_tip(|| "Failed to send EOF for an empty read proxy read");
            }
            Some(length) => Some(
                offset
                    .checked_add(length - 1)
                    .err_tip(|| "Integer overflow protection triggered")?,
            ),
            None => None,
        };
        let already_written = writer.get_bytes_written();
        self.retrier
            .retry(unfold(writer, move |writer| async move {
                let start = offset + (writer.get_bytes_written() - already_written);
                let result = self
                    .attempt(source, key, writer, start, end_inclusive)
                    .await;
                Some((result, writer))
            }))
            .await
    }

    async fn attempt(
        &self,
        source: &dyn PresignedGetUrl,
        key: &StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        start: u64,
        end_inclusive: Option<u64>,
    ) -> RetryResult<()> {
        let origin = match source.presigned_get_url(key, self.presign_expiry).await {
            Ok(origin) => origin,
            Err(e) => return RetryResult::Err(e.append("Failed to presign read proxy URL")),
        };
        let range = end_inclusive.map_or_else(
            || format!("bytes={start}-"),
            |end| format!("bytes={start}-{end}"),
        );
        let response = match self
            .client
            .get(format!("{}{origin}", self.url_prefix))
            .header(RANGE, range)
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => {
                return RetryResult::Retry(make_err!(
                    Code::Unavailable,
                    "Read proxy request for {} failed: {}",
                    key.as_str(),
                    e.without_url()
                ));
            }
        };

        // Bytes this attempt must deliver, from the response's own framing.
        let expected = match response.status() {
            StatusCode::PARTIAL_CONTENT => {
                let content_range = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range);
                let Some((first, last, total)) = content_range.filter(|r| r.0 == start) else {
                    return RetryResult::Retry(make_err!(
                        Code::Unavailable,
                        "Read proxy answered {} with a Content-Range that does not start at byte {start}",
                        key.as_str()
                    ));
                };
                // A short answer can still be internally consistent, so the
                // range must also end where a complete answer ends: at the
                // requested end, or at the end of the object if that comes
                // first. Checked before any byte reaches the writer.
                let complete_last = match (end_inclusive, total) {
                    (Some(end), Some(total)) => Some(end.min(total - 1)),
                    (None, Some(total)) => Some(total - 1),
                    (Some(end), None) => Some(end),
                    (None, None) => None,
                };
                if complete_last != Some(last) {
                    return RetryResult::Retry(make_err!(
                        Code::Unavailable,
                        "Read proxy answered {} with bytes {first}-{last} of {}, which does not complete the requested range",
                        key.as_str(),
                        total.map_or_else(|| "*".to_string(), |t| t.to_string())
                    ));
                }
                Some(last - first + 1)
            }
            // A full body is only usable when the read started at byte 0.
            StatusCode::OK if start == 0 => response.content_length(),
            StatusCode::NOT_FOUND => {
                return RetryResult::Err(make_err!(
                    Code::NotFound,
                    "Read proxy found no object for {}",
                    key.as_str()
                ));
            }
            status => {
                return RetryResult::Retry(make_err!(
                    Code::Unavailable,
                    "Read proxy answered {} with HTTP {status}",
                    key.as_str()
                ));
            }
        };
        let requested = end_inclusive.map(|end| end - start + 1);
        let mut remaining = match (expected, requested) {
            (Some(expected), Some(requested)) => Some(expected.min(requested)),
            (expected, requested) => expected.or(requested),
        };

        let mut body = response.bytes_stream();
        while remaining != Some(0) {
            let Some(chunk) = body.next().await else {
                break;
            };
            let mut bytes = match chunk {
                Ok(bytes) => bytes,
                Err(e) => {
                    return RetryResult::Retry(make_err!(
                        Code::Aborted,
                        "Read proxy body for {} broke off: {}",
                        key.as_str(),
                        e.without_url()
                    ));
                }
            };
            if let Some(left) = remaining {
                // The proxy may send more than was asked for; never pass on
                // bytes beyond the requested range.
                if bytes.len() as u64 > left {
                    bytes.truncate(usize::try_from(left).unwrap_or(usize::MAX));
                }
                remaining = Some(left - bytes.len() as u64);
            }
            if bytes.is_empty() {
                continue;
            }
            if let Err(e) = writer.send(bytes).await {
                return RetryResult::Err(e.append("Failed to send read proxy bytes to consumer"));
            }
        }
        if expected.is_some() && remaining.is_some_and(|left| left > 0) {
            return RetryResult::Retry(make_err!(
                Code::Aborted,
                "Read proxy body for {} ended {} bytes short",
                key.as_str(),
                remaining.unwrap_or_default()
            ));
        }
        match writer.send_eof() {
            Ok(()) => RetryResult::Ok(()),
            Err(e) => RetryResult::Err(e.append("Failed to send read proxy EOF to consumer")),
        }
    }
}

/// For providers that do not read through a proxy yet: refuse to start with
/// `read_proxy` set rather than silently ignore it.
pub fn reject_read_proxy(common: &CommonObjectSpec, provider: &str) -> Result<(), Error> {
    if common.read_proxy.is_some() {
        return Err(make_err!(
            Code::InvalidArgument,
            "read_proxy is not supported by the {provider} object store yet"
        ));
    }
    Ok(())
}

/// Parses `bytes {first}-{last}/{total or *}`; the total is `None` for `*`.
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let (first, last): (u64, u64) = (first.trim().parse().ok()?, last.trim().parse().ok()?);
    let total = match total.trim() {
        "*" => None,
        total => Some(total.parse::<u64>().ok()?),
    };
    (first <= last && total.is_none_or(|total| last < total)).then_some((first, last, total))
}
