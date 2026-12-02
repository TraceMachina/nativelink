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

//! Named store compositions: the CAS, a worker's cache and the Action Cache
//! in the shapes `NativeLink` is run in, built from typed inputs. Each expands
//! at load into the store entries it stands for, so every later pass and the
//! store factory see an ordinary store tree.

use std::collections::{HashMap, HashSet};

use nativelink_error::{Error, make_input_err};
#[cfg(feature = "dev-schema")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::cas_server::StoreConfig;
use crate::serde_utils::{
    convert_boolean_with_shellexpand, convert_data_size_with_shellexpand,
    convert_optional_data_size_with_shellexpand, convert_optional_numeric_with_shellexpand,
    convert_string_with_shellexpand, convert_vec_string_with_shellexpand,
};
use crate::stores::{
    CacheMetricsSpec, CompletenessCheckingSpec, CompressionAlgorithm, CompressionSpec,
    EvictionPolicy, ExistenceCacheSpec, ExperimentalCloudObjectSpec, FastSlowSpec, FilesystemSpec,
    GrpcEndpoint, GrpcSpec, Lz4Config, MemorySpec, NoopSpec, RefSpec, Retry, ShardConfig,
    ShardSpec, SizePartitioningSpec, StoreDirection, StoreSpec, StoreType, VerifySpec,
};

/// The entry count an existence cache keeps when none is given.
const DEFAULT_EXISTENCE_CACHE_MAX_COUNT: u64 = 10_000_000;
/// Redis refuses a value above this size.
const MAX_SMALL_BLOB_BYTES: u64 = 512 * 1024 * 1024;

/// One entry of `compositions`: a name, which other configuration refers to
/// as it would a store's, and exactly one composition.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct CompositionConfig {
    pub name: String,
    /// The CAS over an object store.
    #[serde(default)]
    pub cas_cloud: Option<CasCloudSpec>,
    /// The CAS on local disk only.
    #[serde(default)]
    pub cas_local: Option<CasLocalSpec>,
    /// A worker's local cache in front of the CAS it reads through.
    #[serde(default)]
    pub worker_cache: Option<WorkerCacheSpec>,
    /// The Action Cache.
    #[serde(default)]
    pub ac: Option<AcSpec>,
}

/// The CAS over an object store: an existence cache over a verified
/// memory tier, local disk tier and object store, with an optional Redis
/// tier for small blobs written through to the object store.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct CasCloudSpec {
    pub object_store: ObjectStoreBlock,
    #[serde(default)]
    pub memory: Option<MemoryTier>,
    pub disk: DiskTier,
    /// Blobs below `max_size` are cached in a Redis store in front of the
    /// object store, which keeps every one of them.
    #[serde(default)]
    pub small_blobs: Option<SmallBlobsTier>,
    /// lz4 over a second set of shards at its own key prefix.
    #[serde(default)]
    pub compression: Option<CompressionTier>,
    /// On unless `enabled` is false.
    #[serde(default)]
    pub existence_cache: Option<ExistenceCacheTier>,
    /// Wraps the memory and disk tiers in `cache_metrics`.
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub cache_metrics: bool,
}

/// The CAS on local disk only: a verified memory tier over a disk tier over
/// a filesystem tier of record.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct CasLocalSpec {
    #[serde(default)]
    pub memory: Option<MemoryTier>,
    pub disk: DiskTier,
    /// The filesystem tier of record, under `disk.path`.
    pub content: ContentTier,
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub cache_metrics: bool,
}

/// A worker's disk tier in front of a verified CAS reached over gRPC. The
/// CAS is also an entry of its own, `<name>.cas`, for the worker's
/// `historical_results_store`.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct WorkerCacheSpec {
    pub disk: DiskTier,
    pub cas: WorkerCas,
}

