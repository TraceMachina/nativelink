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

//! Explicit retention policies, expiration math, and baseline pin manifests.
//!
//! Regular build caches rely on short LRU eviction windows (such as 14 days).
//! Large regression baselines need explicit retention control that is decoupled
//! from build cache churn. This module provides:
//!
//! - [`RetentionPolicy`]: permanent pinning or explicit TTL / expiration timestamp.
//! - [`parse_duration_spec`]: human-friendly durations (`30m`, `12h`, `90d`, `1y`).
//! - [`PinManifest`]: a versionable JSON ledger of pinned baselines (e.g. from
//!   `main` merges) with `keep_last` / expiration pruning that produces exact
//!   object-store keys eligible for backend garbage collection.

use core::fmt::{self, Display, Formatter};
use core::str::FromStr;
use core::time::Duration;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use nativelink_error::{Code, Error, make_err, make_input_err};
use prost_types::Timestamp;
use serde::{Deserialize, Serialize};

use crate::digest::ArtifactRef;

/// Seconds in one day (`86_400`).
const SECS_PER_DAY: u64 = 86_400;
/// Seconds in one hour (`3_600`).
const SECS_PER_HOUR: u64 = 3_600;
/// Seconds in one minute (`60`).
const SECS_PER_MINUTE: u64 = 60;
/// Nominal days in a year for `1y` duration shorthand (`365`).
const DAYS_PER_YEAR: u64 = 365;

/// Explicit retention rule attached to a pinned artifact.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RetentionPolicy {
    /// Keep until explicitly unpinned or garbage-collected.
    #[default]
    Permanent,
    /// Retain for `duration` from publication time.
    Ttl {
        /// Time-to-live in seconds.
        seconds: u64,
    },
    /// Retain until an explicit UNIX epoch timestamp (seconds).
    ExpiresAt {
        /// UNIX epoch seconds at which the artifact becomes eligible for eviction.
        unix_seconds: u64,
    },
}

impl RetentionPolicy {
    /// Creates a `Ttl` retention policy from a `Duration`.
    #[must_use]
    pub const fn from_ttl(duration: Duration) -> Self {
        Self::Ttl {
            seconds: duration.as_secs(),
        }
    }

    /// Resolves this policy into an optional expiration UNIX timestamp (seconds)
    /// relative to `now`.
    #[must_use]
    pub fn expire_at_unix_secs(self, now: SystemTime) -> Option<u64> {
        match self {
            Self::Permanent => None,
            Self::Ttl { seconds } => {
                let now_secs = system_time_to_unix_secs(now);
                Some(now_secs.saturating_add(seconds))
            }
            Self::ExpiresAt { unix_seconds } => Some(unix_seconds),
        }
    }

    /// Resolves this policy into a protobuf `Timestamp` suitable for Remote
    /// Asset `PushBlobRequest::expire_at`.
    pub fn to_proto_timestamp(self, now: SystemTime) -> Result<Option<Timestamp>, Error> {
        let Some(secs) = self.expire_at_unix_secs(now) else {
            return Ok(None);
        };
        let seconds = i64::try_from(secs)
            .map_err(|_| make_input_err!("Expiration timestamp {secs} exceeds i64 range"))?;
        Ok(Some(Timestamp { seconds, nanos: 0 }))
    }

    /// Merges `requested` with an existing active expiration timestamp
    /// (`None` = permanent, `Some(unix_secs)` = finite expiry) without ever
    /// shortening retention or downgrading a permanent pin.
    #[must_use]
    pub fn merge_preserving_longer(
        existing_expires_at: Option<u64>,
        requested: Self,
        now: SystemTime,
    ) -> Self {
        let Some(existing_secs) = existing_expires_at else {
            return Self::Permanent;
        };
        match requested.expire_at_unix_secs(now) {
            None => Self::Permanent,
            Some(requested_secs) if existing_secs > requested_secs => Self::ExpiresAt {
                unix_seconds: existing_secs,
            },
            Some(_) => requested,
        }
    }
}

impl Display for RetentionPolicy {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permanent => f.write_str("permanent"),
            Self::Ttl { seconds } => write!(f, "{seconds}s"),
            Self::ExpiresAt { unix_seconds } => write!(f, "unix:{unix_seconds}"),
        }
    }
}

