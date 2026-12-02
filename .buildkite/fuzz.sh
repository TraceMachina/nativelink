#!/usr/bin/env bash
# CI / Fuzz: builds every ClusterFuzzLite target once, then fuzzes them all in
# parallel, on the Docker daemon beside the trusted warm agents.
set -euo pipefail

: "${DOCKER_HOST:?This agent has no Docker daemon.}"

seconds=${FUZZ_SECONDS:-600}
runner=gcr.io/oss-fuzz-base/base-runner@sha256:339a7b05b43629820d5305ce2090a3f82b8c5057d0cc57a44ba9e75b7adaa7d4
# Under /cache, which the Docker daemon also mounts, so bind mounts resolve.
# The cargo caches and corpora stay between jobs; the build output doesn't.
root=/cache/fuzz
out=$root/out
crashes=$root/crashes/$BUILDKITE_JOB_ID
rm -rf "$out"
mkdir -p "$out" "$crashes" "$root/target" "$root/registry" "$root/corpus"
trap 'rm -rf "$out" "$crashes"' EXIT

echo "--- :docker: Building the fuzz targets"
docker build --file .clusterfuzzlite/Dockerfile --tag nativelink-fuzz-builder .
docker run --rm \
    --env FUZZING_LANGUAGE=rust --env SANITIZER=address --env ARCHITECTURE=x86_64 \
    --volume "$out:/out" \
    --volume "$root/target:/src/nativelink/nativelink-test/fuzz/target" \
    --volume "$root/registry:/rust/registry" \
    nativelink-fuzz-builder compile

mapfile -t targets < <(find "$out" -maxdepth 1 -type f -executable -printf '%f\n' | grep -v -E '\.|^llvm-symbolizer$' | sort)
[ "${#targets[@]}" -gt 0 ] || {
    echo "No fuzz targets were built." >&2
    exit 1
}

echo "+++ :bug: Fuzzing ${targets[*]} for $seconds s each"
pids=()
for target in "${targets[@]}"; do
    mkdir -p "$root/corpus/$target"
    # LeakSanitizer stops the process's threads with ptrace.
    docker run --rm --cap-add SYS_PTRACE --shm-size 2g \
        --env FUZZING_ENGINE=libfuzzer --env SANITIZER=address --env RUN_FUZZER_MODE=batch \
        --env CORPUS_DIR=/corpus \
        --volume "$out:/out:ro" \
        --volume "$root/corpus/$target:/corpus" \
        --volume "$crashes:/crashes" \
        "$runner" run_fuzzer "$target" \
        -max_total_time="$seconds" -artifact_prefix="/crashes/$target-" -print_final_stats=1 \
        > "$crashes/$target.log" 2>&1 &
    pids+=("$!")
done

failed=()
for i in "${!targets[@]}"; do
    if ! wait "${pids[$i]}"; then
        failed+=("${targets[$i]}")
    fi
done

for target in "${targets[@]}"; do
    echo "--- :bug: $target"
    tail -n 40 "$crashes/$target.log"
done

if [ "${#failed[@]}" -gt 0 ]; then
    echo "+++ :warning: Crashes in ${failed[*]}; inputs are this job's artifacts"
    (cd "$crashes" && buildkite-agent artifact upload "*")
    exit 1
fi
echo "No crashes in ${targets[*]}."
