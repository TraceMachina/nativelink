#!/usr/bin/env bash
# CI / Coverage: the Nix coverage build, as coverage.yaml ran it. The HTML
# report is the build's coverage-html.tar.gz artifact.
set -euo pipefail

echo "+++ :nix: Coverage"
# Cap parallel rustc/linker jobs to the warm agent's CPU reservation so the
# coverage build does not spawn a full host's worth of compilers inside 48Gi.
out=$(nix build -L --cores 6 --no-link --print-out-paths --no-write-lock-file .#nativelinkCoverageForHost)
cat "$out/text/index.txt"

tar -czf coverage-html.tar.gz -C "$out/html" .
buildkite-agent artifact upload coverage-html.tar.gz
