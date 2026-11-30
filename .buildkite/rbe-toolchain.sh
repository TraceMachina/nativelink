#!/usr/bin/env bash
# One command of toolchain-examples/rbe/cmds.sh against a local NativeLink.
set -euo pipefail

command=${1:?toolchain command required}

echo "--- :nix: Importing the package closure from the Nix step"
buildkite-agent artifact download "nix-ci/*" . --step nix
GITHUB_SHA=$BUILDKITE_COMMIT python3 .github/scripts/nix_ci.py import --directory nix-ci
rm -rf nix-ci

# The local NativeLink keeps its stores here, which outlive the job on warm agents.
rm -rf /tmp/nativelink
trap 'rm -rf /tmp/nativelink' EXIT

echo "+++ :bazel: $command"
nix run -L --no-write-lock-file .#rbe-toolchain-with-nativelink-test "$command"
