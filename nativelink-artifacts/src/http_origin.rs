// Copyright 2026 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Business Source License, Version 1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may request a copy of the License by emailing contact@nativelink.com.
//
// Use of this module requires an enterprise license agreement, which can be
// attained by emailing contact@nativelink.com or signing up for Nativelink
// Cloud at app.nativelink.com.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Streaming HTTP/HTTPS origin client for Artifactory migration and dual-mode
//! read-through fallback.

use core::time::Duration;
use std::collections::BTreeMap;

use nativelink_error::{Code, Error, make_err, make_input_err};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, LOCATION};
use reqwest::{Client, StatusCode, Url};

use crate::disk_cache::StagingWriter;

/// Maximum number of HTTP redirects followed per request.
const MAX_REDIRECTS: usize = 10;

/// Default per-request / per-chunk idle timeout for HTTP origin transfers.
pub const DEFAULT_HTTP_READ_TIMEOUT: Duration = Duration::from_mins(1);

/// Default TCP keepalive probe interval for HTTP origin connections.
pub const DEFAULT_HTTP_TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// Configuration for streaming downloads from an HTTP(S) artifact repository
/// (such as Artifactory) during migration.
#[derive(Clone, Debug)]
pub struct HttpOriginConfig {
    /// HTTP headers sent to the origin (e.g. `Authorization`, `X-JFrog-Art-Api`).
    ///
    /// Custom headers are only attached while requests remain on the exact same
    /// origin (`scheme`, `host`, `port`) as the initial URL; they are stripped
    /// permanently on any cross-origin redirect (such as a 302 from Artifactory
    /// to a presigned S3 or `CloudFront` URL).
    pub headers: BTreeMap<String, String>,
    /// Connection timeout.
    pub connect_timeout: Duration,
    /// Per-response / per-chunk idle timeout so stalled origin connections fail
    /// promptly instead of holding the worker's per-digest download lock.
    pub read_timeout: Option<Duration>,
    /// Optional TCP keepalive interval.
    pub tcp_keepalive: Option<Duration>,
    /// Optional overall transfer timeout (for 5 GiB artifacts over slower links,
    /// leave `None` or set generously while relying on `read_timeout` to detect
    /// stalls).
    pub timeout: Option<Duration>,
}

impl Default for HttpOriginConfig {
    fn default() -> Self {
        Self {
            headers: BTreeMap::new(),
            connect_timeout: Duration::from_secs(30),
            read_timeout: Some(DEFAULT_HTTP_READ_TIMEOUT),
            tcp_keepalive: Some(DEFAULT_HTTP_TCP_KEEPALIVE),
            timeout: None,
        }
    }
}

/// Constant-memory HTTP(S) streaming client for Artifactory migration and
/// fallback reads.
#[derive(Clone, Debug)]
pub struct HttpOriginClient {
    client: Client,
    headers: HeaderMap,
    read_timeout: Option<Duration>,
}

impl HttpOriginClient {
    /// Builds a new [`HttpOriginClient`].
    pub fn new(config: &HttpOriginConfig) -> Result<Self, Error> {
        drop(rustls::crypto::ring::default_provider().install_default());
        let mut headers = HeaderMap::new();
        for (k, v) in &config.headers {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|err| make_input_err!("Invalid HTTP header name '{k}': {err}"))?;
            let value = HeaderValue::from_str(v)
                .map_err(|err| make_input_err!("Invalid HTTP header value for '{k}': {err}"))?;
            headers.insert(name, value);
        }

        // Disable reqwest's built-in redirect follower so we control header
        // stripping across every redirect hop (reqwest does not strip custom
        // auth headers like `X-JFrog-Art-Api` on cross-origin redirects).
        let mut builder = Client::builder()
            .referer(false)
            .connect_timeout(config.connect_timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(read_timeout) = config.read_timeout {
            builder = builder.read_timeout(read_timeout);
        }
        if let Some(keepalive) = config.tcp_keepalive {
            builder = builder.tcp_keepalive(keepalive);
        }
        if let Some(timeout) = config.timeout {
            builder = builder.timeout(timeout);
        }
        let client = builder.build().map_err(|err| {
            make_err!(Code::Internal, "Failed to build HTTP origin client: {err}")
        })?;

        Ok(Self {
            client,
            headers,
            read_timeout: config.read_timeout,
        })
    }

