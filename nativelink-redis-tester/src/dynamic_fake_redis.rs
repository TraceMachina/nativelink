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

use core::fmt;
use core::time::Duration;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use nativelink_util::background_spawn;
use redis::Value;
use redis_protocol::resp2::decode::decode;
use redis_protocol::resp2::types::{OwnedFrame, Resp2Frame};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot::{self, Sender};
use tracing::{debug, info, trace};

use crate::fake_redis::arg_as_string;

/// The error a command answers with instead of running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// `-ERR <message>`.
    Error(String),
    /// `-READONLY`, what a replica answers a write with after a failover.
    ReadOnly,
    /// `-OOM`, what a full server with `noeviction` answers a write with.
    Oom,
    /// The command runs, then the client reads `-ERR <message>`: a reply
    /// lost after the write landed, as a timeout loses it.
    AppliedThenError(String),
    /// The command runs, then the connection closes before the reply, as
    /// when the server or the network goes with the write landed.
    AppliedThenDropped,
    /// `-NOREPLICAS`, what a primary with `min-replicas-to-write` answers a
    /// write with once it has heard from too few replicas.
    NoReplicas,
    /// The command runs and its reply waits this long (tokio time), with
    /// the rest of what the connection was sent: a slow server.
    Held(Duration),
}

impl Fault {
    fn reply(&self) -> String {
        match self {
            Self::Error(message) | Self::AppliedThenError(message) => {
                format!("-ERR {message}\r\n")
            }
            Self::ReadOnly => "-READONLY You can't write against a read only replica.\r\n".into(),
            Self::Oom => "-OOM command not allowed when used memory > 'maxmemory'.\r\n".into(),
            Self::AppliedThenDropped | Self::Held(_) => String::new(),
            Self::NoReplicas => "-NOREPLICAS Not enough good replicas to write.\r\n".into(),
        }
    }
}

#[derive(Clone, Debug)]
struct FaultRule {
    /// Upper-case command name, or `*` for any.
    command: String,
    /// Matches commands whose first argument starts with this.
    key_prefix: Option<String>,
    fault: Fault,
    /// How many more commands it fails; `None` is until cleared.
    remaining: Option<u64>,
}

/// What the fake does wrong, consulted on every command and connection.
/// The default does nothing wrong.
#[derive(Debug, Default)]
struct FaultPolicy {
    rules: Vec<FaultRule>,
    /// Commands received, by upper-case name, faulted ones included.
    counts: HashMap<String, u64>,
    /// Commands received since the start; never reset.
    total: u64,
    /// The same, by the port of the listener they came through.
    per_listener: HashMap<u16, u64>,
    /// Versioned writes refused because the record had changed.
    version_conflicts: u64,
    /// Fenced writes refused because the lease was another's.
    fence_refusals: u64,
    /// Connections are closed and new ones refused while set.
    partitioned: bool,
    /// Bumped to close every open connection once.
    generation: u64,
    /// Held before each reply is written.
    latency: Option<Duration>,
    /// Ports whose listener is gone: its connections close and it accepts
    /// no more, as when the process that held them dies.
    retired: HashSet<u16>,
    /// Ports whose connections take commands and answer none.
    silent: HashSet<u16>,
    /// Ports whose connections read nothing; see `hold_listener`.
    held: HashSet<u16>,
    /// What `INFO server` reports; 7.4.0 until set.
    redis_version: Option<String>,
    /// Past `maxmemory` with `noeviction`: a write that may grow memory is
    /// refused, unless a script declaring `allow-oom` sends it.
    out_of_memory: bool,
    /// What `INFO memory` reports: `used_memory` and `maxmemory`.
    memory: (u64, u64),
    /// What `CONFIG GET maxmemory-policy` answers; `noeviction` until set.
    eviction_policy: Option<String>,
    /// The search indexes `FT._LIST` names.
    search_indexes: Vec<String>,
    /// How long the reply to the command just matched is held.
    hold_reply: Option<Duration>,
}

impl FaultPolicy {
    /// The reply that replaces the command's, whether the command still
    /// runs, and whether the connection then closes instead of replying.
    fn on_command(
        &mut self,
        port: u16,
        command: &str,
        key: Option<&str>,
    ) -> Option<(String, bool, bool)> {
        *self.counts.entry(command.to_string()).or_default() += 1;
        self.total += 1;
        *self.per_listener.entry(port).or_default() += 1;
        let index = self.rules.iter().position(|rule| {
            (rule.command == "*" || rule.command == command)
                && rule
                    .key_prefix
                    .as_ref()
                    .is_none_or(|prefix| key.is_some_and(|key| key.starts_with(prefix.as_str())))
        })?;
        let rule = &mut self.rules[index];
        if let Fault::Held(hold) = rule.fault {
            self.hold_reply = Some(hold);
            if let Some(remaining) = &mut rule.remaining {
                *remaining -= 1;
                if *remaining == 0 {
                    self.rules.remove(index);
                }
            }
            return None;
        }
        let reply = (
            rule.fault.reply(),
            matches!(
                rule.fault,
                Fault::AppliedThenError(_) | Fault::AppliedThenDropped
            ),
            matches!(rule.fault, Fault::AppliedThenDropped),
        );
        if let Some(remaining) = &mut rule.remaining {
            *remaining -= 1;
            if *remaining == 0 {
                self.rules.remove(index);
            }
        }
        Some(reply)
    }
}

/// How many leading bytes of `buf` are whole RESP frames.
fn complete_frames_len(buf: &[u8]) -> usize {
    let mut index = 0;
    while index < buf.len() {
        match decode(&buf[index..]) {
            Ok(Some((_, amt))) => index += amt,
            _ => break,
        }
    }
    index
}

type FakeClock = Arc<dyn Fn() -> Duration + Send + Sync>;

/// Tokio's clock, as time since the fake was made.
fn tokio_clock() -> FakeClock {
    let start = tokio::time::Instant::now();
    Arc::new(move || start.elapsed())
}

/// Commands that write, for faults aimed at writes only.
pub const WRITE_COMMANDS: &[&str] = &["EVALSHA", "HMSET", "EXPIRE", "PUBLISH"];

pub trait SubscriptionManagerNotify {
    fn notify_for_test(&self, value: String);
}

/// Subscribers, each with the port of the listener it connected through.
type Subscribers<S> = Vec<(u16, Arc<S>)>;

