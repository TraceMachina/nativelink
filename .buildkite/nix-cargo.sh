#!/usr/bin/env bash
# CI / Nix's nightly Cargo Dev job: cargo test with the dev shell's toolchain.
set -euo pipefail

# Its own directory: the dev shell's toolchain and flags differ from cargo.sh's.
export CARGO_TARGET_DIR=/cache/nix-cargo-target

nix develop --impure --command bash -euo pipefail -c '
echo "--- :azure: Azurite"
(cd nativelink-store/tests/azurite_runner && pnpm install --frozen-lockfile && pnpm run test)

echo "+++ :rust: Test"
cargo test --all --profile=smol
'
