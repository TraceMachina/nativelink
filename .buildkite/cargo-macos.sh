#!/usr/bin/env bash
# CI / Cargo's macOS job: build, nextest, doctests and the schema export, as
# .buildkite/cargo.sh does on Linux. A hosted Mac has no Nix, so the toolchain
# comes from rustup and the tools from their prebuilt releases.
set -euo pipefail

toolchain=1.97.1 # Same as Nix
export RUSTFLAGS=-Dwarnings
export PATH=$HOME/.cargo/bin:$PATH

echo "--- :rust: Toolchain $toolchain"
if ! command -v rustup > /dev/null; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
fi
rustup toolchain install "$toolchain" --profile minimal
rustup default "$toolchain"
curl --proto '=https' --tlsv1.2 -LsSf https://get.nexte.st/latest/mac | tar zxf - -C "$HOME/.cargo/bin"

echo "--- :rust: Build"
cargo build --all --profile=smol

echo "--- :azure: Azurite"
command -v pnpm > /dev/null || brew install pnpm
(cd nativelink-store/tests/azurite_runner && pnpm install --frozen-lockfile && pnpm run test)

echo "+++ :rust: Test"
cargo nextest run --workspace --cargo-profile=smol --no-fail-fast

echo "+++ :rust: Doctests"
cargo test --workspace --exclude nativelink-proto --doc --profile=smol

echo "+++ :rust: Schema export"
cargo run --bin build-schema --features dev-schema --package nativelink-config