/// The CAS a worker reads through: one endpoint, or several that each blob
/// is assigned to by its digest.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct WorkerCas {
    #[serde(deserialize_with = "convert_vec_string_with_shellexpand")]
    pub endpoints: Vec<String>,
    /// Default: "main".
    #[serde(
        default = "default_instance_name",
        deserialize_with = "convert_string_with_shellexpand"
    )]
    pub instance_name: String,
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub connections_per_endpoint: Option<usize>,
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub rpc_timeout_s: Option<u64>,
    /// Default: eight retries 0.3 s apart with half jitter, so a CAS pod
    /// being replaced is a retry rather than a failed action.
    #[serde(default)]
    pub retry: Option<Retry>,
}

fn default_instance_name() -> String {
    "main".to_string()
}

/// The Action Cache: completeness checked against `cas`, over an optional
/// memory tier, an optional Redis cache tier and exactly one durable tier.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct AcSpec {
    /// The store or composition whose blobs an action result must name.
    pub cas: String,
    #[serde(default)]
    pub memory: Option<MemoryTier>,
    /// A `redis_store` entry, a cache in front of the durable tier.
    #[serde(default)]
    pub redis: Option<String>,
    #[serde(default)]
    pub object_store: Option<ObjectStoreBlock>,
    #[serde(default)]
    pub disk: Option<DiskTier>,
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub cache_metrics: bool,
}

/// An object store: the provider's own block, which must set `key_prefix`
/// and may set only what the provider reads, and the shard count.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ObjectStoreBlock {
    /// Unset: one store at `key_prefix`. N: N stores at `<key_prefix><i>/`,
    /// each blob on one of them by its digest. A store written without
    /// shards is not read by one with them.
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub shards: Option<usize>,
    /// Kept as written when set. Default: six retries 0.3 s apart with half
    /// jitter, as for every cloud store.
    #[serde(default)]
    pub retry: Option<Retry>,
    #[serde(flatten)]
    pub store: ExperimentalCloudObjectSpec,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct MemoryTier {
    /// Required, and not 0.
    #[serde(deserialize_with = "convert_data_size_with_shellexpand")]
    pub max_bytes: usize,
    /// Default: a tenth of `max_bytes`.
    #[serde(
        default,
        deserialize_with = "convert_optional_data_size_with_shellexpand"
    )]
    pub evict_bytes: Option<usize>,
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub max_count: Option<u64>,
    /// CAS only: a blob above this size skips the memory tier.
    #[serde(
        default,
        deserialize_with = "convert_optional_data_size_with_shellexpand"
    )]
    pub max_blob_bytes: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct DiskTier {
    /// The directory the tier's files live under.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub path: String,
    /// Required, and not 0.
    #[serde(deserialize_with = "convert_data_size_with_shellexpand")]
    pub max_bytes: usize,
    /// Default: a tenth of `max_bytes`.
    #[serde(
        default,
        deserialize_with = "convert_optional_data_size_with_shellexpand"
    )]
    pub evict_bytes: Option<usize>,
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub max_concurrent_writes: Option<usize>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ContentTier {
    /// Required, and not 0.
    #[serde(deserialize_with = "convert_data_size_with_shellexpand")]
    pub max_bytes: usize,
    /// Default: a tenth of `max_bytes`.
    #[serde(
        default,
        deserialize_with = "convert_optional_data_size_with_shellexpand"
    )]
    pub evict_bytes: Option<usize>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct SmallBlobsTier {
    /// A `redis_store` entry.
    pub store: String,
    /// Blobs below this size go to Redis as well; at most 512 MiB.
    #[serde(deserialize_with = "convert_data_size_with_shellexpand")]
    pub max_size: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct CompressionTier {
    /// Where the compressed shards live; must not overlap the raw prefix.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub key_prefix: String,
    /// Keep the raw shards behind the compressed ones, read only, so blobs
    /// written before compression was on are still found.
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub read_raw: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExistenceCacheTier {
    /// Default: true.
    #[serde(
        default = "default_true",
        deserialize_with = "convert_boolean_with_shellexpand"
    )]
    pub enabled: bool,
    /// Default: 10,000,000.
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub max_count: Option<u64>,
    /// Unset: derived from the object expiry, as for any existence cache.
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub max_seconds: Option<u32>,
}

