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

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;

use rand::Rng;
#[cfg(feature = "dev-schema")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::serde_utils::{
    convert_boolean_with_shellexpand, convert_data_size_with_shellexpand,
    convert_duration_with_shellexpand, convert_numeric_with_shellexpand,
    convert_optional_data_size_with_shellexpand, convert_optional_numeric_with_shellexpand,
    convert_optional_string_with_shellexpand, convert_string_with_shellexpand,
    convert_vec_string_with_shellexpand,
};

/// Name of the store. This type will be used when referencing a store
/// in the `CasConfig::stores`'s map key.
pub type StoreRefName = String;

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum ConfigDigestHashFunction {
    /// Use the sha256 hash function.
    /// <https://en.wikipedia.org/wiki/SHA-2>
    Sha256,

    /// Use the blake3 hash function.
    /// <https://en.wikipedia.org/wiki/BLAKE_(hash_function)>
    Blake3,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum StoreSpec {
    /// Cache metrics store wraps another store and emits low-cardinality
    /// OpenTelemetry cache operation metrics for the wrapped store.
    ///
    /// This wrapper is opt-in. Stores that are not explicitly wrapped by
    /// `cache_metrics` are constructed exactly as they are without this
    /// wrapper and do not pay its hot-path timing or recording cost.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "cache_metrics": {
    ///   "cache_type": "cas",
    ///   "backend": {
    ///     "filesystem": {
    ///       "content_path": "~/.cache/nativelink/content_path-cas",
    ///       "temp_path": "~/.cache/nativelink/tmp_path-cas"
    ///     }
    ///   }
    /// }
    /// ```
    ///
    CacheMetrics(Box<CacheMetricsSpec>),

    /// Memory store will store all data in a hashmap in memory.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "memory": {
    ///   "eviction_policy": {
    ///     "max_bytes": "10mb",
    ///   }
    /// }
    /// ```
    ///
    Memory(MemorySpec),

    /// A generic blob store that will store files on the cloud
    /// provider. This configuration will never delete files, so you are
    /// responsible for purging old files in other ways.
    /// It supports the following backends:
    ///
    /// 1. **Amazon S3:**
    ///    S3 store will use Amazon's S3 service as a backend to store
    ///    the files. This configuration can be used to share files
    ///    across multiple instances. Uses system certificates for TLS
    ///    verification via `rustls-platform-verifier`.
    ///
    ///   **Example JSON Config:**
    ///   ```json
    ///   "experimental_cloud_object_store": {
    ///     "provider": "aws",
    ///     "region": "eu-north-1",
    ///     "bucket": "crossplane-bucket-af79aeca9",
    ///     "key_prefix": "test-prefix-index/",
    ///     "retry": {
    ///       "max_retries": 6,
    ///       "delay": 0.3,
    ///       "jitter": 0.5
    ///     },
    ///     "multipart_max_concurrent_uploads": 10
    ///   }
    ///   ```
    ///
    /// 2. **Google Cloud Storage:**
    ///    GCS store uses Google's GCS service as a backend to store
    ///    the files. This configuration can be used to share files
    ///    across multiple instances.
    ///
    ///   **Example JSON Config:**
    ///   ```json
    ///   "experimental_cloud_object_store": {
    ///     "provider": "gcs",
    ///     "bucket": "test-bucket",
    ///     "key_prefix": "test-prefix-index/",
    ///     "retry": {
    ///       "max_retries": 6,
    ///       "delay": 0.3,
    ///       "jitter": 0.5
    ///     },
    ///     "multipart_max_concurrent_uploads": 10
    ///   }
    ///   ```
    ///
    /// 3. **Azure Blob Store:**
    ///    Azure Blob store will use Microsoft's Azure Blob service as a
    ///    backend to store the files. This configuration can be used to
    ///    share files across multiple instances.
    ///
    ///   **Example JSON Config:**
    ///   ```json
    ///   "experimental_cloud_object_store": {
    ///     "provider": "azure",
    ///     "account_name": "cloudshell1393657559",
    ///     "container": "simple-test-container",
    ///     "key_prefix": "folder/",
    ///     "retry": {
    ///         "max_retries": 6,
    ///         "delay": 0.3,
    ///         "jitter": 0.5
    ///     },
    ///     "multipart_max_concurrent_uploads": 10
    ///   }
    ///   ```
    ///
    /// 4. **NetApp ONTAP S3:**
    ///    NetApp ONTAP S3 store will use ONTAP's S3-compatible storage as a backend
    ///    to store files. This store is specifically configured for ONTAP's S3 requirements
    ///    including custom TLS configuration, credentials management, and proper vserver
    ///    configuration.
    ///
    ///    This store uses AWS environment variables for credentials:
    ///    - `AWS_ACCESS_KEY_ID`
    ///    - `AWS_SECRET_ACCESS_KEY`
    ///    - `AWS_DEFAULT_REGION`
    ///
    ///    **Example JSON Config:**
    ///    ```json
    ///    "experimental_cloud_object_store": {
    ///      "provider": "ontap",
    ///      "endpoint": "https://ontap-s3-endpoint:443",
    ///      "vserver_name": "your-vserver",
    ///      "bucket": "your-bucket",
    ///      "root_certificates": "/path/to/certs.pem",  // Optional
    ///      "key_prefix": "test-prefix/",               // Optional
    ///      "retry": {
    ///        "max_retries": 6,
    ///        "delay": 0.3,
    ///        "jitter": 0.5
    ///      },
    ///      "multipart_max_concurrent_uploads": 10
    ///    }
    ///    ```
    ///
    /// 5. **Cloudflare R2:**
    ///    R2 store uses Cloudflare's R2 service as a backend. R2 speaks the
    ///    S3 API, so this is a thin wrapper that derives the account-scoped
    ///    endpoint (`https://{account_id}.r2.cloudflarestorage.com`) for you.
    ///
    ///    **Example JSON Config:**
    ///    ```json
    ///    "experimental_cloud_object_store": {
    ///      "provider": "r2",
    ///      "account_id": "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4",
    ///      "bucket": "nativelink-cas",
    ///      "key_prefix": "test-prefix/",
    ///      "retry": {
    ///        "max_retries": 6,
    ///        "delay": 0.3,
    ///        "jitter": 0.5
    ///      },
    ///      "multipart_max_concurrent_uploads": 10
    ///    }
    ///    ```
    ///
    /// 6. **Oracle Cloud Infrastructure (OCI) Object Storage:**
    ///    OCI store uses Oracle Cloud Infrastructure's S3-compatible Object
    ///    Storage API. The path-style endpoint is derived from your Object
    ///    Storage `namespace` and `region` as
    ///    `https://{namespace}.compat.objectstorage.{region}.oci.customer-oci.com`.
    ///    Authenticate with a Customer Secret Key (Access Key/Secret Key pair
    ///    created under User Settings -> Customer secret keys in the OCI
    ///    console); the secret cannot be retrieved after generation, so read
    ///    it from an env var via shellexpand.
    ///
    ///    **Example JSON Config:**
    ///    ```json
    ///    "experimental_cloud_object_store": {
    ///      "provider": "oci",
    ///      "namespace": "your-object-storage-namespace",
    ///      "region": "us-phoenix-1",
    ///      "bucket": "nativelink-cas",
    ///      "access_key_id": "oci_access_key_id",
    ///      "secret_access_key": "oci_secret_access_key",
    ///      "key_prefix": "test-prefix/",
    ///      "retry": {
    ///        "max_retries": 6,
    ///        "delay": 0.3,
    ///        "jitter": 0.5
    ///      }
    ///    }
    ///    ```
    ///
    /// 7. **Alibaba Cloud OSS:**
    ///    Uses the OSS S3-compatible endpoint and AWS `SigV4`. Supply the OSS
    ///    access key explicitly per store, for example by shell-expanding
    ///    `OSS_ACCESS_KEY_ID` and `OSS_ACCESS_KEY_SECRET` in the config.
    ///    Set `cname` to true with an explicit HTTPS `endpoint` to use a custom
    ///    domain bound to the bucket, without adding the bucket to the host or
    ///    path. The default is false. Configure the domain binding, DNS, and
    ///    TLS certificate before starting the store.
    ///
    ///    **Example JSON Config:**
    ///    ```json
    ///    "experimental_cloud_object_store": {
    ///      "provider": "oss",
    ///      "region": "cn-hangzhou",
    ///      "bucket": "example-build-cache",
    ///      "access_key_id": "oss_access_key_id",
    ///      "secret_access_key": "oss_secret_access_key",
    ///      "cname": false,
    ///      "key_prefix": "cas/"
    ///    }
    ///    ```
    ExperimentalCloudObjectStore(ExperimentalCloudObjectSpec),

    /// ONTAP S3 Existence Cache provides a caching layer on top of the ONTAP S3 store
    /// to optimize repeated existence checks. It maintains an in-memory cache of object
    /// digests and periodically syncs this cache to disk for persistence.
    ///
    /// The cache helps reduce latency for repeated calls to check object existence,
    /// while still ensuring eventual consistency with the underlying ONTAP S3 store.
    ///
    /// Example JSON Config:
    /// ```json
    /// "ontap_s3_existence_cache": {
    ///   "index_path": "/path/to/cache/index.json",
    ///   "sync_interval_seconds": 300,
    ///   "backend": {
    ///     "endpoint": "https://ontap-s3-endpoint:443",
    ///     "vserver_name": "your-vserver",
    ///     "bucket": "your-bucket",
    ///     "key_prefix": "test-prefix/"
    ///   }
    /// }
    /// ```
    ///
    OntapS3ExistenceCache(Box<OntapS3ExistenceCacheSpec>),

    /// Verify store is used to apply verifications to an underlying
    /// store implementation. It is strongly encouraged to validate
    /// as much data as you can before accepting data from a client,
    /// failing to do so may cause the data in the store to be
    /// populated with invalid data causing all kinds of problems.
    ///
    /// The suggested configuration is to have the CAS validate the
    /// hash and size and the AC validate nothing.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "verify": {
    ///   "backend": {
    ///     "memory": {
    ///       "eviction_policy": {
    ///         "max_bytes": "500mb"
    ///       }
    ///     },
    ///   },
    ///   "verify_size": true,
    ///   "verify_hash": true
    /// }
    /// ```
    ///
    Verify(Box<VerifySpec>),

    /// Completeness checking store verifies if the
    /// output files & folders exist in the CAS before forwarding
    /// the request to the underlying store.
    /// Note: This store should only be used on AC stores.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "completeness_checking": {
    ///   "backend": {
    ///     "filesystem": {
    ///       "content_path": "~/.cache/nativelink/content_path-ac",
    ///       "temp_path": "~/.cache/nativelink/tmp_path-ac",
    ///       "eviction_policy": {
    ///         "max_bytes": "500mb",
    ///       }
    ///     }
    ///   },
    ///   "cas_store": {
    ///     "ref_store": {
    ///       "name": "CAS_MAIN_STORE"
    ///     }
    ///   }
    /// }
    /// ```
    ///
    CompletenessChecking(Box<CompletenessCheckingSpec>),

    /// A compression store that will compress the data inbound and
    /// outbound. There will be a non-trivial cost to compress and
    /// decompress the data, but in many cases if the final store is
    /// a store that requires network transport and/or storage space
    /// is a concern it is often faster and more efficient to use this
    /// store before those stores.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "compression": {
    ///   "compression_algorithm": {
    ///     "lz4": {}
    ///   },
    ///   "backend": {
    ///     "filesystem": {
    ///       "content_path": "/tmp/nativelink/data/content_path-cas",
    ///       "temp_path": "/tmp/nativelink/data/tmp_path-cas",
    ///       "eviction_policy": {
    ///         "max_bytes": "2gb",
    ///       }
    ///     }
    ///   }
    /// }
    /// ```
    ///
    Compression(Box<CompressionSpec>),

    /// A dedup store will take the inputs and run a rolling hash
    /// algorithm on them to slice the input into smaller parts then
    /// run a sha256 algorithm on the slice and if the object doesn't
    /// already exist, upload the slice to the `content_store` using
    /// a new digest of just the slice. Once all parts exist, an
    /// Action-Cache-like digest will be built and uploaded to the
    /// `index_store` which will contain a reference to each
    /// chunk/digest of the uploaded file. Downloading a request will
    /// first grab the index from the `index_store`, and forward the
    /// download content of each chunk as if it were one file.
    ///
    /// This store is exceptionally good when the following conditions
    /// are met:
    /// * Content is mostly the same (inserts, updates, deletes are ok)
    /// * Content is not compressed or encrypted
    /// * Uploading or downloading from `content_store` is the bottleneck.
    ///
    /// Note: This store pairs well when used with `CompressionSpec` as
    /// the `content_store`, but never put `DedupSpec` as the backend of
    /// `CompressionSpec` as it will negate all the gains.
    ///
    /// Note: When running `.has()` on this store, it will only check
    /// to see if the entry exists in the `index_store` and not check
    /// if the individual chunks exist in the `content_store`.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "dedup": {
    ///   "index_store": {
    ///     "memory": {
    ///       "eviction_policy": {
    ///          "max_bytes": "1GB",
    ///       }
    ///     }
    ///   },
    ///   "content_store": {
    ///     "compression": {
    ///       "compression_algorithm": {
    ///         "lz4": {}
    ///       },
    ///       "backend": {
    ///         "fast_slow": {
    ///           "fast": {
    ///             "memory": {
    ///               "eviction_policy": {
    ///                 "max_bytes": "500MB",
    ///               }
    ///             }
    ///           },
    ///           "slow": {
    ///             "filesystem": {
    ///               "content_path": "/tmp/nativelink/data/content_path-content",
    ///               "temp_path": "/tmp/nativelink/data/tmp_path-content",
    ///               "eviction_policy": {
    ///                 "max_bytes": "2gb"
    ///               }
    ///             }
    ///           }
    ///         }
    ///       }
    ///     }
    ///   }
    /// }
    /// ```
    ///
    Dedup(Box<DedupSpec>),

    /// Existence store will wrap around another store and cache calls
    /// to has so that subsequent `has_with_results` calls will be
    /// faster. This is useful for cases when you have a store that
    /// is slow to respond to has calls.
    /// Note: This store should only be used on CAS stores.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "existence_cache": {
    ///   "backend": {
    ///     "memory": {
    ///       "eviction_policy": {
    ///         "max_bytes": "500mb",
    ///       }
    ///     }
    ///   },
    ///   // Note this is the existence store policy, not the backend policy
    ///   "eviction_policy": {
    ///     "max_seconds": 100,
    ///   }
    /// }
    /// ```
    ///
    ExistenceCache(Box<ExistenceCacheSpec>),

    /// `FastSlow` store will first try to fetch the data from the `fast`
    /// store and then if it does not exist try the `slow` store.
    /// When the object does exist in the `slow` store, it will copy
    /// the data to the `fast` store while returning the data.
    /// This store should be thought of as a store that "buffers"
    /// the data to the `fast` store.
    /// On uploads it will mirror data to both `fast` and `slow` stores.
    ///
    /// WARNING: If you need data to always exist in the `slow` store
    /// for something like remote execution, be careful because this
    /// store will never check to see if the objects exist in the
    /// `slow` store if it exists in the `fast` store (i.e. it assumes
    /// that if an object exists in the `fast` store it will exist in
    /// the `slow` store).
    ///
    /// ***Example JSON Config:***
    /// ```json
    /// "fast_slow": {
    ///   "fast": {
    ///     "filesystem": {
    ///       "content_path": "/tmp/nativelink/data/content_path-index",
    ///       "temp_path": "/tmp/nativelink/data/tmp_path-index",
    ///       "eviction_policy": {
    ///         "max_bytes": "500mb",
    ///       }
    ///     }
    ///   },
    ///   "slow": {
    ///     "filesystem": {
    ///       "content_path": "/tmp/nativelink/data/content_path-index",
    ///       "temp_path": "/tmp/nativelink/data/tmp_path-index",
    ///       "eviction_policy": {
    ///         "max_bytes": "500mb",
    ///       }
    ///     }
    ///   }
    /// }
    /// ```
    ///
    FastSlow(Box<FastSlowSpec>),

    /// Shards the data to multiple stores. This is useful for cases
    /// when you want to distribute the load across multiple stores.
    /// The digest hash is used to determine which store to send the
    /// data to.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "shard": {
    ///   "stores": [
    ///    {
    ///     "store": {
    ///       "memory": {
    ///         "eviction_policy": {
    ///             "max_bytes": "10mb"
    ///         },
    ///       },
    ///     },
    ///     "weight": 1
    ///   }]
    /// }
    /// ```
    ///
    Shard(ShardSpec),

    /// Stores the data on the filesystem. This store is designed for
    /// local persistent storage. Restarts of this program should restore
    /// the previous state, meaning anything uploaded will be persistent
    /// as long as the filesystem integrity holds.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "filesystem": {
    ///   "content_path": "/tmp/nativelink/data-worker-test/content_path-cas",
    ///   "temp_path": "/tmp/nativelink/data-worker-test/tmp_path-cas",
    ///   "eviction_policy": {
    ///     "max_bytes": "10gb",
    ///   }
    /// }
    /// ```
    ///
    Filesystem(FilesystemSpec),

    /// Store used to reference a store in the root store manager.
    /// This is useful for cases when you want to share a store in different
    /// nested stores. Example, you may want to share the same memory store
    /// used for the action cache, but use a `FastSlowSpec` and have the fast
    /// store also share the memory store for efficiency.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "ref_store": {
    ///   "name": "FS_CONTENT_STORE"
    /// }
    /// ```
    ///
    RefStore(RefSpec),

    /// Uses the size field of the digest to separate which store to send the
    /// data. This is useful for cases when you'd like to put small objects
    /// in one store and large objects in another store. This should only be
    /// used if the size field is the real size of the content, in other
    /// words, don't use on AC (Action Cache) stores. Any store where you can
    /// safely use `VerifySpec.verify_size = true`, this store should be safe
    /// to use (i.e. CAS stores).
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "size_partitioning": {
    ///   "size": "128mib",
    ///   "lower_store": {
    ///     "memory": {
    ///       "eviction_policy": {
    ///         "max_bytes": "${NATIVELINK_CAS_MEMORY_CONTENT_LIMIT:-100mb}"
    ///       }
    ///     }
    ///   },
    ///   "upper_store": {
    ///     /// This store discards data larger than 128mib.
    ///     "noop": {}
    ///   }
    /// }
    /// ```
    ///
    SizePartitioning(Box<SizePartitioningSpec>),

    /// This store will pass-through calls to another gRPC store. This store
    /// is not designed to be used as a sub-store of another store, but it
    /// does satisfy the interface and will likely work.
    ///
    /// One major GOTCHA is that some stores use a special function on this
    /// store to get the size of the underlying object, which is only reliable
    /// when this store is serving the a CAS store, not an AC store. If using
    /// this store directly without being a child of any store there are no
    /// side effects and is the most efficient way to use it.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "grpc": {
    ///   "instance_name": "main",
    ///   "endpoints": [
    ///     {"address": "grpc://${CAS_ENDPOINT:-127.0.0.1}:50051"}
    ///   ],
    ///   "connections_per_endpoint": "5",
    ///   "rpc_timeout_s": "5m",
    ///   "store_type": "ac",
    ///   // Static headers attached to every outgoing request to the upstream
    ///   // remote cache. Useful for fixed service-account credentials.
    ///   "headers": {
    ///     "authorization": "Bearer my-static-token"
    ///   },
    ///   // Header names to copy from the inbound client request and forward to
    ///   // the upstream remote cache. Use this to pass through dynamic
    ///   // credentials such as a JWT sent by the build client.
    ///   "forward_headers": ["authorization", "x-custom-token"]
    /// }
    /// ```
    ///
    Grpc(GrpcSpec),

    /// Stores data in any stores compatible with Redis APIs.
    ///
    /// Pairs well with `SizePartitioning` and/or `FastSlow` stores.
    /// Ideal for accepting small object sizes as most redis store
    /// services have a max file upload of between 256Mb-512Mb.
    ///
    /// If you are using Redis together with any stores above it
    /// e.g. existence cache, you will need to configure `notify-keyspace-events`
    /// to `KA` as per <https://redis.io/docs/latest/develop/pubsub/keyspace-notifications/#configuration>
    /// in order for us to get eviction events. Failing to do so will get you
    /// log messages complaining about it, as well as errors like <https://github.com/TraceMachina/nativelink/issues/2436>
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "redis_store": {
    ///   "addresses": [
    ///     "redis://127.0.0.1:6379/",
    ///   ],
    ///   "max_client_permits": 1000,
    /// }
    /// ```
    ///
    RedisStore(RedisSpec),

    /// Noop store is a store that sends streams into the void and all data
    /// retrieval will return 404 (`NotFound`). This can be useful for cases
    /// where you may need to partition your data and part of your data needs
    /// to be discarded.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "noop": {}
    /// ```
    ///
    Noop(NoopSpec),

    /// Experimental `MongoDB` store implementation.
    ///
    /// This store uses `MongoDB` as a backend for storing data. It supports
    /// both CAS (Content Addressable Storage) and scheduler data with
    /// optional change streams for real-time updates.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "experimental_mongo": {
    ///     "connection_string": "mongodb://localhost:27017",
    ///     "database": "nativelink",
    ///     "cas_collection": "cas",
    ///     "key_prefix": "cas:",
    ///     "read_chunk_size": 65536,
    ///     "max_concurrent_uploads": 10,
    ///     "enable_change_streams": false,
    ///     "max_requests": "100"
    /// }
    /// ```
    ///
    ExperimentalMongo(ExperimentalMongoSpec),

    /// A store implementation registered at startup by the binary that
    /// embeds `NativeLink`, selected by `provider` name. The stock open
    /// source `nativelink` binary registers no external providers, so
    /// using this spec there fails at startup with an error naming the
    /// unknown provider and the (empty) registered set. Distributions
    /// that link additional store implementations, such as the
    /// enterprise multi-cloud replication store, register their
    /// providers before the server starts.
    ///
    /// The `config` value is passed to the registered provider verbatim
    /// and is not validated by `NativeLink`'s configuration tooling. That
    /// also means any stores nested inside `config` are opaque to
    /// config-wide processing such as `grpc` store adjustments; the
    /// provider is responsible for constructing and validating its own
    /// configuration.
    ///
    /// **Example JSON Config:**
    /// ```json
    /// "external": {
    ///   "provider": "multi_cloud",
    ///   "config": {}
    /// }
    /// ```
    ///
    External(ExternalSpec),
}

impl StoreSpec {
    pub(crate) fn visit_grpc_specs(&self, visitor: &mut dyn FnMut(&GrpcSpec)) {
        match self {
            Self::CacheMetrics(spec) => spec.backend.visit_grpc_specs(visitor),
            Self::Verify(spec) => spec.backend.visit_grpc_specs(visitor),
            Self::Compression(spec) => spec.backend.visit_grpc_specs(visitor),
            Self::Dedup(spec) => {
                spec.index_store.visit_grpc_specs(visitor);
                spec.content_store.visit_grpc_specs(visitor);
            }
            Self::ExistenceCache(spec) => spec.backend.visit_grpc_specs(visitor),
            Self::CompletenessChecking(spec) => {
                spec.backend.visit_grpc_specs(visitor);
                spec.cas_store.visit_grpc_specs(visitor);
            }
            Self::FastSlow(spec) => {
                spec.fast.visit_grpc_specs(visitor);
                spec.slow.visit_grpc_specs(visitor);
            }
            Self::Shard(spec) => {
                for shard in &spec.stores {
                    shard.store.visit_grpc_specs(visitor);
                }
            }
            Self::SizePartitioning(spec) => {
                spec.lower_store.visit_grpc_specs(visitor);
                spec.upper_store.visit_grpc_specs(visitor);
            }
            Self::Grpc(spec) => visitor(spec),
            // An external store's `config` is opaque to NativeLink's
            // config tooling, so stores nested inside it are not visited.
            Self::Memory(_)
            | Self::ExperimentalCloudObjectStore(_)
            | Self::OntapS3ExistenceCache(_)
            | Self::Filesystem(_)
            | Self::RefStore(_)
            | Self::RedisStore(_)
            | Self::Noop(_)
            | Self::ExperimentalMongo(_)
            | Self::External(_) => {}
        }
    }

    pub(crate) fn visit_grpc_specs_mut(&mut self, visitor: &mut dyn FnMut(&mut GrpcSpec)) {
        match self {
            Self::CacheMetrics(spec) => spec.backend.visit_grpc_specs_mut(visitor),
            Self::Verify(spec) => spec.backend.visit_grpc_specs_mut(visitor),
            Self::Compression(spec) => spec.backend.visit_grpc_specs_mut(visitor),
            Self::Dedup(spec) => {
                spec.index_store.visit_grpc_specs_mut(visitor);
                spec.content_store.visit_grpc_specs_mut(visitor);
            }
            Self::ExistenceCache(spec) => spec.backend.visit_grpc_specs_mut(visitor),
            Self::CompletenessChecking(spec) => {
                spec.backend.visit_grpc_specs_mut(visitor);
                spec.cas_store.visit_grpc_specs_mut(visitor);
            }
            Self::FastSlow(spec) => {
                spec.fast.visit_grpc_specs_mut(visitor);
                spec.slow.visit_grpc_specs_mut(visitor);
            }
            Self::Shard(spec) => {
                for shard in &mut spec.stores {
                    shard.store.visit_grpc_specs_mut(visitor);
                }
            }
            Self::SizePartitioning(spec) => {
                spec.lower_store.visit_grpc_specs_mut(visitor);
                spec.upper_store.visit_grpc_specs_mut(visitor);
            }
            Self::Grpc(spec) => visitor(spec),
            // An external store's `config` is opaque to NativeLink's
            // config tooling, so stores nested inside it are not visited.
            Self::Memory(_)
            | Self::ExperimentalCloudObjectStore(_)
            | Self::OntapS3ExistenceCache(_)
            | Self::Filesystem(_)
            | Self::RefStore(_)
            | Self::RedisStore(_)
            | Self::Noop(_)
            | Self::ExperimentalMongo(_)
            | Self::External(_) => {}
        }
    }
}

/// Configuration for an individual shard of the store.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ShardConfig {
    /// Store to shard the data to.
    pub store: StoreSpec,

    /// The weight of the store. This is used to determine how much data
    /// should be sent to the store. The actual percentage is the sum of
    /// all the store's weights divided by the individual store's weight.
    ///
    /// Default: 1
    #[serde(deserialize_with = "convert_optional_numeric_with_shellexpand")]
    pub weight: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ShardSpec {
    /// Stores to shard the data to.
    pub stores: Vec<ShardConfig>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExternalSpec {
    /// Name of the externally registered store provider that constructs
    /// this store. The embedding binary must register the provider before
    /// the server starts; startup fails otherwise, naming this provider
    /// and listing the providers that are registered.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub provider: String,

    /// Provider-defined configuration, passed to the registered provider
    /// verbatim. Defaults to an empty object. `NativeLink` does not
    /// validate this value; the provider does.
    #[serde(default = "empty_external_config")]
    pub config: serde_json::Value,
}

fn empty_external_config() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct CacheMetricsSpec {
    /// Low-cardinality cache type label for metrics, for example `cas` or `ac`.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub cache_type: String,

    /// Allow repair requests to remove the backend's copy. Defaults to false.
    /// Enable only for disposable cache tiers with a separate correct copy to
    /// refill from. Memory and filesystem stores evict when asked, even if
    /// they hold the only copy. Keep this disabled when wrapping such a tier.
    /// This only gates removal through this wrapper, not the backend's own
    /// eviction policy. Place the wrapper around the tier inside the verifier.
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub allow_remove: bool,

    /// Store to wrap with cache operation metrics.
    pub backend: StoreSpec,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct SizePartitioningSpec {
    /// Size to partition the data on.
    #[serde(deserialize_with = "convert_data_size_with_shellexpand")]
    pub size: u64,

    /// Store to send data when object is < (less than) size.
    pub lower_store: StoreSpec,

    /// Store to send data when object is >= (less than eq) size.
    pub upper_store: StoreSpec,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct RefSpec {
    /// Name of the store under the root "stores" config object.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub name: String,
}

/// Filesystem profile controlling default I/O sizing, durability, directory
/// sharding, and metadata-quirk handling for [`FilesystemSpec`].
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum FilesystemType {
    /// Local block-backed filesystem (`ext4`, `XFS`, `Btrfs`, `ZFS`, `APFS`, `NTFS`).
    /// Preserves the classic flat directory layout (`directory_sharding_depth: 0`),
    /// `full` durability, and 32 KiB read buffers with zero automatic behavior
    /// change on upgrade or rollback.
    #[default]
    Local,
    /// Opt-in startup detection using OS probes (`statfs(2)` on Linux and macOS,
    /// path inspection on Windows) to select matching I/O, durability, and
    /// sharding defaults for the backing mount.
    Auto,
    /// In-memory filesystem (`tmpfs`, `ramfs`). Skips no-op `fsync` calls while
    /// keeping a flat directory layout.
    Tmpfs,
    /// Lustre parallel filesystem (Amazon `FSx` for Lustre, Azure Managed Lustre,
    /// GCP Managed Lustre, or on-prem Lustre). Enables hash-prefix sharding,
    /// 1 MiB streaming buffers, `fdatasync` durability, bounded startup scans,
    /// and non-fatal `chmod` handling.
    Lustre,
    /// NFS (`NFSv3`/`NFSv4`, Amazon EFS, GCP Filestore, Azure Files NFS).
    /// Enables hash-prefix sharding, 1 MiB streaming buffers, skips redundant
    /// `fsync` calls, ignores `.nfs*` silly-rename artifacts, and uses
    /// non-fatal `chmod` handling.
    Nfs,
    /// `CephFS` distributed filesystem. Enables hash-prefix sharding, 1 MiB
    /// streaming buffers, `fdatasync` durability, and bounded metadata scans.
    #[serde(rename = "cephfs")]
    CephFs,
    /// IBM Storage Scale (`GPFS`). Enables hash-prefix sharding, 1 MiB
    /// streaming buffers, `fdatasync` durability, and bounded metadata scans.
    Gpfs,
    /// `BeeGFS` parallel filesystem. Enables hash-prefix sharding, 1 MiB
    /// streaming buffers, `fdatasync` durability, and bounded metadata scans.
    #[serde(rename = "beegfs")]
    BeeGfs,
    /// WEKA (`WekaFS`) parallel filesystem. Enables hash-prefix sharding,
    /// 512 KiB streaming buffers, `fdatasync` durability, and higher metadata
    /// scan concurrency.
    Weka,
    /// FUSE, `virtiofs`, or `9p` mount (for example `JuiceFS`, `s3fs`,
    /// `gcsfuse`). Enables hash-prefix sharding, 512 KiB streaming buffers,
    /// `fdatasync` durability, and conservative metadata scan concurrency.
    Fuse,
    /// SMB / CIFS network share. Enables hash-prefix sharding, 256 KiB
    /// streaming buffers, `fdatasync` durability, and conservative metadata
    /// scan concurrency.
    Smb,
}

/// Durability sync strategy used before publishing a newly written blob in
/// [`FilesystemSpec`].
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum FilesystemSyncMode {
    /// Choose durability semantics from the active `filesystem_type` profile
    /// (`full` for local block storage, `data` for parallel and distributed
    /// filesystems, `none` for `tmpfs` and NFS).
    #[default]
    Auto,
    /// Flush both file data and metadata (`sync_all` or coalesced
    /// `F_FULLFSYNC` on macOS) before publishing a blob.
    Full,
    /// Flush file data only (`sync_data` / `fdatasync`) before publishing a
    /// blob. Avoids metadata-server sync storms on parallel filesystems such as
    /// Lustre, `CephFS`, `GPFS`, and `BeeGFS`.
    Data,
    /// Skip `fsync` / `fdatasync` entirely and rely on close-to-open
    /// consistency (NFS) or ephemeral memory (`tmpfs`).
    None,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct FilesystemSpec {
    /// Path on the system where to store the actual content. This is where
    /// the bulk of the data will be placed.
    /// On service boot this folder will be scanned and all files will be
    /// added to the cache (unless `shared_storage` is true). In the event one
    /// of the files doesn't match the criteria, the file will be deleted.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub content_path: String,

    /// A temporary location of where files that are being uploaded or
    /// deleted will be placed while the content cannot be guaranteed to be
    /// accurate. This location must be on the same block device as
    /// `content_path` so atomic moves can happen (i.e. move without copy).
    /// All files in this folder will be deleted on every startup (or isolated
    /// per instance when `shared_storage` is true).
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub temp_path: String,

    /// Buffer size to use when reading files. When set to `0` (the default),
    /// the buffer size is chosen from the active `filesystem_type` profile
    /// (32 KiB for local/`tmpfs`, 256 KiB for SMB, 512 KiB for WEKA/FUSE,
    /// and 1 MiB for NFS/Lustre/`CephFS`/`GPFS`/`BeeGFS`).
    /// Default: 0 (auto from `filesystem_type`).
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub read_buffer_size: u32,

    /// Policy used to evict items out of the store. Failure to set this
    /// value will cause items to never be removed from the store causing
    /// infinite memory usage.
    pub eviction_policy: Option<EvictionPolicy>,

    /// The block size of the filesystem for the running machine
    /// value is used to determine an entry's actual size on disk consumed
    /// For a 4KB block size filesystem, a 1B file actually consumes 4KB
    /// Default: 4kb
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub block_size: u64,

    /// Maximum number of concurrent write operations allowed.
    /// Each write involves streaming data to a temp file and syncing it
    /// according to `sync_mode`, which can saturate disk I/O when many writes
    /// happen simultaneously.
    /// Limiting concurrency prevents disk saturation from blocking the async
    /// runtime.
    /// A value of 0 means unlimited (no concurrency limit).
    /// Default: unlimited
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_concurrent_writes: usize,

    /// When true, advise the kernel to drop the page cache for each blob after
    /// it is written or read (`posix_fadvise` with `POSIX_FADV_DONTNEED`). On
    /// real filesystems this takes a globally serialized, all-CPU kernel path
    /// that stalls on many-core hosts, and it evicts the page-cache tier that
    /// fast-disk deployments rely on. Leave off unless you specifically want to
    /// keep this store's I/O out of the page cache.
    /// Default: false
    #[serde(default)]
    pub evict_page_cache: bool,

    /// Filesystem profile controlling default read buffer size, durability
    /// sync mode, directory sharding depth, startup metadata scan concurrency,
    /// and filesystem-specific quirk handling (such as `.nfs*` silly-rename
    /// entries and non-fatal `chmod` errors).
    ///
    /// Defaults to `"local"` so existing deployments keep identical flat-layout,
    /// full-durability behavior with zero automatic behavior change on upgrade
    /// or rollback. Set `"auto"` to opt into startup detection via `statfs(2)`
    /// (Linux/macOS) or UNC path inspection (Windows), or name a specific
    /// profile (`"tmpfs"`, `"lustre"`, `"nfs"`, `"cephfs"`, `"gpfs"`,
    /// `"beegfs"`, `"weka"`, `"fuse"`, `"smb"`). Explicit `read_buffer_size`,
    /// `sync_mode`, and `directory_sharding_depth` settings always override
    /// the profile defaults.
    ///
    /// Default: `"local"`
    #[serde(default)]
    pub filesystem_type: FilesystemType,

    /// Durability sync strategy used before publishing a newly written blob.
    ///
    /// - `"auto"`: Derived from the active `filesystem_type` profile.
    /// - `"full"`: `sync_all` (or coalesced `F_FULLFSYNC` on macOS).
    /// - `"data"`: `sync_data` (`fdatasync`), avoiding extra metadata flushes.
    /// - `"none"`: Skip explicit `fsync`/`fdatasync` calls.
    ///
    /// Default: `"auto"`
    #[serde(default)]
    pub sync_mode: FilesystemSyncMode,

    /// Number of two-hex-character hash-prefix directory levels under the
    /// content directory (`0`, `1`, or `2`).
    ///
    /// - `0`: Flat layout (`d2/<key>`), default for local disks and `tmpfs`.
    /// - `1`: 256 subdirectories (`d2/<ab>/<key>`), default for Lustre, NFS,
    ///   `CephFS`, `GPFS`, `BeeGFS`, WEKA, FUSE, and SMB to avoid metadata
    ///   server single-directory lock contention.
    /// - `2`: 65,536 subdirectories (`d2/<ab>/<cd>/<key>`), created lazily on
    ///   demand for very large multi-million-object parallel mounts.
    ///
    /// Values greater than `2` are rejected at startup. Existing flat files
    /// remain readable if sharding depth is increased on a non-shared store.
    /// Defaults to `0` for local/`tmpfs` and `1` for parallel and network
    /// filesystems.
    ///
    /// Default: derived from `filesystem_type`
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub directory_sharding_depth: Option<u8>,

    /// Enable multi-node shared-mount mode for parallel or network filesystems
    /// (such as Lustre, NFS/EFS, `CephFS`, `GPFS`, `BeeGFS`, or WEKA) mounted
    /// concurrently by multiple `NativeLink` CAS servers or workers.
    ///
    /// When enabled:
    /// - Blobs are stored under deterministic content-addressed paths (`sd2/`
    ///   and `ss2/`) without per-process generation suffixes so peer nodes can
    ///   discover and read blobs written by other nodes immediately.
    /// - Startup does not scan `content_path`, giving fast boot times on large
    ///   shared volumes; cache misses fall through to on-disk `stat` checks.
    /// - Each instance isolates its temporary uploads and `.exec` executable
    ///   variants under a per-instance directory so restarts never interfere
    ///   with active peer nodes.
    /// - Local `eviction_policy` bounds only this node's in-memory file index
    ///   and never unlinks shared blobs out from under peer nodes; manage
    ///   shared volume capacity with an external cleanup policy (for example
    ///   Lustre Robinhood or periodic age-based pruning).
    ///
    /// Default: false
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub shared_storage: bool,
}

// NetApp ONTAP S3 Spec
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalOntapS3Spec {
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub endpoint: String,
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub vserver_name: String,
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub bucket: String,
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub root_certificates: Option<String>,

    /// Common retry and upload configuration
    #[serde(flatten)]
    pub common: CommonObjectSpec,
}

// Cloudflare R2 Spec
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalR2Spec {
    /// Cloudflare account ID. Endpoint is derived as
    /// `https://{account_id}.r2.cloudflarestorage.com`.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub account_id: String,

    /// Bucket name to use as the backend.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub bucket: String,

    /// Explicit R2 access key.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub access_key_id: Option<String>,

    /// Explicit R2 secret key.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub secret_access_key: Option<String>,

    /// Retry and upload settings.
    #[serde(flatten)]
    pub common: CommonObjectSpec,
}

// Oracle Cloud Infrastructure (OCI) Object Storage Spec.
//
// Uses the OCI Object Storage Amazon S3 Compatibility API. The store talks to
// the path-style compatibility endpoint, which embeds the Object Storage
// namespace in the host and the bucket in the request path:
// `https://{namespace}.compat.objectstorage.{region}.oci.customer-oci.com/{bucket}/{object}`.
// Authentication uses a Customer Secret Key (an Access Key/Secret Key pair
// generated under User Settings in the OCI console) signed with AWS SigV4.
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalOciSpec {
    /// OCI Object Storage namespace. This is the immutable, system-generated
    /// top-level container assigned to the tenancy (the same name in every
    /// region). It is the host prefix of the derived path-style endpoint:
    /// `https://{namespace}.compat.objectstorage.{region}.oci.customer-oci.com`.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub namespace: String,

    /// OCI region identifier, for example `us-phoenix-1` or `us-ashburn-1`.
    /// Used both to build the endpoint host and as the AWS `SigV4` signing
    /// region. If your tooling cannot set an OCI region identifier, OCI also
    /// accepts `us-east-1` to target the tenancy home region.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub region: String,

    /// Bucket name to use as the backend. Bucket names must be unique within
    /// the Object Storage namespace.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub bucket: String,

    /// Customer Secret Key access key. When omitted (along with
    /// `secret_access_key`), the default AWS credential chain is used instead.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub access_key_id: Option<String>,

    /// Customer Secret Key secret. OCI does not allow retrieving a secret key
    /// after generation, so store it securely (for example via `${ENV_VAR}`
    /// shell expansion).
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub secret_access_key: Option<String>,

    /// Retry and upload settings.
    #[serde(flatten)]
    pub common: CommonObjectSpec,
}

/// Alibaba Cloud OSS through its S3-compatible API.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalOssSpec {
    /// OSS region, for example `cn-hangzhou`. Used for AWS `SigV4` signing
    /// and to derive the default S3-compatible endpoint.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub region: String,

    /// Bucket name to use as the backend.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub bucket: String,

    /// Access key ID for this store. Required; no AWS credential-chain fallback.
    /// Use shell expansion, for example `${OSS_ACCESS_KEY_ID}`.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub access_key_id: String,

    /// Access key secret for this store. Use `${OSS_ACCESS_KEY_SECRET}` to
    /// keep it out of the config file. Independent of AWS S3 store credentials.
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub secret_access_key: String,

    /// Optional STS token for this store, for example `${OSS_SESSION_TOKEN}`.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub session_token: Option<String>,

    /// Optional HTTPS S3-compatible service endpoint, without a bucket or path.
    /// Default: `https://s3.oss-{region}.aliyuncs.com`.
    /// With `cname: true`, this must be the custom domain bound to the bucket.
    /// Native OSS REST endpoints are not interchangeable with this endpoint.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub endpoint: Option<String>,

    /// Use `endpoint` as the bucket's custom domain without adding the bucket
    /// to the host or path. Requires an explicit HTTPS endpoint, an OSS domain
    /// binding, and a valid certificate for that domain. Default: false.
    #[serde(default)]
    pub cname: bool,

    /// Prefix prepended verbatim to each object key, for example `cas/`.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub key_prefix: Option<String>,

    /// Retry policy for the shared S3 store. SDK retries are disabled to avoid
    /// multiplying attempts. Default: the standard store retry policy.
    #[serde(default)]
    pub retry: Retry,

    /// Maximum concurrent part requests per upload. Must be positive.
    /// Default: 2. Queued parts are bounded by the same count; this is not
    /// a global byte budget. Part size is chosen by the shared S3 store.
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub multipart_max_concurrent_uploads: Option<usize>,
}

impl core::fmt::Debug for ExperimentalOssSpec {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ExperimentalOssSpec")
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("endpoint", &self.endpoint)
            .field("cname", &self.cname)
            .field("key_prefix", &self.key_prefix)
            .field("retry", &self.retry)
            .field(
                "multipart_max_concurrent_uploads",
                &self.multipart_max_concurrent_uploads,
            )
            .field("credentials", &"<redacted>")
            .finish()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct OntapS3ExistenceCacheSpec {
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub index_path: String,
    #[serde(deserialize_with = "convert_numeric_with_shellexpand")]
    pub sync_interval_seconds: u32,
    pub backend: Box<ExperimentalOntapS3Spec>,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum StoreDirection {
    /// The store operates normally and all get and put operations are
    /// handled by it.
    #[default]
    Both,
    /// Update operations will cause persistence to this store, but Get
    /// operations will be ignored.
    /// This only makes sense on the fast store as the slow store will
    /// never get written to on Get anyway.
    Update,
    /// Get operations will cause persistence to this store, but Update
    /// operations will be ignored.
    Get,
    /// Operate as a read only store, only really makes sense if there's
    /// another way to write to it.
    ReadOnly,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct FastSlowSpec {
    /// Fast store that will be attempted to be contacted before reaching
    /// out to the `slow` store.
    pub fast: StoreSpec,

    /// How to handle the fast store. This can be useful to set to Get for
    /// worker nodes such that results are persisted to the slow store only.
    #[serde(default)]
    pub fast_direction: StoreDirection,

    /// If the object does not exist in the `fast` store it will try to
    /// get it from this store.
    pub slow: StoreSpec,

    /// How to handle the slow store. This can be useful if creating a diode
    /// and you wish to have an upstream read only store.
    #[serde(default)]
    pub slow_direction: StoreDirection,

    /// Reads of blobs at or above this size skip the leader/follower dedup
    /// map and stream straight from the slow store without populating the
    /// fast tier. `0` (the default) disables the bypass: every read goes
    /// through dedup, matching the prior behaviour. Enable it by setting a
    /// threshold — 256 MiB is a reasonable starting point for backends where
    /// large-blob dedup is a net loss (followers tend to time out anyway),
    /// but the right value is workload-dependent.
    /// Default: disabled (0)
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub bypass_dedup_threshold_bytes: u64,

    /// Maximum seconds an existence check (`has`, which serves
    /// `FindMissingBlobs` and upload checks) waits on a key whose
    /// slow-store write is still in flight before reporting the key
    /// missing. The clock runs from when the write registered, not per
    /// call, so a wedged write delays existence checks at most once. A
    /// missing report costs at worst a duplicate upload of a blob that was
    /// landing anyway — or, through a completeness check over an action
    /// result, a rebuild of that action — while an unbounded wait hands
    /// every existence check a wedged writer's fate. Size it under your
    /// clients' own deadlines (Bazel's default `--remote_timeout` is 60)
    /// and above your slow store's usual worst-case write; 30 is a sound
    /// starting point. `0` (the default) waits indefinitely — the behavior
    /// before this field existed — so nothing changes until it is set.
    /// Default: 0 (wait indefinitely)
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub has_slow_write_wait_timeout_s: usize,

    /// Maximum seconds a cache fill (the read that populates the fast tier
    /// from the slow tier while streaming to its reader) may go without
    /// moving a single byte before it fails with `DEADLINE_EXCEEDED`. Only
    /// the stalled fill fails: its dedup entry is removed so the next
    /// reader of the key leads a fresh fill, and followers already fall
    /// back to reading the slow store directly after their own bounded
    /// wait. The clock measures inactivity and resets on every chunk — a
    /// whole-transfer deadline would be wrong here, because a
    /// multi-gigabyte blob legitimately streams for minutes. The same
    /// timeout bounds the sizing `has()` the fill issues first, and a
    /// transfer that has fully moved gets one further window for the fast
    /// tier's commit — grace enough that a completed fill is not discarded
    /// over a slow local sync, still a bound when the fast tier is a
    /// remote store whose commit can wedge.
    /// `0` (the default) keeps today's behavior: no inactivity bound.
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub leader_inactivity_timeout_s: usize,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct MemorySpec {
    /// Policy used to evict items out of the store. Failure to set this
    /// value will cause items to never be removed from the store causing
    /// infinite memory usage.
    pub eviction_policy: Option<EvictionPolicy>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct DedupSpec {
    /// Store used to store the index of each dedup slice. This store
    /// should generally be fast and small.
    pub index_store: StoreSpec,

    /// The store where the individual chunks will be uploaded. This
    /// store should generally be the slower & larger store.
    pub content_store: StoreSpec,

    /// Minimum size that a chunk will be when slicing up the content.
    /// Note: This setting can be increased to improve performance
    /// because it will actually not check this number of bytes when
    /// deciding where to partition the data.
    ///
    /// Default: 64k
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub min_size: u32,

    /// A best-effort attempt will be made to keep the average size
    /// of the chunks to this number. It is not a guarantee, but a
    /// slight attempt will be made.
    ///
    /// This value will also be about the threshold used to determine
    /// if we should even attempt to dedup the entry or just forward
    /// it directly to the `content_store` without an index. The actual
    /// value will be about `normal_size * 1.3` due to implementation
    /// details.
    ///
    /// Default: 256k
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub normal_size: u32,

    /// Maximum size a chunk is allowed to be.
    ///
    /// Default: 512k
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub max_size: u32,

    /// Due to implementation detail, we want to prefer to download
    /// the first chunks of the file so we can stream the content
    /// out and free up some of our buffers. This configuration
    /// will be used to restrict the number of concurrent chunk
    /// downloads at a time per `get()` request.
    ///
    /// This setting will also affect how much memory might be used
    /// per `get()` request. Estimated worst case memory per `get()`
    /// request is: `max_concurrent_fetch_per_get * max_size`.
    ///
    /// Default: 10
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_concurrent_fetch_per_get: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExistenceCacheSpec {
    /// The underlying store wrap around. All content will first flow
    /// through self before forwarding to backend. In the event there
    /// is an error detected in self, the connection to the backend
    /// will be terminated, and early termination should always cause
    /// updates to fail on the backend.
    pub backend: StoreSpec,

    /// Policy used to evict items out of the store. Failure to set this
    /// value will cause items to never be removed from the store causing
    /// infinite memory usage.
    pub eviction_policy: Option<EvictionPolicy>,

    /// Stop waiting for the backend after this long when checking whether
    /// blobs exist, and answer with what is known so far. Blobs that have not
    /// been checked yet are reported as missing, which makes a client upload
    /// them (the same thing it does when its own request times out, but it
    /// keeps the answers that did arrive). The unfinished backend lookup is
    /// stopped, not left running in the background.
    /// Set this a little below the client's own timeout (Siso allows 10s).
    /// Default: 0. Zero means wait for the backend however long it takes.
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub lookup_timeout_seconds: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct VerifySpec {
    /// The underlying store wrap around. All content will first flow
    /// through self before forwarding to backend. In the event there
    /// is an error detected in self, the connection to the backend
    /// will be terminated, and early termination should always cause
    /// updates to fail on the backend.
    pub backend: StoreSpec,

    /// If set the store will verify the size of the data before accepting
    /// an upload of data.
    ///
    /// This should be set to false for AC, but true for CAS stores.
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub verify_size: bool,

    /// If the data should be hashed and verify that the key matches the
    /// computed hash. The hash function is automatically determined based
    /// request and if not set will use the global default.
    ///
    /// This should be set to false for AC, but true for CAS stores.
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub verify_hash: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct CompletenessCheckingSpec {
    /// The underlying store that will have it's results validated before sending to client.
    pub backend: StoreSpec,

    /// When a request is made, the results are decoded and all output digests/files are verified
    /// to exist in this CAS store before returning success.
    pub cas_store: StoreSpec,
}

#[derive(Serialize, Deserialize, Debug, Default, PartialEq, Eq, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct Lz4Config {
    /// Size of the blocks to compress.
    /// Higher values require more ram, but might yield slightly better
    /// compression ratios.
    ///
    /// Default: 65536 (64k).
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub block_size: u32,

    /// Maximum size allowed to attempt to deserialize data into.
    /// This is needed because the `block_size` is embedded into the data
    /// so if there was a bad actor, they could upload an extremely large
    /// `block_size`'ed entry and we'd allocate a large amount of memory
    /// when retrieving the data. To prevent this from happening, we
    /// allow you to specify the maximum that we'll attempt to deserialize.
    ///
    /// Default: value in `block_size`.
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub max_decode_block_size: u32,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum CompressionAlgorithm {
    /// LZ4 compression algorithm is extremely fast for compression and
    /// decompression, however does not perform very well in compression
    /// ratio. In most cases build artifacts are highly compressible, however
    /// lz4 is quite good at aborting early if the data is not deemed very
    /// compressible.
    ///
    /// see: <https://lz4.github.io/lz4/>
    Lz4(Lz4Config),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct CompressionSpec {
    /// The underlying store wrap around. All content will first flow
    /// through self before forwarding to backend. In the event there
    /// is an error detected in self, the connection to the backend
    /// will be terminated, and early termination should always cause
    /// updates to fail on the backend.
    pub backend: StoreSpec,

    /// The compression algorithm to use.
    pub compression_algorithm: CompressionAlgorithm,
}

/// Eviction policy always works on LRU (Least Recently Used). Any time an entry
/// is touched it updates the timestamp. Inserts and updates will execute the
/// eviction policy removing any expired entries and/or the oldest entries
/// until the store size becomes smaller than `max_bytes`.
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct EvictionPolicy {
    /// Maximum number of bytes before eviction takes place.
    /// Default: 0. Zero means never evict based on size.
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub max_bytes: usize,

    /// When eviction starts based on hitting `max_bytes`, continue until
    /// `max_bytes - evict_bytes` is met to create a low watermark. This stops
    /// operations from thrashing when the store is close to the limit.
    /// Default: 0
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub evict_bytes: usize,

    /// Maximum number of seconds for an entry to live since it was last
    /// accessed before it is evicted.
    /// Default: 0. Zero means never evict based on time.
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub max_seconds: u32,

    /// Maximum size of the store before an eviction takes place.
    /// Default: 0. Zero means never evict based on count.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_count: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "provider", rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum ExperimentalCloudObjectSpec {
    Aws(ExperimentalAwsSpec),
    Gcs(ExperimentalGcsSpec),
    Azure(ExperimentalAzureSpec),
    Ontap(ExperimentalOntapS3Spec),
    R2(ExperimentalR2Spec),
    Oci(ExperimentalOciSpec),
    Oss(ExperimentalOssSpec),
}

impl Default for ExperimentalCloudObjectSpec {
    fn default() -> Self {
        Self::Aws(ExperimentalAwsSpec::default())
    }
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalAwsSpec {
    /// S3 region. Usually us-east-1, us-west-2, af-south-1, exc...
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub region: String,

    /// Bucket name to use as the backend.
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub bucket: String,

    /// Endpoint to talk to instead of the AWS regional endpoint. Set this to
    /// point the store at an S3-compatible service, for example
    /// `https://s3.example.com`. When omitted, the SDK resolves the endpoint
    /// from `region`.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub endpoint: Option<String>,

    /// Address objects as `{endpoint}/{bucket}/{key}` rather than
    /// `{bucket}.{endpoint}/{key}`. Many S3-compatible services serve only the
    /// path-style form.
    ///
    /// Default: false
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub force_path_style: bool,

    /// Access key to sign requests with. When this and `secret_access_key` are
    /// both omitted, the default AWS credential chain is used instead.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub access_key_id: Option<String>,

    /// Secret key to sign requests with. Prefer `${ENV_VAR}` shell expansion
    /// over writing the secret into the config file.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub secret_access_key: Option<String>,

    /// Common retry and upload configuration
    #[serde(flatten)]
    pub common: CommonObjectSpec,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalGcsSpec {
    /// Bucket name to use as the backend.
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub bucket: String,

    /// Chunk size for resumable uploads.
    ///
    /// Default: 2MB
    #[serde(
        default,
        deserialize_with = "convert_optional_data_size_with_shellexpand"
    )]
    pub resumable_chunk_size: Option<usize>,

    /// Common retry and upload configuration
    #[serde(flatten)]
    pub common: CommonObjectSpec,

    /// Error if authentication was not found.
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub authentication_required: bool,

    /// Connection timeout in milliseconds.
    /// Default: 3000
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub connection_timeout_s: u64,

    /// Read timeout in milliseconds.
    /// Default: 3000
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub read_timeout_s: u64,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalAzureSpec {
    /// The Azure Storage account name. Used to build the default container URL
    /// `https://{account_name}.blob.core.windows.net/{container}` when `sas_url`
    /// is not provided.
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub account_name: String,

    /// The container name to use as the backend.
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub container: String,

    /// Optional blob endpoint host override (for example an Azurite emulator host
    /// such as `http://127.0.0.1:10000/devstoreaccount1`). When set, this replaces
    /// the default `https://{account_name}.blob.core.windows.net` endpoint. The
    /// container is always appended to form the final container URL. Ignored when
    /// `sas_url` is set.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub endpoint: Option<String>,

    /// Optional pre-formed SAS URL pointing at the container. When set, the store
    /// uses it directly as the container URL with no credential (the SAS token is
    /// expected to already be present in the URL), and `account_name`, `container`,
    /// and `endpoint` are ignored for URL construction.
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub sas_url: Option<String>,

    /// Common retry and upload configuration.
    #[serde(flatten)]
    pub common: CommonObjectSpec,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct CommonObjectSpec {
    /// If you wish to prefix the location in the bucket. If None, no prefix will be used.
    #[serde(default)]
    pub key_prefix: Option<String>,

    /// Retry configuration to use when a network request fails.
    #[serde(default)]
    pub retry: Retry,

    /// If the number of seconds since the `last_modified` time of the object
    /// is greater than this value, the object will not be considered
    /// "existing". This allows for external tools to delete objects that
    /// have not been uploaded in a long time. If a client receives a `NotFound`
    /// the client should re-upload the object.
    ///
    /// There should be sufficient buffer time between how long the expiration
    /// configuration of the external tool is and this value. Keeping items
    /// around for a few days is generally a good idea.
    ///
    /// Default: 0. Zero means never consider an object expired.
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub consider_expired_after_s: u32,

    /// The maximum buffer size to retain in case of a retryable error
    /// during upload. Setting this to zero will disable upload buffering;
    /// this means that in the event of a failure during upload, the entire
    /// upload will be aborted and the client will likely receive an error.
    ///
    /// Default: 5MB.
    #[serde(
        default,
        deserialize_with = "convert_optional_data_size_with_shellexpand"
    )]
    pub max_retry_buffer_per_request: Option<usize>,

    /// Maximum number of concurrent `UploadPart` requests per `MultipartUpload`.
    ///
    /// Default: 10.
    ///
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub multipart_max_concurrent_uploads: Option<usize>,

    /// Allow unencrypted HTTP connections. Only use this for local testing.
    ///
    /// Default: false
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub insecure_allow_http: bool,

    /// Disable HTTP/2 connections and only use HTTP/1.1. Default client
    /// configuration will have HTTP/1.1 and HTTP/2 enabled for connection
    /// schemes. HTTP/2 should be disabled if environments have poor support
    /// or performance related to HTTP/2. Safe to keep default unless
    /// underlying network environment, S3, or GCS API servers specify otherwise.
    ///
    /// Default: false
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub disable_http2: bool,

    /// Minimum number of seconds to wait after a response that asked the
    /// client to slow down (HTTP 503 `ServerBusy` or 429) when it carries no
    /// `Retry-After` header.
    ///
    /// Default: 2.0
    #[serde(default = "default_throttle_retry_delay_s")]
    pub throttle_retry_delay_s: f32,

    /// Longest wait honoured from a `Retry-After` header. A server or proxy
    /// asking for more waits this long instead, and the capped wait is
    /// logged. Must not be less than `throttle_retry_delay_s`.
    ///
    /// Default: 60.0
    #[serde(default = "default_throttle_retry_max_delay_s")]
    pub throttle_retry_max_delay_s: f32,

    /// Seconds one operation may spend waiting on throttled responses
    /// without spending any of `retry.max_retries`: while the budget lasts
    /// each throttle waits what the server asked (at least
    /// `throttle_retry_delay_s`, at most `throttle_retry_max_delay_s`) and
    /// the attempt is not counted, so a long throttle is ridden out rather
    /// than failed on the seventh try. Once it is used up, throttles spend
    /// attempts and backoff like any other transient error. 0 turns the
    /// budget off.
    ///
    /// Default: 120.0
    #[serde(default = "default_throttle_retry_budget_s")]
    pub throttle_retry_budget_s: f32,

    /// Most downloads (`GET`) this process keeps in flight against the
    /// object store at once, each counted until its body has been sent on.
    /// Further downloads wait in the process for a permit instead of being
    /// sent and refused, which turns an account over its limit into
    /// queueing here rather than wasted requests and retries in lockstep.
    /// Existence checks (`HEAD`) are not counted: they move no bytes, so
    /// they never wait behind a body going to a slow client, and a
    /// throttled `HEAD` does not move the limit. 0 (the default) leaves
    /// downloads unbounded, as before.
    ///
    /// Default: 0
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_concurrent_reads: usize,

    /// With `max_concurrent_reads` set, let the bound move: a throttled
    /// download (503 `ServerBusy` or 429) halves it, not below
    /// `min_concurrent_reads`, and a run of answered downloads raises it
    /// by one back toward `max_concurrent_reads`. Many processes behind one
    /// account then converge on a share of its limit. Off, the bound is
    /// fixed at `max_concurrent_reads`.
    ///
    /// Default: false
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub adaptive_read_concurrency: bool,

    /// Floor for the adaptive read bound.
    ///
    /// Default: 4
    #[serde(
        default = "default_min_concurrent_reads",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub min_concurrent_reads: usize,

    /// Most requests of any kind this store keeps in flight against the
    /// object store at once: existence checks (`HEAD`), downloads, uploads,
    /// block staging and commits, and the cleanup after a failed upload.
    /// Each request holds a connection of its own for its whole length
    /// (Azure Blob Storage speaks HTTP/1.1), so this bounds the connections
    /// the store opens and the local ports they take toward the account.
    /// At the limit, further requests wait in the process, first come first
    /// served, for one in flight to finish: nothing is sent or refused, so
    /// the cost shows up as latency against callers' deadlines. A download
    /// holds its permit while its body streams to the reader, so the store
    /// refuses to start unless `max_concurrent_reads` is above 0 and below
    /// this: downloads then never hold more than `max_concurrent_reads`
    /// permits, and existence checks and uploads always keep the rest.
    /// Every store in a `shard` has a limit of its own, so N shards hold up
    /// to N times this. 0 (the default) leaves requests unbounded, as
    /// before.
    ///
    /// Default: 0
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_concurrent_requests: usize,
}

const fn default_min_concurrent_reads() -> usize {
    4
}

const fn default_throttle_retry_delay_s() -> f32 {
    2.0
}

const fn default_throttle_retry_max_delay_s() -> f32 {
    60.0
}

const fn default_throttle_retry_budget_s() -> f32 {
    120.0
}

impl Default for CommonObjectSpec {
    fn default() -> Self {
        Self {
            key_prefix: None,
            retry: Retry::default(),
            consider_expired_after_s: 0,
            max_retry_buffer_per_request: None,
            multipart_max_concurrent_uploads: None,
            insecure_allow_http: false,
            disable_http2: false,
            throttle_retry_delay_s: default_throttle_retry_delay_s(),
            throttle_retry_max_delay_s: default_throttle_retry_max_delay_s(),
            throttle_retry_budget_s: default_throttle_retry_budget_s(),
            max_concurrent_reads: 0,
            adaptive_read_concurrency: false,
            min_concurrent_reads: default_min_concurrent_reads(),
            max_concurrent_requests: 0,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum StoreType {
    /// The store is content addressable storage.
    Cas,
    /// The store is an action cache.
    Ac,
    /// A write-only event sink using `ByteStream.Write`. Only string keys and
    /// exact upload sizes are accepted. The resource hash identifies the key,
    /// not the payload; the size describes the payload. The upstream must be an
    /// event receiver, not a CAS. Reads and existence checks are unsupported.
    /// Use this for BEP/origin event forwarding, never for cache data.
    EventSink,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ClientTlsConfig {
    /// Path to the certificate authority to use to validate the remote.
    ///
    /// Default: None
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub ca_file: Option<String>,

    /// Path to the certificate file for client authentication.
    ///
    /// Default: None
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub cert_file: Option<String>,

    /// Path to the private key file for client authentication.
    ///
    /// Default: None
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub key_file: Option<String>,

    /// If set the client will use the native roots for TLS connections,
    /// instead of `ca_file`. A client certificate set with `cert_file` and
    /// `key_file` is still presented.
    ///
    /// Default: false
    #[serde(default)]
    pub use_native_roots: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct GrpcEndpoint {
    /// The endpoint address (i.e. `grpc(s)://example.com:443`).
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub address: String,
    /// The TLS configuration to use to connect to the endpoint (if grpcs).
    pub tls_config: Option<ClientTlsConfig>,
    /// The maximum concurrency to allow on this endpoint.
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub concurrency_limit: Option<usize>,

    /// Timeout for establishing a TCP connection to the endpoint (seconds).
    /// If not set or 0, defaults to 30 seconds.
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub connect_timeout_s: u64,

    /// TCP keepalive interval (seconds). Sends TCP keepalive probes at this
    /// interval to detect dead connections at the OS level.
    /// If not set or 0, defaults to 30 seconds.
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub tcp_keepalive_s: u64,

    /// HTTP/2 keepalive interval (seconds). Sends HTTP/2 PING frames at this
    /// interval to detect dead connections at the application level.
    /// If not set or 0, defaults to 30 seconds.
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub http2_keepalive_interval_s: u64,

    /// HTTP/2 keepalive timeout (seconds). If a PING response is not received
    /// within this duration, the connection is considered dead.
    /// If not set or 0, defaults to 20 seconds.
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub http2_keepalive_timeout_s: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct GrpcSpec {
    /// Instance name for gRPC calls. Proxy calls will have the `instance_name` changed to this.
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub instance_name: String,

    /// The endpoint of the grpc connection.
    pub endpoints: Vec<GrpcEndpoint>,

    /// The type of the upstream store, this ensures that the correct server calls are made.
    pub store_type: StoreType,

    /// Retry configuration to use when a network request fails.
    #[serde(default)]
    pub retry: Retry,

    /// Limit the number of simultaneous upstream requests to this many. A
    /// value of zero is treated as unlimited. If the limit is reached the
    /// request is queued.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_concurrent_requests: usize,

    /// The number of connections to make to each specified endpoint to balance
    /// the load over multiple TCP connections.
    /// Default: 1.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub connections_per_endpoint: usize,

    /// Maximum time (seconds) allowed for a single RPC request (e.g. a
    /// `ByteStream.Write` call) before it is cancelled.
    ///
    /// A value of 0 (the default) disables the per-RPC timeout. Dead
    /// connections are still detected by the HTTP/2 and TCP keepalive
    /// mechanisms configured on each endpoint.
    ///
    /// For large uploads (multi-GB), either leave this at 0 or set it
    /// large enough to accommodate the full transfer time.
    ///
    /// Default: 0 (disabled)
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub rpc_timeout_s: u64,

    /// Maximum time (seconds) a single request waits for a connection to
    /// the upstream to open. When it is exceeded the request fails with
    /// `Unavailable`.
    ///
    /// A request waits when no connection is open, for instance while the
    /// upstream is unreachable: the requests on a connection that breaks
    /// fail at once, and later ones wait for the store to reconnect. With
    /// `max_concurrent_requests` set, the wait for a free slot counts too.
    ///
    /// A value of 0 (the default) waits until a connection opens, however
    /// long that takes.
    ///
    /// Default: 0 (no limit)
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    pub connection_wait_timeout_s: u64,

    /// Use legacy `ByteStream` resource name format, omitting the digest
    /// function component from the path.
    ///
    /// Modern `NativeLink` generates resource names like:
    ///   `{instance}/blobs/{digest_function}/{hash}/{size}`
    ///
    /// Older backends (e.g. Buildbarn pre-v0.3) expect the original format:
    ///   `{instance}/blobs/{hash}/{size}`
    ///
    /// Set this to `true` when connecting to such backends to avoid
    /// `InvalidArgument: Unsupported digest function` errors.
    ///
    /// Default: false
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub use_legacy_resource_names: bool,

    /// Static headers to attach to every outgoing gRPC request sent to this
    /// store's upstream endpoints. Useful for fixed authentication tokens
    /// (e.g. `{"authorization": "Bearer <token>"}`) and other static metadata.
    #[serde(default)]
    pub headers: HashMap<String, String>,

    /// Header names to forward from the incoming client request to every
    /// outgoing upstream request. The header value is taken from the client
    /// request that triggered this store operation. Use this to pass through
    /// dynamic credentials such as JWT tokens sent by build clients.
    ///
    /// Example: `["authorization", "x-custom-token"]`
    ///
    /// `NativeLink` also automatically injects the current OpenTelemetry trace
    /// context (`traceparent` / `tracestate`) into every outgoing request.
    #[serde(default)]
    pub forward_headers: Vec<String>,

    /// Optional and experimental: coalesce small-blob reads into
    /// `BatchReadBlobs` RPCs instead of issuing one `ByteStream` `Read`
    /// stream per blob. Each `ByteStream` read carries a fixed per-RPC cost,
    /// so batching many small reads into a single `BatchReadBlobs` request
    /// can dramatically reduce read latency for small blobs.
    ///
    /// Only full reads (offset 0, whole blob) of blobs at or below
    /// `max_blob_size_bytes` are batched; everything else continues to use
    /// the `ByteStream` `Read` path.
    ///
    /// Incompatible with `forward_headers`: batched reads share one upstream
    /// RPC across many client requests, so per-client forwarded headers
    /// (e.g. credentials) cannot be attached. Configuring both is rejected
    /// at startup.
    ///
    /// Default: unset (disabled). When unset there is zero behavior change.
    #[serde(default)]
    pub experimental_read_batching: Option<GrpcReadBatchingConfig>,

    /// Compress this store's own blob transfers on the wire with REAPI
    /// `compressed-blobs/zstd`. Uploads and full-blob downloads of blobs at
    /// or above 64 KiB are zstd-compressed; smaller blobs and ranged reads
    /// keep the identity path.
    ///
    /// The upstream instance must have
    /// `capabilities.remote_cache_compression` enabled, otherwise compressed
    /// requests fail with `InvalidArgument`. This setting is what makes
    /// NativeLink-to-NativeLink hops (for example worker to CAS) benefit
    /// from wire compression; it is independent of what external clients
    /// such as Bazel negotiate for themselves.
    ///
    /// Compressed uploads do not resume mid-stream (mirroring the REAPI
    /// server contract): a transport failure part-way through a compressed
    /// upload surfaces immediately to the caller instead of retrying, and
    /// outer callers retry the whole upload.
    ///
    /// When combined with `experimental_chunked_uploads`, chunked uploads
    /// take precedence for blobs at or above the chunking threshold.
    ///
    /// When zstd wire compression is enabled elsewhere in the process,
    /// omitting this setting enables it automatically for CAS gRPC stores.
    /// Set it explicitly to `false` to opt this store out.
    ///
    /// Default: inherited from the process-wide zstd wire-compression intent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "convert_boolean_with_shellexpand"
    )]
    pub experimental_remote_cache_compression: Option<bool>,
}

impl GrpcSpec {
    /// Whether this store should use REAPI zstd wire compression.
    #[must_use]
    pub fn remote_cache_compression_enabled(&self) -> bool {
        self.experimental_remote_cache_compression.unwrap_or(false)
    }
}

/// Configuration for experimental small-blob read coalescing in a gRPC
/// store. See [`GrpcSpec::experimental_read_batching`].
#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct GrpcReadBatchingConfig {
    /// Only blobs at or below this size (in bytes) are eligible for
    /// batching. Larger blobs always use the `ByteStream` `Read` path.
    ///
    /// Default: 131072 (128 KiB).
    #[serde(
        default = "default_read_batching_max_blob_size_bytes",
        deserialize_with = "convert_data_size_with_shellexpand"
    )]
    pub max_blob_size_bytes: u64,

    /// Maximum total payload bytes packed into a single `BatchReadBlobs`
    /// request. This should leave headroom under the 4 MiB default gRPC
    /// message limit for protobuf framing overhead.
    ///
    /// Default: 3145728 (3 MiB).
    #[serde(
        default = "default_read_batching_max_batch_bytes",
        deserialize_with = "convert_data_size_with_shellexpand"
    )]
    pub max_batch_bytes: u64,

    /// Maximum number of concurrent `BatchReadBlobs` RPCs dispatched by the
    /// coalescer. Must be greater than zero.
    ///
    /// Default: 4.
    #[serde(
        default = "default_read_batching_dispatch_slots",
        deserialize_with = "convert_numeric_with_shellexpand"
    )]
    pub dispatch_slots: usize,

    /// Bound on the number of payload bytes waiting in the coalescer queue.
    /// When exceeded, new read requests bypass batching and fall back to the
    /// regular `ByteStream` `Read` path instead of blocking.
    ///
    /// Default: 33554432 (32 MiB).
    #[serde(
        default = "default_read_batching_max_queued_bytes",
        deserialize_with = "convert_data_size_with_shellexpand"
    )]
    pub max_queued_bytes: u64,
}

const fn default_read_batching_max_blob_size_bytes() -> u64 {
    128 * 1024 // 128 KiB.
}

const fn default_read_batching_max_batch_bytes() -> u64 {
    3 * 1024 * 1024 // 3 MiB.
}

const fn default_read_batching_dispatch_slots() -> usize {
    4
}

const fn default_read_batching_max_queued_bytes() -> u64 {
    32 * 1024 * 1024 // 32 MiB.
}

/// The possible error codes that might occur on an upstream request.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum ErrorCode {
    Cancelled = 1,
    Unknown = 2,
    InvalidArgument = 3,
    DeadlineExceeded = 4,
    NotFound = 5,
    AlreadyExists = 6,
    PermissionDenied = 7,
    ResourceExhausted = 8,
    FailedPrecondition = 9,
    Aborted = 10,
    OutOfRange = 11,
    Unimplemented = 12,
    Internal = 13,
    Unavailable = 14,
    DataLoss = 15,
    Unauthenticated = 16,
    // Note: This list is duplicated from nativelink-error/lib.rs.
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct RedisSpec {
    /// The hostname or IP address of the Redis server.
    /// Ex: `["redis://username:password@redis-server-url:6380/99"]`
    /// 99 Represents database ID, 6380 represents the port.
    #[serde(deserialize_with = "convert_vec_string_with_shellexpand")]
    pub addresses: Vec<String>,

    /// DEPRECATED: use `command_timeout_ms`
    /// The response timeout for the Redis connection in seconds.
    ///
    /// Default: 10
    #[serde(default)]
    pub response_timeout_s: u64,

    /// DEPRECATED: use `connection_timeout_ms`
    ///
    /// The connection timeout for the Redis connection in seconds.
    ///
    /// Default: 10
    #[serde(default)]
    pub connection_timeout_s: u64,

    /// An optional and experimental Redis channel to publish write events to.
    ///
    /// If set, every time a write operation is made to a Redis node
    /// then an event will be published to a Redis channel with the given name.
    /// If unset, the writes will still be made,
    /// but the write events will not be published.
    ///
    /// Default: (Empty String / No Channel)
    #[serde(default)]
    pub experimental_pub_sub_channel: Option<String>,

    /// An optional prefix to prepend to all keys in this store.
    ///
    /// Setting this value can make it convenient to query or
    /// organize your data according to the shared prefix.
    ///
    /// Default: (Empty String / No Prefix)
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub key_prefix: String,

    /// Set the mode Redis is operating in.
    ///
    /// Available options are "cluster" for
    /// [cluster mode](https://redis.io/docs/latest/operate/oss_and_stack/reference/cluster-spec/),
    /// "sentinel" for [sentinel mode](https://redis.io/docs/latest/operate/oss_and_stack/management/sentinel/),
    /// or "standard" if Redis is operating in neither cluster nor sentinel mode.
    ///
    /// Default: standard,
    #[serde(default)]
    pub mode: RedisMode,

    /// Deprecated as redis-rs doesn't use it
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub broadcast_channel_capacity: usize,

    /// The amount of time in milliseconds until the redis store considers the
    /// command to be timed out. This will trigger a retry of the command and
    /// potentially a reconnection to the redis server.
    ///
    /// Default: 10000 (10 seconds)
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub command_timeout_ms: u64,

    /// The amount of time in milliseconds until the redis store considers the
    /// connection to unresponsive. This will trigger a reconnection to the
    /// redis server.
    ///
    /// Default: 3000 (3 seconds)
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub connection_timeout_ms: u64,

    /// Per-call ceiling for the `check_health` PING in milliseconds.
    ///
    /// Default: 4000 (4 seconds)
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub health_check_timeout_ms: u64,

    /// The amount of data to read from the redis server at a time.
    /// This is used to limit the amount of memory used when reading
    /// large objects from the redis server as well as limiting the
    /// amount of time a single read operation can take.
    ///
    /// IMPORTANT: If this value is too high, the `command_timeout_ms`
    /// might be triggered if the latency or throughput to the redis
    /// server is too low.
    ///
    /// Default: 64KiB
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub read_chunk_size: usize,

    /// The number of connections to keep open to the redis servers.
    ///
    /// Default: 3
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub connection_pool_size: usize,

    /// Expire keys written by this store after this many seconds.
    ///
    /// Redis does not expire these on its own, so a store whose consumer
    /// stops keeps every key it ever wrote. A BEP store is the case this
    /// exists for: if the ETL stops consuming, the backlog grows until the
    /// Redis node runs out of memory.
    ///
    /// Set this per store, not globally. The same store type backs the CAS
    /// fast tier and the scheduler, and expiring scheduler state would drop
    /// in-flight actions.
    ///
    /// This trades data for a bound. Anything not consumed within the window
    /// is deleted, so the value has to exceed the longest consumer outage you
    /// intend to survive, and it must also exceed how long a single upload can
    /// take: the temp key an upload builds carries this same TTL, and an
    /// upload that outlives it fails rather than publishing a key that was
    /// recreated without its first chunks.
    ///
    /// Unset, the temp key still expires, after an hour, so an upload that
    /// stops part way (its client gone, the process gone) never leaves a key
    /// behind for good. Nothing else cleans those up.
    ///
    /// Zero disables expiry. One second is the smallest value that enables it,
    /// and any value that small is almost certainly a mistake.
    ///
    /// Default: 0 (keys never expire)
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub key_ttl_s: u64,

    /// The maximum number of upload chunks to allow per update.
    /// This is used to limit the amount of memory used when uploading
    /// large objects to the redis server. A good rule of thumb is to
    /// think of the data as:
    /// `AVAIL_MEMORY / (read_chunk_size * max_chunk_uploads_per_update) = THORETICAL_MAX_CONCURRENT_UPLOADS`
    /// (note: it's a good idea to divide `AVAIL_MAX_MEMORY` by ~10 to account for other memory usage)
    ///
    /// Default: 10
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_chunk_uploads_per_update: usize,

    /// The COUNT value passed when scanning keys in Redis.
    /// This is used to hint the amount of work that should be done per response.
    ///
    /// Default: 10000
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub scan_count: usize,

    /// Retry configuration to use when a network request fails.
    #[serde(default)]
    pub retry: Retry,

    /// Maximum number of permitted actions to the Redis store at any one time
    /// This stops problems with timeouts due to many, many inflight actions
    /// Default: 500
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_client_permits: usize,

    /// Maximum number of items returned per cursor for the search indexes
    /// May reduce thundering herd issues with worker provisioner at higher node counts,
    /// Default: 1500
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_count_per_cursor: u64,

    /// Replace scheduler indexes an older release created `TEMPORARY` with
    /// persistent ones, keeping every hash.
    ///
    /// A temporary index is never garbage collected on `RediSearch` 2.10, so
    /// every query walks every dead entry it has collected, and dropping one
    /// the ordinary way deletes the hashes it covers (so does its idle
    /// expiry). With this set, a persistent index is built beside each
    /// temporary one, reads move to it once it holds every key (the scan
    /// finished, nothing failed to index, and it counts as many keys as the
    /// old one), and the old one is removed with the keys left in place.
    ///
    /// Set it only once no process older than v1.8.1 writes this store: those
    /// create the index temporary again. Turn it on for every process that
    /// reads the store together where possible: during a rolling restart,
    /// the processes without it recreate the old index each time it is
    /// retired and the ones with it retire it again. No key is lost, but each
    /// round costs a backfill.
    ///
    /// Building the replacement needs free memory below `maxmemory`, about
    /// what a clean index of the live keys takes. A Redis already full of
    /// dead entries refuses it; the migration then waits, logs an error and
    /// leaves everything in place. Restarting Redis frees that memory: it
    /// rebuilds every index from the keys, without the dead entries, though
    /// a temporary index stays temporary and fills up again.
    ///
    /// Default: false
    #[serde(default)]
    pub migrate_temporary_indexes: bool,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub enum RedisMode {
    /// Use Redis Cluster.
    Cluster,

    /// Use Redis Sentinel.
    Sentinel,

    /// Use a standalone Redis server.
    #[default]
    Standard,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct NoopSpec {}

/// Retry configuration. This configuration is exponential and each iteration
/// a jitter as a percentage is applied of the calculated delay. For example:
/// ```haskell
/// Retry{
///   max_retries: 7,
///   delay: 0.1,
///   jitter: 0.5,
/// }
/// ```
/// will result in:
/// Attempt - Delay
/// 1         0ms
/// 2         75ms - 125ms
/// 3         150ms - 250ms
/// 4         300ms - 500ms
/// 5         600ms - 1s
/// 6         1.2s - 2s
/// 7         2.4s - 4s
/// 8         4.8s - 8s
/// Remember that to get total results is additive, meaning the above results
/// would mean a single request would have a total delay of 9.525s - 15.875s.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct Retry {
    /// Maximum number of retries until retrying stops.
    /// Setting this to zero will always attempt 1 time, but not retry.
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_retries: usize,

    /// Delay in seconds for exponential back off.
    #[serde(default)]
    pub delay: f32,

    /// Amount of jitter to add as a percentage in decimal form. This will
    /// change the formula like:
    /// ```haskell
    /// random(
    ///    (2 ^ {attempt_number}) * {delay} * (1 - (jitter / 2)),
    ///    (2 ^ {attempt_number}) * {delay} * (1 + (jitter / 2)),
    /// )
    /// ```
    #[serde(default)]
    pub jitter: f32,

    /// A list of error codes to retry on, if this isn't set then the default
    /// error codes to retry on are used. These default codes are the most
    /// likely to be non-permanent.
    ///  - `Unknown`
    ///  - `Cancelled`
    ///  - `DeadlineExceeded`
    ///  - `ResourceExhausted`
    ///  - `Aborted`
    ///  - `Internal`
    ///  - `Unavailable`
    ///  - `DataLoss`
    #[serde(default)]
    pub retry_on_errors: Option<Vec<ErrorCode>>,
}

/// Configuration for `ExperimentalMongoDB` store.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "dev-schema", derive(JsonSchema))]
pub struct ExperimentalMongoSpec {
    /// `ExperimentalMongoDB` connection string.
    /// Example: <mongodb://localhost:27017> or <mongodb+srv://cluster.mongodb.net>
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    pub connection_string: String,

    /// The database name to use.
    /// Default: "nativelink"
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub database: String,

    /// The collection name for CAS data.
    /// Default: "cas"
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub cas_collection: String,

    /// The collection name for scheduler data.
    /// Default: "scheduler"
    #[serde(default, deserialize_with = "convert_string_with_shellexpand")]
    pub scheduler_collection: String,

    /// Prefix to prepend to all keys stored in `MongoDB`.
    /// Default: ""
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub key_prefix: Option<String>,

    /// The maximum amount of data to read from `MongoDB` in a single chunk (in bytes).
    /// Default: 65536 (64KB)
    #[serde(default, deserialize_with = "convert_data_size_with_shellexpand")]
    pub read_chunk_size: usize,

    /// Deprecated, unused
    /// Maximum number of concurrent uploads allowed.
    /// Default: 10
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub max_concurrent_uploads: usize,

    /// Connection timeout in milliseconds.
    /// Default: 3000
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub connection_timeout_ms: u64,

    /// Command timeout in milliseconds.
    /// Default: 10000
    #[serde(default, deserialize_with = "convert_numeric_with_shellexpand")]
    pub command_timeout_ms: u64,

    /// Enable `MongoDB` change streams for real-time updates.
    /// Required for scheduler subscriptions.
    /// Default: false
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    pub enable_change_streams: bool,

    /// Write concern 'w' parameter.
    /// Can be a number (e.g., 1) or string (e.g., "majority").
    /// Default: None (uses `MongoDB` default)
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    pub write_concern_w: Option<String>,

    /// Write concern 'j' parameter (journal acknowledgment).
    /// Default: None (uses `MongoDB` default)
    #[serde(default)]
    pub write_concern_j: Option<bool>,

    /// Write concern timeout in milliseconds.
    /// Default: None (uses `MongoDB` default)
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub write_concern_timeout_ms: Option<u32>,

    /// Limits the number of requests at any one time
    /// Default: Unlimited
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    pub max_requests: Option<usize>,
}

impl Retry {
    pub fn make_jitter_fn(&self) -> Arc<dyn Fn(Duration) -> Duration + Send + Sync> {
        if self.jitter == 0f32 {
            Arc::new(move |delay: Duration| delay)
        } else {
            let local_jitter = self.jitter;
            Arc::new(move |delay: Duration| {
                delay.mul_f32(local_jitter.mul_add(rand::rng().random::<f32>() - 0.5, 1.))
            })
        }
    }
}
