#!/usr/bin/env bash
# CI / Bazel's nightly compatibility lane: the test suite on Bazel 8 with its
# own lockfile (.github/scripts/README-bazel8-lockfile.md).
set -euo pipefail

cp MODULE.bazel8.lock MODULE.bazel.lock
export USE_BAZEL_VERSION=8.8.2
# Its own output base, so Bazel 9's on this agent stays warm for the next job.
echo "startup --output_base=/cache/bazel8-output-base" > user.bazelrc

# The remote cache can drop a blob between its existence check and the
# consuming action; Bazel then re-executes the producers.
exec .buildkite/test-bazel.sh test //... --experimental_remote_cache_eviction_retries=5
