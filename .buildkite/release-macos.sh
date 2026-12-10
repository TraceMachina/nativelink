#!/usr/bin/env bash
# Release / Signed artifacts' macOS build, on a Buildkite-hosted Mac: builds
# nativelink-aarch64-darwin with Nix, packages and tests it as GitHub did, and
# leaves the unsigned tarball as an artifact. nativelink-deploy signs it.
set -euo pipefail

tag=${BUILDKITE_TAG:?a release tag build}
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
    echo "Not a release tag: $tag" >&2
    exit 1
}
asset=nativelink-${tag#v}-aarch64-apple-darwin

if ! command -v nix > /dev/null; then
    echo "--- :nix: Installing Nix"
    installer=$(mktemp)
    curl --proto '=https' --tlsv1.2 -sSfL -o "$installer" \
        https://github.com/DeterminateSystems/nix-installer/releases/download/v3.13.0/nix-installer-aarch64-darwin
    echo "5d73a5309a41945789aba797cd21afa16ed38229f3c2a04d5a88c12328c8fc4e  $installer" | shasum -a 256 -c -
    chmod +x "$installer"
    # The CI agents' public cache; this job pushes nothing to it.
    "$installer" install --no-confirm \
        --extra-conf "extra-substituters = https://attic.uc1.scdev.nativelink.net/nativelink" \
        --extra-conf "extra-trusted-public-keys = nativelink:rKAGA1YHc6/sjaX4+QLUHl15N0a0o0d2v+Mt0zyz5sg="
    # shellcheck disable=SC1091
    . /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh
fi

echo "--- :nix: Building nativelink-aarch64-darwin"
nix build --fallback -L --no-write-lock-file .#nativelink-aarch64-darwin

stage=$(mktemp -d)
install -m 0755 result/bin/nativelink "$stage/nativelink"
install -m 0644 LICENSE README.md "$stage/"
mkdir -p dist
tar -C "$stage" -czf "dist/$asset.tar.gz" nativelink LICENSE README.md

# v1.6.6 shipped a /nix/store libiconv install name and couldn't launch off
# the builder (#2727), so test the packaged binary, not the build output.
echo "+++ :apple: Testing $asset"
check=$(mktemp -d)
tar -C "$check" -xzf "dist/$asset.tar.gz"
otool -L "$check/nativelink"
if otool -L "$check/nativelink" | tail -n +2 | grep /nix/store; then
    echo "The binary links against /nix/store paths users don't have." >&2
    exit 1
fi
codesign --verify --verbose "$check/nativelink"
# With no config it prints its usage and exits non-zero: that proves it loads.
output=$("$check/nativelink" 2>&1 || true)
echo "$output"
grep -q 'Usage: nativelink' <<< "$output" || {
    echo "The packaged binary didn't start." >&2
    exit 1
}

# For nativelink-deploy to check; HEAD, as BUILDKITE_COMMIT may be an annotated tag's object.
printf '%s %s\n' "$tag" "$(git rev-parse HEAD)" > release-tag
