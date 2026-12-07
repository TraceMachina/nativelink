#!/usr/bin/env bash
# One command of toolchain-examples/rbe/cmds.sh against a local NativeLink.
set -euo pipefail

command=${1:?toolchain command required}

echo "--- :nix: Importing the package closure from the Nix step"
buildkite-agent artifact download "nix-ci/*" . --step nix
GITHUB_SHA=$(git rev-parse HEAD) python3 tools/ci/nix_ci.py import --directory nix-ci
toolchain=$(jq -r .outputs.toolchain nix-ci/nix.json)
rm -rf nix-ci

# The local NativeLink keeps its stores here, which outlive the job on warm agents.
rm -rf /tmp/nativelink

# Unprivileged, as on GitHub's runners: some tests expect permission errors
# that root never gets. A fresh HOME each run: a Bazel output base kept from an
# earlier run abandons uploads to the new local NativeLink, which logs them as
# errors. Only the repository cache, which holds downloads by hash, and
# Bazelisk's downloaded Bazel are kept, so neither is fetched again each run.
# A force-killed run skips the exit trap and leaves its home and Bazel server.
# Each agent owns its volume and runs one job, so whatever is left is stale.
pkill -u ubuntu || true
rm -rf /cache/rbe-home /cache/rbe-home.*
home=$(mktemp -d /cache/rbe-home.XXXXXX)
repository_cache=/cache/rbe-repository-cache
bazelisk_home=/cache/rbe-bazelisk
mkdir -p "$repository_cache" "$bazelisk_home"
chown ubuntu:ubuntu "$home" "$repository_cache" "$bazelisk_home"
echo "common --repository_cache=$repository_cache" > "$home/.bazelrc"
trap 'pkill -u ubuntu -f "$home" || true; rm -rf /tmp/nativelink; chmod -R u+w "$home" 2> /dev/null; rm -rf "$home"' EXIT
chown -R ubuntu:ubuntu toolchain-examples
# Fixed paths the toolchains write to; a run as root leaves them unwritable.
for shared in /tmp/zig-cache /tmp/absl_testing /tmp/rules_python_pycache; do
    if [[ -e $shared ]]; then chown -R ubuntu:ubuntu "$shared"; fi
done

echo "+++ :bazel: $command"
runuser -u ubuntu -- env HOME="$home" BAZELISK_HOME="$bazelisk_home" "$toolchain/bin/rbe-toolchain-test" "$command"
