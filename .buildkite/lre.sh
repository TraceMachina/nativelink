#!/usr/bin/env bash
# CI / LRE: builds the example with the given toolchain (lre-cc or lre-rs).
set -euo pipefail

toolchain=$1

# Host Bazel must not load the dev shell's C++ libraries.
nix develop --impure --command env -u LD_LIBRARY_PATH ./tools/bazel-retry.sh run \
    --config=nl-quiet \
    --lockfile_mode=error \
    --verbose_failures \
    "@local-remote-execution//examples:$toolchain"
