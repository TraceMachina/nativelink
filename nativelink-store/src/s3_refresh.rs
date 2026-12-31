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

//! Background, rate-limited `Last-Modified` refresh for S3-compatible stores.

use core::time::Duration;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Weak};

use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::operation::get_object::GetObjectOutput;
use aws_sdk_s3::operation::head_object::{HeadObjectError, HeadObjectOutput};
use aws_sdk_s3::primitives::DateTime;
use aws_sdk_s3::types::{MetadataDirective, ServerSideEncryption, StorageClass};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use nativelink_config::stores::CommonObjectSpec;
use nativelink_error::{Code, Error, error_if, make_err};
use nativelink_util::instant_wrapper::InstantWrapper;
use nativelink_util::task::JoinHandleDropGuard;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep_until, timeout};
use tracing::{debug, info, warn};

use super::S3Store;

const MAX_PENDING: usize = 8192;
const MAX_COPY_CONCURRENCY: usize = 4;
const STATS_INTERVAL: Duration = Duration::from_mins(1);
const MAX_FRESH: usize = 65_536;
const REFRESH_TIMEOUT: Duration = Duration::from_secs(5);
// Single-request S3 CopyObject is limited to 5 GiB.
const MAX_SINGLE_COPY_BYTES: u64 = 5 * 1024 * 1024 * 1024;

// (not_prioritized, last_modified_secs): prioritized jobs sort before ordinary
// ones, and older objects sort first within each tier.
type Priority = (bool, u64);

#[derive(Debug, Clone)]
pub(super) struct ObjectRefreshMeta {
    pub(super) last_modified: u64,
    pub(super) content_length: Option<u64>,
    pub(super) version_id: Option<String>,
    pub(super) storage_class: Option<StorageClass>,
    pub(super) server_side_encryption: Option<ServerSideEncryption>,
    pub(super) cache_control: Option<String>,
    pub(super) content_disposition: Option<String>,
    pub(super) content_encoding: Option<String>,
    pub(super) content_language: Option<String>,
    pub(super) content_type: Option<String>,
    pub(super) website_redirect_location: Option<String>,
    pub(super) metadata: Option<HashMap<String, String>>,
}

impl ObjectRefreshMeta {
    pub(super) fn from_head(output: &HeadObjectOutput) -> Option<Self> {
        let last_modified = u64::try_from(output.last_modified()?.secs()).ok()?;
        Some(Self {
            last_modified,
            content_length: output
                .content_length()
                .and_then(|len| u64::try_from(len).ok()),
            version_id: output.version_id().map(str::to_owned),
            storage_class: output.storage_class().cloned(),
            server_side_encryption: output.server_side_encryption().cloned(),
            cache_control: output.cache_control().map(str::to_owned),
            content_disposition: output.content_disposition().map(str::to_owned),
            content_encoding: output.content_encoding().map(str::to_owned),
            content_language: output.content_language().map(str::to_owned),
            content_type: output.content_type().map(str::to_owned),
            website_redirect_location: output.website_redirect_location().map(str::to_owned),
            metadata: output.metadata().cloned(),
        })
    }

    pub(super) fn from_get(output: &GetObjectOutput) -> Option<Self> {
        let last_modified = u64::try_from(output.last_modified()?.secs()).ok()?;
        Some(Self {
            last_modified,
            content_length: output
                .content_length()
                .and_then(|len| u64::try_from(len).ok()),
            version_id: output.version_id().map(str::to_owned),
            storage_class: output.storage_class().cloned(),
            server_side_encryption: output.server_side_encryption().cloned(),
            cache_control: output.cache_control().map(str::to_owned),
            content_disposition: output.content_disposition().map(str::to_owned),
            content_encoding: output.content_encoding().map(str::to_owned),
            content_language: output.content_language().map(str::to_owned),
            content_type: output.content_type().map(str::to_owned),
            website_redirect_location: output.website_redirect_location().map(str::to_owned),
            metadata: output.metadata().cloned(),
        })
    }
}