    /// Streams the body of `url` directly into `staging` in bounded chunks.
    /// Digest verification happens automatically when `staging` is published by
    /// [`crate::disk_cache::DiskCache`].
    pub async fn download_to_staging(
        &self,
        url: &str,
        mut staging: StagingWriter,
    ) -> Result<StagingWriter, Error> {
        let initial_url = Url::parse(url)
            .map_err(|err| make_input_err!("Invalid HTTP origin URL '{url}': {err}"))?;
        validate_http_scheme(&initial_url, url)?;

        let mut current_url = initial_url.clone();
        let mut still_on_initial_origin = true;
        let mut response = None;

        for hop in 0..=MAX_REDIRECTS {
            let mut req = self.client.get(current_url.clone());
            if still_on_initial_origin && !self.headers.is_empty() {
                req = req.headers(self.headers.clone());
            }

            let resp = await_with_optional_timeout(req.send(), self.read_timeout, || {
                format!("HTTP origin request timed out for '{current_url}'")
            })
            .await?
            .map_err(|err| {
                let code = if err.is_timeout() {
                    Code::DeadlineExceeded
                } else {
                    Code::Unavailable
                };
                make_err!(code, "Failed to request HTTP origin '{current_url}': {err}")
            })?;

            if resp.status().is_redirection() {
                if hop == MAX_REDIRECTS {
                    return Err(make_err!(
                        Code::Unavailable,
                        "HTTP origin '{url}' exceeded maximum redirect limit ({MAX_REDIRECTS})"
                    ));
                }
                let location = resp
                    .headers()
                    .get(LOCATION)
                    .ok_or_else(|| {
                        make_err!(
                            Code::Unavailable,
                            "HTTP origin '{current_url}' returned redirect {} without Location header",
                            resp.status()
                        )
                    })?
                    .to_str()
                    .map_err(|err| {
                        make_err!(
                            Code::Unavailable,
                            "HTTP origin '{current_url}' returned non-UTF-8 Location header: {err}"
                        )
                    })?;
                let next_url = current_url.join(location).map_err(|err| {
                    make_err!(
                        Code::Unavailable,
                        "HTTP origin '{current_url}' returned invalid redirect Location '{location}': {err}"
                    )
                })?;
                validate_http_scheme(&next_url, location)?;
                still_on_initial_origin =
                    still_on_initial_origin && is_same_origin(&initial_url, &next_url);
                current_url = next_url;
                continue;
            }

            response = Some(resp);
            break;
        }

        let mut response = response.ok_or_else(|| {
            make_err!(
                Code::Unavailable,
                "HTTP origin '{url}' failed to produce a final response"
            )
        })?;

        if response.status() != StatusCode::OK {
            let status = response.status();
            let code = if status == StatusCode::NOT_FOUND {
                Code::NotFound
            } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                Code::PermissionDenied
            } else {
                Code::Unavailable
            };
            return Err(make_err!(
                code,
                "HTTP origin '{current_url}' returned status {status}"
            ));
        }

        loop {
            let maybe_chunk =
                await_with_optional_timeout(response.chunk(), self.read_timeout, || {
                    format!("HTTP origin body read timed out for '{current_url}'")
                })
                .await?
                .map_err(|err| {
                    let code = if err.is_timeout() {
                        Code::DeadlineExceeded
                    } else {
                        Code::Unavailable
                    };
                    make_err!(
                        code,
                        "HTTP origin transfer interrupted for '{current_url}': {err}"
                    )
                })?;

            let Some(chunk) = maybe_chunk else {
                break;
            };
            if !chunk.is_empty() {
                staging.write_chunk(&chunk).await?;
            }
        }

        Ok(staging)
    }
}

fn validate_http_scheme(url: &Url, display: &str) -> Result<(), Error> {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(make_input_err!(
            "HTTP origin URL '{display}' must use http or https scheme with a host"
        ));
    }
    Ok(())
}

fn is_same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.port_or_known_default() == b.port_or_known_default()
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
}

async fn await_with_optional_timeout<F, T, M>(
    fut: F,
    timeout: Option<Duration>,
    message: M,
) -> Result<T, Error>
where
    F: Future<Output = T>,
    M: FnOnce() -> String,
{
    match timeout {
        Some(limit) => tokio::time::timeout(limit, fut)
            .await
            .map_err(|_| make_err!(Code::DeadlineExceeded, "{}", message())),
        None => Ok(fut.await),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_origin_checks_scheme_host_and_port() {
        let base = Url::parse("https://artifactory.internal/artifactory/a.bin").unwrap();
        assert!(is_same_origin(
            &base,
            &Url::parse("https://ARTIFACTORY.INTERNAL:443/artifactory/b.bin").unwrap()
        ));
        assert!(!is_same_origin(
            &base,
            &Url::parse("http://artifactory.internal/artifactory/b.bin").unwrap()
        ));
        assert!(!is_same_origin(
            &base,
            &Url::parse("https://s3.amazonaws.com/bucket/b.bin").unwrap()
        ));
        assert!(!is_same_origin(
            &base,
            &Url::parse("https://artifactory.internal:8443/artifactory/b.bin").unwrap()
        ));
    }
}
