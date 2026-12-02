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

//! Every configuration in the repository that declares stores, and every
//! store config the Helm chart renders, loads as before: the same entries
//! with the same trees.

use std::fs;
use std::path::{Path, PathBuf};

use nativelink_config::cas_server::CasConfig;
use pretty_assertions::assert_eq;
use serde_json::Value;

/// Each configuration file in the repository with a `stores` list.
const CONFIGS: [&str; 35] = [
    "deployment-examples/docker-compose/cas-server-multi-worker.json5",
    "deployment-examples/docker-compose/local-storage-cas.json5",
    "deployment-examples/docker-compose/scheduler-multi-worker.json5",
    "deployment-examples/docker-compose/scheduler.json5",
    "deployment-examples/docker-compose/test-multi-worker-simple.json5",
    "deployment-examples/docker-compose/worker-shared-cas.json5",
    "deployment-examples/docker-compose/worker.json5",
    "integration_tests/buck2/buck2_cas.json5",
    "integration_tests/buildstream/buildstream_cas.json5",
    "integration_tests/mongo/mongo.json5",
    "kubernetes/components/worker/worker.json5",
    "kubernetes/nativelink/nativelink-config.json5",
    "nativelink-config/examples/advanced_http.json5",
    "nativelink-config/examples/azure_blob_backend.json5",
    "nativelink-config/examples/basic_cas.json5",
    "nativelink-config/examples/chunking_cas.json5",
    "nativelink-config/examples/ci_cache_and_schedulers.json5",
    "nativelink-config/examples/ci_single_use_workers.json5",
    "nativelink-config/examples/filesystem_cas.json5",
    "nativelink-config/examples/gcs_backend.json5",
    "nativelink-config/examples/legacy_service_config.json5",
    "nativelink-config/examples/local_rbe_self_test.json5",
    "nativelink-config/examples/mongo.json5",
    "nativelink-config/examples/oci_backend.json5",
    "nativelink-config/examples/ontap_backend.json5",
    "nativelink-config/examples/r2_backend.json5",
    "nativelink-config/examples/redis.json5",
    "nativelink-config/examples/s3_backend_with_local_fast_cas.json5",
    "nativelink-config/examples/s3_compatible_backend.json5",
    "nativelink-config/examples/scheduler_match_logging_disable.json5",
    "nativelink-config/examples/stores-config.json5",
    "nativelink-config/examples/tmpfs-worker.json5",
    "nativelink-config/examples/worker_with_redis_scheduler.json5",
    "nativelink-config/tests/duplicate_servers.json5",
    "toolchain-examples/nativelink-config.json5",
];

/// A configuration refused today, with what refuses it; still refused so.
const REFUSED: (&str, &str) = (
    "nativelink-config/tests/duplicate_servers.json5",
    "CAS and AC use the same store",
);

/// Outside Bazel's view (`.bazelignore`); cargo loads it.
const BAZEL_IGNORED: &str = "toolchain-examples/nativelink-config.json5";

/// The repository root, seen from the crate (cargo) or the workspace root
/// (Bazel).
fn root() -> PathBuf {
    if Path::new("nativelink-config").exists() {
        PathBuf::from(".")
    } else {
        PathBuf::from("..")
    }
}

