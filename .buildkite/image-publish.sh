#!/usr/bin/env bash
# Images / OCI's publish half, on nativelink-deploy: pushes IMAGE to GHCR from
# Attic, where post-merge's image step cached it, and uploads its Trivy scan.
# NL_IMAGE_TAG replaces the date-commit tag. Nothing is pushed unless NL_PUSH=true.
set -euo pipefail
# shellcheck disable=SC1091 # Checked on its own.
. .buildkite/github.sh

image=${1:?image required}
entry=$(jq -ce --arg image "$image" '.include[] | select(.image == $image)' .github/images-matrix.json)
tag=${NL_IMAGE_TAG:-$(date -u +%Y-%m-%d)-$(git rev-parse HEAD)}
[[ $tag =~ ^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$ ]] || {
    echo "Not an image tag: $tag" >&2
    exit 1
}
multi_arch=$(jq -r '."multi-arch"' <<< "$entry")
if [[ $multi_arch == true ]]; then
    read -ra targets <<< "$(jq -r .components <<< "$entry")"
else
    targets=("$image")
fi

installables=()
for target in "${targets[@]}"; do
    installables+=(".#$target" ".#$target.copyTo")
done
echo "--- :nix: Fetching $image"
nix build -L --no-link --no-write-lock-file "${installables[@]}"

GHCR_USERNAME=$(need GHCR_USER)
GHCR_PASSWORD=$(need GHCR_TOKEN)
export GHCR_USERNAME GHCR_PASSWORD
# Keyless cosign signs as this pipeline: Fulcio trusts Buildkite's OIDC tokens.
SIGSTORE_ID_TOKEN=$(buildkite-agent oidc request-token --audience sigstore --lifetime 3600)
printf %s "$SIGSTORE_ID_TOKEN" | buildkite-agent redactor add > /dev/null
export SIGSTORE_ID_TOKEN

echo "--- :docker: Logging in to GHCR"
nix run --no-write-lock-file .#regctl-ghcr-login

ref=ghcr.io/tracemachina/$image:$tag
if [[ ${NL_PUSH:-false} != true ]]; then
    buildkite-agent annotate --style info --context "image-$image" \
        "Built $image and logged in to GHCR; NL_PUSH is off, so $ref wasn't pushed."
    exit 0
fi

echo "+++ :docker: Publishing $ref"
rm -f trivy-results.sarif
if [[ $multi_arch == true ]]; then
    nix run --no-write-lock-file .#create-multi-arch-image ghcr.io "tracemachina/$image:$tag" "${targets[@]}"
else
    GHCR_REGISTRY=ghcr.io/tracemachina nix run --no-write-lock-file .#publish-ghcr "$image" "$tag"
fi
buildkite-agent annotate --style success --context "image-$image" "Published \`$ref\`."

# As on GitHub: main's scans go to code scanning, a release tag's don't.
if [[ -z ${NL_IMAGE_TAG:-} && -f trivy-results.sarif ]]; then
    echo "--- :github: Uploading the Trivy scan"
    sarif_upload trivy-results.sarif "$(jq -r '."sarif-category"' <<< "$entry")"
fi