impl FromStr for RetentionPolicy {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("permanent") || s.eq_ignore_ascii_case("never") {
            return Ok(Self::Permanent);
        }
        if let Some(ts) = s.strip_prefix("unix:") {
            let unix_seconds = ts.parse::<u64>().map_err(|err| {
                make_input_err!("Invalid unix timestamp '{ts}' in retention '{raw}': {err}")
            })?;
            return Ok(Self::ExpiresAt { unix_seconds });
        }
        let duration = parse_duration_spec(s)?;
        Ok(Self::from_ttl(duration))
    }
}

/// Parses human-friendly retention durations such as `30s`, `15m`, `12h`, `90d`,
/// `26w`, or `1y`.
pub fn parse_duration_spec(raw: &str) -> Result<Duration, Error> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(make_input_err!("Duration cannot be empty"));
    }
    let split_idx = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num_str, unit) = s.split_at(split_idx);
    let value = num_str
        .parse::<u64>()
        .map_err(|err| make_input_err!("Invalid duration '{raw}': {err}"))?;
    let multiplier = match unit.to_ascii_lowercase().as_str() {
        "" | "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => SECS_PER_MINUTE,
        "h" | "hr" | "hrs" => SECS_PER_HOUR,
        "d" | "day" | "days" => SECS_PER_DAY,
        "w" | "wk" | "wks" => SECS_PER_DAY * 7,
        "y" | "yr" | "yrs" => SECS_PER_DAY * DAYS_PER_YEAR,
        other => {
            return Err(make_input_err!(
                "Unknown duration unit '{other}' in '{raw}'; expected s, m, h, d, w, or y"
            ));
        }
    };
    let secs = value
        .checked_mul(multiplier)
        .ok_or_else(|| make_input_err!("Duration '{raw}' overflows u64 seconds"))?;
    Ok(Duration::from_secs(secs))
}

/// Converts a `SystemTime` to whole UNIX epoch seconds (clamped at 0 for
/// pre-epoch timestamps).
#[must_use]
pub fn system_time_to_unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Returns `true` if a protobuf `Timestamp` is at or before `now`.
#[must_use]
pub fn is_proto_timestamp_expired(ts: &Timestamp, now: SystemTime) -> bool {
    let now_ts: Timestamp = now.into();
    (ts.seconds, ts.nanos) <= (now_ts.seconds, now_ts.nanos)
}

/// Metadata for one explicitly retained artifact in a [`PinManifest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PinnedArtifactRecord {
    /// Content-addressed artifact digest (with exact size).
    pub artifact: ArtifactRef,
    /// When this artifact was pinned (UNIX epoch seconds).
    pub pinned_at_unix_secs: u64,
    /// Optional expiration time (UNIX epoch seconds). `None` means permanent.
    pub expires_at_unix_secs: Option<u64>,
    /// Optional free-form labels (e.g., `git_commit`, `branch`, `generator`).
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl PinnedArtifactRecord {
    /// Returns `true` if this record has expired as of `now_unix_secs`.
    #[must_use]
    pub const fn is_expired(&self, now_unix_secs: u64) -> bool {
        match self.expires_at_unix_secs {
            Some(exp) => exp <= now_unix_secs,
            None => false,
        }
    }

    /// Object-store key matching `NativeLink`'s S3/GCS/Azure CAS layout
    /// (`{key_prefix}{hash}-{size}`) for backend garbage-collection scripts.
    ///
    /// Note: On non-`dedup` object stores this key addresses the full artifact
    /// object directly. On a `dedup` store it addresses the entry in
    /// `index_store`; chunk objects in `content_store` are keyed by chunk hash
    /// and require chunk-aware garbage collection or a separate chunk retention
    /// policy to reclaim space.
    #[must_use]
    pub fn object_store_key(&self, key_prefix: &str) -> String {
        match self.artifact.size_bytes {
            Some(size) => format!("{key_prefix}{}-{size}", self.artifact.hash),
            None => format!("{key_prefix}{}", self.artifact.hash),
        }
    }
}

/// Persistent ledger of explicitly pinned artifacts for deterministic eviction
/// and garbage collection of long-lived CAS baselines.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PinManifest {
    /// Manifest format version.
    pub version: u32,
    /// Pinned artifacts keyed by `"{algorithm}:{hash}"`.
    pub entries: BTreeMap<String, PinnedArtifactRecord>,
}

/// Result of evaluating retention rules (`keep_last` and/or expiration) against
/// a [`PinManifest`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct EvictionPlan {
    /// Records that remain pinned.
    pub retained: Vec<PinnedArtifactRecord>,
    /// Records that are expired or exceeded `keep_last` and are eligible for
    /// backend eviction.
    pub evictable: Vec<PinnedArtifactRecord>,
}

