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

use core::cmp;
use core::ops::{Bound, RangeBounds};
use core::pin::Pin;
use core::time::Duration;
use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use aws_config::default_provider::credentials;
use aws_config::provider_config::ProviderConfig;
use aws_config::{AppName, BehaviorVersion};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::{Credentials, Region};
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::operation::create_multipart_upload::CreateMultipartUploadOutput;
use aws_sdk_s3::operation::get_object::GetObjectError;
use aws_sdk_s3::operation::head_object::HeadObjectError;
use aws_sdk_s3::primitives::ByteStream; // SdkBody
use aws_sdk_s3::types::builders::{CompletedMultipartUploadBuilder, CompletedPartBuilder};
use aws_smithy_runtime_api::client::http::HttpClient as SmithyHttpClient;
use aws_smithy_types::body::SdkBody;
use futures::future::FusedFuture;
use futures::stream::{self, FuturesUnordered, unfold};
use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt};
use nativelink_config::stores::ExperimentalAwsSpec;
// Note: S3 store should be very careful about the error codes it returns
// when in a retryable wrapper. Always prefer Code::Aborted or another
// retryable code over Code::InvalidArgument or make_input_err!().
// ie: Don't import make_input_err!() to help prevent this.
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_metric::MetricsComponent;
use nativelink_util::adaptive_permits::AdaptivePermits;
use nativelink_util::buf_channel::{
    DropCloserReadHalf, DropCloserWriteHalf, make_buf_channel_pair,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::health_utils::{HealthRegistryBuilder, HealthStatus, HealthStatusIndicator};
use nativelink_util::instant_wrapper::InstantWrapper;
use nativelink_util::retry::{Retrier, RetryResult};
use nativelink_util::store_trait::{
    RemoveCallback, StoreDriver, StoreKey, StoreOptimizations, UploadSizeInfo,
};
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::sleep;
use tracing::{error, info, warn};

use crate::cas_utils::is_zero_digest;
use crate::common_s3_utils::{BodyWrapper, TlsClient};

// S3 object cannot be larger than this number. See:
// https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html
const MAX_UPLOAD_SIZE: u64 = 48 * 1024 * 1024 * 1024 * 1024; // 48TiB (technically should be 48.8 TiB, but close enough)

// S3 parts cannot be smaller than this number. See:
// https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html
const MIN_MULTIPART_SIZE: u64 = 5 * 1024 * 1024; // 5MB.

// S3 parts cannot be larger than this number. See:
// https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html
const MAX_MULTIPART_SIZE: u64 = 5 * 1024 * 1024 * 1024; // 5GB.

// S3 parts cannot be more than this number. See:
// https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html
// Note: Type 'u64' chosen to simplify calculations
const MAX_UPLOAD_PARTS: u64 = 10_000;

// Default max buffer size for retrying upload requests.
// Note: If you change this, adjust the docs in the config.
const DEFAULT_MAX_RETRY_BUFFER_PER_REQUEST: usize = 5 * 1024 * 1024; // 5MB.

// Default limit for concurrent part uploads per multipart upload.
// Note: If you change this, adjust the docs in the config.
const DEFAULT_MULTIPART_MAX_CONCURRENT_UPLOADS: usize = 10;

/// Most existence checks one `has_with_results` call keeps going at once, so
/// a `FindMissingBlobs` naming 100,000 digests does not hold 100,000 request
/// futures. `max_concurrent_requests` bounds them across calls.
const MAX_CONCURRENT_HAS_REQUESTS: usize = 256;

#[derive(Debug, MetricsComponent)]
pub struct S3Store<NowFn> {
    s3_client: Arc<Client>,
    now_fn: NowFn,
    #[metric(help = "The bucket name for the S3 store")]
    bucket: String,
    #[metric(help = "The key prefix for the S3 store")]
    key_prefix: String,
    retrier: Retrier,
    #[metric(help = "The number of seconds to consider an object expired")]
    consider_expired_after_s: i64,
    #[metric(help = "The number of bytes to buffer for retrying requests")]
    max_retry_buffer_per_request: usize,
    #[metric(help = "The number of concurrent uploads allowed for multipart uploads")]
    multipart_max_concurrent_uploads: usize,
    /// Bounds downloads in flight; `None` leaves them unbounded. See
    /// `CommonObjectSpec::max_concurrent_reads`.
    read_permits: Option<Arc<AdaptivePermits>>,
    /// Bounds every request in flight, of any kind; `None` leaves them
    /// unbounded. See `CommonObjectSpec::max_concurrent_requests`.
    request_permits: Option<Arc<Semaphore>>,

    remove_callbacks: Mutex<Vec<RemoveCallback>>,
}

impl<I, NowFn> S3Store<NowFn>
where
    I: InstantWrapper,
    NowFn: Fn() -> I + Send + Sync + Unpin + 'static,
{
    pub async fn new(spec: &ExperimentalAwsSpec, now_fn: NowFn) -> Result<Arc<Self>, Error> {
        Self::new_with_http_clients(
            spec,
            TlsClient::new(&spec.common.clone())?,
            TlsClient::new_for_credentials(&spec.common)?,
            now_fn,
        )
        .await
    }

    /// Builds the store with caller-supplied HTTP clients. Production uses
    /// [`Self::new`] (which injects a [`TlsClient`]); tests inject a mock (e.g.
    /// `StaticReplayClient`) to exercise wire behavior such as endpoint
    /// overrides and path-style addressing without a live bucket.
    pub async fn new_with_http_clients<C>(
        spec: &ExperimentalAwsSpec,
        http_client: C,
        credential_http_client: C,
        now_fn: NowFn,
    ) -> Result<Arc<Self>, Error>
    where
        C: SmithyHttpClient + Clone + 'static,
    {
        let jitter_fn = spec.common.retry.make_jitter_fn();
        let s3_client = {
            let region = Region::new(Cow::Owned(spec.region.clone()));

            let loader = aws_config::defaults(BehaviorVersion::latest())
                .app_name(AppName::new("nativelink").expect("valid app name"))
                .timeout_config(
                    aws_config::timeout::TimeoutConfig::builder()
                        .connect_timeout(Duration::from_secs(15))
                        .build(),
                )
                .region(region.clone())
                .http_client(http_client);

            // With `common.retry` set the store retries; SDK retries would
            // multiply every attempt underneath it.
            let loader = if spec.common.retry.max_retries > 0 {
                loader.retry_config(RetryConfig::standard().with_max_attempts(1))
            } else {
                loader
            };

            let loader = if let Some(key_id) = &spec.access_key_id
                && let Some(secret) = &spec.secret_access_key
            {
                loader.credentials_provider(Credentials::new(
                    key_id,
                    secret,
                    None,
                    None,
                    "s3-explicit",
                ))
            } else {
                loader.credentials_provider(
                    credentials::DefaultCredentialsChain::builder()
                        .configure(
                            ProviderConfig::without_region()
                                .with_region(Some(region))
                                .with_http_client(credential_http_client),
                        )
                        .build()
                        .await,
                )
            };

            let config = loader.load().await;

            let mut config_builder =
                aws_sdk_s3::config::Builder::from(&config).force_path_style(spec.force_path_style);

            if let Some(endpoint) = &spec.endpoint {
                config_builder = config_builder.endpoint_url(endpoint);
            }

            Client::from_conf(config_builder.build())
        };
        Self::new_with_client_and_jitter(spec, s3_client, jitter_fn, now_fn)
    }

    pub fn new_with_client_and_jitter(
        spec: &ExperimentalAwsSpec,
        s3_client: Client,
        jitter_fn: Arc<dyn Fn(Duration) -> Duration + Send + Sync>,
        now_fn: NowFn,
    ) -> Result<Arc<Self>, Error> {
        let max_concurrent_requests = spec.common.max_concurrent_requests;
        let max_concurrent_reads = spec.common.max_concurrent_reads;
        if max_concurrent_requests > 0
            && (max_concurrent_reads == 0 || max_concurrent_reads >= max_concurrent_requests)
        {
            return Err(make_err!(
                Code::InvalidArgument,
                "max_concurrent_requests ({max_concurrent_requests}) needs max_concurrent_reads between 1 and {}: a download holds its request permit while its body streams, so without that gap downloads can take every permit and stall existence checks and uploads (max_concurrent_reads is {max_concurrent_reads})",
                max_concurrent_requests - 1
            ));
        }
        Ok(Arc::new(Self {
            s3_client: Arc::new(s3_client),
            now_fn,
            bucket: spec.bucket.clone(),
            key_prefix: spec
                .common
                .key_prefix
                .as_ref()
                .unwrap_or(&String::new())
                .clone(),
            retrier: Retrier::new(
                Arc::new(|duration| Box::pin(sleep(duration))),
                jitter_fn,
                spec.common.retry.clone(),
            )
            .with_client("s3"),
            consider_expired_after_s: i64::from(spec.common.consider_expired_after_s),
            max_retry_buffer_per_request: spec
                .common
                .max_retry_buffer_per_request
                .unwrap_or(DEFAULT_MAX_RETRY_BUFFER_PER_REQUEST),
            multipart_max_concurrent_uploads: spec
                .common
                .multipart_max_concurrent_uploads
                .unwrap_or(DEFAULT_MULTIPART_MAX_CONCURRENT_UPLOADS),
            // Fixed: this store does not tell throttles apart yet, so
            // `adaptive_read_concurrency` does not move it.
            read_permits: (max_concurrent_reads > 0).then(|| {
                AdaptivePermits::new(
                    "s3",
                    max_concurrent_reads,
                    max_concurrent_reads,
                    max_concurrent_reads,
                    0,
                )
            }),
            request_permits: (max_concurrent_requests > 0)
                .then(|| Arc::new(Semaphore::new(max_concurrent_requests))),
            remove_callbacks: Mutex::new(Vec::new()),
        }))
    }

    fn make_s3_path(&self, key: &StoreKey<'_>) -> String {
        format!("{}{}", self.key_prefix, key.as_str())
    }

    fn parse_s3_key(&self, s3_key: &str) -> Option<StoreKey<'static>> {
        let relative = s3_key.strip_prefix(&self.key_prefix)?;
        if relative.is_empty() {
            return None;
        }
        if let Some((hash, size_str)) = relative.rsplit_once('-')
            && hash.len() == 64
            && let Ok(size) = size_str.parse::<u64>()
            && let Ok(digest) = DigestInfo::try_new(hash, size)
        {
            return Some(StoreKey::Digest(digest));
        }
        Some(StoreKey::Str(Cow::Owned(relative.to_owned())))
    }

    /// A permit for one request when requests are bounded, taken after any
    /// read permit. None is held across a retry's wait, while an upload's
    /// bytes arrive, or into a nested call, so nothing holding one waits for
    /// another.
    async fn request_permit(&self) -> Option<OwnedSemaphorePermit> {
        crate::common_s3_utils::request_permit(self.request_permits.as_ref()).await
    }

    async fn has(self: Pin<&Self>, digest: StoreKey<'_>) -> Result<Option<u64>, Error> {
        let digest_clone = digest.into_owned();
        self.retrier
            .retry(unfold((), move |state| {
                let local_digest = digest_clone.clone();
                async move {
                    let result = {
                        let _request_permit = self.request_permit().await;
                        self.s3_client
                            .head_object()
                            .bucket(&self.bucket)
                            .key(self.make_s3_path(&local_digest))
                            .send()
                            .await
                    };

                    match result {
                        Ok(head_object_output) => {
                            if self.consider_expired_after_s != 0
                                && let Some(last_modified) = head_object_output.last_modified
                            {
                                let now_s = (self.now_fn)()
                                    .unix_timestamp()
                                    .try_into()
                                    .unwrap_or(i64::MAX);
                                if last_modified.secs() + self.consider_expired_after_s <= now_s {
                                    let remove_callbacks = self.remove_callbacks.lock().clone();
                                    let mut callbacks: FuturesUnordered<_> = remove_callbacks
                                        .iter()
                                        .map(|callback| callback.callback(local_digest.borrow()))
                                        .collect();
                                    while callbacks.next().await.is_some() {}
                                    return Some((RetryResult::Ok(None), state));
                                }
                            }
                            let Some(length) = head_object_output.content_length else {
                                return Some((RetryResult::Ok(None), state));
                            };
                            if length >= 0 {
                                return Some((RetryResult::Ok(Some(length as u64)), state));
                            }
                            Some((
                                RetryResult::Err(make_err!(
                                    Code::InvalidArgument,
                                    "Negative content length in S3: {length:?}",
                                )),
                                state,
                            ))
                        }
                        Err(sdk_error) => match sdk_error.into_service_error() {
                            HeadObjectError::NotFound(_) => Some((RetryResult::Ok(None), state)),
                            other => Some((
                                RetryResult::Retry(
                                    Error::from_std_err(Code::Unavailable, &other)
                                        .append("Unhandled HeadObjectError in S3"),
                                ),
                                state,
                            )),
                        },
                    }
                }
            }))
            .await
    }
}

