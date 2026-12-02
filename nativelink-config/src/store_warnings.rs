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

//! Warnings about store settings that have no effect, given once at load.
//! None of them refuses a configuration: one that loaded before still loads.

use std::collections::{BTreeMap, BTreeSet};

use tracing::warn;

use crate::cas_server::StoreConfig;
use crate::stores::StoreSpec;

/// Calls `visit` with the name of each entry and every spec in its tree.
fn for_each_spec<'a>(stores: &'a [StoreConfig], mut visit: impl FnMut(&'a str, &'a StoreSpec)) {
    for store in stores {
        let mut pending = vec![&store.spec];
        while let Some(spec) = pending.pop() {
            visit(&store.name, spec);
            pending.extend(spec.children());
        }
    }
}

/// Store names a config's roles name under any of `keys`, at any depth.
fn names_under(value: &serde_json::Value, keys: &[&str], names: &mut BTreeSet<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if keys.contains(&key.as_str())
                    && let Some(name) = value.as_str()
                {
                    names.insert(name.to_string());
                }
                names_under(value, keys, names);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                names_under(item, keys, names);
            }
        }
        _ => {}
    }
}

fn named<'a>(stores: &'a [StoreConfig], name: &str) -> Option<&'a StoreSpec> {
    stores
        .iter()
        .find(|store| store.name == name)
        .map(|store| &store.spec)
}

/// Whether a tree keeps a copy that is neither a cache tier nor a noop.
fn durable(stores: &[StoreConfig], spec: &StoreSpec, seen: &mut BTreeSet<String>) -> bool {
    match spec {
        StoreSpec::RedisStore(_) | StoreSpec::Noop(_) | StoreSpec::Memory(_) => false,
        StoreSpec::RefStore(reference) => {
            seen.insert(reference.name.clone())
                && named(stores, &reference.name).is_some_and(|spec| durable(stores, spec, seen))
        }
        StoreSpec::FastSlow(fast_slow) => durable(stores, &fast_slow.slow, seen),
        StoreSpec::CompletenessChecking(spec) => durable(stores, &spec.backend, seen),
        _ => {
            let children = spec.children();
            children.is_empty()
                || children
                    .into_iter()
                    .any(|child| durable(stores, child, seen))
        }
    }
}

/// Whether a `fast_slow`'s slow side takes its writes and keeps a durable
/// copy of them, so its fast side is only ever a cache.
pub(crate) fn covers_its_fast_side(
    stores: &[StoreConfig],
    fast_slow: &crate::stores::FastSlowSpec,
) -> bool {
    let slow_takes_writes = !matches!(
        fast_slow.slow_direction,
        crate::stores::StoreDirection::ReadOnly | crate::stores::StoreDirection::Get
    );
    slow_takes_writes && durable(stores, &fast_slow.slow, &mut BTreeSet::new())
}

/// The Redis stores a tree reaches, each with whether it sits as the fast
/// side of a `fast_slow` over a durable slow side that takes writes.
fn redis_in<'a>(
    stores: &'a [StoreConfig],
    spec: &'a StoreSpec,
    name: Option<&'a str>,
    covered: bool,
    seen: &mut BTreeSet<String>,
    found: &mut Vec<(Option<&'a str>, &'a crate::stores::RedisSpec, bool)>,
) {
    match spec {
        StoreSpec::RedisStore(redis) => found.push((name, redis, covered)),
        StoreSpec::RefStore(reference) => {
            if seen.insert(reference.name.clone())
                && let Some(spec) = named(stores, &reference.name)
            {
                redis_in(stores, spec, Some(&reference.name), covered, seen, found);
            }
        }
        StoreSpec::FastSlow(fast_slow) => {
            redis_in(
                stores,
                &fast_slow.fast,
                name,
                covered || covers_its_fast_side(stores, fast_slow),
                seen,
                found,
            );
            redis_in(stores, &fast_slow.slow, name, covered, seen, found);
        }
        // The CAS a completeness check reads is a tree of its own; only the
        // values it checks are this one's.
        StoreSpec::CompletenessChecking(spec) => {
            redis_in(stores, &spec.backend, name, covered, seen, found);
        }
        _ => {
            for child in spec.children() {
                redis_in(stores, child, name, covered, seen, found);
            }
        }
    }
}