pub struct FakeRedisBackend<S: SubscriptionManagerNotify> {
    /// Contains a list of all of the Redis keys -> fields.
    pub table: Arc<Mutex<HashMap<String, HashMap<String, Value>>>>,
    /// Keys that hold a plain string, as the scheduler lease and its
    /// generation counter do.
    strings: Arc<Mutex<HashMap<String, String>>>,
    /// The scripts loaded, by hash.
    scripts: Arc<Mutex<HashMap<String, ScriptKind>>>,
    /// How many replicas `WAIT` says have the writes.
    replicas: Arc<AtomicI64>,
    /// What `INFO replication` reports: the replicas connected, and
    /// `min-replicas-to-write` (0 is unset).
    connected_replicas: Arc<AtomicI64>,
    min_replicas_to_write: Arc<AtomicI64>,
    /// What `ROLE` reports: a replica when set, the master until then.
    replica_role: Arc<AtomicBool>,
    /// TTL (seconds) attached to each key via `EXPIRE` or the versioned
    /// write, so tests can assert a key was given a bounded lifetime.
    pub expiries: Arc<Mutex<HashMap<String, i64>>>,
    /// When each key with a TTL goes, on `clock`. Every command first
    /// removes the keys past theirs, as Redis would have.
    deadlines: Arc<Mutex<HashMap<String, Duration>>>,
    /// The time keys expire by. Tokio's clock unless a test sets its own,
    /// so a paused runtime (the simulator's) expires keys as it advances.
    clock: Arc<Mutex<FakeClock>>,
    subscription_manager: Arc<Mutex<Option<Arc<S>>>>,
    /// Further subscribers, in the order they were added. Each hears every
    /// `PUBLISH` while its listener is up, always in that order: the first
    /// client added hears first, and a client added again after a restart
    /// hears last.
    subscribers: Arc<Mutex<Subscribers<S>>>,
    faults: Arc<Mutex<FaultPolicy>>,
}

// By hand: every field is shared, so a clone needs no `S: Clone`.
impl<S: SubscriptionManagerNotify> Clone for FakeRedisBackend<S> {
    fn clone(&self) -> Self {
        Self {
            table: self.table.clone(),
            strings: self.strings.clone(),
            scripts: self.scripts.clone(),
            replicas: self.replicas.clone(),
            connected_replicas: self.connected_replicas.clone(),
            min_replicas_to_write: self.min_replicas_to_write.clone(),
            replica_role: self.replica_role.clone(),
            expiries: self.expiries.clone(),
            deadlines: self.deadlines.clone(),
            clock: self.clock.clone(),
            subscription_manager: self.subscription_manager.clone(),
            subscribers: self.subscribers.clone(),
            faults: self.faults.clone(),
        }
    }
}

impl<S: SubscriptionManagerNotify + Send + 'static + Sync> Default for FakeRedisBackend<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: SubscriptionManagerNotify> fmt::Debug for FakeRedisBackend<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeRedisBackend").finish()
    }
}

const FAKE_SCRIPT_SHA: &str = "d89e3573a1f9689c22115e8a41bd332d0c7c2643";

/// The scripts the fake runs. Each but the versioned write names itself on
/// its first line, `-- nativelink: <name>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScriptKind {
    VersionSet,
    FencedVersionSet,
    FencedSet,
    LeaseAcquire,
    LeaseRenew,
    LeaseRelease,
    JournalAppend,
    FencedStringSet,
    FencedUnlink,
}

/// The scripts the fake has a stand-in for, by the SHA1 Redis knows each
/// by. A script edited since has another hash and finds no stand-in, so
/// the tests fail until its stand-in, and then its hash here, are updated.
const STAND_INS: &[(&str, ScriptKind)] = &[
    (FAKE_SCRIPT_SHA, ScriptKind::VersionSet),
    (
        "b5b968e31dea9f471df30f6c8deea3f1da6e9171",
        ScriptKind::FencedVersionSet,
    ),
    (
        "173f7a99ae093d152c88a09735901ba4c66f4d4c",
        ScriptKind::FencedSet,
    ),
    (
        "819e0812648c996fc8a14fa16418d09514c4b9a0",
        ScriptKind::LeaseAcquire,
    ),
    (
        "3c8e302f81b35bbe2573c79f27016ac2b3dfd663",
        ScriptKind::LeaseRenew,
    ),
    (
        "06e5f00abca8e7157a89e90a4a656fd00ed55c78",
        ScriptKind::LeaseRelease,
    ),
    (ACQUIRE_ALLOW_OOM_SHA, ScriptKind::LeaseAcquire),
    (
        "18652d4d7a84d0226b128c7e8a5267db4a3415e1",
        ScriptKind::JournalAppend,
    ),
    (
        "31a65c200cc5b966d45b8854a12ea6808beb8b17",
        ScriptKind::FencedStringSet,
    ),
    (
        "1072c2132ed614c6e3cef361d42be84e98d897c5",
        ScriptKind::FencedUnlink,
    ),
];

/// The lease acquire as sent to Redis 7, declaring `allow-oom`.
const ACQUIRE_ALLOW_OOM_SHA: &str = "9397a41ff440905afe467cf191f403f4d3da6823";

impl ScriptKind {
    fn of_sha(sha: &str) -> Option<Self> {
        STAND_INS
            .iter()
            .find(|(known, _)| *known == sha)
            .map(|(_, kind)| *kind)
    }
}

/// Whether the fake runs a stand-in for the script with this SHA1.
#[must_use]
pub fn has_stand_in(sha: &str) -> bool {
    ScriptKind::of_sha(sha).is_some()
}

