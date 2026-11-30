#!/usr/bin/env bash
# One command of toolchain-examples/rbe/cmds.sh against a local NativeLink.
set -euo pipefail

command=${1:?toolchain command required}

echo "--- :nix: Importing the package closure from the Nix step"
buildkite-agent artifact download "nix-ci/*" . --step nix
GITHUB_SHA=$BUILDKITE_COMMIT python3 .github/scripts/nix_ci.py import --directory nix-ci
toolchain=$(jq -r .outputs.toolchain nix-ci/nix.json)
rm -rf nix-ci

# The local NativeLink keeps its stores here, which outlive the job on warm agents.
rm -rf /tmp/nativelink
trap 'rm -rf /tmp/nativelink' EXIT

# Unprivileged, as on GitHub's runners: some tests expect permission errors
# that root never gets. Its HOME on the volume keeps Bazel's caches warm.
home=/cache/rbe-home
mkdir -p "$home"
chown ubuntu:ubuntu "$home"
chown -R ubuntu:ubuntu toolchain-examples
# Fixed paths the toolchains write to; a run as root leaves them unwritable.
for shared in /tmp/zig-cache /tmp/absl_testing /tmp/rules_python_pycache; do
    if [[ -e $shared ]]; then chown -R ubuntu:ubuntu "$shared"; fi
done

echo "+++ :bazel: $command"
runuser -u ubuntu -- env HOME="$home" "$toolchain/bin/rbe-toolchain-test" "$command"
