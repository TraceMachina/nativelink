#!/usr/bin/env bash
# Images / OCI's test half, on post-merge's warm agents: builds IMAGE, tests it
# as GitHub did, and caches it in Attic for nativelink-deploy to publish.
set -euo pipefail

image=${1:?image required}
entry=$(jq -ce --arg image "$image" '.include[] | select(.image == $image)' .github/images-matrix.json)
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

echo "--- :nix: Building $image"
# Not in mapfile's process substitution, whose failure set -e never sees.
paths=$(nix build -L --no-link --print-out-paths --no-write-lock-file "${installables[@]}")
mapfile -t paths <<< "$paths"

registry=
loaded=
cleanup() {
    if [[ -n $registry ]]; then docker rm -f "$registry" > /dev/null 2>&1 || true; fi
    if [[ -n $loaded ]]; then docker image rm "$loaded" > /dev/null 2>&1 || true; fi
}
trap cleanup EXIT

echo "+++ :docker: Testing $image"
if [[ $multi_arch == true ]]; then
    # create-multi-arch-image turns TLS off for exactly localhost:5000.
    registry=$(docker run -d -p 127.0.0.1:5000:5000 \
        docker.io/library/registry:3@sha256:66d78699d82f4e3d727920a71d4eea2fca96629a9179a92e3e5374c93283fdf5)
    tag=$(git rev-parse HEAD)
    nix run --no-write-lock-file .#create-multi-arch-image localhost:5000 "$image:$tag" "${targets[@]}"
    nix run --no-write-lock-file .#local-image-test "localhost:5000/$image:$tag"
else
    # local-image-test loads it into the warm agent's Docker, which keeps images.
    loaded=$(nix eval --raw --no-write-lock-file ".#$image.imageName"):$(nix eval --raw --no-write-lock-file ".#$image.imageTag")
    nix run --no-write-lock-file .#local-image-test "$image"
fi

echo "--- :nix: Caching $image in Attic"
.buildkite/attic-push.sh "${paths[@]}" || echo "^^^ +++ Attic push failed; nativelink-deploy will build $image itself."
