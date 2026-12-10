#!/usr/bin/env bash
# attic-push.sh PATH...: pushes the closures of built store paths to the
# nativelink Attic cache. Only post-merge's main builds hold the token.
set -euo pipefail

if ! ATTIC_TOKEN=$(buildkite-agent secret get ATTIC_TOKEN 2> /dev/null); then
    echo "No Attic token; skipping the push."
    exit 0
fi

attic=$(nix build --no-link --print-out-paths "${ATTIC_CLIENT:?}")
# Keeps the token out of argv.
config=$(mktemp -d)
trap 'rm -rf "$config"' EXIT
mkdir "$config/attic"
cat > "$config/attic/config.toml" << TOML
default-server = "nativelink"
[servers.nativelink]
endpoint = "https://attic.uc1.scdev.nativelink.net/"
token = "$ATTIC_TOKEN"
TOML
printf '%s\n' "$@" | XDG_CONFIG_HOME=$config "$attic/bin/attic" push --stdin nativelink
