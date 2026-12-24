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
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, StatusCode};

use crate::disk_cache::StagingWriter;

/// Configuration for streaming downloads from an HTTP(S) artifact repository
/// (such as Artifactory) during migration.
#[derive(Clone, Debug)]
pub struct HttpOriginConfig {
    /// HTTP headers sent to the origin (e.g. `Authorization`, `X-JFrog-Art-Api`).
    pub headers: BTreeMap<String, String>,
    /// Connection timeout.
    pub connect_timeout: Duration,
    /// Optional overall transfer timeout (for 5 GiB artifacts over slower links,
    /// leave `None` or set generously).
    pub timeout: Option<Duration>,
}

impl Default for HttpOriginConfig {
    fn default() -> Self {
        Self {
            headers: BTreeMap::new(),
            connect_timeout: Duration::from_secs(30),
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

        let mut builder = Client::builder()
            .referer(false)
            .connect_timeout(config.connect_timeout)
            .redirect(reqwest::redirect::Policy::limited(10));
        if let Some(timeout) = config.timeout {
            builder = builder.timeout(timeout);
        }
        let client = builder.build().map_err(|err| {
            make_err!(Code::Internal, "Failed to build HTTP origin client: {err}")
        })?;

        Ok(Self { client, headers })
    }

    /// Streams the body of `url` directly into `staging` in bounded chunks.
    /// Digest verification happens automatically when `staging` is published by
    /// [`crate::disk_cache::DiskCache`].
    pub async fn download_to_staging(
        &self,
        url: &str,
        mut staging: StagingWriter,
    ) -> Result<StagingWriter, Error> {
        let parsed = reqwest::Url::parse(url)
            .map_err(|err| make_input_err!("Invalid HTTP origin URL '{url}': {err}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(make_input_err!(
                "HTTP origin URL '{url}' must use http or https scheme"
            ));
        }

        let mut response = self
            .client
            .get(parsed)
            .headers(self.headers.clone())
            .send()
            .await
            .map_err(|err| {
                make_err!(
                    Code::Unavailable,
                    "Failed to request HTTP origin '{url}': {err}"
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
                "HTTP origin '{url}' returned status {status}"
            ));
        }

        while let Some(chunk) = response.chunk().await.map_err(|err| {
            make_err!(
                Code::Unavailable,
                "HTTP origin transfer interrupted for '{url}': {err}"
            )
        })? {
            if !chunk.is_empty() {
                staging.write_chunk(&chunk).await?;
            }
        }

        Ok(staging)
    }
}
