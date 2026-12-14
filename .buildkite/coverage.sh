#!/usr/bin/env bash
# CI / Coverage: the Nix coverage build, as coverage.yaml ran it. The HTML
# report is the build's coverage-html.tar.gz artifact.
set -euo pipefail

echo "+++ :nix: Coverage"
out=$(nix build -L --no-link --print-out-paths --no-write-lock-file .#nativelinkCoverageForHost)
cat "$out/text/index.txt"

tar -czf coverage-html.tar.gz -C "$out/html" .
buildkite-agent artifact upload coverage-html.tar.gz