/// `host:port` of a Redis address, without scheme, credentials or database.
fn server(address: &str) -> &str {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, rest)| rest);
    rest.split('/').next().unwrap_or(rest)
}

/// Warns once at load, never refuses, about Redis kept as more than a cache
/// in the trees of stores the CAS and AC roles name: Redis with no durable
/// copy beside it, an AC cache tier without `key_ttl_s`, and a cache Redis
/// on the same server as a Redis store of record.
pub(crate) fn warn_redis_beyond_a_cache(config: &crate::cas_server::CasConfig) {
    let Ok(roles) = serde_json::to_value((&config.servers, &config.workers, &config.schedulers))
    else {
        return;
    };
    let stores = &config.stores;
    let mut content_roots = BTreeSet::new();
    names_under(
        &roles,
        &["cas_store", "cas_fast_slow_store"],
        &mut content_roots,
    );
    let mut ac_roots = BTreeSet::new();
    names_under(&roles, &["ac_store"], &mut ac_roots);
    let mut record_roots = BTreeSet::new();
    names_under(
        &roles,
        &["redis_store", "snapshot_store", "store"],
        &mut record_roots,
    );

    let mut caches = BTreeMap::new();
    for (root, is_ac) in content_roots
        .iter()
        .map(|root| (root, false))
        .chain(ac_roots.iter().map(|root| (root, true)))
    {
        let Some(spec) = named(stores, root) else {
            continue;
        };
        let mut found = Vec::new();
        redis_in(
            stores,
            spec,
            Some(root),
            false,
            &mut BTreeSet::new(),
            &mut found,
        );
        for (redis_name, redis, covered) in found {
            let redis_name = redis_name.unwrap_or(root);
            if !covered {
                warn!(
                    store = %root,
                    redis = %redis_name,
                    "This store keeps data in Redis with no durable copy, and Redis evicts; put Redis as the fast side of a fast_slow over an object store, filesystem or gRPC store"
                );
            } else if is_ac && redis.key_ttl_s == 0 {
                warn!(
                    store = %root,
                    redis = %redis_name,
                    "The Action Cache's Redis tier has no key_ttl_s, so a result replaced while Redis failed a write is served until evicted; set key_ttl_s"
                );
            }
            caches.insert(redis_name.to_string(), redis);
        }
    }
    let mut record_servers = BTreeMap::new();
    for root in &record_roots {
        if let Some(StoreSpec::RedisStore(redis)) = named(stores, root) {
            for address in &redis.addresses {
                record_servers.insert(server(address).to_string(), root.clone());
            }
        }
    }
    for (cache, redis) in caches {
        for address in &redis.addresses {
            if let Some(record) = record_servers.get(server(address)) {
                warn!(
                    cache = %cache,
                    record = %record,
                    server = %server(address),
                    "A cache Redis shares a server with a Redis store of record; one server has one eviction policy, so give each role its own"
                );
            }
        }
    }
}

/// Marks the filesystem stores with a `max_bytes` in the trees of the stores
/// the CAS and AC roles name, following `ref_store` names, so they keep their
/// volume from filling. Not a worker's `cas_fast_slow_store`: the worker's own
/// disk accounting owns that volume, and under an ephemeral-storage limit the
/// volume's free space is the node's, not the limit's. Warns once for each
/// filesystem store with no `max_bytes`, which never evicts.
pub(crate) fn mark_volume_floor(config: &mut crate::cas_server::CasConfig) {
    let mut roots = BTreeSet::new();
    if let Ok(roles) = serde_json::to_value((&config.servers, &config.workers, &config.schedulers))
    {
        names_under(&roles, &["cas_store", "ac_store"], &mut roots);
    }
    let mut pending: Vec<String> = roots.iter().cloned().collect();
    while let Some(name) = pending.pop() {
        let mut specs: Vec<&StoreSpec> = named(&config.stores, &name).into_iter().collect();
        while let Some(spec) = specs.pop() {
            if let StoreSpec::RefStore(reference) = spec
                && roots.insert(reference.name.clone())
            {
                pending.push(reference.name.clone());
            }
            specs.extend(spec.children());
        }
    }
    let mut unbounded = BTreeSet::new();
    for store in &mut config.stores {
        let in_role = roots.contains(&store.name);
        let mut specs = vec![&mut store.spec];
        while let Some(spec) = specs.pop() {
            if let StoreSpec::Filesystem(filesystem) = &mut *spec {
                if filesystem
                    .eviction_policy
                    .as_ref()
                    .is_none_or(|policy| policy.max_bytes == 0)
                {
                    unbounded.insert(store.name.clone());
                } else if in_role {
                    filesystem.keep_volume_free = true;
                }
            }
            specs.extend(spec.children_mut());
        }
    }
    for store in unbounded {
        warn!(
            store = %store,
            "This filesystem store has no eviction_policy.max_bytes: it never evicts, so its writes fail once its volume is full; set max_bytes"
        );
    }
}

