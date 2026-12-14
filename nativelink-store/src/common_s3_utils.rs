// Copyright 2025 Trace Machina, Inc. All rights reserved.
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
use core::pin::Pin;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::{Context, Poll};
use core::time::Duration;
use std::sync::Arc;

use aws_config::retry::ErrorKind::TransientError;
use aws_sdk_s3::operation::abort_multipart_upload::AbortMultipartUploadError;
use aws_smithy_runtime_api::client::http::{
    HttpClient as SmithyHttpClient, HttpConnector as SmithyHttpConnector, HttpConnectorFuture,
    HttpConnectorSettings, SharedHttpConnector,
};
use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_runtime_api::http::Response;
use aws_smithy_types::body::SdkBody;
use bytes::{Bytes, BytesMut};
use futures::Stream;
use http_body::{Frame, SizeHint};
use http_body_util::BodyExt;
use hyper::{Method, Request};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client as LegacyClient;
use hyper_util::client::legacy::connect::HttpConnector as LegacyHttpConnector;
use hyper_util::rt::TokioExecutor;
use nativelink_config::stores::CommonObjectSpec;
// Note: S3 store should be very careful about the error codes it returns
// when in a retryable wrapper. Always prefer Code::Aborted or another
// retryable code over Code::InvalidArgument or make_input_err!().
// ie: Don't import make_input_err!() to help prevent this.
use nativelink_error::{Code, Error, make_err};
use nativelink_util::buf_channel::DropCloserReadHalf;
use nativelink_util::metrics::record_object_store_request_wait;
use nativelink_util::retry::{Retrier, RetryResult};
use nativelink_util::{background_spawn, fs};
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep, sleep};
use tracing::{info, warn};

/// Failed multipart uploads the process aborts at once. Past this, an
/// upload's parts are left to the bucket's lifecycle rule for incomplete
/// uploads, so an outage that fails many uploads does not pile up aborts.
static ABORTS: Semaphore = Semaphore::const_new(16);

/// Failed multipart uploads left to the bucket's lifecycle rule because
/// [`ABORTS`] was full.
static ABORTS_LEFT: AtomicU64 = AtomicU64::new(0);

/// How many failed multipart uploads this process left to the bucket's
/// lifecycle rule instead of aborting them.
pub fn multipart_aborts_left_to_lifecycle() -> u64 {
    ABORTS_LEFT.load(Ordering::Relaxed)
}

/// A permit from the S3 store's request pool when its requests are bounded,
/// counted on `store.object.request_waits` when none was free. See
/// `CommonObjectSpec::max_concurrent_requests`.
pub(crate) async fn request_permit(
    requests: Option<&Arc<Semaphore>>,
) -> Option<OwnedSemaphorePermit> {
    let requests = requests?;
    if requests.available_permits() == 0 {
        record_object_store_request_wait("s3");
    }
    Some(
        Arc::clone(requests)
            .acquire_owned()
            .await
            .expect("The request permit pool is never closed"),
    )
}

/// Aborts a failed multipart upload on a task of its own, so the upload's
/// error is not held up by the abort's retries or by `requests`. An upload
/// the endpoint no longer has is gone already and is not asked about again.
pub(crate) fn abort_multipart_upload(
    store: &'static str,
    client: Arc<aws_sdk_s3::Client>,
    retrier: Retrier,
    requests: Option<Arc<Semaphore>>,
    bucket: String,
    key: String,
    upload_id: String,
) {
    let Ok(slot) = ABORTS.try_acquire() else {
        let left = ABORTS_LEFT.fetch_add(1, Ordering::Relaxed) + 1;
        warn!(
            store,
            key,
            left,
            "Too many multipart aborts in flight; the bucket's lifecycle rule removes this upload's parts"
        );
        return;
    };
    background_spawn!("abort_multipart_upload", async move {
        let _slot = slot;
        let (client, requests, bucket, key, upload_id) =
            (&client, &requests, &bucket, &key, &upload_id);
        let result = retrier
            .retry(futures::stream::unfold((), move |()| async move {
                // Each attempt takes its own, so none is held across a retry's wait.
                let _request_permit = request_permit(requests.as_ref()).await;
                let result = client
                    .abort_multipart_upload()
                    .bucket(bucket)
                    .key(key)
                    .upload_id(upload_id)
                    .send()
                    .await;
                Some((
                    match result {
                        Ok(_) => RetryResult::Ok(()),
                        Err(err)
                            if err
                                .as_service_error()
                                .is_some_and(AbortMultipartUploadError::is_no_such_upload) =>
                        {
                            RetryResult::Ok(())
                        }
                        Err(err) => RetryResult::Retry(Error::from_std_err(Code::Aborted, &err)),
                    },
                    (),
                ))
            }))
            .await;
        if let Err(err) = result {
            info!(
                ?err,
                store, key, "Failed to abort a failed multipart upload"
            );
        }
    });
}