const fn default_true() -> bool {
    true
}

/// The entries `compositions` expand to, to append to `stores`. Refuses
/// anything the named form does not allow, naming the entry; never looks
/// into a `stores` entry beyond the kind of one a composition names.
pub(crate) fn expand(
    compositions: &[CompositionConfig],
    stores: &[StoreConfig],
) -> Result<Vec<StoreConfig>, Error> {
    let mut names: HashSet<&str> = stores.iter().map(|store| store.name.as_str()).collect();
    for composition in compositions {
        if !names.insert(&composition.name) {
            return Err(make_input_err!(
                "Composition '{}': the name is already a store or another composition",
                composition.name
            ));
        }
    }
    let mut expanded = Vec::new();
    let mut prefixes = Vec::new();
    for composition in compositions {
        let mut build = Build {
            name: &composition.name,
            stores,
            names: &names,
            entries: Vec::new(),
            prefixes: &mut prefixes,
        };
        let kinds = [
            composition
                .cas_cloud
                .as_ref()
                .map(|spec| build.cas_cloud(spec)),
            composition
                .cas_local
                .as_ref()
                .map(|spec| build.cas_local(spec)),
            composition
                .worker_cache
                .as_ref()
                .map(|spec| build.worker_cache(spec)),
            composition.ac.as_ref().map(|spec| build.ac(spec)),
        ];
        let mut set = kinds.into_iter().flatten();
        match (set.next(), set.next()) {
            (Some(result), None) => result?,
            _ => {
                return Err(make_input_err!(
                    "Composition '{}' must set exactly one of cas_cloud, cas_local, worker_cache and ac",
                    composition.name
                ));
            }
        }
        for entry in &build.entries {
            if entry.name != composition.name && names.contains(entry.name.as_str()) {
                return Err(make_input_err!(
                    "Store '{}' has the name of an entry composition '{}' generates",
                    entry.name,
                    composition.name
                ));
            }
        }
        expanded.append(&mut build.entries);
    }
    for (i, (identity, prefix, owner)) in prefixes.iter().enumerate() {
        for (other_identity, other_prefix, other_owner) in &prefixes[i + 1..] {
            if identity == other_identity && overlaps(prefix, other_prefix) {
                return Err(make_input_err!(
                    "Compositions '{owner}' and '{other_owner}' have overlapping key prefixes '{prefix}' and '{other_prefix}' in one bucket"
                ));
            }
        }
    }
    Ok(expanded)
}

/// Whether one key prefix is the start of the other, so their keys mix.
fn overlaps(prefix: &str, other: &str) -> bool {
    prefix.starts_with(other) || other.starts_with(prefix)
}

/// One composition being expanded: its name, what it may reference, and the
/// entries and key prefixes it produces.
struct Build<'a> {
    name: &'a str,
    stores: &'a [StoreConfig],
    names: &'a HashSet<&'a str>,
    entries: Vec<StoreConfig>,
    prefixes: &'a mut Vec<(String, String, String)>,
}

