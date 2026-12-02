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

//! Each named composition against the store tree the Helm chart renders for
//! the same deployment, and what the named form refuses.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use nativelink_config::cas_server::CasConfig;
use nativelink_error::Error;
use pretty_assertions::assert_eq;
use serde_json::Value;

/// The chart's renders: `nativelink-config/tests/chart_renders`, from the
/// crate (cargo) or the workspace root (Bazel).
fn renders_dir() -> PathBuf {
    let crate_relative = PathBuf::from("tests/chart_renders");
    if crate_relative.exists() {
        crate_relative
    } else {
        PathBuf::from("nativelink-config/tests/chart_renders")
    }
}

/// `text` with each `${NAME}` or `${NAME:-default}` replaced by a fixed
/// value, as the pod's environment would: a number where the chart puts the
/// placeholder in a numeric field, `test-NAME` otherwise.
fn with_environment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let end = start + rest[start..].find('}').expect("a closed placeholder");
        let name = rest[start + 2..end].split(":-").next().unwrap_or_default();
        match name {
            "MAX_INFLIGHT_TASKS" | "PP_CPU" | "PP_DISK_KB" | "PP_MEMORY_KB" | "PP_GPU" => {
                out.push('4');
            }
            _ => {
                out.push_str("test-");
                out.push_str(name);
            }
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

fn load(text: &str) -> Result<CasConfig, Error> {
    CasConfig::try_from_json5_str(&with_environment(text))
}

fn render(name: &str) -> CasConfig {
    let path = renders_dir().join(format!("{name}.json5"));
    let text = fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    load(&text).unwrap_or_else(|err| panic!("{name}: {err:?}"))
}

/// `name`'s tree with every `ref_store` replaced by the tree it names, so two
/// configs that name their helper entries differently still compare. Every
/// provider defaults multipart uploads to 10, which the chart writes out.
fn resolved(config: &CasConfig, name: &str) -> Value {
    fn inline(value: &Value, by_name: &HashMap<&str, Value>, depth: usize) -> Value {
        assert!(depth < 32, "a ref_store cycle");
        match value {
            Value::Object(map) => {
                if let (1, Some(reference)) = (map.len(), map.get("ref_store")) {
                    let target = reference["name"].as_str().unwrap();
                    return inline(&by_name[target], by_name, depth + 1);
                }
                Value::Object(
                    map.iter()
                        .map(|(key, value)| {
                            let value = if key == "multipart_max_concurrent_uploads"
                                && value == &Value::from(10)
                            {
                                Value::Null
                            } else {
                                inline(value, by_name, depth)
                            };
                            (key.clone(), value)
                        })
                        .collect(),
                )
            }
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| inline(item, by_name, depth))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    let by_name: HashMap<&str, Value> = config
        .stores
        .iter()
        .map(|store| {
            (
                store.name.as_str(),
                serde_json::to_value(&store.spec).unwrap(),
            )
        })
        .collect();
    inline(
        by_name
            .get(name)
            .unwrap_or_else(|| panic!("no store {name}")),
        &by_name,
        0,
    )
}

const REDIS: &str = r#"
    { name: "AC_REDIS_STORE", redis_store: { addresses: ["${REDIS_AC_SLOW_STORE_URL}"],
      max_client_permits: 500, connection_pool_size: 3, command_timeout_ms: 10000, connection_timeout_ms: 3000,
      mode: "sentinel" } },
    { name: "CAS_REDIS_STORE", redis_store: { addresses: ["${REDIS_CAS_SLOW_STORE_URL}"],
      max_client_permits: 500, connection_pool_size: 3, command_timeout_ms: 10000, connection_timeout_ms: 3000,
      mode: "sentinel" } },"#;
const MEMORY: &str = r#"memory: { max_bytes: "1gb", evict_bytes: "200mb", max_count: 100000, max_blob_bytes: "16mb" },"#;
const MEMORY_NO_BYPASS: &str =
    r#"memory: { max_bytes: "1gb", evict_bytes: "200mb", max_count: 100000 },"#;
const DISK: &str = r#"disk: { path: "/tmp/nativelink/data", max_bytes: "8gb", evict_bytes: "2gb", max_concurrent_writes: 50 },"#;
const SMALL_BLOBS: &str = r#"small_blobs: { store: "CAS_REDIS_STORE", max_size: "4M" },"#;
const EXISTENCE: &str = "existence_cache: { max_count: 322122 },";
const NO_EXISTENCE: &str = "existence_cache: { enabled: false },";
const AC_MEMORY: &str =
    r#"memory: { max_bytes: "100mb", evict_bytes: "20mb", max_count: 150000 },"#;

fn aws(prefix: &str, shards: &str) -> String {
    format!(
        r#"{{ provider: "aws", region: "${{NATIVE_LINK_AWS_REGION:-us-east-1}}",
             bucket: "${{NATIVE_LINK_AWS_S3_CAS_BUCKET:-not_set}}", key_prefix: "{prefix}" {shards} }}"#
    )
}