pub(crate) fn install_default_rustls_crypto_provider() {
    drop(rustls::crypto::ring::default_provider().install_default());
}

#[derive(Clone)]
pub struct TlsClient {
    client: LegacyClient<HttpsConnector<LegacyHttpConnector>, SdkBody>,
    retrier: Retrier,
    /// The SDK's connect timeout, from the settings it hands each request.
    connect_timeout: Option<Duration>,
}

impl TlsClient {
    pub fn new(common: &CommonObjectSpec) -> Result<Self, Error> {
        Self::new_with_http_support(common, common.insecure_allow_http)
    }

    /// Creates a client for AWS credential discovery.
    ///
    /// The default credential chain uses plain HTTP for link-local metadata
    /// services, including the EKS Pod Identity, ECS, and EC2 providers.
    pub fn new_for_credentials(common: &CommonObjectSpec) -> Result<Self, Error> {
        Self::new_with_http_support(common, true)
    }

    fn new_with_http_support(common: &CommonObjectSpec, allow_http: bool) -> Result<Self, Error> {
        install_default_rustls_crypto_provider();

        let connector_with_roots = HttpsConnectorBuilder::new()
            .try_with_platform_verifier()
            .map_err(|e| {
                make_err!(
                    Code::InvalidArgument,
                    "Failed to load CA root certificates for the TLS client: {e}. \
                     Mount a CA bundle into the container and point SSL_CERT_FILE \
                     or SSL_CERT_DIR at it."
                )
            })?;

        let connector_with_schemes = if allow_http {
            connector_with_roots.https_or_http()
        } else {
            connector_with_roots.https_only()
        };

        let connector = if common.disable_http2 {
            connector_with_schemes.enable_http1().build()
        } else {
            connector_with_schemes.enable_http1().enable_http2().build()
        };

        Ok(Self::with_https_connector(common, connector))
    }

    pub fn with_https_connector(
        common: &CommonObjectSpec,
        connector: HttpsConnector<LegacyHttpConnector>,
    ) -> Self {
        install_default_rustls_crypto_provider();

        // One body frame buffered per HTTP/2 stream, so a pull from the body
        // follows what the connection has sent rather than running a
        // megabyte ahead of it.
        let client = LegacyClient::builder(TokioExecutor::new())
            .http2_max_send_buf_size(BODY_FRAME_BYTES)
            .build(connector);

        Self {
            client,
            retrier: Retrier::new(
                Arc::new(|duration| Box::pin(sleep(duration))),
                common.retry.make_jitter_fn(),
                common.retry.clone(),
            )
            .with_client("s3_http"),
            connect_timeout: None,
        }
    }
}

impl core::fmt::Debug for TlsClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> Result<(), core::fmt::Error> {
        f.debug_struct("TlsClient").finish_non_exhaustive()
    }
}

impl SmithyHttpClient for TlsClient {
    fn http_connector(
        &self,
        settings: &HttpConnectorSettings,
        _components: &RuntimeComponents,
    ) -> SharedHttpConnector {
        SharedHttpConnector::new(Self {
            client: self.client.clone(),
            retrier: self.retrier.clone(),
            connect_timeout: settings.connect_timeout(),
        })
    }
}

struct RequestBuilder<'a> {
    components: &'a RequestComponents,
}

impl<'a> RequestBuilder<'a> {
    #[inline]
    const fn new(components: &'a RequestComponents) -> Self {
        Self { components }
    }

