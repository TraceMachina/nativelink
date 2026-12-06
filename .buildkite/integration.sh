#!/usr/bin/env bash
# CI / Integration: builds the Compose image, then runs run_integration_tests.sh
# against it, on the Docker daemon beside the trusted warm agents.
set -euo pipefail

: "${DOCKER_HOST:?This agent has no Docker daemon.}"

work=$(mktemp -d)
trap 'pkill -f "docker events --filter type=container" || true; rm -rf "$work"' EXIT
repo=${BUILDKITE_REPO#https://github.com/}
repo=${repo%.git}

endpoint=grpcs://ci.nativelink.com:443
worker_image=docker.io/library/node:22-bookworm@sha256:0e5f906573693feaa1e21057ebdcfdb5bd5021f050b2dc7c9deceb629c7da2a8

# Only main uploads local results, as in test-bazel.sh.
upload=false
if [ "$BUILDKITE_BRANCH" = main ] && [ "$BUILDKITE_PULL_REQUEST" = false ]; then
    upload=true
fi

# The image build mounts these as secrets, so the key never lands in a layer.
# The key goes through a credential helper, not a header flag, so it stays out
# of the command line Bazel reports in its build events.
(umask 077 && buildkite-agent secret get NATIVELINK_API_KEY > "$work/api-key")
{
    echo "common --config=nl-cache"
    echo "common --config=nl-rbe"
    echo "common --remote_cache=$endpoint"
    echo "common --remote_executor=$endpoint"
    echo "common --remote_instance_name=main"
    echo "common --remote_default_exec_properties=container-image=$worker_image"
    echo "common --remote_default_exec_properties=cpu_count=1000"
    echo "common --remote_default_exec_properties=memory_kb=2000000"
    echo "common --remote_default_exec_properties=disk_kb=1000000"
    # Part of every cache key, as in test-bazel.sh, so the build reuses main's results.
    echo "common --extra_toolchains=@@rules_python++python+pythons_hub//:all"
    echo "common --action_env=BAZEL_DO_NOT_DETECT_CPP_TOOLCHAIN=1"
    echo "common --remote_upload_local_results=$upload"
    echo "common --credential_helper=ci.nativelink.com=/root/nativelink/.buildkite/docker-build-credentials.sh"
    echo "common --remote_header=x-nativelink-project=nativelink-github-ci"
    # Build events, so the build shows on ci.nativelink.com.
    echo "common --bes_backend=$endpoint"
    echo "common --bes_header=x-nativelink-project=nativelink-github-ci"
    echo "common --bes_results_url=https://ci.nativelink.com/a/loadtest/build/"
    # The NAT gateway drops connections idle for 350 s without telling either
    # end. Keepalives hold execution streams open, and catch a dropped one.
    echo "common --grpc_keepalive_time=30s"
    echo "common --grpc_keepalive_timeout=20s"
} > "$work/user.bazelrc"
{
    echo "common --build_metadata=ROLE=CI"
    echo "common --build_metadata=ci=buildkite"
    echo "common --build_metadata=pipeline=$(python3 .github/scripts/ci_stage.py)"
    echo "common --build_metadata=job=$BUILDKITE_BUILD_NUMBER"
    echo "common --build_metadata=stage=$BUILDKITE_STEP_KEY"
    echo "common --build_metadata=ci_url=$BUILDKITE_BUILD_URL"
    echo "common --build_metadata=branch=$BUILDKITE_BRANCH"
    echo "common --build_metadata=commit=$(git rev-parse HEAD)"
    echo "common --build_metadata=pr=$BUILDKITE_PULL_REQUEST"
    echo "common --build_metadata=repo=$repo"
} > "$work/ci-metadata.bazelrc"

echo "--- :docker: Building the Compose image"
# Plain lines, so Bazel's output and summary stay readable in the job log.
docker build \
    --progress=plain \
    --file deployment-examples/docker-compose/Dockerfile \
    --build-arg OPT_LEVEL=fastbuild \
    --build-arg ADDITIONAL_BAZEL_FLAGS=--extra_toolchains=@rust_toolchains//:all \
    --secret id=nativelink-bazelrc,src="$work/user.bazelrc" \
    --secret id=ci-metadata,src="$work/ci-metadata.bazelrc" \
    --secret id=nativelink-api-key,src="$work/api-key" \
    --tag trace_machina/nativelink:latest \
    .

# The runner calls sudo, which the agent lacks and root doesn't need, and perl.
mkdir "$work/bin"
printf '#!/bin/sh\nexec "$@"\n' > "$work/bin/sudo"
chmod +x "$work/bin/sudo"
PERL=$(nix build --no-link --print-out-paths --no-write-lock-file --inputs-from . 'nixpkgs#perl^out')
SHIMS=$work/bin
export PERL SHIMS
# Upload-dependent tests (chunking_cache_test, simple_cache_test) skip unless 1.
NL_LOCAL_UPLOADS=$([ "$upload" = true ] && echo 1 || echo 0)
export NL_LOCAL_UPLOADS

# A Compose container that fails, such as the worker, leaves its test waiting
# for ever, and the runner removes it with its log. Print the log as it exits.
docker events --filter type=container --filter event=die \
    --format '{{.Actor.Attributes.name}} {{.Actor.Attributes.exitCode}}' |
    while read -r name code; do
        case $code in 0 | 137 | 143) continue ;; esac
        echo "+++ :warning: $name exited with status $code"
        docker logs --tail 50 "$name" 2>&1 || true
    done &

echo "+++ :docker: Integration tests"
# Expands inside the dev shell. Host Bazel must not load its C++ libraries, nor
# the dev shell's lre.bazelrc: GitHub runs these tests without it, and its LRE
# platforms break chunking_cache_test.
# shellcheck disable=SC2016
nix develop --impure --command bash -euo pipefail -c '
unset LD_LIBRARY_PATH
rm -f lre.bazelrc
PATH=$SHIMS:$PERL/bin:$PATH
./run_integration_tests.sh
'
