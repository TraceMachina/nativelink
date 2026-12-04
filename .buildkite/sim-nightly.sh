#!/usr/bin/env bash
# CI / Simulation nightly (RFC-0060): many property cases from a fresh seed,
# the full-size scale rows, and the known failures with their closing items.
# SIM_CASES and SIM_SEED override the defaults.
set -euo pipefail

export CARGO_TARGET_DIR=/cache/sim-target
# Release speed for the scale rows without the LTO build time.
export CARGO_PROFILE_RELEASE_LTO=false

cases=${SIM_CASES:-512}
seed=${SIM_SEED:-$(($(date -u +%Y%m%d) * 100000))}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
known=$work/known-failures.tsv

# Expands inside the dev shell, where cargo is on PATH.
# shellcheck disable=SC2016
sim() { nix develop --impure --command bash -euo pipefail -c 'cargo test --release -p nativelink-sim "$@"' sim "$@"; }

echo "--- :rust: Build the tests"
sim --no-run

status=0

echo "+++ :test_tube: Property cases from seed $seed, $cases each"
SIM_PROPERTY_SEED=$seed SIM_PROPERTY_CASES=$cases sim --test sim_property_test || status=1

echo "+++ :test_tube: Catalogue and scale at full size"
SIM_KNOWN_FAILURES=$known sim --test sim_catalogue_test --test sim_scale_test -- \
    --include-ignored --skip fleet_800 || status=1

# L4 in RFC-0060 §11: at 800 workers and 50,000 actions the Redis run doesn't
# settle. Reported, not failed, until it's triaged.
echo "--- :test_tube: Fleet at 800 workers (L4)"
if sim --test sim_scale_test -- --ignored --exact fleet_800 > "$work/fleet-800.txt" 2>&1; then
    fleet="fleet_800: passed"
else
    fleet="fleet_800: failed (L4)"$'\n\n```\n'"$(grep -m1 -A1 panicked "$work/fleet-800.txt" | cut -c1-600 || true)"$'\n```'
fi

{
    echo "Property seeds from $seed, $cases cases each."
    echo
    echo "$fleet"
    echo
    echo "| Scenario | Backend | Invariants | Closed by |"
    echo "|---|---|---|---|"
    if [ -f "$known" ]; then
        sort -u "$known" | awk -F'\t' '{ printf "| %s | %s | %s | %s |\n", $1, $2, $3, $4 }'
    fi
} | buildkite-agent annotate --style "$([ "$status" = 0 ] && echo info || echo error)" --context sim-nightly

exit "$status"