    #[inline]
    #[allow(unused_qualifications, reason = "false positive on hyper::http::Error")]
    fn build(&self) -> Result<Request<SdkBody>, hyper::http::Error> {
        let mut req_builder = Request::builder()
            .method(self.components.method.clone())
            .uri(self.components.uri.clone())
            .version(self.components.version);

        let headers_map = req_builder.headers_mut().unwrap();
        for (name, value) in &self.components.headers {
            headers_map.insert(name, value.clone());
        }

        match &self.components.body_data {
            BufferedBodyState::Cloneable(body) => {
                let cloned_body = body.try_clone().expect("Body should be cloneable");
                req_builder.body(cloned_body)
            }
            BufferedBodyState::Buffered(bytes) => req_builder.body(SdkBody::from(bytes.clone())),
            BufferedBodyState::Empty => req_builder.body(SdkBody::empty()),
        }
    }
}

/// How long a request may wait on the object store with no byte moved, while
/// whoever reads it is waiting, before it fails and the store's retry takes
/// over. Time its reader spends elsewhere, behind a slow client, does not
/// count, so a slow consumer is never mistaken for a stalled peer.
const STALL_TIMEOUT: Duration = Duration::from_mins(1);

/// How long a single `PutObject` (every blob under the 5 MiB multipart
/// threshold) may wait for a connection, and the base of its wait for the
/// answer.
/// S3's guidance for requests under 512 KB is to retry one that has not
/// returned in 2 s; this is five times that.
const SINGLE_PUT_STALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The slowest path, per connection, a single `PutObject` is never cut on.
/// Its last byte is when the connection takes it, not when S3 has it: the
/// kernel's buffers and any proxy's may still hold the whole body, so the wait
/// for the answer allows for all of it at this rate.
const SINGLE_PUT_FLOOR_BYTES_PER_S: u32 = 128 * 1024;

/// How long a single `PutObject` of `size` bytes waits for its answer after
/// its last byte before the store retries it: 10 s plus the body's time at
/// 128 KiB/s, at most [`STALL_TIMEOUT`]. 14 s at 512 KiB, 42 s at 4 MiB.
/// A deadline around such an upload (the CAS's per-blob one on
/// `BatchUpdateBlobs`) needs room for this and a retry.
#[must_use]
pub fn single_put_stall_bound(size: u64) -> Duration {
    SINGLE_PUT_STALL_TIMEOUT
        .saturating_add(Duration::from_secs(size) / SINGLE_PUT_FLOOR_BYTES_PER_S)
        .min(STALL_TIMEOUT)
}

/// How long a request may wait for its connection to take any of it. On
/// HTTP/2 this includes time queued for a stream slot, so a single
/// `PutObject` gets it too.
const UNPOLLED_TIMEOUT: Duration = Duration::from_mins(3);

/// Request bodies go to the connection in frames this size, so each pull
/// follows the bytes the connection actually took.
const BODY_FRAME_BYTES: usize = 64 * 1024;

type BoxError = Box<dyn core::error::Error + Send + Sync>;

#[derive(Debug)]
struct Stalled(&'static str);

impl core::fmt::Display for Stalled {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Nothing moved for {} s while {}",
            STALL_TIMEOUT.as_secs(),
            self.0
        )
    }
}

impl core::error::Error for Stalled {}

/// When the connection last pulled from the request's body: none until it
/// first does, which on HTTP/2 is once the request has a stream, so a
/// request queued for a stream slot is not counted as stalled.
#[derive(Clone, Debug, Default)]
struct Progress(Arc<Mutex<Option<Instant>>>);

impl Progress {
    fn touch(&self) {
        *self.0.lock() = Some(Instant::now());
    }

    fn deadline(&self, stall: Duration) -> Option<Instant> {
        self.0.lock().map(|last| last + stall)
    }
}

/// A request body cut into frames, noting each one the connection pulls.
struct ProgressBody {
    inner: SdkBody,
    pending: Bytes,
    progress: Progress,
    /// An empty body still hands the connection one empty frame, so the
    /// connection polls it once the request is under way and the clock
    /// starts then, not when the request was queued.
    empty_frame_due: bool,
}

