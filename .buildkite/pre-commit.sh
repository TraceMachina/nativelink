#!/usr/bin/env bash
# Skips the fork build-results replay tests, which only GitHub's workflows need.
set -euo pipefail

echo "--- :python: CI script tests"
python3 -m unittest discover -s .github/scripts -p 'test_ci*.py'

echo "--- :nix: nix flake check"
nix flake check --no-write-lock-file