/// Warns once for each object store setting its provider does not read,
/// naming the stores that set it.
pub(crate) fn warn_ignored_object_fields(stores: &[StoreConfig]) {
    let mut ignored: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for_each_spec(stores, |name, spec| {
        let (provider, fields) = match spec {
            StoreSpec::ExperimentalCloudObjectStore(object) => {
                (object.provider(), object.ignored_fields())
            }
            _ => return,
        };
        for field in fields {
            ignored.entry((provider, field)).or_default().insert(name);
        }
    });
    for ((provider, field), stores) in ignored {
        warn!(
            provider,
            field,
            ?stores,
            "This object store setting has no effect: the provider does not read it"
        );
    }
}

/// Warns once for each deprecated store setting that is set, naming the
/// stores that set it. Nothing reads them; they stay in the schema so a
/// configuration that sets them still loads.
pub(crate) fn warn_deprecated_fields(stores: &[StoreConfig]) {
    let mut set: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for_each_spec(stores, |name, spec| {
        let fields = match spec {
            StoreSpec::RedisStore(redis) => vec![
                (
                    "redis_store.connection_pool_size",
                    redis.connection_pool_size != 0,
                ),
                (
                    "redis_store.response_timeout_s",
                    redis.response_timeout_s != 0,
                ),
                (
                    "redis_store.broadcast_channel_capacity",
                    redis.broadcast_channel_capacity != 0,
                ),
            ],
            StoreSpec::ExperimentalMongo(mongo) => vec![(
                "experimental_mongo.max_concurrent_uploads",
                mongo.max_concurrent_uploads != 0,
            )],
            StoreSpec::FastSlow(fast_slow) => vec![(
                "fast_slow.has_slow_write_wait_timeout_s",
                fast_slow.has_slow_write_wait_timeout_s != 0,
            )],
            _ => return,
        };
        for (field, is_set) in fields {
            if is_set {
                set.entry(field).or_default().insert(name);
            }
        }
    });
    for (field, stores) in set {
        warn!(
            field,
            ?stores,
            "This store setting is deprecated and has no effect"
        );
    }
}

/// Warns once, naming each entry of `stores` that composes other stores by
/// hand, unless `experimental_tree` is set. A leaf entry is a building
/// block and is never named; nothing here refuses an entry.
pub(crate) fn warn_free_tree(stores: &[StoreConfig], experimental_tree: bool) {
    if experimental_tree {
        return;
    }
    let trees: Vec<&str> = stores
        .iter()
        .filter(|store| {
            !store.spec.children().is_empty()
                || matches!(store.spec, StoreSpec::OntapS3ExistenceCache(_))
        })
        .map(|store| store.name.as_str())
        .collect();
    if !trees.is_empty() {
        warn!(
            stores = ?trees,
            "These stores are composed by hand and load as before; declare them in compositions, or set experimental_tree to true to keep the tree without this warning"
        );
    }
}

#[cfg(test)]
mod tests {
    use tracing_test::traced_test;

    use crate::cas_server::CasConfig;

    fn load(stores: &str) {
        CasConfig::try_from_json5_str(&format!("{{ stores: [{stores}], servers: [] }}")).unwrap();
    }