#[derive(Debug)]
pub(super) struct AccessRefresh {
    after_s: u64,
    priority_after_s: u64,
    spacing: Duration,
    queue: Mutex<Queue>,
    ready: Notify,
}

#[derive(Debug, Default)]
struct Queue {
    // Priority work first, then oldest known Last-Modified within each tier.
    pending: BTreeSet<(Priority, String)>,
    jobs: HashMap<String, Job>,
    fresh_until: HashMap<String, u64>,
    fresh_deadlines: BTreeSet<(u64, String)>,
    started: u64,
    completed: u64,
    failed: u64,
    dropped: u64,
    replaced: u64,
}

#[derive(Debug)]
struct Job {
    priority: Priority,
    meta: ObjectRefreshMeta,
}

impl Queue {
    fn remember_fresh(&mut self, key: &str, until: u64) {
        if self
            .fresh_until
            .get(key)
            .is_some_and(|previous| *previous >= until)
        {
            return;
        }
        if let Some(previous) = self.fresh_until.insert(key.to_owned(), until) {
            self.fresh_deadlines.remove(&(previous, key.to_owned()));
        }
        self.fresh_deadlines.insert((until, key.to_owned()));
        if self.fresh_until.len() > MAX_FRESH
            && let Some((_, evicted)) = self.fresh_deadlines.pop_first()
        {
            self.fresh_until.remove(&evicted);
        }
    }
}

fn refresh_copy_source(bucket: &str, key: &str) -> Result<String, Error> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    // Reject keys whose dot segments a URL parser could normalize to another
    // object before signing or sending a copy.
    if key.split('/').any(|segment| matches!(segment, "." | "..")) {
        return Err(make_err!(
            Code::FailedPrecondition,
            "S3 access refresh does not support dot segments in object keys"
        ));
    }
    let mut source = format!("/{bucket}/");
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            source.push(char::from(byte));
        } else {
            source.push('%');
            source.push(char::from(HEX[usize::from(byte >> 4)]));
            source.push(char::from(HEX[usize::from(byte & 0xf)]));
        }
    }
    Ok(source)
}

impl AccessRefresh {
    pub(super) fn from_config(config: &CommonObjectSpec) -> Result<Option<Arc<Self>>, Error> {
        if config.refresh_after_s == 0 {
            return Ok(None);
        }
        let rate = config.refresh_requests_per_second.unwrap_or(10);
        error_if!(rate == 0, "S3 refresh_requests_per_second must be positive");
        error_if!(
            config.refresh_priority_after_s != 0
                && config.refresh_priority_after_s <= config.refresh_after_s,
            "S3 refresh_priority_after_s must be greater than refresh_after_s"
        );
        error_if!(
            config.consider_expired_after_s != 0
                && (config.refresh_after_s >= config.consider_expired_after_s
                    || config.refresh_priority_after_s >= config.consider_expired_after_s),
            "S3 refresh thresholds must precede consider_expired_after_s"
        );
        Ok(Some(Arc::new(Self {
            after_s: u64::from(config.refresh_after_s),
            priority_after_s: u64::from(config.refresh_priority_after_s),
            spacing: Duration::from_nanos(1_000_000_000_u64.div_ceil(u64::from(rate))),
            queue: Mutex::default(),
            ready: Notify::new(),
        })))
    }

