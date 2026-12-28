#!/usr/bin/env bash
# CI / Cargo's Linux job: build, nextest, doctests and the schema export.
set -euo pipefail

NEXTEST=$(nix build --no-link --print-out-paths --no-write-lock-file --inputs-from . nixpkgs#cargo-nextest)
export NEXTEST
export RUSTFLAGS=-Dwarnings
# Buildkite cleans the checkout between builds, so the target directory lives on the agent's volume.
export CARGO_TARGET_DIR=/cache/cargo-target

# Expands inside the dev shell, where cargo and pnpm are on PATH.
# shellcheck disable=SC2016
nix develop --impure --command bash -euo pipefail -c '
PATH=$NEXTEST/bin:$PATH

echo "--- :rust: Build"
cargo build --all --profile=smol

echo "--- :azure: Azurite"
(cd nativelink-store/tests/azurite_runner && pnpm install --frozen-lockfile && pnpm run test)

echo "+++ :rust: Test"
cargo nextest run --workspace --cargo-profile=smol --no-fail-fast

echo "+++ :rust: Doctests"
cargo test --workspace --exclude nativelink-proto --doc --profile=smol

echo "+++ :rust: Schema export"
cargo run --bin build-schema --features dev-schema --package nativelink-config
'