impl http_body::Body for ProgressBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        if this.progress.0.lock().is_none() {
            this.progress.touch();
        }
        if this.empty_frame_due {
            this.empty_frame_due = false;
            return Poll::Ready(Some(Ok(Frame::data(Bytes::new()))));
        }
        if this.pending.is_empty() {
            match Pin::new(&mut this.inner).poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => this.pending = data,
                    Err(frame) => return Poll::Ready(Some(Ok(frame))),
                },
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err))),
                Poll::Ready(None) => return Poll::Ready(None),
            }
        }
        let chunk = this
            .pending
            .split_to(this.pending.len().min(BODY_FRAME_BYTES));
        this.progress.touch();
        Poll::Ready(Some(Ok(Frame::data(chunk))))
    }

    fn is_end_stream(&self) -> bool {
        !self.empty_frame_due && self.pending.is_empty() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let inner = self.inner.size_hint();
        let pending = self.pending.len() as u64;
        let mut hint = SizeHint::new();
        hint.set_lower(inner.lower() + pending);
        if let Some(upper) = inner.upper() {
            hint.set_upper(upper + pending);
        }
        hint
    }
}

/// A response body that fails once its reader has waited on it for
/// [`STALL_TIMEOUT`] without a frame. The clock arms on the first wait after
/// a frame and is dropped by the next frame, so it never runs while the
/// reader is busy elsewhere.
struct StallBody {
    inner: hyper::body::Incoming,
    stall: Option<Pin<Box<Sleep>>>,
}

impl http_body::Body for StallBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        if let Poll::Ready(frame) = Pin::new(&mut this.inner).poll_frame(cx) {
            this.stall = None;
            return Poll::Ready(frame.map(|frame| frame.map_err(Into::into)));
        }
        let stall = this
            .stall
            .get_or_insert_with(|| Box::pin(sleep(STALL_TIMEOUT)));
        if stall.as_mut().poll(cx).is_ready() {
            this.stall = None;
            return Poll::Ready(Some(Err(Stalled("receiving a response body").into())));
        }
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

mod execution {
    use super::conversions::ResponseExt;
    use super::{
        Code, Duration, HttpsConnector, LegacyClient, LegacyHttpConnector, Method, Progress,
        ProgressBody, RequestBuilder, RequestComponents, Response, RetryResult,
        SINGLE_PUT_STALL_TIMEOUT, STALL_TIMEOUT, SdkBody, UNPOLLED_TIMEOUT, fs, make_err,
        single_put_stall_bound,
    };

