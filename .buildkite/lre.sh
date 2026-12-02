#!/usr/bin/env bash
# CI / LRE: builds and runs the example with the given toolchain (lre-cc or
# lre-rs) on the agent. GitHub's job also builds locally: remote execution is
# off there, and test-bazel.sh's nl-toolchain platform is incompatible with it.
set -euo pipefail

toolchain=$1

# Host Bazel must not load the dev shell's C++ libraries.
nix develop --impure --command env -u LD_LIBRARY_PATH ./tools/bazel-retry.sh run \
    --config=nl-quiet \
    --lockfile_mode=error \
    --verbose_failures \
    "@local-remote-execution//examples:$toolchain"
