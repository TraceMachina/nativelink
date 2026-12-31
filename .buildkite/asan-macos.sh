#!/usr/bin/env bash
# AddressSanitizer on the hosted Mac (queue macos). Linux AddressSanitizer stays
# the Bazel step in pipeline.yml. This agent has no Nix, so the toolchain comes
# from rustup, as in cargo-macos.sh. The prebuilt standard library is not
# instrumented, so the target rebuilds it. Host build scripts stay unsanitized.
#
# aarch64-apple-darwin's AddressSanitizer does not include LeakSanitizer, so
# this lane does not set detect_leaks. Leak reports stay on the Linux lane.
set -euo pipefail

export PATH=$HOME/.cargo/bin:$PATH

case $(uname -m) in
arm64)
    target=aarch64-apple-darwin
    export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS=-Zsanitizer=address
    ;;
x86_64)
    target=x86_64-apple-darwin
    export CARGO_TARGET_X86_64_APPLE_DARWIN_RUSTFLAGS=-Zsanitizer=address
    ;;
*)
    echo "No Rust AddressSanitizer target for $(uname -m)." >&2
    exit 1
    ;;
esac

echo "--- :rust: Nightly toolchain for $target"
if ! command -v rustup > /dev/null; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
fi
rustup toolchain install nightly --profile minimal --component rust-src
rustup target add "$target" --toolchain nightly

# Store tests spawn azurite from this package's node_modules.
echo "--- :azure: Azurite"
command -v pnpm > /dev/null || brew install pnpm
(cd nativelink-store/tests/azurite_runner && pnpm install --frozen-lockfile)

echo "+++ :rust: AddressSanitizer tests"
export ASAN_OPTIONS=halt_on_error=1
cargo +nightly test --workspace --target "$target" -Zbuild-std -- --test-threads=1