fn gcs(prefix: &str, shards: &str) -> String {
    format!(
        r#"{{ provider: "gcs", bucket: "${{NATIVE_LINK_GCS_BUCKET}}", key_prefix: "{prefix}" {shards} }}"#
    )
}

fn azure(prefix: &str, shards: &str) -> String {
    format!(
        r#"{{ provider: "azure", account_name: "${{AZURE_STORAGE_ACCOUNT}}",
             container: "${{AZURE_STORAGE_CONTAINER}}", key_prefix: "{prefix}" {shards} }}"#
    )
}

fn oci(prefix: &str, shards: &str) -> String {
    format!(
        r#"{{ provider: "oci", namespace: "${{OCI_NAMESPACE}}", region: "${{OCI_REGION}}",
             bucket: "${{OCI_BUCKET}}", key_prefix: "{prefix}" {shards} }}"#
    )
}

fn named(compositions: &str) -> CasConfig {
    load(&format!(
        "{{ stores: [{REDIS}], compositions: [{compositions}], servers: [] }}"
    ))
    .unwrap_or_else(|err| panic!("{err:?}"))
}

/// The named CAS (and AC, when the chart's maps) against the chart's.
fn assert_maps(render_name: &str, cas: &str, ac: Option<&str>) {
    let chart = render(render_name);
    let ac_entry = ac.map(|ac| format!(r#"{{ name: "AC", ac: {{ cas: "CAS", {ac} }} }},"#));
    let named = named(&format!(
        r#"{{ name: "CAS", {cas} }}, {}"#,
        ac_entry.unwrap_or_default()
    ));
    assert_eq!(
        resolved(&chart, "CAS_STORE"),
        resolved(&named, "CAS"),
        "{render_name}: the CAS"
    );
    if ac.is_some() {
        assert_eq!(
            resolved(&chart, "AC_STORE"),
            resolved(&named, "AC"),
            "{render_name}: the AC"
        );
    }
}

#[test]
fn cas_cloud_expands_to_the_chart_tree() {
    let shards = |n: u32| format!(", shards: {n}");
    assert_maps(
        "aws-redis",
        &format!(
            "cas_cloud: {{ object_store: {}, {MEMORY} {DISK} {SMALL_BLOBS} {EXISTENCE} }}",
            aws("cas/", &shards(2))
        ),
        None,
    );
    assert_maps(
        "aws-plain-metrics",
        &format!(
            "cas_cloud: {{ object_store: {}, {MEMORY_NO_BYPASS} {DISK} {NO_EXISTENCE} cache_metrics: true }}",
            aws("cas/", &shards(2))
        ),
        Some(&format!(
            "{AC_MEMORY} object_store: {}, cache_metrics: true",
            aws("ac/", "")
        )),
    );
    assert_maps(
        "gcs-redis-metrics",
        &format!(
            "cas_cloud: {{ object_store: {}, {MEMORY_NO_BYPASS} {DISK} {SMALL_BLOBS} {EXISTENCE} cache_metrics: true }}",
            gcs("cas/", &shards(2))
        ),
        None,
    );
    assert_maps(
        "gcs-plain",
        &format!(
            "cas_cloud: {{ object_store: {}, {MEMORY} {DISK} {EXISTENCE} }}",
            gcs("cas/", &shards(2))
        ),
        Some(&format!("{AC_MEMORY} object_store: {}", gcs("ac/", ""))),
    );
    let azure_limits = ", shards: 4, max_concurrent_reads: 64, adaptive_read_concurrency: true,
        max_concurrent_requests: 256, consider_expired_after_s: 1209600";
    assert_maps(
        "azure-redis-limits",
        &format!(
            "cas_cloud: {{ object_store: {}, {MEMORY} {DISK} {SMALL_BLOBS} {EXISTENCE} cache_metrics: true }}",
            azure("cas/", azure_limits)
        ),
        None,
    );
    assert_maps(
        "azure-plain",
        &format!(
            "cas_cloud: {{ object_store: {}, {MEMORY} {DISK} {NO_EXISTENCE} }}",
            azure("cas/", &shards(4))
        ),
        Some(&format!("{AC_MEMORY} object_store: {}", azure("ac/", ""))),
    );
    assert_maps(
        "oci-redis",
        &format!(
            "cas_cloud: {{ object_store: {}, {MEMORY} {DISK} {SMALL_BLOBS} {EXISTENCE} }}",
            oci("cas/", &shards(2))
        ),
        None,
    );
    assert_maps(
        "oci-plain-metrics",
        &format!(
            "cas_cloud: {{ object_store: {}, {MEMORY} {DISK} {EXISTENCE} cache_metrics: true }}",
            oci("cas/", &shards(2))
        ),
        Some(&format!(
            "{AC_MEMORY} object_store: {}, cache_metrics: true",
            oci("ac/", "")
        )),
    );
    assert_maps(
        "azure-compression-raw",
        &format!(
            r#"cas_cloud: {{ object_store: {}, {MEMORY} {DISK} {SMALL_BLOBS} {EXISTENCE}
                compression: {{ key_prefix: "cas-lz4/", read_raw: true }} }}"#,
            azure("cas/", &shards(4))
        ),
        None,
    );
    assert_maps(
        "aws-compression",
        &format!(
            r#"cas_cloud: {{ object_store: {}, {MEMORY} {DISK} {EXISTENCE}
                compression: {{ key_prefix: "cas-lz4/" }} }}"#,
            aws("cas/", &shards(2))
        ),
        Some(&format!("{AC_MEMORY} object_store: {}", aws("ac/", ""))),
    );
}

