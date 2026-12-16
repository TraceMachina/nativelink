#!/usr/bin/env bash
set -euo pipefail

# The Bazel command and its arguments; `test //...` unless given.
if [[ $# -eq 0 ]]; then set -- test //...; fi
command=$1
shift

endpoint=grpcs://ci.nativelink.com:443
worker_image=docker.io/library/node:22-bookworm@sha256:0e5f906573693feaa1e21057ebdcfdb5bd5021f050b2dc7c9deceb629c7da2a8

repo=${BUILDKITE_REPO#https://github.com/}
repo=${repo%.git}

oidc=$(buildkite-agent oidc request-token --audience https://ci.nativelink.com --lifetime 3600)

flags=(
    --config=nl-toolchain
    --config=nl-quiet
    --lockfile_mode=error
    --verbose_failures
    --build_metadata=ROLE=CI
    --build_metadata=ci=buildkite
    --build_metadata=pipeline="$(python3 tools/ci/ci_stage.py)"
    --build_metadata=job="$BUILDKITE_BUILD_NUMBER"
    --build_metadata=stage="$BUILDKITE_STEP_KEY"
    --build_metadata=ci_url="$BUILDKITE_BUILD_URL"
    --build_metadata=branch="$BUILDKITE_BRANCH"
    --build_metadata=commit="$BUILDKITE_COMMIT"
    --build_metadata=pr="$BUILDKITE_PULL_REQUEST"
    --build_metadata=repo="$repo"
    --build_metadata=runner="$BUILDKITE_AGENT_NAME"
    --build_metadata=author="$BUILDKITE_BUILD_CREATOR_EMAIL"
    --build_metadata=job_started="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    # Note we don't call it anything starting BUILDKITE as those get trimmed out currently
    --build_metadata=bk-oidc="$oidc"
    # Part of every cache key: both lanes must pass the same values.
    --extra_toolchains=@@rules_python++python+pythons_hub//:all
    --remote_default_exec_properties=container-image="$worker_image"
    --remote_default_exec_properties=cpu_count=1000
    --remote_default_exec_properties=memory_kb=2000000
    --remote_default_exec_properties=disk_kb=1000000
)

# The credential helper adds the key, so it never appears in argv.
cache_flags=(
    --config=nl-cache
    --remote_cache="$endpoint"
    --remote_instance_name=main
    --credential_helper=ci.nativelink.com="$PWD/tools/ci/benchmark_credentials.py"
    --remote_header=x-nativelink-project=nativelink-github-ci
)
NL_ENDPOINTS=$endpoint
export NL_ENDPOINTS

if [[ $BUILDKITE_PIPELINE_SLUG == *-forks ]]; then
    # Fork code can read this key, so it must only read the cache.
    if NL_API_KEY=$(buildkite-agent secret get NATIVELINK_READ_KEY 2> /dev/null); then
        export NL_API_KEY
        flags+=("${cache_flags[@]}" --remote_upload_local_results=false)
    else
        echo "No read-only cache key in this cluster: building without a remote cache."
    fi
    # Set by nix develop's lre.bazelrc on trusted builds, and part of every cache key.
    flags+=(--action_env=BAZEL_DO_NOT_DETECT_CPP_TOOLCHAIN=1)
    # The pod requests 2 CPUs on a shared node; sized to the node, local tests
    # starve each other past the 60 s short timeout.
    flags+=(--local_resources=cpu=2)
    exec ./tools/bazel-retry.sh "$command" "${flags[@]}" "$@"
fi

# Only main uploads local results; remote actions are cached either way.
upload=false
if [ "$BUILDKITE_BRANCH" = main ] && [ "$BUILDKITE_PULL_REQUEST" = false ]; then
    upload=true
fi

NL_API_KEY=$(buildkite-agent secret get NATIVELINK_API_KEY)
export NL_API_KEY

flags+=(
    "${cache_flags[@]}"
    --config=nl-rbe
    --remote_executor="$endpoint"
    --bes_backend="$endpoint"
    --bes_header=x-nativelink-project=nativelink-github-ci
    --bes_results_url=https://ci.nativelink.com/a/loadtest/build/
    --remote_upload_local_results="$upload"
    --jobs=48
)

# Host Bazel must not load the dev shell's C++ libraries.
exec nix develop --impure --command \
    env -u LD_LIBRARY_PATH ./tools/bazel-retry.sh "$command" "${flags[@]}" "$@"
