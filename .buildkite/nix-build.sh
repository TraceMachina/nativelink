#!/usr/bin/env bash
set -euo pipefail

packages=(
    .#nativelink
    .#nativelink-is-executable-test
    .#rbe-toolchain-with-nativelink-test
    .#rbe-toolchain-list
)

nix build -L --no-write-lock-file --no-link "${packages[@]}"

echo "--- :nix: Checking the binary starts"
nix run --no-write-lock-file .#nativelink-is-executable-test

if [[ $BUILDKITE_PIPELINE_SLUG == *-forks ]]; then
    exit 0
fi

# The rbe steps import this closure, in the format .github/scripts/nix_ci.py
# reads, instead of rebuilding NativeLink on their own agents.
echo "--- :nix: Exporting the package closure for the rbe steps"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/nix-ci"
outputs=$(nix eval --json --no-write-lock-file .#packages.x86_64-linux --apply 'p: {
    nativelink = p.nativelink.outPath;
    installation = p.nativelink-is-executable-test.outPath;
    toolchain = p.rbe-toolchain-with-nativelink-test.outPath;
    commands = p.rbe-toolchain-list.outPath;
}')
commands=$("$(jq -r .commands <<< "$outputs")/bin/rbe-toolchain-list")
# Not in mapfile's process substitution, whose failure set -e never sees.
paths=$(jq -r '.[]' <<< "$outputs" | xargs nix-store --query --requisites)
mapfile -t closure <<< "$paths"
nix-store --export "${closure[@]}" | gzip -1 > "$work/nix-ci/closure.nar.gz"
# BUILDKITE_COMMIT is HEAD in builds started without a commit.
jq -n --arg revision "$(git rev-parse HEAD)" --argjson outputs "$outputs" --argjson commands "$commands" \
    --arg sha256 "$(sha256sum "$work/nix-ci/closure.nar.gz" | cut -d' ' -f1)" \
    --argjson bytes "$(stat -c %s "$work/nix-ci/closure.nar.gz")" \
    '{kind: "nix", revision: $revision, system: "x86_64-linux", exit_code: 0, outputs: $outputs,
      matrix: {command: $commands}, sha256: $sha256, bytes: $bytes, build_seconds: 0}' \
    > "$work/nix-ci/nix.json"
(cd "$work" && buildkite-agent artifact upload "nix-ci/*")

if ! jq -e 'all(.[]; test("^[a-z0-9][a-z0-9-]{0,40}$"))' <<< "$commands" > /dev/null; then
    echo "^^^ +++ A toolchain command name isn't a valid step key: $commands" >&2
    exit 1
fi
# A retry after an agent loss would upload the same step keys again, which Buildkite rejects.
if buildkite-agent meta-data exists rbe-steps-uploaded; then
    echo "The rbe steps were uploaded by an earlier attempt."
else
    jq '{steps: [.[] | {
        label: (":bazel: RBE " + .),
        key: ("rbe-" + .),
        command: (".buildkite/rbe-toolchain.sh " + .),
        timeout_in_minutes: 45,
        retry: {automatic: [
            {exit_status: -1, signal_reason: "none", limit: 2},
            {exit_status: "*", signal_reason: "agent_stop", limit: 2},
            {exit_status: "*", signal_reason: "agent_refused", limit: 2},
            {exit_status: "*", signal_reason: "process_run_error", limit: 2},
            {exit_status: "*", signal_reason: "stack_error", limit: 2}
        ]}
    }]}' <<< "$commands" | buildkite-agent pipeline upload --no-interpolation
    buildkite-agent meta-data set rbe-steps-uploaded true
fi
if ! ATTIC_TOKEN=$(buildkite-agent secret get ATTIC_TOKEN 2> /dev/null); then
    echo "No Attic token; skipping the push."
    exit 0
fi

# A failed push only costs a rebuild elsewhere, so it does not fail the build.
push() {
    local attic config derivations
    attic=$(nix build --no-link --print-out-paths "${ATTIC_CLIENT:?}") || return
    # Keeps the token out of argv.
    config=$(mktemp -d) || return
    trap 'rm -rf "$config"' RETURN
    mkdir "$config/attic" || return
    cat > "$config/attic/config.toml" << TOML || return
default-server = "nativelink"
[servers.nativelink]
endpoint = "https://attic.uc1.scdev.nativelink.net/"
token = "$ATTIC_TOKEN"
TOML
    mapfile -t derivations < <(nix path-info --derivation --no-write-lock-file "${packages[@]}")
    [[ ${#derivations[@]} -gt 0 ]] || return
    nix-store --query --requisites --include-outputs "${derivations[@]}" |
        grep -v '\.drv$' |
        XDG_CONFIG_HOME=$config "$attic/bin/attic" push --stdin nativelink
}

echo "--- :nix: Pushing to Attic"
push || echo "^^^ +++ Attic push failed; the build result stands."