#[test]
fn cas_local_expands_to_the_chart_tree() {
    let ac = r#"memory: { max_bytes: "100mb", evict_bytes: "20mb", max_count: 150000 },
        disk: { path: "/tmp/nativelink/data", max_bytes: "1gb", evict_bytes: "200mb" }"#;
    let content = r#"content: { max_bytes: "16gb", evict_bytes: "4gb" }"#;
    assert_maps(
        "filesystem-metrics",
        &format!("cas_local: {{ {MEMORY} {DISK} {content}, cache_metrics: true }}"),
        Some(&format!("{ac}, cache_metrics: true")),
    );
    assert_maps(
        "filesystem-plain",
        &format!("cas_local: {{ {MEMORY_NO_BYPASS} {DISK} {content} }}"),
        Some(ac),
    );
}

#[test]
fn worker_cache_expands_to_the_chart_tree() {
    let cas = |endpoints: &str| {
        format!(
            r#"{{ name: "WORKER", worker_cache: {{
                 disk: {{ path: "/tmp/nativelink", max_bytes: "20G", evict_bytes: "2G" }},
                 cas: {{ endpoints: [{endpoints}], connections_per_endpoint: 5, rpc_timeout_s: 1200,
                        retry: {{ max_retries: 8, delay: 0.3, jitter: 0.5 }} }} }} }}"#
        )
    };
    for (render_name, endpoints) in [
        (
            "worker-grpc",
            r#""grpc://${CAS_ENDPOINT:-127.0.0.1}:50051""#,
        ),
        (
            "worker-sharded",
            r#""grpc://t-nativelink-cas-0:50051", "grpc://t-nativelink-cas-1:50051",
               "grpc://t-nativelink-cas-2:50051""#,
        ),
    ] {
        let chart = render(render_name);
        let named = named(&cas(endpoints));
        assert_eq!(
            resolved(&chart, "WORKER_FAST_SLOW_STORE"),
            resolved(&named, "WORKER"),
            "{render_name}: the cache"
        );
        // What the chart's worker names as its historical results store.
        assert_eq!(
            resolved(&chart, "CAS_STORE"),
            resolved(&named, "WORKER.cas"),
            "{render_name}: the CAS it reads through"
        );
    }
}