#[async_trait]
impl<I, NowFn> StoreDriver for S3Store<NowFn>
where
    I: InstantWrapper,
    NowFn: Fn() -> I + Send + Sync + Unpin + 'static,
{
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn remove(self: Pin<&Self>, key: StoreKey<'_>) -> Result<bool, Error> {
        if is_zero_digest(key.borrow()) {
            return Ok(false);
        }
        let owned_key = key.into_owned();
        let s3_path = self.make_s3_path(&owned_key);
        self.retrier
            .retry(unfold((), move |state| {
                let s3_path = s3_path.clone();
                async move {
                    let result = {
                        let _request_permit = self.request_permit().await;
                        self.s3_client
                            .delete_object()
                            .bucket(&self.bucket)
                            .key(s3_path)
                            .send()
                            .await
                    };
                    match result {
                        Ok(_) => Some((RetryResult::Ok(()), state)),
                        Err(sdk_error) => Some((
                            RetryResult::Retry(
                                Error::from_std_err(Code::Unavailable, &sdk_error)
                                    .append("Failed to delete object in S3"),
                            ),
                            state,
                        )),
                    }
                }
            }))
            .await?;

        let remove_callbacks = self.remove_callbacks.lock().clone();
        let mut callbacks: FuturesUnordered<_> = remove_callbacks
            .iter()
            .map(|callback| callback.callback(owned_key.borrow()))
            .collect();
        while callbacks.next().await.is_some() {}
        Ok(true)
    }

    async fn list(
        self: Pin<&Self>,
        range: (Bound<StoreKey<'_>>, Bound<StoreKey<'_>>),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        self.list_with_age(range, &mut |key, _age_secs| handler(key))
            .await
    }

    async fn list_with_age(
        self: Pin<&Self>,
        range: (Bound<StoreKey<'_>>, Bound<StoreKey<'_>>),
        handler: &mut (dyn for<'a> FnMut(&'a StoreKey, Option<u64>) -> bool + Send + Sync + '_),
    ) -> Result<u64, Error> {
        let mut continuation_token: Option<String> = None;
        let mut count = 0_u64;
        let now_s = (self.now_fn)()
            .unix_timestamp()
            .try_into()
            .unwrap_or(i64::MAX);

        loop {
            let page_token = continuation_token.clone();
            let output = self
                .retrier
                .retry(unfold((), move |state| {
                    let page_token = page_token.clone();
                    async move {
                        let result = {
                            let _request_permit = self.request_permit().await;
                            let mut req = self
                                .s3_client
                                .list_objects_v2()
                                .bucket(&self.bucket)
                                .prefix(&self.key_prefix);
                            if let Some(token) = &page_token {
                                req = req.continuation_token(token);
                            }
                            req.send().await
                        };
                        match result {
                            Ok(output) => Some((RetryResult::Ok(output), state)),
                            Err(sdk_error) => Some((
                                RetryResult::Retry(
                                    Error::from_std_err(Code::Unavailable, &sdk_error)
                                        .append("Failed to list objects in S3"),
                                ),
                                state,
                            )),
                        }
                    }
                }))
                .await?;

            if let Some(contents) = output.contents {
                for object in contents {
                    let Some(raw_key) = object.key.as_deref() else {
                        continue;
                    };
                    let Some(store_key) = self.parse_s3_key(raw_key) else {
                        continue;
                    };
                    if !range.contains(&store_key) {
                        continue;
                    }
                    let age_secs = object
                        .last_modified
                        .map(|ts| u64::try_from(now_s.saturating_sub(ts.secs())).unwrap_or(0));
                    let keep_going = handler(&store_key, age_secs);
                    count += 1;
                    if !keep_going {
                        return Ok(count);
                    }
                }
            }

            match output.next_continuation_token {
                Some(token) => continuation_token = Some(token),
                None => break,
            }
        }
        Ok(count)
    }

    async fn has_with_results(
        self: Pin<&Self>,
        keys: &[StoreKey<'_>],
        results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        // Each check is made only when it can start: one holds the whole
        // request future, which is large.
        let mut checks = stream::iter(0..keys.len())
            .map(|i| async move {
                let key = keys[i].borrow();
                // We need to do a special pass to ensure our zero key exist.
                if is_zero_digest(key.borrow()) {
                    return Ok::<_, Error>((i, Some(0)));
                }
                Ok((i, self.has(key).await?))
            })
            .buffer_unordered(MAX_CONCURRENT_HAS_REQUESTS);
        while let Some((i, size)) = checks.try_next().await? {
            results[i] = size;
        }
        Ok(())
    }

    fn optimized_for(&self, optimization: StoreOptimizations) -> bool {
        matches!(optimization, StoreOptimizations::LazyExistenceOnSync)
    }

    fn max_upload_size(&self) -> u64 {
        MAX_UPLOAD_SIZE
    }

    async fn update(
        self: Pin<&Self>,
        digest: StoreKey<'_>,
        mut reader: DropCloserReadHalf,
        upload_size: UploadSizeInfo,
    ) -> Result<u64, Error> {
        let s3_path = &self.make_s3_path(&digest);

        let max_size = match upload_size {
            UploadSizeInfo::ExactSize(sz) | UploadSizeInfo::MaxSize(sz) => sz,
        };

        if is_zero_digest(digest.borrow()) {
            let size = reader.drain().await?;
            UploadSizeInfo::ExactSize(0).validate_size(size)?;
            upload_size.validate_size(size)?;
            return Ok(0);
        }

        // Sanity check S3 maximum upload size.
        if max_size > MAX_UPLOAD_SIZE {
            return Err(make_err!(
                Code::FailedPrecondition,
                "File size exceeds max of {MAX_UPLOAD_SIZE}"
            ));
        }

        // Note(aaronmondal) It might be more optimal to use a different
        // heuristic here, but for simplicity we use a hard coded value.
        // Anything going down this if-statement will have the advantage of only
        // 1 network request for the upload instead of minimum of 3 required for
        // multipart upload requests.
        //
        // Note(aaronmondal) If the upload size is not known, we go down the multipart upload path.
        // This is not very efficient, but it greatly reduces the complexity of the code.
        if max_size < MIN_MULTIPART_SIZE && matches!(upload_size, UploadSizeInfo::ExactSize(_)) {
            let UploadSizeInfo::ExactSize(sz) = upload_size else {
                unreachable!("upload_size must be UploadSizeInfo::ExactSize here");
            };
            reader.set_max_recent_data_size(
                u64::try_from(self.max_retry_buffer_per_request)
                    .err_tip(|| "Could not convert max_retry_buffer_per_request to u64")?,
            );
            return self
                .retrier
                .retry(unfold(reader, move |mut reader| async move {
                    let content = match reader
                        .consume(Some(usize::try_from(sz).unwrap_or(usize::MAX).saturating_add(1)))
                        .await
                    {
                        Ok(content) => content,
                        Err(err) => return Some((RetryResult::Err(err), reader)),
                    };
                    if let Err(err) = upload_size.validate_size(content.len() as u64) {
                        return Some((RetryResult::Err(err), reader));
                    }
                    let (mut tx, rx) = make_buf_channel_pair();
                    if !content.is_empty()
                        && let Err(err) = tx.send(content).await
                    {
                        return Some((RetryResult::Err(err), reader));
                    }
                    if let Err(err) = tx.send_eof() {
                        return Some((RetryResult::Err(err), reader));
                    }
                    // Taken once the bytes are in hand, not while they arrive.
                    let _request_permit = self.request_permit().await;
                    let result = self.s3_client
                        .put_object()
                        .bucket(&self.bucket)
                        .key(s3_path.clone())
                        .content_length(sz.try_into().unwrap_or(i64::MAX))
                        .body(ByteStream::from_body_1_x(BodyWrapper { reader: rx, size: sz }))
                        .send()
                        .map_ok_or_else(|e| Err(Error::from_std_err(Code::Aborted, &e)), |_| Ok(sz))
                        .await;

                    // If we failed to upload the file, check to see if we can retry.
                    let retry_result = result.map_or_else(|mut err| {
                        // Ensure our code is Code::Aborted, so the client can retry if possible.
                        err.code = Code::Aborted;
                        let bytes_received = reader.get_bytes_received();
                        if let Err(try_reset_err) = reader.try_reset_stream() {
                            error!(
                                ?bytes_received,
                                err = ?try_reset_err,
                                "Unable to reset stream after failed upload in S3Store::update"
                            );
                            return RetryResult::Err(err
                                .merge(try_reset_err)
                                .append(format!("Failed to retry upload with {bytes_received} bytes received in S3Store::update")));
                        }
                        let err = err.append(format!("Retry on upload happened with {bytes_received} bytes received in S3Store::update"));
                        info!(
                            ?err,
                            ?bytes_received,
                            "Retryable S3 error"
                        );
                        RetryResult::Retry(err)
                    }, RetryResult::Ok);
                    Some((retry_result, reader))
                }))
                .await;
        }

        let upload_id = &self
            .retrier
            .retry(unfold((), move |()| async move {
                let _request_permit = self.request_permit().await;
                let retry_result = self
                    .s3_client
                    .create_multipart_upload()
                    .bucket(&self.bucket)
                    .key(s3_path)
                    .send()
                    .await
                    .map_or_else(
                        |e| {
                            RetryResult::Retry(
                                Error::from_std_err(Code::Aborted, &e)
                                    .append("Failed to create multipart upload to s3"),
                            )
                        },
                        |CreateMultipartUploadOutput { upload_id, .. }| {
                            upload_id.map_or_else(
                                || {
                                    RetryResult::Err(make_err!(
                                        Code::Internal,
                                        "Expected upload_id to be set by s3 response"
                                    ))
                                },
                                RetryResult::Ok,
                            )
                        },
                    );
                Some((retry_result, ()))
            }))
            .await?;

        // S3 requires us to upload in parts if the size is greater than 5GB. The part size must be at least
        // 5MB (except last part) and can have up to 10,000 parts.

        // Calculate of number of chunks if we upload in 5MB chucks (min chunk size), clamping to
        // 10,000 parts and correcting for lossy integer division. This provides the
        let chunk_count = (max_size / MIN_MULTIPART_SIZE).clamp(0, MAX_UPLOAD_PARTS - 1) + 1;

        // Using clamped first approximation of number of chunks, calculate byte count of each
        // chunk, excluding last chunk, clamping to min/max upload size 5MB, 5GB.
        let bytes_per_upload_part =
            (max_size / chunk_count).clamp(MIN_MULTIPART_SIZE, MAX_MULTIPART_SIZE);

        // Sanity check before continuing.
        if !(MIN_MULTIPART_SIZE..MAX_MULTIPART_SIZE).contains(&bytes_per_upload_part) {
            return Err(make_err!(
                Code::FailedPrecondition,
                "Failed to calculate file chuck size (min, max, calc): {MIN_MULTIPART_SIZE}, {MAX_MULTIPART_SIZE}, {bytes_per_upload_part}",
            ));
        }

        let upload_parts = move || async move {
            // Bound both queued parts and in-flight requests so a fast source
            // cannot buffer an entire object behind a slow backend.
            let (tx, mut rx) = mpsc::channel(self.multipart_max_concurrent_uploads);

            let read_stream_fut = async move {
                let retrier = &Pin::get_ref(self).retrier;
                let mut total_uploaded = 0;
                // Note: Our break condition is when we reach EOF.
                for part_number in 1..i32::MAX {
                    let write_buf = reader
                        .consume(Some(usize::try_from(bytes_per_upload_part).err_tip(
                            || "Could not convert bytes_per_upload_part to usize",
                        )?))
                        .await
                        .err_tip(|| "Failed to read chunk in s3_store")?;
                    if write_buf.is_empty() {
                        break; // Reached EOF.
                    }

                    total_uploaded += write_buf.len() as u64;

                    tx.send(retrier.retry(unfold(write_buf, move |write_buf| {
                        async move {
                            let _request_permit = self.request_permit().await;
                            let retry_result = self
                                .s3_client
                                .upload_part()
                                .bucket(&self.bucket)
                                .key(s3_path)
                                .upload_id(upload_id)
                                .body(ByteStream::new(SdkBody::from(write_buf.clone())))
                                .part_number(part_number)
                                .send()
                                .await
                                .map_or_else(
                                    |e| {
                                        RetryResult::Retry(
                                            Error::from_std_err(Code::Aborted, &e).append(format!(
                                                "Failed to upload part {part_number} in S3 store"
                                            )),
                                        )
                                    },
                                    |mut response| {
                                        RetryResult::Ok(
                                            CompletedPartBuilder::default()
                                                // Only set an entity tag if it exists. This saves
                                                // 13 bytes per part on the final request if it can
                                                // omit the `<ETAG><ETAG/>` string.
                                                .set_e_tag(response.e_tag.take())
                                                .part_number(part_number)
                                                .build(),
                                        )
                                    },
                                );
                            Some((retry_result, write_buf))
                        }
                    })))
                    .await
                    .map_err(|err| {
                        Error::from_std_err(Code::Internal, &err)
                            .append("Failed to send part to channel in s3_store")
                    })?;
                }
                Result::<_, Error>::Ok(total_uploaded)
            }
            .fuse();

            let mut upload_futures = FuturesUnordered::new();
            let mut total_uploaded = 0;

            let mut completed_parts = Vec::with_capacity(
                usize::try_from(cmp::min(MAX_UPLOAD_PARTS, chunk_count))
                    .err_tip(|| "Could not convert u64 to usize")?,
            );
            tokio::pin!(read_stream_fut);
            loop {
                if read_stream_fut.is_terminated() && rx.is_empty() && upload_futures.is_empty() {
                    break; // No more data to process.
                }
                tokio::select! {
                    result = &mut read_stream_fut => {
                        total_uploaded = result?;
                    }, // Return error or wait for other futures.
                    Some(upload_result) = upload_futures.next() => completed_parts.push(upload_result?),
                    Some(fut) = rx.recv(), if upload_futures.len() < self.multipart_max_concurrent_uploads => upload_futures.push(fut),
                }
            }

            upload_size.validate_size(total_uploaded)?;

            // Even though the spec does not require parts to be sorted by number, we do it just in case
            // there's an S3 implementation that requires it.
            completed_parts.sort_unstable_by_key(|part| part.part_number);

            self.retrier
                .retry(unfold(completed_parts, move |completed_parts| async move {
                    let _request_permit = self.request_permit().await;
                    Some((
                        self.s3_client
                            .complete_multipart_upload()
                            .bucket(&self.bucket)
                            .key(s3_path)
                            .multipart_upload(
                                CompletedMultipartUploadBuilder::default()
                                    .set_parts(Some(completed_parts.clone()))
                                    .build(),
                            )
                            .upload_id(upload_id)
                            .send()
                            .await
                            .map_or_else(
                                |e| {
                                    RetryResult::Retry(
                                        Error::from_std_err(Code::Aborted, &e).append(
                                            "Failed to complete multipart upload in S3 store",
                                        ),
                                    )
                                },
                                |_| RetryResult::Ok(total_uploaded),
                            ),
                        completed_parts,
                    ))
                }))
                .await
        };
        // Upload our parts and complete the multipart upload.
        // If we fail attempt to abort the multipart upload (cleanup).
        upload_parts()
            .or_else(move |e| async move {
                crate::common_s3_utils::abort_multipart_upload(
                    "S3",
                    Arc::clone(&self.s3_client),
                    self.retrier.clone(),
                    self.request_permits.clone(),
                    self.bucket.clone(),
                    s3_path.clone(),
                    upload_id.clone(),
                );
                Err(e)
            })
            .await
    }

    async fn get_part(
        self: Pin<&Self>,
        key: StoreKey<'_>,
        writer: &mut DropCloserWriteHalf,
        offset: u64,
        length: Option<u64>,
    ) -> Result<(), Error> {
        if is_zero_digest(key.borrow()) || length == Some(0) {
            writer
                .send_eof()
                .err_tip(|| "Failed to send zero EOF in filesystem store get_part")?;
            return Ok(());
        }

        let s3_path = &self.make_s3_path(&key);
        let end_read_byte = length
            .map_or(Some(None), |length| Some(offset.checked_add(length - 1)))
            .err_tip(|| "Integer overflow protection triggered")?;
        // A store above may have sent the first bytes already; a retry skips
        // only what this read sent.
        let sent_before = writer.get_bytes_written();
        let key = &key;

        self.retrier
            .retry(unfold(writer, move |writer| async move {
                let start = offset + writer.get_bytes_written() - sent_before;
                let range = format!(
                    "bytes={start}-{}",
                    end_read_byte.map_or_else(String::new, |v| v.to_string())
                );
                // Both held through the body, so what is in flight is what
                // the limits say.
                let read_permit = match &self.read_permits {
                    Some(reads) => Some(reads.acquire().await),
                    None => None,
                };
                let request_permit = self.request_permit().await;
                let result = self
                    .s3_client
                    .get_object()
                    .bucket(&self.bucket)
                    .key(s3_path)
                    .range(&range)
                    .send()
                    .await;
                // A failed request gives its permits back here: the existence
                // check below takes one of its own.
                let _permits = result.is_ok().then_some((read_permit, request_permit));

                let mut s3_in_stream = match result {
                    Ok(head_object_output) => head_object_output.body,
                    Err(sdk_error) => match sdk_error.into_service_error() {
                        GetObjectError::NoSuchKey(e) => {
                            return Some((
                                RetryResult::Err(
                                    Error::from_std_err(Code::NotFound, &e)
                                        .append("No such key in S3"),
                                ),
                                writer,
                            ));
                        }
                        // A read that starts where the object ends is empty,
                        // as in the other stores. A digest names the size.
                        other
                            if other.code() == Some("InvalidRange")
                                && match key {
                                    StoreKey::Digest(digest) => digest.size_bytes() == start,
                                    StoreKey::Str(_) => {
                                        self.has(key.borrow()).await.ok().flatten() == Some(start)
                                    }
                                } =>
                        {
                            ByteStream::default()
                        }
                        // The object ends before the range starts: a copy
                        // shorter than the read, which no retry lengthens.
                        other if other.code() == Some("InvalidRange") => {
                            warn!(
                                key = %s3_path,
                                range,
                                "S3 object is shorter than the range read; treating it as missing"
                            );
                            return Some((
                                RetryResult::Err(
                                    Error::from_std_err(Code::NotFound, &other)
                                        .append("S3 object is shorter than the range read"),
                                ),
                                writer,
                            ));
                        }
                        other => {
                            return Some((
                                RetryResult::Retry(
                                    Error::from_std_err(Code::Unavailable, &other)
                                        .append("Unhandled GetObjectError in S3"),
                                ),
                                writer,
                            ));
                        }
                    },
                };

                // Copy data from s3 input stream to the writer stream.
                while let Some(maybe_bytes) = s3_in_stream.next().await {
                    match maybe_bytes {
                        Ok(bytes) => {
                            if bytes.is_empty() {
                                // Ignore possible EOF. Different implementations of S3 may or may not
                                // send EOF this way.
                                continue;
                            }
                            if let Err(e) = writer.send(bytes).await {
                                return Some((
                                    RetryResult::Err(
                                        Error::from_std_err(Code::Aborted, &e)
                                            .append("Error sending bytes to consumer in S3"),
                                    ),
                                    writer,
                                ));
                            }
                        }
                        Err(e) => {
                            return Some((
                                RetryResult::Retry(
                                    Error::from_std_err(Code::Aborted, &e)
                                        .append("Bad bytestream element in S3"),
                                ),
                                writer,
                            ));
                        }
                    }
                }
                if let Err(e) = writer.send_eof() {
                    return Some((
                        RetryResult::Err(
                            Error::from_std_err(Code::Aborted, &e)
                                .append("Failed to send EOF to consumer in S3"),
                        ),
                        writer,
                    ));
                }
                Some((RetryResult::Ok(()), writer))
            }))
            .await
    }

    fn inner_store(&self, _digest: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }

    fn as_any<'a>(&'a self) -> &'a (dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_health(self: Arc<Self>, registry: &mut HealthRegistryBuilder) {
        registry.register_indicator(self);
    }

    fn register_remove_callback(self: Arc<Self>, callback: RemoveCallback) -> Result<(), Error> {
        self.remove_callbacks.lock().push(callback);
        Ok(())
    }
}

#[async_trait]
impl<I, NowFn> HealthStatusIndicator for S3Store<NowFn>
where
    I: InstantWrapper,
    NowFn: Fn() -> I + Send + Sync + Unpin + 'static,
{
    fn get_name(&self) -> &'static str {
        "S3Store"
    }

    async fn check_health(&self, namespace: Cow<'static, str>) -> HealthStatus {
        StoreDriver::check_health(Pin::new(self), namespace).await
    }
}