/// `text` with each `${NAME}` that has no default filled in, as a pod's
/// environment would. A placeholder with a default is left to the loader.
fn with_environment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let end = start + rest[start..].find('}').expect("a closed placeholder");
        let placeholder = &rest[start..=end];
        if placeholder.contains(":-") {
            out.push_str(placeholder);
        } else if matches!(
            &placeholder[2..placeholder.len() - 1],
            "MAX_INFLIGHT_TASKS" | "PP_CPU" | "PP_DISK_KB" | "PP_MEMORY_KB" | "PP_GPU"
        ) {
            out.push('4');
        } else {
            out.push_str("test-");
            out.push_str(&placeholder[2..placeholder.len() - 1]);
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// `value` without the two settings the existing load passes fill in: a
/// CAS gRPC store's zstd switch, and an existence cache's TTL, which the
/// pass bounds by the object expiry and, for a cache with no policy, gives
/// a policy holding only that TTL. `cache_body` is whether `value` is the
/// body of an `existence_cache`.
fn without_pass_settings(value: &Value, cache_body: bool) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != "experimental_remote_cache_compression")
                .map(|(key, value)| {
                    let value = if cache_body && key.as_str() == "eviction_policy" {
                        ttl_removed(value)
                    } else {
                        without_pass_settings(value, key.as_str() == "existence_cache")
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| without_pass_settings(item, false))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// An existence cache's policy without its TTL; one that held nothing else
/// is no policy.
fn ttl_removed(policy: &Value) -> Value {
    let Some(map) = policy.as_object() else {
        return policy.clone();
    };
    let rest: serde_json::Map<String, Value> = map
        .iter()
        .filter(|(key, _)| key.as_str() != "max_seconds")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if rest.values().all(|value| value == &Value::from(0)) {
        Value::Null
    } else {
        Value::Object(rest)
    }
}

/// Loads `path` and checks loading keeps exactly the entries it declares,
/// with the trees it declares.
fn loads_unchanged(path: &Path) {
    let text = with_environment(
        &fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display())),
    );
    let declared: CasConfig =
        serde_json5::from_str(&text).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let loaded = CasConfig::try_from_json5_str(&text)
        .unwrap_or_else(|err| panic!("{}: {err:?}", path.display()));
    let trees = |config: &CasConfig| {
        config
            .stores
            .iter()
            .map(|store| {
                (
                    store.name.clone(),
                    without_pass_settings(&serde_json::to_value(&store.spec).unwrap(), false),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(trees(&loaded), trees(&declared), "{}", path.display());
}

/// The `.json5` files under `dir` whose text has a `stores` list.
fn configs_under(dir: &Path, recurse: bool, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if recurse {
                configs_under(&path, recurse, found);
            }
        } else if path.extension().is_some_and(|ext| ext == "json5")
            && fs::read_to_string(&path)
                .is_ok_and(|text| text.contains("stores:") || text.contains("\"stores\""))
        {
            found.push(path);
        }
    }
}

#[test]
fn every_example_config_loads_unchanged() {
    let root = root();
    let mut found = Vec::new();
    for dir in [
        "deployment-examples",
        "integration_tests",
        "kubernetes",
        "toolchain-examples",
        "nativelink-config/examples",
    ] {
        configs_under(&root.join(dir), true, &mut found);
    }
    configs_under(&root.join("nativelink-config/tests"), false, &mut found);
    let mut found: Vec<String> = found
        .iter()
        .map(|path| {
            path.strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    found.sort();
    let expected: Vec<String> = CONFIGS
        .iter()
        .filter(|config| **config != BAZEL_IGNORED || root.join(config).exists())
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        found, expected,
        "a new config with stores belongs in CONFIGS"
    );
    for config in &expected {
        if config == REFUSED.0 {
            let text = fs::read_to_string(root.join(config)).unwrap();
            let err = CasConfig::try_from_json5_str(&text).unwrap_err();
            assert!(format!("{err:?}").contains(REFUSED.1), "{err:?}");
        } else {
            loads_unchanged(&root.join(config));
        }
    }
}

#[test]
fn every_chart_render_loads_unchanged() {
    let dir = root().join("nativelink-config/tests/chart_renders");
    let mut renders = Vec::new();
    configs_under(&dir, false, &mut renders);
    assert_eq!(renders.len(), 16, "{renders:?}");
    for render in &renders {
        loads_unchanged(render);
    }
}

/// Hand-composed examples that could move to a named composition, and so
/// keep the warning that says so.
const MAY_MOVE: [&str; 3] = [
    "deployment-examples/docker-compose/worker-shared-cas.json5",
    "nativelink-config/examples/ci_single_use_workers.json5",
    "nativelink-config/examples/legacy_service_config.json5",
];

/// Every other example that composes stores by hand shows a feature no named
/// composition offers, and says so with `experimental_tree`.
#[test]
fn a_hand_composed_example_sets_experimental_tree_unless_it_may_move() {
    const WRAPPERS: [&str; 10] = [
        "cache_metrics",
        "completeness_checking",
        "compression",
        "dedup",
        "existence_cache",
        "fast_slow",
        "ontap_s3_existence_cache",
        "shard",
        "size_partitioning",
        "verify",
    ];
    let root = root();
    for config in CONFIGS {
        let path = root.join(config);
        if config == REFUSED.0 || MAY_MOVE.contains(&config) || !path.exists() {
            continue;
        }
        let text = with_environment(&fs::read_to_string(&path).unwrap());
        let declared: CasConfig = serde_json5::from_str(&text).unwrap();
        let hand_composed = declared.stores.iter().any(|store| {
            serde_json::to_value(&store.spec)
                .unwrap()
                .as_object()
                .is_some_and(|spec| spec.keys().any(|kind| WRAPPERS.contains(&kind.as_str())))
        });
        assert!(
            !hand_composed || declared.experimental_tree,
            "{config} composes stores by hand without experimental_tree"
        );
    }
}
