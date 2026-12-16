#!/usr/bin/env bash
# CI / LRE: builds and runs the example with the given toolchain (lre-cc or
# lre-rs) on the agent.
set -euo pipefail

toolchain=$1

# Host Bazel must not load the dev shell's C++ libraries.
# nix develop on Linux appends --config=nl-toolchain to lre.bazelrc so
# `bazel test //...` can find stddef.h. That config selects
# @llvm//platforms:linux_x86_64_gnu.2.28, which has no nix-system constraint,
# and these examples are incompatible without one. This job is what builds
# them, so drop that config here and leave it in place for every other build.
# The rc is a symlink into the Nix store; replace the link instead of writing
# through it.
# shellcheck disable=SC2016 # $1 expands in the dev shell, not here.
nix develop --impure --command bash -euo pipefail -c '
  rc=$(mktemp)
  grep -v -- "--config=nl-toolchain" lre.bazelrc > "$rc"
  ln -sfn "$rc" lre.bazelrc
  exec env -u LD_LIBRARY_PATH ./tools/bazel-retry.sh run \
    --config=nl-quiet \
    --lockfile_mode=error \
    --verbose_failures \
    "@local-remote-execution//examples:$1"
' _ "$toolchain"
