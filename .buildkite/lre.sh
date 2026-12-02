#!/usr/bin/env bash
# CI / LRE: builds and runs the example with the given toolchain (lre-cc or
# lre-rs), with NativeLink's remote cache and execution, as on GitHub.
set -euo pipefail

exec .buildkite/test-bazel.sh run "@local-remote-execution//examples:$1"