impl PinManifest {
    /// Current schema version.
    pub const CURRENT_VERSION: u32 = 1;

    /// Creates an empty manifest.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            entries: BTreeMap::new(),
        }
    }

    /// Loads a manifest from disk, returning an empty manifest if the file does
    /// not yet exist.
    pub fn load_or_default(path: &Path) -> Result<Self, Error> {
        match std::fs::read_to_string(path) {
            Ok(contents) => serde_json::from_str(&contents).map_err(|err| {
                make_err!(
                    Code::InvalidArgument,
                    "Failed to parse pin manifest '{}': {err}",
                    path.display()
                )
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::new()),
            Err(err) => Err(make_err!(
                Code::Internal,
                "Failed to read pin manifest '{}': {err}",
                path.display()
            )),
        }
    }

    /// Atomically writes the manifest to disk via write-temp-then-rename.
    pub fn save_atomic(&self, path: &Path) -> Result<(), Error> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to create manifest directory '{}': {err}",
                    parent.display()
                )
            })?;
        }
        let encoded = serde_json::to_vec_pretty(self)
            .map_err(|err| make_err!(Code::Internal, "Failed to serialize pin manifest: {err}"))?;
        let tmp_path = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
        {
            let mut file = std::fs::File::create(&tmp_path).map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to create temporary manifest '{}': {err}",
                    tmp_path.display()
                )
            })?;
            file.write_all(&encoded).map_err(|err| {
                drop(std::fs::remove_file(&tmp_path));
                make_err!(
                    Code::Internal,
                    "Failed to write temporary manifest '{}': {err}",
                    tmp_path.display()
                )
            })?;
            file.sync_all().map_err(|err| {
                drop(std::fs::remove_file(&tmp_path));
                make_err!(
                    Code::Internal,
                    "Failed to sync temporary manifest '{}': {err}",
                    tmp_path.display()
                )
            })?;
        }
        std::fs::rename(&tmp_path, path).map_err(|err| {
            drop(std::fs::remove_file(&tmp_path));
            make_err!(
                Code::Internal,
                "Failed to atomically replace manifest '{}': {err}",
                path.display()
            )
        })?;
        Ok(())
    }

    /// Acquires an exclusive advisory lockfile (`<path>.lock`), loads the
    /// manifest, runs `update`, and atomically persists the updated manifest if
    /// `update` returns `(true, value)`.
    ///
    /// Use this for all concurrent CLI or CI mutations to prevent lost updates
    /// between overlapping `push`, `pin`, `unpin`, and `gc --apply` runs.
    pub fn update_locked<T, F>(path: &Path, update: F) -> Result<T, Error>
    where
        F: FnOnce(&mut Self) -> Result<(bool, T), Error>,
    {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to create manifest directory '{}': {err}",
                    parent.display()
                )
            })?;
        }
        let mut lock_os = path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let lock_path = std::path::PathBuf::from(lock_os);
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| {
                make_err!(
                    Code::Internal,
                    "Failed to open manifest lockfile '{}': {err}",
                    lock_path.display()
                )
            })?;
        lock_file.lock().map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to acquire manifest lockfile '{}': {err}",
                lock_path.display()
            )
        })?;

        let mut manifest = Self::load_or_default(path)?;
        let (dirty, result) = update(&mut manifest)?;
        if dirty {
            manifest.save_atomic(path)?;
        }
        drop(lock_file);
        Ok(result)
    }

    /// Canonical key for a digest in `entries`.
    #[must_use]
    pub fn entry_key(artifact: &ArtifactRef) -> String {
        format!("{}:{}", artifact.algorithm, artifact.hash)
    }

    /// Records or updates a pinned artifact (explicitly applying `policy`).
    ///
    /// If `artifact.size_bytes` is `None` and an existing entry for the same
    /// key already records a byte size, the existing size is preserved so GC
    /// object keys remain complete.
    pub fn record_pin(
        &mut self,
        mut artifact: ArtifactRef,
        policy: RetentionPolicy,
        now: SystemTime,
        metadata: BTreeMap<String, String>,
    ) -> PinnedArtifactRecord {
        let now_secs = system_time_to_unix_secs(now);
        let key = Self::entry_key(&artifact);
        if artifact.size_bytes.is_none()
            && let Some(existing) = self.entries.get(&key)
        {
            artifact.size_bytes = existing.artifact.size_bytes;
        }
        let record = PinnedArtifactRecord {
            artifact,
            pinned_at_unix_secs: now_secs,
            expires_at_unix_secs: policy.expire_at_unix_secs(now),
            metadata,
        };
        self.entries.insert(key, record.clone());
        record
    }

    /// Records or refreshes a pinned artifact without shortening an existing
    /// active retention policy (or downgrading an active `Permanent` pin).
    ///
    /// If an existing entry for the key is already expired at `now`, `policy`
    /// replaces it cleanly. Existing metadata keys are preserved and merged
    /// with any new entries in `metadata`.
    pub fn record_pin_monotonic(
        &mut self,
        mut artifact: ArtifactRef,
        policy: RetentionPolicy,
        now: SystemTime,
        metadata: BTreeMap<String, String>,
    ) -> PinnedArtifactRecord {
        let now_secs = system_time_to_unix_secs(now);
        let key = Self::entry_key(&artifact);
        let (effective_policy, merged_metadata) = match self.entries.get(&key) {
            Some(existing) => {
                if artifact.size_bytes.is_none() {
                    artifact.size_bytes = existing.artifact.size_bytes;
                }
                let mut merged = existing.metadata.clone();
                merged.extend(metadata);
                if existing.is_expired(now_secs) {
                    (policy, merged)
                } else {
                    (
                        RetentionPolicy::merge_preserving_longer(
                            existing.expires_at_unix_secs,
                            policy,
                            now,
                        ),
                        merged,
                    )
                }
            }
            None => (policy, metadata),
        };
        let record = PinnedArtifactRecord {
            artifact,
            pinned_at_unix_secs: now_secs,
            expires_at_unix_secs: effective_policy.expire_at_unix_secs(now),
            metadata: merged_metadata,
        };
        self.entries.insert(key, record.clone());
        record
    }

    /// Explicitly removes a pin from the manifest (used for local disk-cache
    /// pin lists where GC scans `blobs/` directly).
    pub fn unpin(&mut self, artifact: &ArtifactRef) -> Option<PinnedArtifactRecord> {
        self.entries.remove(&Self::entry_key(artifact))
    }

    /// Marks an existing pin entry as expired (`expires_at_unix_secs = Some(1)`)
    /// without removing it from the manifest, so the next `gc --manifest` run
    /// emits its backend object-store key and `gc --manifest --apply` removes
    /// the entry after backend cleanup.
    pub fn mark_expired(&mut self, artifact: &ArtifactRef) -> Option<PinnedArtifactRecord> {
        let key = Self::entry_key(artifact);
        let record = self.entries.get_mut(&key)?;
        if record.artifact.size_bytes.is_none() {
            record.artifact.size_bytes = artifact.size_bytes;
        }
        record.expires_at_unix_secs = Some(1);
        Some(record.clone())
    }

    /// Computes which entries stay pinned and which are eligible for eviction,
    /// applying both explicit expiration timestamps and an optional `keep_last`
    /// cap on the newest non-expired entries.
    #[must_use]
    pub fn plan_eviction(&self, now: SystemTime, keep_last: Option<usize>) -> EvictionPlan {
        let now_secs = system_time_to_unix_secs(now);
        let mut active: Vec<PinnedArtifactRecord> = Vec::new();
        let mut evictable: Vec<PinnedArtifactRecord> = Vec::new();

        for record in self.entries.values() {
            if record.is_expired(now_secs) {
                evictable.push(record.clone());
            } else {
                active.push(record.clone());
            }
        }

        // Order newest first so `keep_last` deterministically retains the most
        // recent baselines (breaking ties by hash for reproducibility).
        active.sort_by(|a, b| {
            b.pinned_at_unix_secs
                .cmp(&a.pinned_at_unix_secs)
                .then_with(|| a.artifact.hash.cmp(&b.artifact.hash))
        });

        if let Some(limit) = keep_last
            && active.len() > limit
        {
            evictable.extend(active.drain(limit..));
        }

        EvictionPlan {
            retained: active,
            evictable,
        }
    }

    /// Removes every entry listed in `plan.evictable` from the manifest.
    pub fn apply_eviction_plan(&mut self, plan: &EvictionPlan) {
        for record in &plan.evictable {
            self.entries.remove(&Self::entry_key(&record.artifact));
        }
    }

    /// Removes entries in `plan.evictable` only if the current manifest entry
    /// still has the same `pinned_at_unix_secs` and `expires_at_unix_secs` as
    /// when `plan` was computed.
    ///
    /// Use this when network GC calls run between planning and persisting the
    /// manifest so a concurrent `push` or `pin` that refreshed or extended a
    /// baseline is not silently dropped. Returns the number of entries removed.
    pub fn apply_eviction_plan_matching(&mut self, plan: &EvictionPlan) -> usize {
        let mut removed = 0_usize;
        for record in &plan.evictable {
            let key = Self::entry_key(&record.artifact);
            let still_matches = self.entries.get(&key).is_some_and(|current| {
                current.pinned_at_unix_secs == record.pinned_at_unix_secs
                    && current.expires_at_unix_secs == record.expires_at_unix_secs
            });
            if still_matches {
                self.entries.remove(&key);
                removed += 1;
            }
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::digest::HashAlgorithm;

    #[test]
    fn parses_durations_and_retention_policies() {
        assert_eq!(
            parse_duration_spec("90d").unwrap(),
            Duration::from_hours(90 * 24)
        );
        assert_eq!(
            parse_duration_spec("12h").unwrap(),
            Duration::from_hours(12)
        );
        assert_eq!(
            parse_duration_spec("1y").unwrap(),
            Duration::from_hours(365 * 24)
        );

        assert_eq!(
            "permanent".parse::<RetentionPolicy>().unwrap(),
            RetentionPolicy::Permanent
        );
        assert_eq!(
            "180d".parse::<RetentionPolicy>().unwrap(),
            RetentionPolicy::Ttl {
                seconds: 180 * 86_400
            }
        );
        assert_eq!(
            "unix:1900000000".parse::<RetentionPolicy>().unwrap(),
            RetentionPolicy::ExpiresAt {
                unix_seconds: 1_900_000_000
            }
        );
    }

    #[test]
    fn plans_eviction_by_expiry_and_keep_last() {
        let mut manifest = PinManifest::new();
        let mk_ref = |byte: u8| {
            ArtifactRef::new(
                HashAlgorithm::Sha256,
                format!("{byte:02x}").repeat(32),
                Some(100),
            )
            .unwrap()
        };

        let t0 = UNIX_EPOCH + Duration::from_secs(1_000);
        let t1 = UNIX_EPOCH + Duration::from_secs(2_000);
        let t2 = UNIX_EPOCH + Duration::from_mins(50);
        let t3 = UNIX_EPOCH + Duration::from_secs(4_000);

        // Expired entry (TTL 500s at t0 => expires at 1500).
        manifest.record_pin(
            mk_ref(1),
            RetentionPolicy::from_ttl(Duration::from_secs(500)),
            t0,
            BTreeMap::new(),
        );
        // Three active permanent entries at t1, t2, t3.
        manifest.record_pin(mk_ref(2), RetentionPolicy::Permanent, t1, BTreeMap::new());
        manifest.record_pin(mk_ref(3), RetentionPolicy::Permanent, t2, BTreeMap::new());
        manifest.record_pin(mk_ref(4), RetentionPolicy::Permanent, t3, BTreeMap::new());

        let plan = manifest.plan_eviction(t3 + Duration::from_secs(10), Some(2));
        assert_eq!(plan.retained.len(), 2);
        assert_eq!(plan.retained[0].artifact, mk_ref(4));
        assert_eq!(plan.retained[1].artifact, mk_ref(3));
        assert_eq!(plan.evictable.len(), 2);

        manifest.apply_eviction_plan(&plan);
        assert_eq!(manifest.entries.len(), 2);
    }

    #[nativelink_macro::nativelink_test]
    async fn update_locked_serializes_concurrent_manifest_writers() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("pins.json");
        let handles: Vec<_> = (0_u8..8)
            .map(|idx| {
                let path = manifest_path.clone();
                nativelink_util::spawn_blocking!("manifest_writer", move || {
                    let artifact = ArtifactRef::new(
                        HashAlgorithm::Sha256,
                        format!("{idx:02x}").repeat(32),
                        Some(100),
                    )
                    .unwrap();
                    PinManifest::update_locked(&path, |m| {
                        m.record_pin(
                            artifact,
                            RetentionPolicy::Permanent,
                            UNIX_EPOCH + Duration::from_secs(1_000 + u64::from(idx)),
                            BTreeMap::new(),
                        );
                        Ok((true, ()))
                    })
                    .unwrap();
                })
            })
            .collect();

        for handle in handles {
            handle.await.unwrap();
        }

        let final_manifest = PinManifest::load_or_default(&manifest_path).unwrap();
        assert_eq!(final_manifest.entries.len(), 8);
    }

    #[test]
    fn monotonic_pin_preserves_permanent_and_longer_retention() {
        let mut manifest = PinManifest::new();
        let artifact = ArtifactRef::new(HashAlgorithm::Sha256, "aa".repeat(32), Some(512)).unwrap();
        let t0 = UNIX_EPOCH + Duration::from_secs(10_000);
        let t1 = t0 + Duration::from_secs(1_000);

        let mut initial_meta = BTreeMap::new();
        initial_meta.insert("release".to_owned(), "v1".to_owned());
        manifest.record_pin(
            artifact.clone(),
            RetentionPolicy::Permanent,
            t0,
            initial_meta,
        );

        // Re-pushing with a 90d TTL must NOT downgrade a permanent pin.
        let mut push_meta = BTreeMap::new();
        push_meta.insert("git_commit".to_owned(), "abc123".to_owned());
        let after = manifest.record_pin_monotonic(
            artifact,
            RetentionPolicy::from_ttl(Duration::from_hours(90 * 24)),
            t1,
            push_meta,
        );
        assert_eq!(after.expires_at_unix_secs, None);
        assert_eq!(
            after.metadata.get("release").map(String::as_str),
            Some("v1")
        );
        assert_eq!(
            after.metadata.get("git_commit").map(String::as_str),
            Some("abc123")
        );

        // Finite retention: 365d must not be shortened to 90d, but 400d extends it.
        let finite = ArtifactRef::new(HashAlgorithm::Sha256, "bb".repeat(32), Some(256)).unwrap();
        let r1 = manifest.record_pin_monotonic(
            finite.clone(),
            RetentionPolicy::from_ttl(Duration::from_hours(365 * 24)),
            t0,
            BTreeMap::new(),
        );
        let r2 = manifest.record_pin_monotonic(
            finite.clone(),
            RetentionPolicy::from_ttl(Duration::from_hours(90 * 24)),
            t1,
            BTreeMap::new(),
        );
        assert_eq!(r2.expires_at_unix_secs, r1.expires_at_unix_secs);

        let r3 = manifest.record_pin_monotonic(
            finite.clone(),
            RetentionPolicy::from_ttl(Duration::from_hours(400 * 24)),
            t1,
            BTreeMap::new(),
        );
        assert!(r3.expires_at_unix_secs.unwrap() > r1.expires_at_unix_secs.unwrap());

        // Expired entry is re-activated cleanly with the new retention.
        let expired = manifest.mark_expired(&finite).unwrap();
        assert_eq!(expired.expires_at_unix_secs, Some(1));
        let revived = manifest.record_pin_monotonic(
            finite,
            RetentionPolicy::from_ttl(Duration::from_hours(90 * 24)),
            t1,
            BTreeMap::new(),
        );
        assert_eq!(
            revived.expires_at_unix_secs,
            Some(system_time_to_unix_secs(t1) + 90 * 86_400)
        );
    }

    #[test]
    fn mark_expired_retains_entry_for_gc_key_emission_until_applied() {
        let mut manifest = PinManifest::new();
        let artifact =
            ArtifactRef::new(HashAlgorithm::Sha256, "cc".repeat(32), Some(4096)).unwrap();
        let t0 = UNIX_EPOCH + Duration::from_secs(5_000);
        manifest.record_pin(artifact, RetentionPolicy::Permanent, t0, BTreeMap::new());

        let checksum_only = ArtifactRef::new(HashAlgorithm::Sha256, "cc".repeat(32), None).unwrap();
        let marked = manifest.mark_expired(&checksum_only).unwrap();
        assert_eq!(marked.expires_at_unix_secs, Some(1));
        assert_eq!(marked.artifact.size_bytes, Some(4096));

        let plan = manifest.plan_eviction(t0 + Duration::from_secs(10), None);
        assert_eq!(plan.retained.len(), 0);
        assert_eq!(plan.evictable.len(), 1);
        assert_eq!(
            plan.evictable[0].object_store_key("artifacts/"),
            format!("artifacts/{}-4096", "cc".repeat(32))
        );

        manifest.apply_eviction_plan(&plan);
        assert!(manifest.entries.is_empty());
    }
}