#[test]
fn the_shard_set_is_one_entry_both_sides_of_the_small_blob_split_share() {
    let config = named(&format!(
        r#"{{ name: "CAS", cas_cloud: {{ object_store: {}, {DISK} {SMALL_BLOBS} }} }}"#,
        aws("cas/", ", shards: 2")
    ));
    let verified = serde_json::to_string(
        &config
            .stores
            .iter()
            .find(|store| store.name == "CAS.verified")
            .unwrap()
            .spec,
    )
    .unwrap();
    assert_eq!(verified.matches(r#""name":"CAS.objects""#).count(), 2);
    assert_eq!(
        config
            .stores
            .iter()
            .filter(|store| store.name == "CAS.objects")
            .count(),
        1
    );
}

#[test]
fn the_smallest_cas_cloud_is_a_verified_disk_over_one_store_with_a_derived_ttl() {
    let config = named(&format!(
        r#"{{ name: "CAS", cas_cloud: {{ object_store: {},
             disk: {{ path: "/d", max_bytes: "10gb" }} }} }}"#,
        azure("cas/", ", consider_expired_after_s: 3600")
    ));
    let tree = resolved(&config, "CAS");
    let cache = &tree["existence_cache"];
    assert_eq!(cache["eviction_policy"]["max_count"], 10_000_000);
    // A tenth of the expiry, by the existence cache bound.
    assert_eq!(cache["eviction_policy"]["max_seconds"], 360);
    let fast_slow = &cache["backend"]["verify"]["backend"]["fast_slow"];
    // A tenth of max_bytes when evict_bytes is unset.
    assert_eq!(
        fast_slow["fast"]["filesystem"]["eviction_policy"]["evict_bytes"],
        1_000_000_000
    );
    let store = &fast_slow["slow"]["experimental_cloud_object_store"];
    assert_eq!(store["key_prefix"], "cas/");
    assert_eq!(store["retry"]["max_retries"], 6);
}

fn refused(compositions: &str, expected: &str) {
    let err = load(&format!(
        "{{ stores: [{REDIS} {{ name: \"MEM\", memory: {{}} }}], compositions: [{compositions}], servers: [] }}"
    ))
    .expect_err(compositions);
    let message = format!("{err:?}");
    assert!(message.contains(expected), "{message}");
}

fn cas_cloud_with(object_store: &str, rest: &str) -> String {
    format!(r#"{{ name: "CAS", cas_cloud: {{ object_store: {object_store}, {DISK} {rest} }} }}"#)
}

#[test]
fn named_compositions_refuse_what_the_named_form_does_not_allow() {
    // A field the provider ignores, per provider; and the throttle settings.
    refused(
        &cas_cloud_with(&aws("cas/", ", max_concurrent_reads: 8"), ""),
        "does not read max_concurrent_reads",
    );
    refused(
        &cas_cloud_with(&gcs("cas/", ", disable_http2: true"), ""),
        "does not read disable_http2",
    );
    refused(
        &cas_cloud_with(
            r#"{ provider: "ontap", endpoint: "https://e", vserver_name: "v", bucket: "b",
                 key_prefix: "cas/", insecure_allow_http: true }"#,
            "",
        ),
        "does not read insecure_allow_http",
    );
    refused(
        &cas_cloud_with(&azure("cas/", ", throttle_retry_delay_s: 5"), ""),
        "throttle settings are fixed",
    );
    // An unknown field, a missing prefix, no kind or two.
    refused(
        &cas_cloud_with(&aws("cas/", ""), "colour: 1,"),
        "unknown field",
    );
    refused(
        &cas_cloud_with(r#"{ provider: "aws", region: "r", bucket: "b" }"#, ""),
        "key_prefix is required",
    );
    refused(r#"{ name: "X" }"#, "exactly one of");
    refused(
        &format!(
            r#"{{ name: "X", cas_local: {{ {DISK} content: {{ max_bytes: 1 }} }},
                 ac: {{ cas: "MEM", disk: {{ path: "/a", max_bytes: 10 }} }} }}"#
        ),
        "exactly one of",
    );
    // References of the wrong kind.
    refused(
        &cas_cloud_with(
            &aws("cas/", ""),
            r#"small_blobs: { store: "MEM", max_size: "4M" },"#,
        ),
        "is not a redis_store entry",
    );
    refused(
        r#"{ name: "AC", ac: { cas: "NOWHERE", disk: { path: "/a", max_bytes: 10 } } }"#,
        "is not a store or composition",
    );
    // An AC with no durable tier, or two; Redis is never one.
    refused(
        r#"{ name: "AC", ac: { cas: "MEM", redis: "AC_REDIS_STORE" } }"#,
        "exactly one durable tier",
    );
    // Overlapping prefixes in one bucket, the compression prefix included.
    refused(
        &format!(
            r#"{}, {{ name: "AC", ac: {{ cas: "CAS", object_store: {} }} }}"#,
            cas_cloud_with(&aws("cas/", ""), ""),
            aws("cas/ac/", "")
        ),
        "overlapping key prefixes",
    );
    refused(
        &cas_cloud_with(
            &aws("cas/", ""),
            r#"compression: { key_prefix: "cas/lz4/" },"#,
        ),
        "overlapping key prefixes",
    );
    // Sizes out of order.
    refused(
        r#"{ name: "C", cas_local: { disk: { path: "/d", max_bytes: 0 }, content: { max_bytes: 1 } } }"#,
        "disk.max_bytes must not be 0",
    );
    refused(
        r#"{ name: "C", cas_local: { disk: { path: "/d", max_bytes: 10, evict_bytes: 10 }, content: { max_bytes: 1 } } }"#,
        "evict_bytes must be below max_bytes",
    );
    refused(
        &cas_cloud_with(
            &aws("cas/", ""),
            "memory: { max_bytes: 10, max_blob_bytes: 11 },",
        ),
        "max_blob_bytes must not be above",
    );
    refused(
        &cas_cloud_with(
            &aws("cas/", ""),
            r#"small_blobs: { store: "CAS_REDIS_STORE", max_size: "1gb" },"#,
        ),
        "at most 512 MiB",
    );
    refused(
        &cas_cloud_with(&aws("cas/", ", shards: 0"), ""),
        "shards must not be 0",
    );
    refused(
        r#"{ name: "W", worker_cache: { disk: { path: "/w", max_bytes: 10 }, cas: { endpoints: [] } } }"#,
        "endpoints must not be empty",
    );
    // Names: a duplicate, and a store named like a generated helper.
    refused(
        r#"{ name: "MEM", cas_local: { disk: { path: "/d", max_bytes: 10 }, content: { max_bytes: 1 } } }"#,
        "already a store",
    );
}