    pub(super) fn schedule(&self, key: &str, now: u64, meta: ObjectRefreshMeta) {
        let modified = meta.last_modified;
        let age = now.saturating_sub(modified);
        let mut queue = self.queue.lock();
        if age < self.after_s {
            queue.remember_fresh(key, modified.saturating_add(self.after_s));
            return;
        }
        if queue
            .fresh_until
            .get(key)
            .is_some_and(|until| now < *until)
        {
            return;
        }
        let prioritized = self.priority_after_s != 0 && age >= self.priority_after_s;
        let Queue {
            pending,
            jobs,
            dropped,
            replaced,
            ..
        } = &mut *queue;
        if let Some(job) = jobs.get_mut(key) {
            if prioritized && job.priority.0 && pending.remove(&(job.priority, key.to_owned())) {
                job.priority.0 = false;
                pending.insert((job.priority, key.to_owned()));
            }
            return;
        }
        let priority = (!prioritized, modified);
        if jobs.len() >= MAX_PENDING {
            if pending.last().is_some_and(|(lowest, _)| priority < *lowest)
                && let Some((_, evicted)) = pending.pop_last()
            {
                jobs.remove(&evicted);
                *replaced += 1;
            } else {
                *dropped += 1;
                if dropped.is_power_of_two() {
                    warn!(dropped = *dropped, "S3 access refresh queue full");
                }
                return;
            }
        }
        pending.insert((priority, key.to_owned()));
        jobs.insert(key.to_owned(), Job { priority, meta });
        debug!(s3_key = key, "S3 access refresh queued");
        self.ready.notify_one();
    }
}