impl<S: SubscriptionManagerNotify + Send + 'static + Sync> FakeRedisBackend<S> {
    pub fn new() -> Self {
        Self {
            table: Arc::new(Mutex::new(HashMap::new())),
            strings: Arc::new(Mutex::new(HashMap::new())),
            scripts: Arc::new(Mutex::new(HashMap::new())),
            replicas: Arc::new(AtomicI64::new(1)),
            connected_replicas: Arc::new(AtomicI64::new(1)),
            min_replicas_to_write: Arc::new(AtomicI64::new(0)),
            replica_role: Arc::new(AtomicBool::new(false)),
            expiries: Arc::new(Mutex::new(HashMap::new())),
            deadlines: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(Mutex::new(tokio_clock())),
            subscription_manager: Arc::new(Mutex::new(None)),
            subscribers: Arc::new(Mutex::new(Vec::new())),
            faults: Arc::new(Mutex::new(FaultPolicy::default())),
        }
    }

    /// Answers the next `times` commands named `command` (`*` for any)
    /// whose key starts with `key_prefix` with `fault`; `None` is until
    /// `clear_faults`.
    pub fn fail_commands(
        &self,
        command: &str,
        key_prefix: Option<&str>,
        fault: Fault,
        times: Option<u64>,
    ) {
        if times == Some(0) {
            return;
        }
        self.faults.lock().unwrap().rules.push(FaultRule {
            command: command.to_ascii_uppercase(),
            key_prefix: key_prefix.map(str::to_string),
            fault,
            remaining: times,
        });
    }

    /// Expires keys by `clock` (a time that only moves forward) instead of
    /// tokio's, for a test that drives its own, such as `MockClock`.
    pub fn set_clock(&self, clock: impl Fn() -> Duration + Send + Sync + 'static) {
        *self.clock.lock().unwrap() = Arc::new(clock);
    }

    fn now(&self) -> Duration {
        let clock = self.clock.lock().unwrap().clone();
        clock()
    }

    /// How long `key` has left, or `None` when it has no TTL (or is gone).
    pub fn time_to_live(&self, key: &str) -> Option<Duration> {
        let deadline = *self.deadlines.lock().unwrap().get(key)?;
        Some(deadline.saturating_sub(self.now()))
    }

    /// Gives `key` a TTL of `seconds`, or removes it now when that is not
    /// positive, as `EXPIRE` does.
    pub fn set_ttl(&self, key: &str, seconds: i64) {
        if seconds <= 0 {
            self.remove_key(key);
            return;
        }
        self.expiries
            .lock()
            .unwrap()
            .insert(key.to_string(), seconds);
        let deadline = self.now() + Duration::from_secs(seconds.unsigned_abs());
        self.deadlines
            .lock()
            .unwrap()
            .insert(key.to_string(), deadline);
    }

    fn clear_ttl(&self, key: &str) {
        self.expiries.lock().unwrap().remove(key);
        self.deadlines.lock().unwrap().remove(key);
    }

    fn remove_key(&self, key: &str) {
        self.table.lock().unwrap().remove(key);
        self.strings.lock().unwrap().remove(key);
        self.clear_ttl(key);
    }

    /// Gives `key` a TTL of `ms` milliseconds, as `PEXPIRE` and `SET .. PX`
    /// do.
    fn set_ttl_ms(&self, key: &str, ms: u64) {
        self.expiries.lock().unwrap().insert(
            key.to_string(),
            i64::try_from(ms.div_ceil(1000)).unwrap_or(i64::MAX),
        );
        let deadline = self.now() + Duration::from_millis(ms);
        self.deadlines
            .lock()
            .unwrap()
            .insert(key.to_string(), deadline);
    }

    /// The string `key` holds, as `GET` reads it.
    pub fn string(&self, key: &str) -> Option<String> {
        self.remove_expired();
        self.strings.lock().unwrap().get(key).cloned()
    }

    /// The string keys starting with `prefix`, sorted.
    pub fn string_keys(&self, prefix: &str) -> Vec<String> {
        self.remove_expired();
        let mut keys: Vec<String> = self
            .strings
            .lock()
            .unwrap()
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// Sets the string `key` holds, with no expiry.
    pub fn set_string(&self, key: &str, value: &str) {
        self.strings
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_string());
        self.clear_ttl(key);
    }

    /// How many replicas `WAIT` reports from now on; 1 until set.
    pub fn set_replicas(&self, replicas: i64) {
        self.replicas.store(replicas, Ordering::Release);
    }

    /// What `INFO replication` reports from now on: `connected` replicas
    /// (1 until set) and `min-replicas-to-write` (0, unset, until set).
    pub fn set_replication(&self, connected: i64, min_replicas_to_write: i64) {
        self.connected_replicas.store(connected, Ordering::Release);
        self.min_replicas_to_write
            .store(min_replicas_to_write, Ordering::Release);
    }

    /// A server of its own holding a copy of this one's keys, expiries and
    /// scripts, as a replica promoted out of it does, on the same clock.
    /// Its listeners and subscribers are its own; its faults and command
    /// counts are shared with this one's, so one count covers both.
    #[must_use]
    pub fn fork(&self) -> Self {
        let fork = Self::new();
        fork.table
            .lock()
            .unwrap()
            .clone_from(&self.table.lock().unwrap());
        fork.strings
            .lock()
            .unwrap()
            .clone_from(&self.strings.lock().unwrap());
        fork.scripts
            .lock()
            .unwrap()
            .clone_from(&self.scripts.lock().unwrap());
        fork.expiries
            .lock()
            .unwrap()
            .clone_from(&self.expiries.lock().unwrap());
        fork.deadlines
            .lock()
            .unwrap()
            .clone_from(&self.deadlines.lock().unwrap());
        fork.clock
            .lock()
            .unwrap()
            .clone_from(&self.clock.lock().unwrap());
        for (from, to) in [
            (&self.replicas, &fork.replicas),
            (&self.connected_replicas, &fork.connected_replicas),
            (&self.min_replicas_to_write, &fork.min_replicas_to_write),
        ] {
            to.store(from.load(Ordering::Acquire), Ordering::Release);
        }
        Self {
            faults: self.faults.clone(),
            ..fork
        }
    }

    /// The version `INFO server` reports from now on. Below 7 a script
    /// that declares flags does not compile, as on Redis 6.
    pub fn set_redis_version(&self, version: &str) {
        self.faults.lock().unwrap().redis_version = Some(version.to_string());
    }

    fn redis_major_version(&self) -> u32 {
        self.faults
            .lock()
            .unwrap()
            .redis_version
            .as_deref()
            .and_then(|version| version.split('.').next()?.parse().ok())
            .unwrap_or(7)
    }

    /// Whether the server is past `maxmemory` from now on: a write that
    /// may grow memory answers `OOM`, as on Redis 7 with `noeviction`.
    pub fn set_out_of_memory(&self, out_of_memory: bool) {
        self.faults.lock().unwrap().out_of_memory = out_of_memory;
    }

    /// Whether running `kind` now would send a command Redis refuses when
    /// out of memory (`SET`, `INCR`, `HSET`; not `PEXPIRE`, `DEL`).
    fn grows_memory(&self, kind: ScriptKind, keys: &[String], argv: &[OwnedFrame]) -> bool {
        match kind {
            ScriptKind::VersionSet
            | ScriptKind::FencedVersionSet
            | ScriptKind::FencedSet
            | ScriptKind::JournalAppend
            | ScriptKind::FencedStringSet => true,
            ScriptKind::LeaseAcquire => {
                let token = argv[0].as_bytes().unwrap_or_default();
                !self
                    .strings
                    .lock()
                    .unwrap()
                    .get(&keys[0])
                    .is_some_and(|held| {
                        held.as_bytes().starts_with(token)
                            && held.as_bytes().get(token.len()) == Some(&b' ')
                    })
            }
            ScriptKind::LeaseRenew | ScriptKind::LeaseRelease | ScriptKind::FencedUnlink => false,
        }
    }

    /// What `INFO memory` reports from now on: `used` bytes against a
    /// `maxmemory` of `max` (0 is none).
    pub fn set_memory(&self, used: u64, max: u64) {
        self.faults.lock().unwrap().memory = (used, max);
    }

    /// The search indexes `FT._LIST` names from now on, as if created.
    pub fn set_search_indexes(&self, names: &[&str]) {
        self.faults.lock().unwrap().search_indexes =
            names.iter().map(|name| (*name).to_string()).collect();
    }

    /// The search indexes left.
    pub fn search_indexes(&self) -> Vec<String> {
        self.faults.lock().unwrap().search_indexes.clone()
    }

    /// What `CONFIG GET maxmemory-policy` answers from now on.
    pub fn set_eviction_policy(&self, policy: &str) {
        self.faults.lock().unwrap().eviction_policy = Some(policy.to_string());
    }

    /// Whether `ROLE` reports this server a replica from now on.
    pub fn set_replica_role(&self, replica: bool) {
        self.replica_role.store(replica, Ordering::Release);
    }

    /// The script `sha` names, as loaded or known.
    fn script_kind(&self, sha: &str) -> Option<ScriptKind> {
        if sha == FAKE_SCRIPT_SHA {
            return Some(ScriptKind::VersionSet);
        }
        self.scripts.lock().unwrap().get(sha).copied()
    }

    /// The versioned write: `value` holds the data and the index fields.
    fn version_set(
        &self,
        key: &str,
        expected_existing_version: i64,
        expiry: i64,
        mut value: HashMap<String, Value>,
    ) -> Value {
        let mut ret: Option<Value> = None;
        trace!(
            key,
            expected_existing_version,
            expiry,
            ?value,
            "Want to insert with EVALSHA"
        );
        let version = match self.table.lock().unwrap().entry(key.to_string()) {
            Entry::Occupied(mut occupied_entry) => {
                let version = occupied_entry
                    .get()
                    .get("version")
                    .expect("No version field");
                let Value::BulkString(version_bytes) = version else {
                    panic!("Non-bulkstring version: {version:?}");
                };
                let version_int: i64 = str::from_utf8(version_bytes)
                    .expect("Version field not valid string")
                    .parse()
                    .expect("Unable to parse version field");
                if version_int == expected_existing_version {
                    let new_version = version_int + 1;
                    debug!(%key, %new_version, "Version update");
                    value.insert(
                        "version".into(),
                        Value::BulkString(format!("{new_version}").as_bytes().to_vec()),
                    );
                    occupied_entry.insert(value);
                    new_version
                } else {
                    debug!(%key, %version_int, %expected_existing_version, "Version mismatch");
                    ret = Some(Value::Array(vec![Value::Int(0), Value::Int(version_int)]));
                    -1
                }
            }
            Entry::Vacant(vacant_entry) => {
                if expected_existing_version != 0 {
                    debug!(%key, %expected_existing_version, "Version mismatch, expected zero");
                    ret = Some(Value::Array(vec![Value::Int(0), Value::Int(0)]));
                    -1
                } else {
                    debug!(%key, "Version insert");
                    value.insert("version".into(), Value::BulkString(b"1".to_vec()));
                    vacant_entry.insert_entry(value);
                    1
                }
            }
        };
        if let Some(r) = ret {
            self.faults.lock().unwrap().version_conflicts += 1;
            return r;
        }
        // The script deletes the key before it writes, which drops any TTL,
        // then sets the one it was given.
        if expiry == 0 {
            self.clear_ttl(key);
        } else {
            self.set_ttl(key, expiry);
        }
        Value::Array(vec![Value::Int(1), Value::Int(version)])
    }

    /// Runs the script `kind` on its keys and arguments, as Redis would run
    /// its Lua.
    fn run_script(&self, kind: ScriptKind, keys: &[String], argv: &[OwnedFrame]) -> Value {
        let arg = |index: usize| -> String {
            str::from_utf8(argv[index].as_bytes().expect("Script argument not bytes"))
                .expect("Script argument not UTF-8")
                .to_string()
        };
        let number =
            |index: usize| -> i64 { arg(index).parse().expect("Script argument not a number") };
        let fields = |from: usize| -> HashMap<String, Value> {
            argv[from..]
                .chunks(2)
                .map(|pair| {
                    (
                        str::from_utf8(pair[0].as_bytes().expect("Field name not bytes"))
                            .expect("Unable to parse field name as string")
                            .to_string(),
                        Value::BulkString(
                            pair[1].as_bytes().expect("Field value not bytes").to_vec(),
                        ),
                    )
                })
                .collect()
        };
        let holds = |lease: &str, value: &str| {
            self.strings
                .lock()
                .unwrap()
                .get(lease)
                .is_some_and(|held| held == value)
        };
        match kind {
            ScriptKind::VersionSet => {
                let mut value = HashMap::from([(
                    "data".to_string(),
                    Value::BulkString(argv[2].as_bytes().unwrap().to_vec()),
                )]);
                value.extend(fields(3));
                self.version_set(&keys[0], number(0), number(1), value)
            }
            ScriptKind::FencedVersionSet => {
                if !holds(&keys[1], &arg(3)) {
                    self.faults.lock().unwrap().fence_refusals += 1;
                    return Value::Array(vec![Value::Int(-1), Value::Int(0)]);
                }
                let mut value = HashMap::from([(
                    "data".to_string(),
                    Value::BulkString(argv[2].as_bytes().unwrap().to_vec()),
                )]);
                value.extend(fields(4));
                self.version_set(&keys[0], number(0), number(1), value)
            }
            ScriptKind::FencedSet => {
                if !holds(&keys[1], &arg(0)) {
                    self.faults.lock().unwrap().fence_refusals += 1;
                    return Value::Array(vec![Value::Int(-1), Value::Int(0)]);
                }
                self.table
                    .lock()
                    .unwrap()
                    .entry(keys[0].clone())
                    .or_default()
                    .extend(fields(2));
                let ttl = number(1);
                if ttl != 0 {
                    self.set_ttl(&keys[0], ttl);
                }
                Value::Array(vec![Value::Int(1), Value::Int(0)])
            }
            ScriptKind::LeaseAcquire => {
                let (token, ttl_ms) = (arg(0), number(1).unsigned_abs());
                let held = self.strings.lock().unwrap().get(&keys[0]).cloned();
                if let Some(held) = held {
                    if held.starts_with(&format!("{token} ")) {
                        self.set_ttl_ms(&keys[0], ttl_ms);
                        return Value::Array(vec![
                            Value::Int(1),
                            Value::BulkString(held.into_bytes()),
                        ]);
                    }
                    return Value::Array(vec![Value::Int(0), Value::BulkString(held.into_bytes())]);
                }
                let generation = {
                    let mut strings = self.strings.lock().unwrap();
                    let next = strings.get(&keys[1]).map_or(0, |count| {
                        count.parse::<i64>().expect("Counter not a number")
                    }) + 1;
                    strings.insert(keys[1].clone(), next.to_string());
                    next
                };
                let value = format!("{token} {generation} {}", arg(2));
                self.strings
                    .lock()
                    .unwrap()
                    .insert(keys[0].clone(), value.clone());
                self.set_ttl_ms(&keys[0], ttl_ms);
                Value::Array(vec![Value::Int(1), Value::BulkString(value.into_bytes())])
            }
            ScriptKind::LeaseRenew => {
                if !holds(&keys[0], &arg(0)) {
                    return Value::Int(0);
                }
                self.set_ttl_ms(&keys[0], number(1).unsigned_abs());
                Value::Int(1)
            }
            ScriptKind::LeaseRelease => {
                if !holds(&keys[0], &arg(0)) {
                    return Value::Int(0);
                }
                self.remove_key(&keys[0]);
                Value::Int(1)
            }
            ScriptKind::JournalAppend => {
                if !holds(&keys[1], &arg(0)) {
                    self.faults.lock().unwrap().fence_refusals += 1;
                    return Value::Int(-1);
                }
                let mut strings = self.strings.lock().unwrap();
                strings.insert(keys[0].clone(), arg(2));
                let head = strings
                    .get(&keys[2])
                    .map_or(0, |head| head.parse::<i64>().expect("Head not a number"));
                if number(1) > head {
                    strings.insert(keys[2].clone(), arg(1));
                }
                Value::Int(head)
            }
            ScriptKind::FencedStringSet => {
                if !holds(&keys[1], &arg(0)) {
                    self.faults.lock().unwrap().fence_refusals += 1;
                    return Value::Int(-1);
                }
                self.set_string(&keys[0], &arg(1));
                Value::Int(1)
            }
            ScriptKind::FencedUnlink => {
                if !holds(&keys[0], &arg(0)) {
                    self.faults.lock().unwrap().fence_refusals += 1;
                    return Value::Int(-1);
                }
                let mut removed = 0;
                for key in &keys[1..] {
                    let present = self.strings.lock().unwrap().contains_key(key)
                        || self.table.lock().unwrap().contains_key(key);
                    if present {
                        self.remove_key(key);
                        removed += 1;
                    }
                }
                Value::Int(removed)
            }
        }
    }

    /// Removes every key whose TTL has run out.
    pub fn remove_expired(&self) {
        let now = self.now();
        let expired: Vec<String> = self
            .deadlines
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            debug!(%key, "Key expired");
            self.remove_key(&key);
        }
    }

    /// A failover as the client sees it: every connection closes once,
    /// then writes answer `READONLY` `readonly_writes` times.
    pub fn failover(&self, readonly_writes: u64) {
        self.drop_connections();
        for command in WRITE_COMMANDS {
            self.fail_commands(command, None, Fault::ReadOnly, Some(readonly_writes));
        }
    }

    /// Removes every fault rule, the partition and the latency.
    pub fn clear_faults(&self) {
        let mut faults = self.faults.lock().unwrap();
        faults.rules.clear();
        faults.partitioned = false;
        faults.latency = None;
    }

    /// Closes every open connection and refuses new ones until called
    /// with `false`.
    pub fn partition(&self, partitioned: bool) {
        let mut faults = self.faults.lock().unwrap();
        faults.partitioned = partitioned;
        if partitioned {
            faults.generation += 1;
        }
    }

    /// Closes every connection made through `port`'s listener and refuses
    /// new ones there; the data and the other listeners stay. A connection
    /// closes when its client next sends, so a command fails at once, as
    /// across a partition that resets connections.
    pub fn retire_listener(&self, port: u16) {
        self.faults.lock().unwrap().retired.insert(port);
    }

    /// Leaves every connection through `port`'s listener open, new ones
    /// included, reading what its client sends and running and answering
    /// none of it, as across a partition that drops packets: a command
    /// waits for the client's own timeout. Its subscriber hears no publish.
    pub fn silence_listener(&self, port: u16) {
        self.faults.lock().unwrap().silent.insert(port);
    }

    /// Serves `port`'s listener again after `retire_listener` or
    /// `silence_listener`: with either, a partition of the one client that
    /// uses it. A connection that went silent closes when its client next
    /// sends, since the replies it never sent would shift every later one;
    /// its client reconnects.
    // shortcut: what a silent connection read is dropped, where TCP would
    // deliver it late once the network heals; deliver it if a scenario
    // needs late writes.
    pub fn restore_listener(&self, port: u16) {
        let mut faults = self.faults.lock().unwrap();
        faults.retired.remove(&port);
        faults.silent.remove(&port);
    }

    /// Reads nothing more from `port`'s connections, new ones included, so
    /// what their client sends waits in the socket, as across a partition
    /// that drops packets and TCP retransmits them. On `release_held`, what
    /// waited is run, late, and the connections close unanswered: a reply
    /// that late would match a later request.
    pub fn hold_listener(&self, port: u16) {
        self.faults.lock().unwrap().held.insert(port);
    }

    /// Ends every `hold_listener`.
    pub fn release_held(&self) {
        self.faults.lock().unwrap().held.clear();
    }

    /// Closes every open connection once; new ones are accepted.
    pub fn drop_connections(&self) {
        self.faults.lock().unwrap().generation += 1;
    }

    /// Holds each reply for `latency` (tokio time) before writing it.
    pub fn set_latency(&self, latency: Option<Duration>) {
        self.faults.lock().unwrap().latency = latency;
    }

    /// Deletes every key starting with `prefix`, as an eviction would.
    /// Returns how many went.
    pub fn evict_prefix(&self, prefix: &str) -> usize {
        let mut table = self.table.lock().unwrap();
        let mut strings = self.strings.lock().unwrap();
        let before = table.len() + strings.len();
        table.retain(|key, _| !key.starts_with(prefix));
        strings.retain(|key, _| !key.starts_with(prefix));
        before - table.len() - strings.len()
    }

    /// Commands received since the last reset, by upper-case name.
    pub fn command_counts(&self) -> HashMap<String, u64> {
        self.faults.lock().unwrap().counts.clone()
    }

    /// Commands received since the fake started.
    pub fn commands_total(&self) -> u64 {
        self.faults.lock().unwrap().total
    }

    /// Commands received through `port`'s listener since the fake started:
    /// one client's share when each client has a listener of its own.
    pub fn commands_from(&self, port: u16) -> u64 {
        self.faults
            .lock()
            .unwrap()
            .per_listener
            .get(&port)
            .copied()
            .unwrap_or(0)
    }

    /// Versioned writes refused since the fake started because the record
    /// was no longer at the version the writer read: races a writer lost.
    pub fn version_conflicts(&self) -> u64 {
        self.faults.lock().unwrap().version_conflicts
    }

    /// How many fenced writes were refused because the scheduler lease
    /// named another writer.
    pub fn fence_refusals(&self) -> u64 {
        self.faults.lock().unwrap().fence_refusals
    }

    pub fn reset_command_counts(&self) {
        self.faults.lock().unwrap().counts.clear();
    }

    pub fn set_subscription_manager(&self, subscription_manager: Arc<S>) {
        self.subscription_manager
            .lock()
            .unwrap()
            .replace(subscription_manager);
    }

    /// Adds the subscriber of a client that connected through `port`'s
    /// listener, for a fake that several clients share. A publish notifies
    /// subscribers in the order they were added, so in the simulator replica
    /// 0 hears first until it restarts.
    pub fn add_subscriber(&self, port: u16, subscription_manager: Arc<S>) {
        self.subscribers
            .lock()
            .unwrap()
            .push((port, subscription_manager));
    }

    async fn dynamic_fake_redis(self, listener: TcpListener, listener_ready_tx: Sender<()>) {
        let faults = self.faults.clone();
        let port = listener.local_addr().map_or(0, |addr| addr.port());
        // The replies, whether the connection closes instead, and how long
        // to hold them, as a blocked `WAIT` does.
        let inner = move |buf: &[u8]| -> (String, bool, Option<Duration>) {
            let mut output = String::new();
            let mut dropped = false;
            let mut hold = None;
            let mut buf_index = 0;
            loop {
                let frame = match decode(&buf[buf_index..]).unwrap() {
                    Some((frame, amt)) => {
                        buf_index += amt;
                        frame
                    }
                    None => {
                        panic!("No frame!");
                    }
                };
                let (cmd, args) = {
                    if let OwnedFrame::Array(a) = frame {
                        if let OwnedFrame::BulkString(s) = a.first().unwrap() {
                            let args: Vec<_> = a[1..].to_vec();
                            (str::from_utf8(s).unwrap().to_string(), args)
                        } else {
                            panic!("Array not starting with cmd: {a:?}");
                        }
                    } else {
                        panic!("Non array cmd: {frame:?}");
                    }
                };

                self.remove_expired();
                let key = args
                    .first()
                    .and_then(|arg| arg.as_bytes())
                    .and_then(|bytes| str::from_utf8(bytes).ok());
                // EVALSHA's key is its third argument, after the sha and the
                // key count.
                let key = if cmd.eq_ignore_ascii_case("EVALSHA") {
                    args.get(2)
                        .and_then(|arg| arg.as_bytes())
                        .and_then(|bytes| str::from_utf8(bytes).ok())
                } else {
                    key
                };
                let fault =
                    self.faults
                        .lock()
                        .unwrap()
                        .on_command(port, &cmd.to_ascii_uppercase(), key);
                let slow_reply = self.faults.lock().unwrap().hold_reply.take();
                if let Some(slow_reply) = slow_reply {
                    hold =
                        Some(hold.map_or(slow_reply, |longest: Duration| longest.max(slow_reply)));
                }
                if let Some((reply, false, _)) = &fault {
                    output.push_str(reply);
                    if buf_index == buf.len() {
                        break;
                    }
                    continue;
                }

                let ret: Value = match cmd.as_str() {
                    "HELLO" => Value::Map(vec![(
                        Value::SimpleString("server".into()),
                        Value::SimpleString("redis".into()),
                    )]),
                    "CLIENT" => {
                        // We can safely ignore these, as it's just setting the library name/version
                        Value::Int(0)
                    }
                    "SCRIPT" => {
                        assert_eq!(args[0], OwnedFrame::BulkString(b"LOAD".to_vec()));

                        let OwnedFrame::BulkString(ref script) = args[1] else {
                            panic!("Script should be a bulkstring: {args:?}");
                        };
                        let body = str::from_utf8(script).expect("Script not UTF-8");
                        if body.starts_with("#!") && self.redis_major_version() < 7 {
                            output.push_str("-ERR Error compiling script (new function): user_script:1: unexpected symbol near '#'\r\n");
                            if buf_index == buf.len() {
                                break;
                            }
                            continue;
                        }
                        let sha = redis::Script::new(body).get_hash().to_string();
                        let Some(kind) = ScriptKind::of_sha(&sha) else {
                            let first_line = body.lines().next().unwrap_or_default();
                            output.push_str("-ERR fake Redis has no stand-in for script ");
                            output.push_str(&sha);
                            output.push_str(" (");
                            output.push_str(first_line);
                            output.push_str(")\r\n");
                            if buf_index == buf.len() {
                                break;
                            }
                            continue;
                        };
                        self.scripts.lock().unwrap().insert(sha.clone(), kind);
                        Value::SimpleString(sha)
                    }

                    // As Redis: with too few replicas it blocks for its
                    // timeout before it answers.
                    "WAIT" => {
                        let arg = |index: usize| -> u64 {
                            args.get(index)
                                .and_then(OwnedFrame::as_bytes)
                                .and_then(|bytes| str::from_utf8(bytes).ok())
                                .and_then(|text| text.parse().ok())
                                .unwrap_or(0)
                        };
                        let replicas = self.replicas.load(Ordering::Acquire);
                        let timeout_ms = arg(1);
                        if replicas < i64::try_from(arg(0)).unwrap_or(i64::MAX) && timeout_ms > 0 {
                            hold = Some(Duration::from_millis(timeout_ms));
                        }
                        Value::Int(replicas)
                    }

                    // Asked by a sentinel client of the primary it was given,
                    // and by a leader looking for evidence it was demoted.
                    "ROLE" if self.replica_role.load(Ordering::Acquire) => Value::Array(vec![
                        Value::BulkString(b"slave".to_vec()),
                        Value::BulkString(b"127.0.0.1".to_vec()),
                        Value::Int(6379),
                        Value::BulkString(b"connected".to_vec()),
                        Value::Int(0),
                    ]),
                    "ROLE" => Value::Array(vec![
                        Value::BulkString(b"master".to_vec()),
                        Value::Int(0),
                        Value::Array(Vec::new()),
                    ]),

                    "INFO"
                        if args.first().and_then(OwnedFrame::as_bytes)
                            == Some(b"memory".as_slice()) =>
                    {
                        let (used, max) = self.faults.lock().unwrap().memory;
                        Value::BulkString(
                            format!("# Memory\r\nused_memory:{used}\r\nmaxmemory:{max}\r\n")
                                .into_bytes(),
                        )
                    }
                    "INFO"
                        if args.first().and_then(OwnedFrame::as_bytes)
                            == Some(b"server".as_slice()) =>
                    {
                        let version = self
                            .faults
                            .lock()
                            .unwrap()
                            .redis_version
                            .clone()
                            .unwrap_or_else(|| "7.4.0".to_string());
                        Value::BulkString(
                            format!("# Server\r\nredis_version:{version}\r\n").into_bytes(),
                        )
                    }
                    "INFO" => {
                        let connected = self.connected_replicas.load(Ordering::Acquire);
                        let min = self.min_replicas_to_write.load(Ordering::Acquire);
                        // Redis prints the good-replica count only with
                        // `min-replicas-to-write` set.
                        let good = if min > 0 {
                            format!("min_slaves_good_slaves:{connected}\r\n")
                        } else {
                            String::new()
                        };
                        Value::BulkString(
                            format!(
                                "# Replication\r\nrole:master\r\nconnected_slaves:{connected}\r\n{good}"
                            )
                            .into_bytes(),
                        )
                    }

                    "GET" => self
                        .strings
                        .lock()
                        .unwrap()
                        .get(key.expect("GET names a key"))
                        .map_or(Value::Nil, |value| {
                            Value::BulkString(value.clone().into_bytes())
                        }),
                    "MGET" => {
                        let strings = self.strings.lock().unwrap();
                        Value::Array(
                            args.iter()
                                .map(|key| {
                                    str::from_utf8(key.as_bytes().expect("Key not bytes"))
                                        .ok()
                                        .and_then(|key| strings.get(key))
                                        .map_or(Value::Nil, |value| {
                                            Value::BulkString(value.clone().into_bytes())
                                        })
                                })
                                .collect(),
                        )
                    }
                    "SCAN" => {
                        let pattern = args
                            .iter()
                            .position(|arg| {
                                arg.as_bytes()
                                    .is_some_and(|arg| arg.eq_ignore_ascii_case(b"MATCH"))
                            })
                            .and_then(|at| args.get(at + 1)?.as_bytes())
                            .and_then(|pattern| str::from_utf8(pattern).ok())
                            .unwrap_or("*")
                            .to_string();
                        // Only the patterns the store sends: an escaped
                        // prefix and a final `*`.
                        let mut prefix = String::new();
                        let mut chars = pattern.trim_end_matches('*').chars();
                        while let Some(c) = chars.next() {
                            prefix.push(if c == '\\' {
                                chars.next().unwrap_or(c)
                            } else {
                                c
                            });
                        }
                        let mut keys: Vec<Value> = self
                            .strings
                            .lock()
                            .unwrap()
                            .keys()
                            .chain(self.table.lock().unwrap().keys())
                            .filter(|key| key.starts_with(&prefix))
                            .map(|key| Value::BulkString(key.clone().into_bytes()))
                            .collect();
                        keys.dedup();
                        Value::Array(vec![Value::BulkString(b"0".to_vec()), Value::Array(keys)])
                    }
                    "CONFIG" => {
                        let name = args
                            .get(1)
                            .and_then(OwnedFrame::as_bytes)
                            .and_then(|name| str::from_utf8(name).ok())
                            .unwrap_or_default()
                            .to_string();
                        let value = match name.as_str() {
                            "maxmemory-policy" => Some(
                                self.faults
                                    .lock()
                                    .unwrap()
                                    .eviction_policy
                                    .clone()
                                    .unwrap_or_else(|| "noeviction".to_string()),
                            ),
                            "maxmemory" => Some(self.faults.lock().unwrap().memory.1.to_string()),
                            _ => None,
                        };
                        Value::Map(
                            value
                                .into_iter()
                                .map(|value| {
                                    (
                                        Value::BulkString(name.clone().into_bytes()),
                                        Value::BulkString(value.into_bytes()),
                                    )
                                })
                                .collect(),
                        )
                    }
                    "PSUBSCRIBE" => {
                        // This does nothing at the moment, maybe we need to implement it later.
                        Value::Int(0)
                    }

                    "PUBLISH" => {
                        let mut receivers: Vec<Arc<S>> = self
                            .subscription_manager
                            .lock()
                            .unwrap()
                            .iter()
                            .cloned()
                            .collect();
                        {
                            let faults = self.faults.lock().unwrap();
                            receivers.extend(
                                self.subscribers
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .filter(|(port, _)| {
                                        !faults.retired.contains(port)
                                            && !faults.silent.contains(port)
                                    })
                                    .map(|(_, subscriber)| subscriber.clone()),
                            );
                        }
                        let message: String =
                            str::from_utf8(args[1].as_bytes().expect("Notification not bytes"))
                                .expect("Notification not UTF-8")
                                .into();
                        for receiver in &receivers {
                            receiver.notify_for_test(message.clone());
                        }
                        Value::Int(i64::try_from(receivers.len()).unwrap_or(i64::MAX))
                    }

                    "FT._LIST" => Value::Array(
                        self.faults
                            .lock()
                            .unwrap()
                            .search_indexes
                            .iter()
                            .map(|name| Value::BulkString(name.clone().into_bytes()))
                            .collect(),
                    ),
                    "FT.DROPINDEX" => {
                        let name = key.unwrap_or_default().to_string();
                        self.faults
                            .lock()
                            .unwrap()
                            .search_indexes
                            .retain(|index| *index != name);
                        Value::Okay
                    }
                    "FT.AGGREGATE" => {
                        // The query is either "*" (match all) or @field:{ value }.
                        let OwnedFrame::BulkString(ref raw_query) = args[1] else {
                            panic!("Aggregate query should be a string: {args:?}");
                        };
                        let query = str::from_utf8(raw_query).unwrap();
                        // The real ft_aggregate caller now passes an explicit
                        // `TIMEOUT <ms>` clause before `LOAD`. Tolerate both
                        // shapes here so this fake doesn't break older callers
                        // and the LOAD-args check still validates the bit we
                        // actually care about.
                        let load_offset = if matches!(args.get(2), Some(OwnedFrame::BulkString(b)) if b == b"TIMEOUT")
                        {
                            // Skip "TIMEOUT" and its millisecond argument.
                            4
                        } else {
                            2
                        };
                        // Lazy implementation making assumptions.
                        assert_eq!(
                            args[load_offset..load_offset + 4],
                            vec![
                                OwnedFrame::BulkString(b"LOAD".to_vec()),
                                OwnedFrame::BulkString(b"2".to_vec()),
                                OwnedFrame::BulkString(b"data".to_vec()),
                                OwnedFrame::BulkString(b"version".to_vec())
                            ]
                        );
                        let mut results = vec![Value::Int(0)];

                        // `SORTBY <n> <@field> <ASC|DESC> ...`: honour the first
                        // key so tests can assert the order the scheduler asks
                        // for. Missing sort fields sort first, like RediSearch.
                        let sort_spec = args
                            .iter()
                            .position(|a| matches!(a, OwnedFrame::BulkString(b) if b == b"SORTBY"))
                            .and_then(|i| {
                                let field = args.get(i + 2)?.as_bytes()?;
                                let field = str::from_utf8(field).ok()?.trim_start_matches('@').to_string();
                                let desc = matches!(args.get(i + 3), Some(OwnedFrame::BulkString(d)) if d == b"DESC");
                                Some((field, desc))
                            });
                        // RediSearch returns ten rows for a SORTBY with no
                        // MAX, whatever the cursor's COUNT.
                        let capped = args
                            .iter()
                            .any(|a| matches!(a, OwnedFrame::BulkString(b) if b == b"SORTBY"))
                            && !args
                                .iter()
                                .any(|a| matches!(a, OwnedFrame::BulkString(b) if b == b"MAX"));
                        // Ties come back in key order rather than the
                        // table's hash order, so a run repeats.
                        let sorted = |mut rows: Vec<(String, HashMap<String, Value>)>| {
                            rows.sort_by(|a, b| a.0.cmp(&b.0));
                            let mut rows: Vec<_> = rows.into_iter().map(|(_, f)| f).collect();
                            if let Some((field, desc)) = &sort_spec {
                                let key = |r: &HashMap<String, Value>| match r.get(field) {
                                    Some(Value::BulkString(b)) => b.clone(),
                                    _ => Vec::new(),
                                };
                                rows.sort_by_key(key);
                                if *desc {
                                    rows.reverse();
                                }
                            }
                            if capped {
                                rows.truncate(10);
                            }
                            rows
                        };

                        if query == "*" {
                            // Wildcard query - return all records that have both data and version fields.
                            // Some entries (e.g., from HSET) may not have version field.
                            let rows: Vec<_> = self
                                .table
                                .lock()
                                .unwrap()
                                .iter()
                                .filter(|(_, f)| {
                                    f.contains_key("data") && f.contains_key("version")
                                })
                                .map(|(k, f)| (k.clone(), f.clone()))
                                .collect();
                            for fields in sorted(rows) {
                                results.push(Value::Array(vec![
                                    Value::BulkString(b"data".to_vec()),
                                    fields["data"].clone(),
                                    Value::BulkString(b"version".to_vec()),
                                    fields["version"].clone(),
                                ]));
                            }
                        } else {
                            // Field-specific query: @field:{ value }
                            assert_eq!(&query[..1], "@");
                            let mut parts = query[1..].split(':');
                            let field = parts.next().expect("No field name");
                            let value = parts.next().expect("No value");
                            let value = value
                                .strip_prefix("{ ")
                                .and_then(|s| s.strip_suffix(" }"))
                                .unwrap_or(value);
                            let rows: Vec<_> = self
                                .table
                                .lock()
                                .unwrap()
                                .iter()
                                .filter(|(_, f)| {
                                    f.get(field)
                                        == Some(&Value::BulkString(value.as_bytes().to_vec()))
                                })
                                .map(|(k, f)| (k.clone(), f.clone()))
                                .collect();
                            for fields in sorted(rows) {
                                {
                                    let mut record = vec![
                                        Value::BulkString(b"data".to_vec()),
                                        fields.get("data").expect("No data field").clone(),
                                    ];
                                    // LOAD leaves out fields the hash does not
                                    // have, so a non-versioned record comes
                                    // back without a version.
                                    if let Some(version) = fields.get("version") {
                                        record.push(Value::BulkString(b"version".to_vec()));
                                        record.push(version.clone());
                                    }
                                    results.push(Value::Array(record));
                                }
                            }
                        }

                        results[0] =
                            Value::Int(i64::try_from(results.len() - 1).unwrap_or(i64::MAX));
                        Value::Array(vec![
                            Value::Array(results),
                            Value::Int(0), // Means no more items in cursor.
                        ])
                    }

                    "EVALSHA" => {
                        let sha = str::from_utf8(args[0].as_bytes().expect("Sha not bytes"))
                            .expect("Sha not UTF-8");
                        let Some(kind) = self.script_kind(sha) else {
                            output.push_str("-NOSCRIPT No matching script. Please use EVAL.\r\n");
                            if buf_index == buf.len() {
                                break;
                            }
                            continue;
                        };
                        let key_count: usize =
                            str::from_utf8(args[1].as_bytes().expect("Key count not bytes"))
                                .expect("Key count not UTF-8")
                                .parse()
                                .expect("Key count not a number");
                        let keys: Vec<String> = args[2..2 + key_count]
                            .iter()
                            .map(|key| {
                                str::from_utf8(key.as_bytes().expect("Key not bytes"))
                                    .expect("Key cannot be parsed as string")
                                    .to_string()
                            })
                            .collect();
                        let script_args = &args[2 + key_count..];
                        if self.faults.lock().unwrap().out_of_memory
                            && sha != ACQUIRE_ALLOW_OOM_SHA
                            && self.grows_memory(kind, &keys, script_args)
                        {
                            output.push_str(&Fault::Oom.reply());
                            if buf_index == buf.len() {
                                break;
                            }
                            continue;
                        }
                        self.run_script(kind, &keys, script_args)
                    }

                    "HMSET" => {
                        let mut values = HashMap::new();
                        assert_eq!(
                            (args.len() - 1).rem_euclid(2),
                            0,
                            "Non-even args for hmset: {args:?}"
                        );
                        let (chunks, rest) = args[1..].as_chunks::<2>();
                        assert_eq!(rest, [], "Uneven hmset args");
                        for [key, value] in chunks {
                            let key_name: String =
                                str::from_utf8(key.as_bytes().expect("Key argument is not bytes"))
                                    .expect("Unable to parse key as string")
                                    .into();
                            values.insert(
                                key_name,
                                Value::BulkString(value.as_bytes().unwrap().to_vec()),
                            );
                        }
                        let key =
                            str::from_utf8(args[0].as_bytes().expect("Key argument is not bytes"))
                                .expect("Unable to parse key as string")
                                .into();
                        debug!(%key, ?values, "Inserting with HMSET");
                        self.table.lock().unwrap().insert(key, values);
                        Value::Okay
                    }

                    "EXPIRE" => {
                        // `EXPIRE key seconds`: record the TTL; return 1
                        // if the key existed, else 0 (as real Redis does).
                        let key_name =
                            str::from_utf8(args[0].as_bytes().expect("Key argument is not bytes"))
                                .expect("Unable to parse key name")
                                .to_string();
                        let seconds = str::from_utf8(
                            args[1].as_bytes().expect("EXPIRE seconds is not bytes"),
                        )
                        .expect("EXPIRE seconds is not utf8")
                        .parse::<i64>()
                        .expect("EXPIRE seconds is not an integer");
                        let exists = self.table.lock().unwrap().contains_key(&key_name);
                        if exists {
                            self.set_ttl(&key_name, seconds);
                            Value::Int(1)
                        } else {
                            Value::Int(0)
                        }
                    }

                    "HMGET" => {
                        let key_name =
                            str::from_utf8(args[0].as_bytes().expect("Key argument is not bytes"))
                                .expect("Unable to parse key name");

                        if let Some(fields) = self.table.lock().unwrap().get(key_name) {
                            trace!(%key_name, keys = ?fields.keys(), "Getting keys with HMGET, some keys");
                            let mut result = vec![];
                            for key in &args[1..] {
                                let field_name = str::from_utf8(
                                    key.as_bytes().expect("Field argument is not bytes"),
                                )
                                .expect("Unable to parse requested field");
                                if let Some(value) = fields.get(field_name) {
                                    result.push(value.clone());
                                } else {
                                    debug!(%key_name, %field_name, "Missing field");
                                    result.push(Value::Nil);
                                }
                            }
                            Value::Array(result)
                        } else {
                            trace!(%key_name, "Getting keys with HMGET, empty");
                            let null_count = i64::try_from(args.len() - 1).unwrap();
                            Value::Array(vec![Value::Nil, Value::Int(null_count)])
                        }
                    }
                    actual => {
                        panic!("Mock command not implemented! {actual:?}");
                    }
                };

                match fault {
                    Some((_, true, true)) => dropped = true,
                    Some((reply, true, false)) => output.push_str(&reply),
                    _ => arg_as_string(&mut output, ret),
                }
                if buf_index == buf.len() {
                    break;
                }
            }
            (output, dropped, hold)
        };
        listener_ready_tx
            .send(())
            .expect("Expected successful send");
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                panic!("accept error");
            };
            // As Redis does. Without it Linux holds small replies and
            // pushes for the client's delayed ACK.
            stream.set_nodelay(true).expect("set TCP_NODELAY");
            let generation = {
                let faults = faults.lock().unwrap();
                if faults.partitioned || faults.retired.contains(&port) {
                    drop(stream);
                    continue;
                }
                faults.generation
            };
            let handler = inner.clone();
            let faults = faults.clone();
            background_spawn!("dynamic_fake_redis_connection", async move {
                let mut buf = vec![0; 8192];
                // Bytes read but not yet a whole command: a command can span
                // two reads.
                let mut pending: Vec<u8> = Vec::new();
                let mut went_silent = false;
                let mut was_held = false;
                loop {
                    if faults.lock().unwrap().held.contains(&port) {
                        was_held = true;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                    if was_held {
                        // What waited in the socket runs now, unanswered.
                        loop {
                            match stream.try_read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(read) => pending.extend_from_slice(&buf[..read]),
                            }
                        }
                        let complete = complete_frames_len(&pending);
                        if complete > 0 {
                            let commands: Vec<u8> = pending.drain(..complete).collect();
                            drop(handler(&commands));
                        }
                        return;
                    }
                    let Ok(read) = stream.read(&mut buf).await else {
                        return;
                    };
                    let silent = {
                        let faults = faults.lock().unwrap();
                        if read == 0
                            || faults.generation != generation
                            || faults.retired.contains(&port)
                        {
                            return;
                        }
                        faults.silent.contains(&port)
                    };
                    if silent {
                        went_silent = true;
                        continue;
                    }
                    if went_silent {
                        return;
                    }
                    pending.extend_from_slice(&buf[..read]);
                    let complete = complete_frames_len(&pending);
                    if complete == 0 {
                        continue;
                    }
                    let commands: Vec<u8> = pending.drain(..complete).collect();
                    let (output, dropped, hold) = handler(&commands);
                    if dropped {
                        return;
                    }
                    if let Some(hold) = hold {
                        tokio::time::sleep(hold).await;
                    }
                    let latency = faults.lock().unwrap().latency;
                    if let Some(latency) = latency {
                        tokio::time::sleep(latency).await;
                    }
                    if faults.lock().unwrap().generation != generation {
                        return;
                    }
                    if !output.is_empty() && stream.write_all(output.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    }

    pub async fn run(self) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        info!("Using port {port}");

        let (listener_ready_tx, listener_ready_rx) = oneshot::channel::<()>();

        background_spawn!("listener", async move {
            self.dynamic_fake_redis(listener, listener_ready_tx).await;
        });

        listener_ready_rx
            .await
            .expect("Expected successful listener boot");

        port
    }
}