#[test]
fn a_store_named_like_a_generated_helper_is_refused_only_beside_its_composition() {
    let local = r#"{ name: "CAS", cas_local: { disk: { path: "/d", max_bytes: 10 }, content: { max_bytes: 1 } } }"#;
    let err = load(&format!(
        r#"{{ stores: [{{ name: "CAS.verified", memory: {{}} }}], compositions: [{local}], servers: [] }}"#
    ))
    .unwrap_err();
    assert!(
        format!("{err:?}").contains("has the name of an entry composition 'CAS' generates"),
        "{err:?}"
    );
    // A dotted name of the user's own loads, as it always has.
    load(r#"{ stores: [{ name: "cas.main", memory: {} }], servers: [] }"#).unwrap();
    load(&format!(
        r#"{{ stores: [{{ name: "cas.main", memory: {{}} }}], compositions: [{local}], servers: [] }}"#
    ))
    .unwrap();
}

#[test]
fn a_stray_key_before_the_store_kind_still_loads() {
    let config =
        load(r#"{ stores: [{ name: "X", ac: { cas: "Y" }, memory: {} }], servers: [] }"#).unwrap();
    assert!(
        serde_json::to_string(&config.stores[0].spec)
            .unwrap()
            .starts_with(r#"{"memory""#)
    );
}

const LOCAL_CAS: &str = r#"{ name: "CAS", cas_local: { disk: { path: "/d", max_bytes: 10 },
                                                       content: { max_bytes: 10 } } }"#;

#[test]
fn an_ac_puts_redis_between_its_memory_and_its_durable_tier() {
    let config = load(&format!(
        r#"{{ servers: [],
             stores: [{REDIS}
               {{ name: "EXPECTED", completeness_checking: {{
                   backend: {{ fast_slow: {{
                     fast: {{ memory: {{ eviction_policy: {{ max_bytes: 100, evict_bytes: 10 }} }} }},
                     slow: {{ fast_slow: {{
                       fast: {{ ref_store: {{ name: "AC_REDIS_STORE" }} }},
                       slow: {{ experimental_cloud_object_store: {{ provider: "gcs", bucket: "b",
                         key_prefix: "ac/", retry: {{ max_retries: 6, delay: 0.3, jitter: 0.5 }} }} }} }} }} }} }},
                   cas_store: {{ ref_store: {{ name: "CAS" }} }} }} }}],
             compositions: [{LOCAL_CAS},
               {{ name: "AC", ac: {{ cas: "CAS", memory: {{ max_bytes: 100 }}, redis: "AC_REDIS_STORE",
                  object_store: {{ provider: "gcs", bucket: "b", key_prefix: "ac/" }} }} }}] }}"#
    ))
    .unwrap();
    assert_eq!(resolved(&config, "AC"), resolved(&config, "EXPECTED"));
}

