#!/usr/bin/env bash
# release.sh check | assets | publish | refs | config-reference: Release /
# Signed artifacts, Docs / Release references and the release's config
# reference PR, on nativelink-deploy for NL_TAG. Signing, uploading and
# publishing happen only with NL_RELEASE=true.
set -euo pipefail
# shellcheck disable=SC1091 # Checked on its own; it sets repo.
. .buildkite/github.sh
: "${repo:?}"

mode=${1:?check, assets, publish, refs or config-reference}
tag=${NL_TAG:-}
version=${tag#v}
release=${NL_RELEASE:-false}
# GitHub still releases, with its Windows build, until the windows queue has agents.
[[ ${NL_WINDOWS:-0} == 1 ]] || release=false

# The tag must name this build's commit: no build signs another commit as it.
release_tag "$tag"

tools() { nix shell --no-write-lock-file --inputs-from . "$@"; }

off() {
    buildkite-agent annotate --style info --context "release-$mode" "$1 Releasing is off: NL_RELEASE isn't true, or the windows queue has no agents."
    exit 0
}

# The release for the tag, draft or not; empty if there's none.
release_id() {
    api "https://api.github.com/repos/$repo/releases?per_page=100" |
        jq -r --arg tag "$tag" 'first(.[] | select(.tag_name == $tag)) | .id // empty'
}

assets() {
    local linux=(x86_64-unknown-linux-musl:nativelink-x86_64-linux aarch64-unknown-linux-musl:nativelink-aarch64-linux)
    local entry target attr asset stage native
    shopt -s nullglob
    rm -rf dist result-* release-tag
    mkdir dist

    echo "--- :nix: Building the Linux binaries"
    for entry in "${linux[@]}"; do
        target=${entry%%:*} attr=${entry#*:}
        nix build --fallback -L --no-write-lock-file -o "result-$target" ".#$attr"
        asset=nativelink-$version-$target
        stage=$(mktemp -d)
        install -m 0755 "result-$target/bin/nativelink" "$stage/nativelink"
        install -m 0644 LICENSE README.md "$stage/"
        tar -C "$stage" -czf "dist/$asset.tar.gz" nativelink LICENSE README.md
    done

    native=$(uname -m)-unknown-linux-musl
    echo "+++ :linux: Testing nativelink-$version-$native"
    stage=$(mktemp -d)
    tar -C "$stage" -xzf "dist/nativelink-$version-$native.tar.gz"
    output=$("$stage/nativelink" 2>&1 || true)
    echo "$output"
    grep -q 'Usage: nativelink' <<< "$output" || {
        echo "The packaged binary didn't start." >&2
        exit 1
    }

    echo "--- :buildkite: Fetching the macOS and Windows builds"
    # macOS only from post-merge's build of this tag at this commit.
    local from=${BUILDKITE_TRIGGERED_FROM_BUILD_ID:?triggered by nativelink-post-merge}
    [[ ${BUILDKITE_TRIGGERED_FROM_BUILD_PIPELINE_SLUG:-} == nativelink-post-merge ]] || {
        echo "Not triggered by nativelink-post-merge." >&2
        exit 1
    }
    buildkite-agent artifact download release-tag . --build "$from"
    [[ $(< release-tag) == "$tag $(git rev-parse HEAD)" ]] || {
        echo "Build $from isn't the $tag build of $(git rev-parse HEAD)." >&2
        exit 1
    }
    buildkite-agent artifact download 'dist/*' . --build "$from"
    [[ -f dist/nativelink-$version-aarch64-apple-darwin.tar.gz ]] || {
        echo "The tag build left no macOS tarball." >&2
        exit 1
    }
    # Windows comes from this build's release-windows step, never post-merge's.
    rm -f dist/*.zip
    if [[ ${NL_WINDOWS:-0} == 1 ]]; then
        buildkite-agent artifact download 'dist/*.zip' . --step release-windows
        [[ -f dist/nativelink-$version-x86_64-pc-windows-msvc.zip ]] || {
            echo "release-windows left no Windows zip." >&2
            exit 1
        }
    fi

    echo "--- :page_facing_up: SBOMs and checksums"
    for asset in dist/*.tar.gz dist/*.zip; do
        stage=$(mktemp -d)
        case $asset in
        *.zip) tools nixpkgs#unzip --command unzip -q "$asset" -d "$stage" ;;
        *) tar -C "$stage" -xzf "$asset" ;;
        esac
        tools nixpkgs#syft --command syft scan "file:$(echo "$stage"/nativelink*)" \
            -o "spdx-json=${asset%.*}.spdx.json"
    done
    # A .tar.gz's SBOM is named for the asset, as on GitHub.
    for sbom in dist/*.tar.spdx.json; do
        mv "$sbom" "${sbom%.tar.spdx.json}.spdx.json"
    done
    (cd dist && sha256sum -- *.tar.gz *.zip > "nativelink-$version.sha256")
    cat "dist/nativelink-$version.sha256"

    [[ $release == true ]] || off "Built, packaged and checksummed $tag's assets (artifacts); nothing signed or uploaded."

    # Never sign over or replace a published release's assets.
    local id
    id=$(release_id)
    [[ -z $id || $(api "https://api.github.com/repos/$repo/releases/$id" | jq -r .draft) == true ]] || {
        echo "$tag is already published." >&2
        exit 1
    }

    echo "--- :sigstore: Signing as $BUILDKITE_PIPELINE_SLUG"
    local cosign sum arch
    cosign=$(mktemp -d)/cosign
    case $(uname -m) in
    x86_64) sum=783b5d6c74105401c63946c68d9b2a4e1aab3c8abce043e06b8510b02b623ec9 arch=amd64 ;;
    aarch64) sum=bffabe4cf183122b7de3111257a863c99e7dc6cf1093bfd7bf961de1795589b8 arch=arm64 ;;
    esac
    # v2.5.3: v3 dropped the split .sig and .pem files Scorecard looks for.
    curl -fsSL --retry 3 -o "$cosign" "https://github.com/sigstore/cosign/releases/download/v2.5.3/cosign-linux-$arch"
    echo "$sum  $cosign" | sha256sum -c -
    chmod +x "$cosign"
    SIGSTORE_ID_TOKEN=$(buildkite-agent oidc request-token --audience sigstore --lifetime 3600)
    printf %s "$SIGSTORE_ID_TOKEN" | buildkite-agent redactor add > /dev/null
    export SIGSTORE_ID_TOKEN
    for file in dist/*.tar.gz dist/*.zip dist/*.spdx.json "dist/nativelink-$version.sha256"; do
        "$cosign" sign-blob --yes --new-bundle-format=false \
            --output-signature "$file.sig" --output-certificate "$file.pem" "$file"
    done

    # Not SLSA Build L3, which only GitHub's generator gives: a signed
    # statement of which pipeline built which commit, over the checksums.
    jq -n --arg tag "$tag" --arg commit "$(git rev-parse HEAD)" --arg url "$BUILDKITE_BUILD_URL" \
        --arg from "${BUILDKITE_TRIGGERED_FROM_BUILD_ID}" '{
            buildDefinition: {
                buildType: "https://buildkite.com/trace-machina/nativelink-deploy/release@v1",
                externalParameters: {repository: "https://github.com/TraceMachina/nativelink", ref: "refs/tags/\($tag)"},
                resolvedDependencies: [{uri: "git+https://github.com/TraceMachina/nativelink@refs/tags/\($tag)", digest: {gitCommit: $commit}}]
            },
            runDetails: {
                builder: {id: "https://buildkite.com/trace-machina/nativelink-deploy"},
                metadata: {invocationId: $url, triggeredFromBuild: $from}
            }
        }' > provenance.json
    "$cosign" attest-blob --yes --new-bundle-format=false --type slsaprovenance1 --predicate provenance.json \
        --output-signature "dist/nativelink-$version.intoto.jsonl" \
        --output-certificate "dist/nativelink-$version.intoto.jsonl.pem" "dist/nativelink-$version.sha256"

    echo "--- :github: Draft release $tag"
    local file name old
    if [[ -z $id ]]; then
        id=$(jq -n --arg tag "$tag" --arg url "$BUILDKITE_BUILD_URL" \
            '{tag_name: $tag, name: $tag, draft: true, body: "Release notes go here. Publish by unblocking \($url)."}' |
            api -X POST "https://api.github.com/repos/$repo/releases" --data @- | jq -er .id)
    fi
    for file in dist/*; do
        name=${file#dist/}
        old=$(api "https://api.github.com/repos/$repo/releases/$id/assets?per_page=100" |
            jq -r --arg name "$name" 'first(.[] | select(.name == $name)) | .id // empty')
        [[ -z $old ]] || api -X DELETE "https://api.github.com/repos/$repo/releases/assets/$old" > /dev/null
        api -X POST -H 'Content-Type: application/octet-stream' --data-binary "@$file" \
            "https://uploads.github.com/repos/$repo/releases/$id/assets?name=$name" > /dev/null
    done
    url=$(api "https://api.github.com/repos/$repo/releases/$id" | jq -r .html_url)
    buildkite-agent annotate --style success --context release-assets \
        "Signed assets are on [$tag]($url). Write the notes there, then unblock **Publish**."
}

case $mode in
check) echo "$tag is $(git rev-parse HEAD)." ;;
assets) assets ;;
publish)
    [[ $release == true ]] || off "Didn't publish $tag."
    id=$(release_id)
    [[ -n $id ]] || {
        echo "No release for $tag." >&2
        exit 1
    }
    url=$(jq -n '{draft: false, make_latest: "true"}' |
        api -X PATCH "https://api.github.com/repos/$repo/releases/$id" --data @- | jq -r .html_url)
    buildkite-agent annotate --style success --context release-publish "Published [$tag]($url)."
    ;;
refs)
    [[ $release == true ]] || off "Didn't check the release references."
    # Readers copy the snippets from main, so check main's, as GitHub did.
    git fetch --no-tags --quiet origin "+refs/heads/main:refs/remotes/origin/main"
    main=$(mktemp -d)
    git worktree add --quiet --detach "$main" origin/main
    cd "$main"
    tools nixpkgs#nodejs_22 --command node web/apps/docs/scripts/check-release-refs.mjs --resolve --wait 4800
    ;;
config-reference)
    [[ $release == true ]] || off "Didn't open the config reference pull request."
    exec .buildkite/docs-pr.sh config-reference
    ;;
*)
    echo "Unknown mode $mode." >&2
    exit 1
    ;;
esac