    #[test]
    #[traced_test]
    fn a_setting_the_provider_ignores_loads_and_warns_once() {
        load(
            r#"{ name: "A", shard: { stores: [
                 { store: { experimental_cloud_object_store: { provider: "gcs", bucket: "b",
                            max_concurrent_reads: 8, disable_http2: true } }, weight: 1 },
                 { store: { experimental_cloud_object_store: { provider: "gcs", bucket: "b",
                            max_concurrent_reads: 8 } }, weight: 1 } ] } },
               { name: "B", experimental_cloud_object_store: { provider: "aws", region: "r",
                 bucket: "b", disable_http2: true, throttle_retry_delay_s: 5 } }"#,
        );
        assert!(logs_contain(
            r#"provider="gcs" field="max_concurrent_reads" stores={"A"}"#
        ));
        assert!(logs_contain(
            r#"provider="gcs" field="disable_http2" stores={"A"}"#
        ));
        assert!(logs_contain(
            r#"provider="aws" field="throttle_retry_delay_s" stores={"B"}"#
        ));
        logs_assert(|lines| {
            let gcs_reads = lines
                .iter()
                .filter(|line| line.contains(r#"field="max_concurrent_reads""#))
                .count();
            (gcs_reads == 1)
                .then_some(())
                .ok_or_else(|| format!("{gcs_reads} warnings for one setting"))
        });
        // The S3 client reads the HTTP switches.
        assert!(!logs_contain(r#"provider="aws" field="disable_http2""#));
    }

    #[test]
    #[traced_test]
    fn settings_the_provider_reads_or_left_at_their_default_do_not_warn() {
        load(
            r#"{ name: "A", experimental_cloud_object_store: { provider: "azure",
                 account_name: "a", container: "c", max_concurrent_reads: 8,
                 max_concurrent_requests: 16, throttle_retry_delay_s: 5 } },
               { name: "B", experimental_cloud_object_store: { provider: "gcs", bucket: "b",
                 throttle_retry_delay_s: 2.0, min_concurrent_reads: 4 } }"#,
        );
        assert!(!logs_contain("has no effect"));
    }

    #[test]
    #[traced_test]
    fn deprecated_fields_load_and_warn_once() {
        let redis = |name: &str| {
            format!(
                r#"{{ name: "{name}", redis_store: {{ addresses: ["redis://r"],
                     connection_pool_size: 10, response_timeout_s: 5,
                     broadcast_channel_capacity: 4 }} }}"#
            )
        };
        load(&format!(
            r#"{}, {},
               {{ name: "M", experimental_mongo: {{ connection_string: "mongodb://m",
                  max_concurrent_uploads: 8 }} }},
               {{ name: "F", fast_slow: {{ fast: {{ memory: {{}} }}, slow: {{ memory: {{}} }},
                  has_slow_write_wait_timeout_s: 30 }} }}"#,
            redis("R1"),
            redis("R2"),
        ));
        for field in [
            "redis_store.connection_pool_size",
            "redis_store.response_timeout_s",
            "redis_store.broadcast_channel_capacity",
        ] {
            assert!(logs_contain(&format!(
                r#"field="{field}" stores={{"R1", "R2"}}"#
            )));
        }
        assert!(logs_contain(
            r#"field="experimental_mongo.max_concurrent_uploads" stores={"M"}"#
        ));
        assert!(logs_contain(
            r#"field="fast_slow.has_slow_write_wait_timeout_s" stores={"F"}"#
        ));
        logs_assert(|lines| {
            let warnings = lines
                .iter()
                .filter(|line| line.contains("deprecated and has no effect"))
                .count();
            (warnings == 5)
                .then_some(())
                .ok_or_else(|| format!("{warnings} warnings for five settings"))
        });
    }

    #[test]
    #[traced_test]
    fn deprecated_fields_left_unset_do_not_warn() {
        load(
            r#"{ name: "R", redis_store: { addresses: ["redis://r"] } },
               { name: "F", fast_slow: { fast: { memory: {} }, slow: { memory: {} } } }"#,
        );
        assert!(!logs_contain("deprecated and has no effect"));
    }

    #[test]
    #[traced_test]
    fn a_hand_composed_tree_loads_and_warns_once_naming_it() {
        load(
            r#"{ name: "LEAF", memory: {} },
               { name: "TREE", fast_slow: { fast: { ref_store: { name: "NOWHERE" } },
                                            slow: { ref_store: { name: "LEAF" } } } },
               { name: "OTHER", verify: { backend: { memory: {} }, verify_size: true } }"#,
        );
        assert!(logs_contain(r#"stores=["TREE", "OTHER"]"#));
        logs_assert(|lines| {
            let warnings = lines
                .iter()
                .filter(|line| line.contains("composed by hand"))
                .count();
            (warnings == 1)
                .then_some(())
                .ok_or_else(|| format!("{warnings} warnings for one config"))
        });
    }

    #[test]
    #[traced_test]
    fn experimental_tree_keeps_the_tree_without_the_warning() {
        CasConfig::try_from_json5_str(
            r#"{ experimental_tree: true, servers: [],
                 stores: [{ name: "TREE", fast_slow: { fast: { memory: {} }, slow: { memory: {} } } }] }"#,
        )
        .unwrap();
        assert!(!logs_contain("composed by hand"));
    }

    #[test]
    #[traced_test]
    fn leaves_and_compositions_are_not_hand_composed() {
        CasConfig::try_from_json5_str(
            r#"{ servers: [], stores: [{ name: "R", ref_store: { name: "NOWHERE" } }],
                 compositions: [{ name: "C", cas_local: { disk: { path: "/d", max_bytes: 10 },
                                                          content: { max_bytes: 10 } } }] }"#,
        )
        .unwrap();
        assert!(!logs_contain("composed by hand"));
    }

    #[test]
    #[traced_test]
    fn the_ontap_existence_cache_reads_its_http_switches() {
        // Its own S3 client is built from the shared settings, the switches
        // included.
        load(
            r#"{ name: "A", ontap_s3_existence_cache: {
                 backend: { endpoint: "https://e", vserver_name: "v", bucket: "b",
                            insecure_allow_http: true, disable_http2: true },
                 index_path: "/tmp/index.json", sync_interval_seconds: 60 } }"#,
        );
        assert!(!logs_contain("has no effect"));
    }

    const REDIS_AC: &str =
        r#"{ name: "AC_REDIS", redis_store: { addresses: ["redis://cache:6379/3"] } }"#;
    const OBJECTS: &str = r#"{ name: "OBJECTS", experimental_cloud_object_store: { provider: "aws", region: "r", bucket: "b" } }"#;

    fn load_with_roles(stores: &str, services: &str) {
        CasConfig::try_from_json5_str(&format!(
            "{{ stores: [{stores}], servers: [{{ listener: {{ http: {{ socket_address: \"0.0.0.0:50051\" }} }}, services: {{ {services} }} }}] }}"
        ))
        .unwrap();
    }

    #[test]
    #[traced_test]
    fn redis_with_no_durable_copy_is_named_at_load() {
        // Today's chart AC with Redis on: Redis is the slow side.
        load_with_roles(
            &format!(
                r#"{REDIS_AC}, {{ name: "AC", fast_slow: {{ fast: {{ memory: {{}} }}, slow: {{ ref_store: {{ name: "AC_REDIS" }} }} }} }}"#
            ),
            r#"ac: [{ instance_name: "main", ac_store: "AC" }]"#,
        );
        assert!(logs_contain("keeps data in Redis with no durable copy"));
        assert!(logs_contain("redis=AC_REDIS"));
    }

    #[test]
    #[traced_test]
    fn redis_over_a_slow_side_that_takes_no_writes_is_not_a_cache() {
        load_with_roles(
            &format!(
                r#"{REDIS_AC}, {OBJECTS}, {{ name: "AC", fast_slow: {{ fast: {{ ref_store: {{ name: "AC_REDIS" }} }}, slow: {{ ref_store: {{ name: "OBJECTS" }} }}, slow_direction: "read_only" }} }}"#
            ),
            r#"ac: [{ instance_name: "main", ac_store: "AC" }]"#,
        );
        assert!(logs_contain("keeps data in Redis with no durable copy"));
    }

    #[test]
    #[traced_test]
    fn a_cache_redis_over_an_object_store_warns_only_without_a_key_ttl() {
        let ac = |ttl: u64| {
            format!(
                r#"{{ name: "AC_REDIS", redis_store: {{ addresses: ["redis://cache:6379/3"], key_ttl_s: {ttl} }} }}, {OBJECTS}, {{ name: "AC", fast_slow: {{ fast: {{ ref_store: {{ name: "AC_REDIS" }} }}, slow: {{ ref_store: {{ name: "OBJECTS" }} }} }} }}"#
            )
        };
        load_with_roles(
            &ac(86_400),
            r#"ac: [{ instance_name: "main", ac_store: "AC" }]"#,
        );
        assert!(!logs_contain("no durable copy"));
        assert!(!logs_contain("has no key_ttl_s"));
        load_with_roles(&ac(0), r#"ac: [{ instance_name: "main", ac_store: "AC" }]"#);
        assert!(logs_contain("has no key_ttl_s"));
    }

    #[test]
    #[traced_test]
    fn a_cache_redis_on_the_server_of_a_store_of_record_is_named() {
        CasConfig::try_from_json5_str(&format!(
            r#"{{ stores: [{OBJECTS},
                {{ name: "CACHE", redis_store: {{ addresses: ["redis://shared:6379/1"] }} }},
                {{ name: "STATE", redis_store: {{ addresses: ["redis://shared:6379/0"] }} }},
                {{ name: "CAS", fast_slow: {{ fast: {{ ref_store: {{ name: "CACHE" }} }}, slow: {{ ref_store: {{ name: "OBJECTS" }} }} }} }}],
              schedulers: [{{ name: "MAIN", simple: {{ experimental_backend: {{ redis: {{ redis_store: "STATE" }} }} }} }}],
              servers: [{{ listener: {{ http: {{ socket_address: "0.0.0.0:50051" }} }}, services: {{ cas: [{{ instance_name: "main", cas_store: "CAS" }}] }} }}] }}"#
        ))
        .unwrap();
        assert!(logs_contain("shares a server with a Redis store of record"));
        assert!(!logs_contain("no durable copy"));
    }

    #[test]
    #[traced_test]
    fn an_action_cache_checked_against_the_cas_is_judged_by_its_own_redis() {
        CasConfig::try_from_json5_str(&format!(
            r#"{{ stores: [{OBJECTS},
                {{ name: "AC_REDIS", redis_store: {{ addresses: ["redis://cache:6379/3"], key_ttl_s: 86400 }} }},
                {{ name: "CAS_REDIS", redis_store: {{ addresses: ["redis://cache:6379/1"] }} }},
                {{ name: "CAS", fast_slow: {{ fast: {{ ref_store: {{ name: "CAS_REDIS" }} }}, slow: {{ ref_store: {{ name: "OBJECTS" }} }} }} }},
                {{ name: "AC", completeness_checking: {{
                    backend: {{ fast_slow: {{ fast: {{ ref_store: {{ name: "AC_REDIS" }} }}, slow: {{ ref_store: {{ name: "OBJECTS" }} }} }} }},
                    cas_store: {{ ref_store: {{ name: "CAS" }} }} }} }}],
              servers: [{{ listener: {{ http: {{ socket_address: "0.0.0.0:50051" }} }}, services: {{
                cas: [{{ instance_name: "main", cas_store: "CAS" }}],
                ac: [{{ instance_name: "main", ac_store: "AC" }}] }} }}] }}"#
        ))
        .unwrap();
        assert!(!logs_contain("has no key_ttl_s"));
        assert!(!logs_contain("no durable copy"));
    }

    #[test]
    #[traced_test]
    fn a_cache_on_the_server_of_a_store_of_record_is_named_once() {
        CasConfig::try_from_json5_str(&format!(
            r#"{{ stores: [{OBJECTS},
                {{ name: "CACHE", redis_store: {{ addresses: ["redis://shared:6379/1"] }} }},
                {{ name: "STATE", redis_store: {{ addresses: ["redis://shared:6379/0"] }} }},
                {{ name: "CAS", fast_slow: {{ fast: {{ ref_store: {{ name: "CACHE" }} }}, slow: {{ ref_store: {{ name: "OBJECTS" }} }} }} }},
                {{ name: "CAS_TOO", ref_store: {{ name: "CAS" }} }}],
              schedulers: [{{ name: "MAIN", simple: {{ experimental_backend: {{ redis: {{ redis_store: "STATE" }} }} }} }}],
              servers: [{{ listener: {{ http: {{ socket_address: "0.0.0.0:50051" }} }}, services: {{
                cas: [{{ instance_name: "main", cas_store: "CAS" }}],
                bytestream: [{{ instance_name: "main", cas_store: "CAS_TOO" }}] }} }}] }}"#
        ))
        .unwrap();
        logs_assert(|lines: &[&str]| {
            match lines
                .iter()
                .filter(|line| line.contains("shares a server"))
                .count()
            {
                1 => Ok(()),
                n => Err(format!("named {n} times")),
            }
        });
    }

    #[test]
    #[traced_test]
    fn a_redis_store_of_record_alone_is_not_named() {
        CasConfig::try_from_json5_str(
            r#"{ stores: [{ name: "STATE", redis_store: { addresses: ["redis://state:6379/0"] } }],
              schedulers: [{ name: "MAIN", simple: { experimental_backend: { redis: { redis_store: "STATE" } } } }],
              servers: [] }"#,
        )
        .unwrap();
        assert!(!logs_contain("no durable copy"));
        assert!(!logs_contain("store of record"));
    }

    fn keeps_volume_free(spec: &crate::stores::StoreSpec) -> bool {
        match spec {
            crate::stores::StoreSpec::Filesystem(filesystem) => filesystem.keep_volume_free,
            _ => panic!("not a filesystem store: {spec:?}"),
        }
    }

    #[test]
    #[traced_test]
    fn only_cas_and_ac_filesystem_stores_with_a_budget_keep_the_volume_free() {
        let disk = |name: &str, max_bytes: u64| {
            format!(
                r#"{{ name: "{name}", filesystem: {{ content_path: "/tmp/{name}", temp_path: "/tmp/{name}_tmp", eviction_policy: {{ max_bytes: {max_bytes} }} }} }}"#
            )
        };
        let config = CasConfig::try_from_json5_str(&format!(
            r#"{{ stores: [{}, {}, {}, {},
                {{ name: "WORKER_CAS", fast_slow: {{
                    fast: {{ filesystem: {{ content_path: "/tmp/worker", temp_path: "/tmp/worker_tmp", eviction_policy: {{ max_bytes: 1000 }} }} }},
                    slow: {{ ref_store: {{ name: "CAS_DISK" }} }} }} }},
                {{ name: "CAS", fast_slow: {{
                    fast: {{ filesystem: {{ content_path: "/tmp/inline", temp_path: "/tmp/inline_tmp", eviction_policy: {{ max_bytes: 1000 }} }} }},
                    slow: {{ fast_slow: {{ fast: {{ ref_store: {{ name: "CAS_DISK" }} }}, slow: {{ ref_store: {{ name: "UNBOUNDED" }} }} }} }} }} }}],
              servers: [{{ listener: {{ http: {{ socket_address: "0.0.0.0:50051" }} }}, services: {{
                cas: [{{ instance_name: "main", cas_store: "CAS" }}],
                ac: [{{ instance_name: "main", ac_store: "AC_DISK" }}] }} }}],
              workers: [{{ local: {{ worker_api_endpoint: {{ uri: "grpc://127.0.0.1:50061" }},
                cas_fast_slow_store: "WORKER_CAS", work_directory: "/tmp/work", platform_properties: {{}} }} }}] }}"#,
            disk("CAS_DISK", 1000),
            disk("UNBOUNDED", 0),
            disk("AC_DISK", 1000),
            disk("OTHER", 1000),
        ))
        .unwrap();
        let named = |name: &str| {
            &config
                .stores
                .iter()
                .find(|store| store.name == name)
                .unwrap()
                .spec
        };
        assert!(keeps_volume_free(named("CAS_DISK")));
        assert!(keeps_volume_free(named("AC_DISK")));
        assert!(!keeps_volume_free(named("UNBOUNDED")));
        assert!(
            !keeps_volume_free(named("OTHER")),
            "not in a CAS or AC tree"
        );
        let crate::stores::StoreSpec::FastSlow(cas) = named("CAS") else {
            panic!("CAS is a fast_slow");
        };
        assert!(keeps_volume_free(&cas.fast), "an inline store in the tree");
        let crate::stores::StoreSpec::FastSlow(worker) = named("WORKER_CAS") else {
            panic!("WORKER_CAS is a fast_slow");
        };
        assert!(
            !keeps_volume_free(&worker.fast),
            "a worker's cache keeps its own disk accounting"
        );
        assert!(logs_contain("store=UNBOUNDED"));
        assert!(logs_contain("has no eviction_policy.max_bytes"));
        assert!(!logs_contain("store=OTHER"));
    }
}