#[test]
fn the_named_form_refuses_more_of_what_it_does_not_allow() {
    // Both durable tiers on one AC.
    refused(
        &format!(
            r#"{LOCAL_CAS}, {{ name: "AC", ac: {{ cas: "CAS", disk: {{ path: "/a", max_bytes: 10 }},
                 object_store: {} }} }}"#,
            gcs("ac/", "")
        ),
        "exactly one durable tier",
    );
    // A memory bypass on an AC.
    refused(
        &format!(
            r#"{LOCAL_CAS}, {{ name: "AC", ac: {{ cas: "CAS", memory: {{ max_bytes: 10, max_blob_bytes: 5 }},
                 disk: {{ path: "/a", max_bytes: 10 }} }} }}"#
        ),
        "memory.max_blob_bytes is for a CAS",
    );
    // Small blobs of no size, and one byte over Redis's limit.
    refused(
        &cas_cloud_with(
            &aws("cas/", ""),
            r#"small_blobs: { store: "CAS_REDIS_STORE", max_size: 0 },"#,
        ),
        "must be above 0",
    );
    refused(
        &cas_cloud_with(
            &aws("cas/", ""),
            r#"small_blobs: { store: "CAS_REDIS_STORE", max_size: 536870913 },"#,
        ),
        "at most 512 MiB",
    );
}

#[test]
fn the_named_form_accepts_its_boundaries() {
    // Exactly Redis's limit, and a bypass at the whole memory tier.
    named(&cas_cloud_with(
        &aws("cas/", ""),
        r#"small_blobs: { store: "CAS_REDIS_STORE", max_size: 536870912 },
           memory: { max_bytes: 100, max_blob_bytes: 100 },"#,
    ));
}

#[test]
fn a_worker_cache_retries_the_cas_as_the_chart_does_when_unset() {
    let config = named(
        r#"{ name: "WORKER", worker_cache: { disk: { path: "/w", max_bytes: 10 },
             cas: { endpoints: ["grpc://cas:50051"] } } }"#,
    );
    let retry = &resolved(&config, "WORKER.cas")["grpc"]["retry"];
    assert_eq!(
        (&retry["max_retries"], &retry["delay"], &retry["jitter"]),
        (
            &Value::from(8),
            &Value::from(0.3_f32),
            &Value::from(0.5_f32)
        )
    );
}

#[test]
fn a_dotted_composition_name_loads() {
    named(
        r#"{ name: "cas.main", cas_local: { disk: { path: "/d", max_bytes: 10 }, content: { max_bytes: 10 } } }"#,
    );
}

#[test]
fn an_object_store_retry_is_kept_as_written_and_unset_is_the_constant() {
    let retry_of = |retry: &str| {
        let config = named(&format!(
            r#"{{ name: "CAS", cas_cloud: {{ object_store: {{ provider: "gcs", bucket: "b",
                 key_prefix: "cas/" {retry} }}, {DISK} existence_cache: {{ enabled: false }} }} }}"#
        ));
        resolved(&config, "CAS")["verify"]["backend"]["fast_slow"]["slow"]
            ["experimental_cloud_object_store"]["retry"]
            .clone()
    };
    // Zero retries is one attempt, as on the free tree.
    let none = retry_of(", retry: { max_retries: 0 }");
    assert_eq!(none["max_retries"], 0);
    let written = retry_of(r#", retry: { max_retries: 0, retry_on_errors: ["Unavailable"] }"#);
    assert_eq!(written["max_retries"], 0);
    assert_eq!(
        written["retry_on_errors"],
        serde_json::json!(["Unavailable"])
    );
    let unset = retry_of("");
    assert_eq!(
        (&unset["max_retries"], &unset["delay"], &unset["jitter"]),
        (
            &Value::from(6),
            &Value::from(0.3_f32),
            &Value::from(0.5_f32)
        )
    );
}

