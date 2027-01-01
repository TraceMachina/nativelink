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

//! Regression coverage for RUSTSEC-2026-0391, RUSTSEC-2026-0395 through
//! RUSTSEC-2026-0406 and RUSTSEC-2026-0410: memory-safety defects in the
//! zstd stack before zstd 0.14.3, zstd-safe 8.2.0 and zstd-sys 2.1.2.
//!
//! Bumping the direct dependency is not enough. A transitive dependency
//! that requires the older line, such as a crate enabling tonic's `zstd`
//! feature, resolves a second, vulnerable copy beside the fixed one, and
//! that is how the first bump shipped while every advisory stayed open.
//! This test reads the resolved lock and fails when any copy of these
//! crates, not merely the newest, is below its fixed release.

const FIXED_FLOORS: &[(&str, [u64; 3])] = &[
    ("zstd", [0, 14, 3]),
    ("zstd-safe", [8, 2, 0]),
    ("zstd-sys", [2, 1, 2]),
];

/// The lock to audit: the runner's environment names it under Bazel, and a
/// cargo invocation finds it by walking up from its working directory.
fn cargo_lock_contents() -> Option<String> {
    if let Ok(path) = std::env::var("CARGO_LOCK_FOR_AUDIT") {
        return std::fs::read_to_string(path).ok();
    }
    let mut dir = std::env::current_dir().ok()?;
    loop {
        let candidate = dir.join("Cargo.lock");
        if candidate.is_file() {
            return std::fs::read_to_string(candidate).ok();
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Parses `1.2.3`, tolerating build or pre-release suffixes like
/// `2.1.2+zstd.1.5.7`.
fn parse_version(version: &str) -> Option<[u64; 3]> {
    let bare = version.split(['+', '-']).next()?;
    let mut parts = bare.splitn(3, '.');
    Some([
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ])
}

fn resolved_versions(lock: &str, package: &str) -> Vec<String> {
    let mut versions = Vec::new();
    for block in lock.split("[[package]]") {
        let mut name = None;
        let mut version = None;
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("name = \"") {
                name = value.strip_suffix('"');
            } else if let Some(value) = line.strip_prefix("version = \"") {
                version = value.strip_suffix('"');
            }
        }
        if name == Some(package)
            && let Some(version) = version
        {
            versions.push(version.to_owned());
        }
    }
    versions
}

/// Returns the sorted names of packages in `Cargo.lock` that declare a direct
/// dependency on `target` (matching both `"target"` and `"target <ver>"`).
fn direct_dependents(lock: &str, target: &str) -> Vec<String> {
    let mut dependents = Vec::new();
    for block in lock.split("[[package]]") {
        let mut name = None;
        let mut in_deps = false;
        let mut depends_on_target = false;
        for line in block.lines() {
            let trimmed = line.trim();
            if let Some(value) = trimmed.strip_prefix("name = \"") {
                name = value.strip_suffix('"');
            } else if trimmed == "dependencies = [" {
                in_deps = true;
            } else if in_deps {
                if trimmed == "]" {
                    in_deps = false;
                } else if let Some(dep) = trimmed
                    .trim_end_matches(',')
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                {
                    let dep_name = dep.split_whitespace().next().unwrap_or("");
                    if dep_name == target {
                        depends_on_target = true;
                    }
                }
            }
        }
        if depends_on_target && let Some(name) = name {
            dependents.push(name.to_owned());
        }
    }
    dependents.sort();
    dependents.dedup();
    dependents
}

#[test]
fn const_random_is_only_used_by_macro_magic_core() {
    // MODULE.bazel pins `CONST_RANDOM_SEED` on `const-random-macro` so
    // `macro_magic_core` compiles deterministically under Bazel action
    // rewinding. That is safe only while `macro_magic_core` (which uses it
    // solely for a macro hygiene suffix) is the lone consumer. If a future
    // dependency pulls in `const-random` for HashDoS resistance (e.g.
    // `ahash/compile-time-rng`) or nonces, fail loudly instead of silently
    // compiling it with a hardcoded public seed.
    let Some(lock) = cargo_lock_contents() else {
        eprintln!("Cargo.lock is not reachable from this environment; nothing to audit");
        return;
    };
    let const_random_dependents = direct_dependents(&lock, "const-random");
    assert!(
        const_random_dependents
            .iter()
            .all(|dep| dep == "macro_magic_core"),
        "Unexpected Cargo.lock dependent(s) on `const-random`: {const_random_dependents:?}. \
         MODULE.bazel pins CONST_RANDOM_SEED globally on `const-random-macro` for deterministic \
         Bazel builds; verify no new consumer relies on compile-time randomness for security."
    );
    let macro_dependents = direct_dependents(&lock, "const-random-macro");
    assert!(
        macro_dependents.iter().all(|dep| dep == "const-random"),
        "Unexpected Cargo.lock dependent(s) on `const-random-macro`: {macro_dependents:?}. \
         MODULE.bazel pins CONST_RANDOM_SEED globally on `const-random-macro`."
    );
}

#[test]
fn every_resolved_zstd_crate_is_at_or_above_its_fixed_release() {
    let Some(lock) = cargo_lock_contents() else {
        eprintln!("Cargo.lock is not reachable from this environment; nothing to audit");
        return;
    };
    for (package, floor) in FIXED_FLOORS {
        let versions = resolved_versions(&lock, package);
        assert!(
            !versions.is_empty(),
            "{package} disappeared from Cargo.lock; update this audit alongside the dependency"
        );
        for version in &versions {
            let parsed = parse_version(version)
                .unwrap_or_else(|| panic!("unparsable {package} version {version}"));
            assert!(
                parsed >= *floor,
                "{package} {version} resolves below the fixed release \
                 {}.{}.{}; a dependency reintroduced the vulnerable line",
                floor[0],
                floor[1],
                floor[2]
            );
        }
    }
}