    #[inline]
    pub(crate) async fn execute_request(
        client: LegacyClient<HttpsConnector<LegacyHttpConnector>, SdkBody>,
        components: &RequestComponents,
        connect_timeout: Option<Duration>,
    ) -> RetryResult<Response<SdkBody>> {
        let _permit = match fs::get_permit().await {
            Ok(permit) => permit,
            Err(e) => {
                return RetryResult::Retry(make_err!(
                    Code::Unavailable,
                    "Failed to acquire permit: {e}"
                ));
            }
        };

        let request = match RequestBuilder::new(components).build() {
            Ok(req) => req,
            Err(e) => {
                return RetryResult::Err(make_err!(
                    Code::Internal,
                    "Failed to create request: {e}",
                ));
            }
        };

        let (stall, connect_limit) =
            if components.method == Method::PUT && !components.is_multipart_part() {
                (
                    single_put_stall_bound(components.body_len()),
                    SINGLE_PUT_STALL_TIMEOUT,
                )
            } else {
                (STALL_TIMEOUT, UNPOLLED_TIMEOUT)
            };
        let progress = Progress::default();
        // Until the connection first polls the body (on HTTP/1.1, until there
        // is a connection) there is no stall clock:
        // the request gets the connect timeout, at most `connect_limit`, to
        // get a connection (a TLS handshake that never ends) and
        // `UNPOLLED_TIMEOUT` in all (a stream slot that never frees).
        let start = tokio::time::Instant::now();
        let unpolled_deadline = start + UNPOLLED_TIMEOUT;
        let connect_deadline =
            start + connect_timeout.map_or(connect_limit, |t| t.min(connect_limit));
        let mut request = request.map(|body| {
            SdkBody::from_body_1_x(ProgressBody {
                empty_frame_due: http_body::Body::is_end_stream(&body),
                inner: body,
                pending: bytes::Bytes::new(),
                progress: progress.clone(),
            })
        });
        let mut connection = hyper_util::client::legacy::connect::capture_connection(&mut request);
        let mut watching_connection = true;
        let waiting_deadline = |connected: bool| {
            if connected {
                unpolled_deadline
            } else {
                connect_deadline
            }
        };
        let response = client.request(request);
        tokio::pin!(response);
        let result = loop {
            let wake = progress.deadline(stall).unwrap_or_else(|| {
                waiting_deadline(connection.connection_metadata().is_some())
                    .min(tokio::time::Instant::now() + stall)
            });
            tokio::select! {
                result = &mut response => break result,
                // HTTP/1.1 sends the request as soon as it has a connection,
                // and never polls an empty body, so the clock starts here.
                h2 = async {
                    connection
                        .wait_for_connection_metadata()
                        .await
                        .as_ref()
                        .map(hyper_util::client::legacy::connect::Connected::is_negotiated_h2)
                }, if watching_connection => {
                    watching_connection = false;
                    if h2 == Some(false) {
                        progress.touch();
                    }
                }
                () = tokio::time::sleep_until(wake) => {
                    let deadline = progress.deadline(stall);
                    let connected = connection.connection_metadata().is_some();
                    if deadline.unwrap_or_else(|| waiting_deadline(connected)) <= tokio::time::Instant::now() {
                        return RetryResult::Err(if deadline.is_some() {
                            make_err!(
                                Code::Unavailable,
                                "No response from the object store {} s after the request's last byte",
                                stall.as_secs()
                            )
                        } else if connected {
                            make_err!(
                                Code::Unavailable,
                                "The connection took none of the request within {} s",
                                UNPOLLED_TIMEOUT.as_secs()
                            )
                        } else {
                            make_err!(
                                Code::Unavailable,
                                "No connection to the object store within {} s",
                                (connect_deadline - start).as_secs()
                            )
                        });
                    }
                }
            }
        };
        match result {
            Ok(resp) => RetryResult::Ok(resp.into_smithy_response()),
            Err(e) => RetryResult::Retry(make_err!(
                Code::Unavailable,
                "Failed request in S3Store: {e}"
            )),
        }
    }

    #[inline]
    pub(crate) fn create_retry_stream(
        client: LegacyClient<HttpsConnector<LegacyHttpConnector>, SdkBody>,
        components: RequestComponents,
        connect_timeout: Option<Duration>,
    ) -> impl futures::Stream<Item = RetryResult<Response<SdkBody>>> {
        futures::stream::unfold(components, move |components| {
            let client_clone = client.clone();
            async move {
                let result = execute_request(client_clone, &components, connect_timeout).await;

                Some((result, components))
            }
        })
    }
}

enum BufferedBodyState {
    Cloneable(SdkBody),
    Buffered(Bytes),
    Empty,
}

mod body_processing {
    use super::{BodyExt, BufferedBodyState, BytesMut, ConnectorError, SdkBody, TransientError};

    /// Buffer a request body fully into memory.
    ///
    /// TODO(aaronmondal): This could lead to OOMs in extremely constrained
    ///                    environments. Probably better to implement something
    ///                    like a rewindable stream logic.
    #[inline]
    pub(crate) async fn buffer_body(body: SdkBody) -> Result<BufferedBodyState, ConnectorError> {
        let mut bytes = BytesMut::new();
        let mut body_stream = body;
        while let Some(frame) = body_stream.frame().await {
            match frame {
                Ok(frame) => {
                    if let Some(data) = frame.data_ref() {
                        bytes.extend_from_slice(data);
                    }
                }
                Err(e) => {
                    return Err(ConnectorError::other(
                        format!("Failed to read request body: {e}").into(),
                        Some(TransientError),
                    ));
                }
            }
        }

        Ok(BufferedBodyState::Buffered(bytes.freeze()))
    }
}

pub(crate) struct RequestComponents {
    method: Method,
    uri: hyper::Uri,
    version: hyper::Version,
    headers: hyper::HeaderMap,
    body_data: BufferedBodyState,
}