impl Build<'_> {
    fn refuse(&self, what: &str) -> Error {
        make_input_err!("Composition '{}': {what}", self.name)
    }

    fn push(&mut self, name: String, spec: StoreSpec) -> StoreSpec {
        let reference = StoreSpec::RefStore(RefSpec { name: name.clone() });
        self.entries.push(StoreConfig { name, spec });
        reference
    }

    fn redis(&self, field: &str, name: &str) -> Result<StoreSpec, Error> {
        let is_redis = self
            .stores
            .iter()
            .any(|store| store.name == name && matches!(store.spec, StoreSpec::RedisStore(_)));
        if !is_redis {
            return Err(self.refuse(&format!("{field} '{name}' is not a redis_store entry")));
        }
        Ok(StoreSpec::RefStore(RefSpec {
            name: name.to_string(),
        }))
    }

    fn policy(
        &self,
        tier: &str,
        max_bytes: usize,
        evict_bytes: Option<usize>,
    ) -> Result<EvictionPolicy, Error> {
        if max_bytes == 0 {
            return Err(self.refuse(&format!("{tier}.max_bytes must not be 0")));
        }
        let evict_bytes = evict_bytes.unwrap_or(max_bytes / 10);
        if evict_bytes >= max_bytes {
            return Err(self.refuse(&format!("{tier}.evict_bytes must be below max_bytes")));
        }
        Ok(EvictionPolicy {
            max_bytes,
            evict_bytes,
            ..EvictionPolicy::default()
        })
    }

    fn memory(&self, tier: &MemoryTier, label: &str, metrics: bool) -> Result<StoreSpec, Error> {
        let mut policy = self.policy("memory", tier.max_bytes, tier.evict_bytes)?;
        policy.max_count = tier.max_count.unwrap_or(0);
        let memory = with_metrics(
            StoreSpec::Memory(MemorySpec {
                eviction_policy: Some(policy),
            }),
            label,
            metrics,
        );
        let Some(max_blob_bytes) = tier.max_blob_bytes else {
            return Ok(memory);
        };
        if usize::try_from(max_blob_bytes).map_or(true, |bytes| bytes > tier.max_bytes) {
            return Err(self.refuse("memory.max_blob_bytes must not be above memory.max_bytes"));
        }
        Ok(StoreSpec::SizePartitioning(Box::new(
            SizePartitioningSpec {
                size: max_blob_bytes,
                lower_store: memory,
                upper_store: StoreSpec::Noop(NoopSpec {}),
            },
        )))
    }

    fn disk(&self, tier: &DiskTier, content: &str, temp: &str) -> Result<StoreSpec, Error> {
        Ok(StoreSpec::Filesystem(FilesystemSpec {
            content_path: format!("{}/{content}", tier.path),
            temp_path: format!("{}/{temp}", tier.path),
            eviction_policy: Some(self.policy("disk", tier.max_bytes, tier.evict_bytes)?),
            max_concurrent_writes: tier.max_concurrent_writes.unwrap_or(0),
            ..FilesystemSpec::default()
        }))
    }

    /// The store or shard set for `block` at `key_prefix`, recording the
    /// prefix for the overlap check.
    fn objects(
        &mut self,
        block: &ObjectStoreBlock,
        key_prefix: Option<&str>,
    ) -> Result<StoreSpec, Error> {
        let provider = block.store.provider();
        let Some(common) = block.store.common() else {
            return Err(self.refuse(&format!("the {provider} provider has no named form")));
        };
        if let Some(field) = block.store.ignored_fields().first() {
            return Err(self.refuse(&format!(
                "the {provider} store does not read {field}; remove it"
            )));
        }
        if !common.throttle_is_default() {
            return Err(
                self.refuse("the throttle settings are fixed in a composition; remove them")
            );
        }
        let Some(own_prefix) = common.key_prefix.as_deref() else {
            return Err(self.refuse("object_store.key_prefix is required"));
        };
        let prefix = key_prefix.unwrap_or(own_prefix).to_string();
        self.prefixes.push((
            block.store.identity(),
            prefix.clone(),
            self.name.to_string(),
        ));
        let store_at = |prefix: String| {
            let mut store = block.store.clone();
            if let Some(common) = store.common_mut() {
                common.key_prefix = Some(prefix);
                common.retry = block.retry.clone().unwrap_or(Retry {
                    max_retries: 6,
                    delay: 0.3,
                    jitter: 0.5,
                    retry_on_errors: None,
                });
            }
            StoreSpec::ExperimentalCloudObjectStore(store)
        };
        match block.shards {
            None => Ok(store_at(prefix)),
            Some(0) => Err(self.refuse("object_store.shards must not be 0")),
            Some(shards) => Ok(StoreSpec::Shard(ShardSpec {
                stores: (0..shards)
                    .map(|i| ShardConfig {
                        store: store_at(format!("{prefix}{i}/")),
                        weight: Some(1),
                    })
                    .collect(),
            })),
        }
    }

    fn cas_cloud(&mut self, spec: &CasCloudSpec) -> Result<(), Error> {
        let raw = self.objects(&spec.object_store, None)?;
        let objects = match &spec.compression {
            None => raw,
            Some(compression) => {
                let compressed = StoreSpec::Compression(Box::new(CompressionSpec {
                    backend: self.objects(&spec.object_store, Some(&compression.key_prefix))?,
                    compression_algorithm: CompressionAlgorithm::Lz4(Lz4Config::default()),
                }));
                if compression.read_raw {
                    fast_slow(compressed, raw, StoreDirection::ReadOnly)
                } else {
                    compressed
                }
            }
        };
        let below_disk = match &spec.small_blobs {
            None => objects,
            Some(small_blobs) => {
                if small_blobs.max_size == 0 || small_blobs.max_size > MAX_SMALL_BLOB_BYTES {
                    return Err(
                        self.refuse("small_blobs.max_size must be above 0 and at most 512 MiB")
                    );
                }
                let redis = self.redis("small_blobs.store", &small_blobs.store)?;
                let objects = self.push(format!("{}.objects", self.name), objects);
                StoreSpec::SizePartitioning(Box::new(SizePartitioningSpec {
                    size: small_blobs.max_size,
                    lower_store: fast_slow(redis, objects.clone(), StoreDirection::Both),
                    upper_store: objects,
                }))
            }
        };
        let disk = with_metrics(
            self.disk(&spec.disk, "cas-upper-content", "cas-upper-tmp")?,
            "cas_fs_fast",
            spec.cache_metrics,
        );
        let mut tree = fast_slow(disk, below_disk, StoreDirection::Both);
        if let Some(memory) = &spec.memory {
            tree = fast_slow(
                self.memory(memory, "cas_memory", spec.cache_metrics)?,
                tree,
                StoreDirection::Both,
            );
        }
        let verified = self.push(format!("{}.verified", self.name), verified(tree));
        let existence_cache = spec.existence_cache.unwrap_or(ExistenceCacheTier {
            enabled: true,
            max_count: None,
            max_seconds: None,
        });
        let top = if existence_cache.enabled {
            StoreSpec::ExistenceCache(Box::new(ExistenceCacheSpec {
                backend: verified,
                eviction_policy: Some(EvictionPolicy {
                    max_count: existence_cache
                        .max_count
                        .unwrap_or(DEFAULT_EXISTENCE_CACHE_MAX_COUNT),
                    max_seconds: existence_cache.max_seconds.unwrap_or(0),
                    ..EvictionPolicy::default()
                }),
            }))
        } else {
            verified
        };
        self.push(self.name.to_string(), top);
        Ok(())
    }

    fn cas_local(&mut self, spec: &CasLocalSpec) -> Result<(), Error> {
        let disk = with_metrics(
            self.disk(&spec.disk, "cas-upper-content", "cas-upper-tmp")?,
            "cas_fs_fast",
            spec.cache_metrics,
        );
        let content = DiskTier {
            path: spec.disk.path.clone(),
            max_bytes: spec.content.max_bytes,
            evict_bytes: spec.content.evict_bytes,
            max_concurrent_writes: None,
        };
        let content = with_metrics(
            self.disk(&content, "slow-content-cas", "tmp_slow-cas")?,
            "cas_fs_slow",
            spec.cache_metrics,
        );
        let mut tree = fast_slow(disk, content, StoreDirection::Both);
        if let Some(memory) = &spec.memory {
            tree = fast_slow(
                self.memory(memory, "cas_memory", spec.cache_metrics)?,
                tree,
                StoreDirection::Both,
            );
        }
        let verified = self.push(format!("{}.verified", self.name), verified(tree));
        self.push(self.name.to_string(), verified);
        Ok(())
    }

    fn worker_cache(&mut self, spec: &WorkerCacheSpec) -> Result<(), Error> {
        let grpc = |address: &String| {
            StoreSpec::Grpc(GrpcSpec {
                instance_name: spec.cas.instance_name.clone(),
                endpoints: vec![endpoint(address)],
                store_type: StoreType::Cas,
                retry: spec.cas.retry.clone().unwrap_or(Retry {
                    max_retries: 8,
                    delay: 0.3,
                    jitter: 0.5,
                    retry_on_errors: None,
                }),
                max_concurrent_requests: 0,
                connections_per_endpoint: spec.cas.connections_per_endpoint.unwrap_or(0),
                rpc_timeout_s: spec.cas.rpc_timeout_s.unwrap_or(0),
                use_legacy_resource_names: false,
                headers: HashMap::default(),
                forward_headers: Vec::new(),
                experimental_read_batching: None,
                experimental_remote_cache_compression: None,
            })
        };
        let cas = match spec.cas.endpoints.as_slice() {
            [] => return Err(self.refuse("cas.endpoints must not be empty")),
            [address] => grpc(address),
            endpoints => StoreSpec::Shard(ShardSpec {
                stores: endpoints
                    .iter()
                    .map(|address| ShardConfig {
                        store: grpc(address),
                        weight: Some(1),
                    })
                    .collect(),
            }),
        };
        let cas = self.push(format!("{}.cas", self.name), cas);
        let disk = self.disk(&spec.disk, "content_path-cas", "tmp_path-cas")?;
        self.push(
            self.name.to_string(),
            fast_slow(disk, verified(cas), StoreDirection::Both),
        );
        Ok(())
    }

    fn ac(&mut self, spec: &AcSpec) -> Result<(), Error> {
        if spec.cas == self.name {
            return Err(self.refuse("cas must name another store or composition"));
        }
        if !self.names.contains(spec.cas.as_str()) {
            return Err(self.refuse(&format!("cas '{}' is not a store or composition", spec.cas)));
        }
        let mut cached = match (&spec.object_store, &spec.disk) {
            (Some(block), None) => self.objects(block, None)?,
            (None, Some(disk)) => self.disk(disk, "content_path-ac", "tmp_path-ac")?,
            _ => {
                return Err(
                    self.refuse("an AC needs exactly one durable tier, object_store or disk")
                );
            }
        };
        if let Some(redis) = &spec.redis {
            cached = fast_slow(self.redis("redis", redis)?, cached, StoreDirection::Both);
        }
        if let Some(memory) = &spec.memory {
            if memory.max_blob_bytes.is_some() {
                return Err(self.refuse("memory.max_blob_bytes is for a CAS"));
            }
            cached = fast_slow(
                self.memory(memory, "ac", spec.cache_metrics)?,
                cached,
                StoreDirection::Both,
            );
        }
        let cached = self.push(format!("{}.cached", self.name), cached);
        self.push(
            self.name.to_string(),
            StoreSpec::CompletenessChecking(Box::new(CompletenessCheckingSpec {
                backend: cached,
                cas_store: StoreSpec::RefStore(RefSpec {
                    name: spec.cas.clone(),
                }),
            })),
        );
        Ok(())
    }
}