#[test]
fn an_ac_cannot_check_completeness_against_itself() {
    refused(
        r#"{ name: "AC", ac: { cas: "AC", disk: { path: "/a", max_bytes: 10 } } }"#,
        "cas must name another store",
    );
}

#[test]
fn admission_keys_default_to_derived_and_refuse_a_pool_too_small_for_one_upload() {
    let global = |fields: &str| {
        format!("{{ stores: [], servers: [], global: {{ max_open_files: 64{fields} }} }}")
    };
    let config = load(&global("")).unwrap();
    let defaults = config.global.unwrap();
    assert_eq!(defaults.object_store_max_requests, 0);
    assert_eq!(defaults.transfer_budget_bytes, 0);

    let config = load(&global(
        r#", object_store_max_requests: 16, transfer_budget_bytes: "2gb""#,
    ))
    .unwrap();
    let set = config.global.unwrap();
    assert_eq!(set.object_store_max_requests, 16);
    assert_eq!(set.transfer_budget_bytes, 2_000_000_000);

    let err = load(&global(", object_store_max_requests: 15")).unwrap_err();
    assert!(
        err.to_string().contains("object_store_max_requests is 15"),
        "{err}"
    );
}

#[test]
fn a_store_reaches_an_object_store_through_its_tree_and_ref_stores() {
    use nativelink_config::cas_server::store_reaches_object_store;
    let config = load(
        r#"{ servers: [], stores: [
            { name: "OBJECTS", experimental_cloud_object_store: { provider: "aws", region: "r", bucket: "b" } },
            { name: "CAS", fast_slow: { fast: { memory: {} }, slow: { ref_store: { name: "OBJECTS" } } } },
            { name: "LOCAL", fast_slow: { fast: { memory: {} }, slow: { memory: {} } } },
            { name: "LOOP", ref_store: { name: "LOOP" } },
        ] }"#,
    )
    .unwrap();
    assert!(store_reaches_object_store(&config.stores, "OBJECTS"));
    assert!(store_reaches_object_store(&config.stores, "CAS"));
    assert!(!store_reaches_object_store(&config.stores, "LOCAL"));
    assert!(!store_reaches_object_store(&config.stores, "LOOP"));
    assert!(!store_reaches_object_store(&config.stores, "MISSING"));
}

/// A Redis is a cache tier, whose health does not decide the process's, only
/// when it is never anything but the fast side over a durable store that
/// takes writes: the chart's CAS small-blob Redis and the named form's, not
/// the chart's AC Redis that is the Action Cache's only home, nor one a role
/// names, nor one whose slow side keeps no copy or takes no writes.
#[test]
fn only_a_redis_over_a_durable_copy_is_a_cache_tier() {
    let cas_redis = std::collections::HashSet::from(["CAS_REDIS_STORE".to_string()]);
    assert_eq!(render("aws-redis").cache_tier_stores(), cas_redis);
    let composed = named(&format!(
        r#"{{ name: "CAS", cas_cloud: {{ object_store: {}, {DISK} {SMALL_BLOBS} }} }}"#,
        aws("cas/", "")
    ));
    assert_eq!(composed.cache_tier_stores(), cas_redis);

    let over = |slow: &str, cas_store: &str| {
        load(&format!(
            r#"{{ experimental_tree: true, stores: [{REDIS}
                {{ name: "CAS", fast_slow: {{ fast: {{ ref_store: {{ name: "CAS_REDIS_STORE" }} }}, {slow} }} }} ],
              servers: [{{ listener: {{ http: {{ socket_address: "0.0.0.0:0" }} }},
                services: {{ cas: [{{ cas_store: "{cas_store}" }}] }} }}] }}"#
        ))
        .unwrap_or_else(|err| panic!("{err:?}"))
        .cache_tier_stores()
    };
    let objects = format!(
        "slow: {{ experimental_cloud_object_store: {} }}",
        aws("cas/", "")
    );
    assert_eq!(over(&objects, "CAS"), cas_redis);
    assert!(over(&objects, "CAS_REDIS_STORE").is_empty());
    assert!(over("slow: { noop: {} }", "CAS").is_empty());
    assert!(over(&format!("{objects}, slow_direction: \"read_only\""), "CAS").is_empty());
}