impl RequestComponents {
    /// The body's length; one of unknown length is taken as the largest.
    fn body_len(&self) -> u64 {
        match &self.body_data {
            BufferedBodyState::Cloneable(body) => body.content_length().unwrap_or(u64::MAX),
            BufferedBodyState::Buffered(bytes) => bytes.len() as u64,
            BufferedBodyState::Empty => 0,
        }
    }

    /// An `UploadPart`, which carries `uploadId` in its query.
    fn is_multipart_part(&self) -> bool {
        self.uri
            .query()
            .is_some_and(|query| query.split('&').any(|pair| pair.starts_with("uploadId=")))
    }
}

mod conversions {
    use super::{
        BufferedBodyState, ConnectorError, Future, HttpRequest, Method, RequestComponents,
        Response, SdkBody, TransientError, body_processing,
    };

    pub(crate) trait RequestExt {
        fn into_components(self)
        -> impl Future<Output = Result<RequestComponents, ConnectorError>>;
    }

    impl RequestExt for HttpRequest {
        async fn into_components(self) -> Result<RequestComponents, ConnectorError> {
            // Note: This does *not* refer the the HTTP protocol, but to the
            //       version of the http crate.
            let hyper_req = self.try_into_http1x().map_err(|e| {
                ConnectorError::other(
                    format!("Failed to convert to HTTP request: {e}").into(),
                    Some(TransientError),
                )
            })?;

            let method = hyper_req.method().clone();
            let uri = hyper_req.uri().clone();
            let version = hyper_req.version();
            let headers = hyper_req.headers().clone();

            let body = hyper_req.into_body();

            // Only buffer bodies for methods likely to have payloads.
            let needs_buffering = matches!(method, Method::POST | Method::PUT);

            // Preserve the body in case we need to retry.
            let body_data = if needs_buffering {
                if let Some(cloneable_body) = body.try_clone() {
                    BufferedBodyState::Cloneable(cloneable_body)
                } else {
                    body_processing::buffer_body(body).await?
                }
            } else {
                BufferedBodyState::Empty
            };

            Ok(RequestComponents {
                method,
                uri,
                version,
                headers,
                body_data,
            })
        }
    }

    pub(crate) trait ResponseExt {
        fn into_smithy_response(self) -> Response<SdkBody>;
    }

    impl ResponseExt for hyper::Response<hyper::body::Incoming> {
        fn into_smithy_response(self) -> Response<SdkBody> {
            let (parts, body) = self.into_parts();
            let sdk_body = SdkBody::from_body_1_x(super::StallBody {
                inner: body,
                stall: None,
            });
            let mut smithy_resp = Response::new(parts.status.into(), sdk_body);
            let header_pairs: Vec<(String, String)> = parts
                .headers
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .to_str()
                        .ok()
                        .map(|value_str| (name.as_str().to_owned(), value_str.to_owned()))
                })
                .collect();

            for (name, value) in header_pairs {
                smithy_resp.headers_mut().insert(name, value);
            }

            smithy_resp
        }
    }
}

impl SmithyHttpConnector for TlsClient {
    fn call(&self, req: HttpRequest) -> HttpConnectorFuture {
        use conversions::RequestExt;

        let client = self.client.clone();
        let retrier = self.retrier.clone();
        let connect_timeout = self.connect_timeout;

        HttpConnectorFuture::new(Box::pin(async move {
            let components = req.into_components().await?;

            let retry_stream = execution::create_retry_stream(client, components, connect_timeout);

            match retrier.retry(retry_stream).await {
                Ok(response) => Ok(response),
                Err(e) => Err(ConnectorError::other(
                    format!("Connection failed after retries: {e}").into(),
                    Some(TransientError),
                )),
            }
        }))
    }
}

#[derive(Debug)]
pub struct BodyWrapper {
    pub reader: DropCloserReadHalf,
    pub size: u64,
}

impl http_body::Body for BodyWrapper {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let reader = Pin::new(&mut Pin::get_mut(self).reader);
        reader
            .poll_next(cx)
            .map(|maybe_bytes_res| maybe_bytes_res.map(|res| res.map(Frame::data)))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.size)
    }
}