fn fast_slow(fast: StoreSpec, slow: StoreSpec, slow_direction: StoreDirection) -> StoreSpec {
    StoreSpec::FastSlow(Box::new(FastSlowSpec {
        fast,
        fast_direction: StoreDirection::Both,
        slow,
        slow_direction,
        bypass_dedup_threshold_bytes: 0,
        has_slow_write_wait_timeout_s: 0,
        leader_inactivity_timeout_s: 0,
    }))
}

fn verified(backend: StoreSpec) -> StoreSpec {
    StoreSpec::Verify(Box::new(VerifySpec {
        backend,
        verify_size: true,
        verify_hash: true,
    }))
}

fn with_metrics(backend: StoreSpec, label: &str, on: bool) -> StoreSpec {
    if !on {
        return backend;
    }
    StoreSpec::CacheMetrics(Box::new(CacheMetricsSpec {
        cache_type: label.to_string(),
        allow_remove: false,
        backend,
    }))
}

fn endpoint(address: &str) -> GrpcEndpoint {
    GrpcEndpoint {
        address: address.to_string(),
        tls_config: None,
        concurrency_limit: None,
        connect_timeout_s: 0,
        tcp_keepalive_s: 0,
        http2_keepalive_interval_s: 0,
        http2_keepalive_timeout_s: 0,
    }
}