impl<I, NowFn> S3Store<NowFn>
where
    I: InstantWrapper,
    NowFn: Fn() -> I + Send + Sync + Unpin + 'static,
{
    pub(super) fn start_access_refresh(
        refresh: Arc<AccessRefresh>,
        owner: Weak<Self>,
    ) -> JoinHandleDropGuard<()> {
        nativelink_util::spawn!("s3_access_refresh", async move {
            let mut next_copy = Instant::now();
            let mut stats = interval_at(next_copy + STATS_INTERVAL, STATS_INTERVAL);
            stats.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut in_flight = FuturesUnordered::new();
            loop {
                let can_start = in_flight.len() < MAX_COPY_CONCURRENCY
                    && !refresh.queue.lock().pending.is_empty();
                tokio::select! {
                    () = refresh.ready.notified() => {}
                    Some(()) = in_flight.next(), if !in_flight.is_empty() => {}
                    _ = stats.tick() => {
                        let queue = refresh.queue.lock();
                        info!(
                            pending = queue.pending.len(),
                            in_flight = in_flight.len(),
                            started = queue.started,
                            completed = queue.completed,
                            failed = queue.failed,
                            dropped = queue.dropped,
                            replaced = queue.replaced,
                            "S3 access refresh queue statistics"
                        );
                    }
                    () = sleep_until(next_copy), if can_start => {
                        let next = {
                            let mut queue = refresh.queue.lock();
                            queue.pending.pop_first().and_then(|(_, key)| {
                                let meta = queue.jobs.get(&key)?.meta.clone();
                                queue.started += 1;
                                Some((key, meta))
                            })
                        };
                        let Some((key, meta)) = next else {
                            continue;
                        };
                        let owner = owner.clone();
                        let refresh = Arc::clone(&refresh);
                        next_copy = Instant::now() + refresh.spacing;
                        in_flight.push(async move {
                            if let Some(store) = owner.upgrade() {
                                store.run_refresh(&refresh, key, meta).await;
                            }
                        });
                    }
                }
            }
        })
    }

    pub(super) fn refresh_from_head(&self, key: &str, output: &HeadObjectOutput) {
        if let Some(meta) = ObjectRefreshMeta::from_head(output) {
            self.schedule_refresh(key, meta);
        }
    }

    pub(super) fn refresh_from_get(&self, key: &str, output: &GetObjectOutput) {
        if let Some(meta) = ObjectRefreshMeta::from_get(output) {
            self.schedule_refresh(key, meta);
        }
    }

    fn schedule_refresh(&self, key: &str, meta: ObjectRefreshMeta) {
        let Some(refresh) = &self.access_refresh else {
            return;
        };
        let now = (self.now_fn)().unix_timestamp();
        if let Ok(expired_after) = u64::try_from(self.consider_expired_after_s)
            && expired_after > 0
            && meta.last_modified.saturating_add(expired_after) <= now
        {
            return;
        }
        refresh.schedule(key, now, meta);
    }

    async fn run_refresh(&self, refresh: &AccessRefresh, key: String, meta: ObjectRefreshMeta) {
        let result = timeout(
            REFRESH_TIMEOUT,
            self.refresh_object(&key, meta, refresh.after_s),
        )
        .await
        .unwrap_or_else(|_| Err(make_err!(Code::Unavailable, "S3 access refresh timed out")));
        match &result {
            Ok(modified) => debug!(s3_key = key, modified, "S3 access refresh complete"),
            Err(error) if error.code == Code::Aborted => {
                debug!(s3_key = key, "S3 access refresh source changed");
            }
            Err(error) => warn!(s3_key = key, ?error, "S3 access refresh failed"),
        }
        let mut queue = refresh.queue.lock();
        if let Ok(modified) = result {
            queue.completed += 1;
            queue.remember_fresh(&key, modified.saturating_add(refresh.after_s));
        } else {
            queue.failed += 1;
        }
        queue.jobs.remove(&key);
    }

    async fn refresh_object(
        &self,
        key: &str,
        meta: ObjectRefreshMeta,
        after_s: u64,
    ) -> Result<u64, Error> {
        let modified = meta.last_modified;
        if (self.now_fn)().unix_timestamp().saturating_sub(modified) < after_s {
            return Ok(modified);
        }
        match self.copy_for_refresh(key, &meta).await {
            Err(error) if error.code == Code::Aborted => {
                let current = self.refresh_head(key).await?;
                if current > modified
                    && (self.now_fn)().unix_timestamp().saturating_sub(current) < after_s
                {
                    return Ok(current);
                }
                Err(error)
            }
            result => result,
        }
    }

    async fn refresh_head(&self, key: &str) -> Result<u64, Error> {
        let response = self
            .s3_client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|sdk_error| match sdk_error.into_service_error() {
                HeadObjectError::NotFound(_) => {
                    make_err!(Code::NotFound, "S3 access refresh object absent")
                }
                other => Error::from_std_err(Code::Unavailable, &other)
                    .append("S3 access refresh HEAD failed"),
            })?;
        let modified = response
            .last_modified()
            .and_then(|dt| u64::try_from(dt.secs()).ok())
            .ok_or_else(|| {
                make_err!(
                    Code::Unavailable,
                    "S3 access refresh could not determine object age"
                )
            })?;
        Ok(modified)
    }

    async fn copy_for_refresh(&self, key: &str, meta: &ObjectRefreshMeta) -> Result<u64, Error> {
        if meta.version_id.as_deref().is_some_and(|v| v != "null")
            || meta
                .storage_class
                .as_ref()
                .is_some_and(|class| *class != StorageClass::Standard)
            || meta
                .server_side_encryption
                .as_ref()
                .is_some_and(|enc| *enc != ServerSideEncryption::Aes256)
            || meta
                .content_length
                .is_some_and(|len| len > MAX_SINGLE_COPY_BYTES)
        {
            return Err(make_err!(
                Code::FailedPrecondition,
                "S3 access refresh requires a standard unversioned object under 5 GiB without KMS"
            ));
        }

        let modified_secs = i64::try_from(meta.last_modified).map_err(|_| {
            make_err!(
                Code::InvalidArgument,
                "S3 object Last-Modified exceeds DateTime range"
            )
        })?;
        let trimmed_key = key.trim_start_matches('/');
        let mut copy = self
            .s3_client
            .copy_object()
            .bucket(&self.bucket)
            .key(trimmed_key)
            .copy_source(refresh_copy_source(&self.bucket, trimmed_key)?)
            .copy_source_if_unmodified_since(DateTime::from_secs(modified_secs))
            .metadata_directive(MetadataDirective::Replace)
            .storage_class(StorageClass::Standard)
            .set_cache_control(meta.cache_control.clone())
            .set_content_disposition(meta.content_disposition.clone())
            .set_content_encoding(meta.content_encoding.clone())
            .set_content_language(meta.content_language.clone())
            .set_content_type(meta.content_type.clone())
            .set_website_redirect_location(meta.website_redirect_location.clone())
            .set_metadata(meta.metadata.clone());
        if meta.server_side_encryption.is_some() {
            copy = copy.server_side_encryption(ServerSideEncryption::Aes256);
        }
        let response = copy.send().await.map_err(|sdk_error| {
            let is_precondition_failed = sdk_error
                .raw_response()
                .is_some_and(|raw| raw.status().as_u16() == 412)
                || sdk_error
                    .as_service_error()
                    .is_some_and(|err| err.code() == Some("PreconditionFailed"));
            if is_precondition_failed {
                make_err!(Code::Aborted, "S3 access refresh precondition failed")
            } else {
                Error::from_std_err(Code::Unavailable, &sdk_error)
                    .append("S3 access refresh CopyObject failed")
            }
        })?;
        let Some(updated) = response
            .copy_object_result()
            .and_then(|result| result.last_modified())
            .and_then(|dt| u64::try_from(dt.secs()).ok())
            .filter(|&updated| updated > meta.last_modified)
        else {
            return Err(make_err!(
                Code::Unavailable,
                "S3 access refresh copy did not advance Last-Modified"
            ));
        };
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(last_modified: u64) -> ObjectRefreshMeta {
        ObjectRefreshMeta {
            last_modified,
            content_length: Some(128),
            version_id: None,
            storage_class: None,
            server_side_encryption: None,
            cache_control: None,
            content_disposition: None,
            content_encoding: None,
            content_language: None,
            content_type: None,
            website_redirect_location: None,
            metadata: None,
        }
    }

    #[test]
    fn refresh_copy_source_encodes_key_and_rejects_dot_segments() -> Result<(), Error> {
        assert_eq!(
            refresh_copy_source("bucket", "objects/a +?#%2e")?,
            "/bucket/objects/a%20%2B%3F%23%252e"
        );
        for key in ["objects/./blob", "objects/../blob"] {
            assert_eq!(
                refresh_copy_source("bucket", key).unwrap_err().code,
                Code::FailedPrecondition
            );
        }
        Ok(())
    }

    #[test]
    fn refresh_queue_is_bounded_and_prefers_older_objects() -> Result<(), Error> {
        let config = CommonObjectSpec {
            refresh_after_s: 10,
            refresh_priority_after_s: 40,
            ..Default::default()
        };
        let refresh = AccessRefresh::from_config(&config)?.expect("refresh is enabled");
        for index in 0..MAX_PENDING {
            refresh.schedule(
                &index.to_string(),
                index as u64 + 20,
                meta(index as u64),
            );
        }
        refresh.schedule("1", 50, meta(1));
        refresh.schedule("old-overflow", 50, meta(2));
        let newest = MAX_PENDING as u64 + 1;
        refresh.schedule("new-overflow", newest + 20, meta(newest));
        let mut queue = refresh.queue.lock();
        assert_eq!(queue.jobs.len(), MAX_PENDING);
        assert_eq!(queue.dropped, 1);
        assert_eq!(queue.replaced, 1);
        assert!(!queue.jobs.contains_key(&(MAX_PENDING - 1).to_string()));
        assert_eq!(
            queue.pending.pop_first(),
            Some(((false, 1), "1".to_owned()))
        );
        assert_eq!(
            queue.pending.pop_first(),
            Some(((false, 2), "old-overflow".to_owned()))
        );
        assert_eq!(queue.pending.first(), Some(&((true, 0), "0".to_owned())));
        Ok(())
    }

    #[test]
    fn refresh_config_validates_thresholds() {
        for invalid in [
            CommonObjectSpec {
                refresh_after_s: 10,
                refresh_requests_per_second: Some(0),
                ..Default::default()
            },
            CommonObjectSpec {
                refresh_after_s: 10,
                refresh_priority_after_s: 10,
                ..Default::default()
            },
            CommonObjectSpec {
                refresh_after_s: 10,
                consider_expired_after_s: 10,
                ..Default::default()
            },
            CommonObjectSpec {
                refresh_after_s: 10,
                refresh_priority_after_s: 20,
                consider_expired_after_s: 20,
                ..Default::default()
            },
        ] {
            assert!(AccessRefresh::from_config(&invalid).is_err());
        }
    }
}
