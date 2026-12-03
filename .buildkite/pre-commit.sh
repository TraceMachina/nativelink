#!/usr/bin/env bash
# Skips the fork build-results replay tests, which only GitHub's workflows need.
set -euo pipefail

echo "--- :python: CI script tests"
python3 -m unittest discover -s .github/scripts -p 'test_ci*.py'
# Only nix_ci.py's tests: the RBE steps use it. NixTransferTest covers GitHub's cluster dispatch.
python3 -m unittest discover -s .github/scripts -p 'test_nix_ci.py' -k NixCITest
# bazel-retry.sh, which every Bazel step runs through.
python3 tools/test-bazel-retry.py

echo "--- :nix: nix flake check"
nix flake check --no-write-lock-file
