# Copyright 2026 Trace Machina, Inc. All rights reserved.
#
# Licensed under the Business Source License, Version 1.1 (the "License");
# you may not use this file except in compliance with the License.
# You may request a copy of the License by emailing contact@nativelink.com.
#
# Use of this module requires an enterprise license agreement, which can be
# attained by emailing contact@nativelink.com or signing up for Nativelink
# Cloud at app.nativelink.com.
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Custom Bazel test rule that pulls a large checksum-addressed baseline
artifact from NativeLink CAS only during the remote test execution phase.

Host developer machines never download the multi-gigabyte baseline: the BUILD
file only pins a checksum string (`baseline_checksum`). On the remote execution
worker, the generated test wrapper calls `nativelink-artifacts fetch` against a
worker-local persistent disk cache directory and hands the cached read-only
file path directly to the proximity-check test binary.
"""

def _artifact_proximity_test_impl(ctx):
    wrapper = ctx.actions.declare_file(ctx.label.name + "_wrapper.sh")
    fetcher = ctx.executable._fetcher
    test_bin = ctx.executable.test_binary

    extra_flags = []
    if ctx.attr.use_zstd:
        extra_flags.append("--zstd")
    if ctx.attr.fallback_url:
        extra_flags.extend([
            "--fallback-url",
            ctx.attr.fallback_url,
            "--backfill-cas",
        ])

    script = """#!/usr/bin/env bash
set -euo pipefail

FETCHER="{fetcher}"
TEST_BIN="{test_bin}"
CHECKSUM="{checksum}"
INSTANCE="{instance}"
MAX_DISTANCE="{max_distance}"

# Workers should expose a persistent local disk cache directory (e.g. NVMe
# volume mounted into the worker environment) via NATIVELINK_ARTIFACTS_CACHE_DIR
# and the co-located NativeLink endpoint via NATIVELINK_ARTIFACTS_ENDPOINT.
CACHE_DIR="${{NATIVELINK_ARTIFACTS_CACHE_DIR:-/var/cache/nativelink-artifacts}}"
ENDPOINT="${{NATIVELINK_ARTIFACTS_ENDPOINT:-{default_endpoint}}}"

BASELINE_PATH="$("${{FETCHER}}" fetch "${{CHECKSUM}}" \\
  --endpoint "${{ENDPOINT}}" \\
  --instance-name "${{INSTANCE}}" \\
  --cache-dir "${{CACHE_DIR}}" \\
  --materialize path {extra_flags})"

exec "${{TEST_BIN}}" \\
  --baseline "${{BASELINE_PATH}}" \\
  --max-distance "${{MAX_DISTANCE}}" \\
  "$@"
""".format(
        fetcher = fetcher.short_path,
        test_bin = test_bin.short_path,
        checksum = ctx.attr.baseline_checksum,
        instance = ctx.attr.instance_name,
        max_distance = ctx.attr.max_distance,
        default_endpoint = ctx.attr.default_endpoint,
        extra_flags = " ".join(extra_flags),
    )

    ctx.actions.write(
        output = wrapper,
        content = script,
        is_executable = True,
    )

    runfiles = ctx.runfiles(files = [fetcher, test_bin])
    runfiles = runfiles.merge(ctx.attr._fetcher[DefaultInfo].default_runfiles)
    runfiles = runfiles.merge(ctx.attr.test_binary[DefaultInfo].default_runfiles)

    return [
        DefaultInfo(
            executable = wrapper,
            runfiles = runfiles,
        ),
    ]

artifact_proximity_test = rule(
    implementation = _artifact_proximity_test_impl,
    test = True,
    attrs = {
        "baseline_checksum": attr.string(
            mandatory = True,
            doc = "Content checksum (`sha256:<64-hex>` or `sha256:<64-hex>/<size>`) of the pinned baseline artifact.",
        ),
        "test_binary": attr.label(
            mandatory = True,
            executable = True,
            cfg = "target",
            doc = "Proximity-check binary accepting `--baseline <path>` and `--max-distance <float>`.",
        ),
        "max_distance": attr.string(
            default = "0.01",
            doc = "Maximum allowed distance metric between generated and baseline artifacts.",
        ),
        "instance_name": attr.string(
            default = "artifacts",
            doc = "Dedicated NativeLink REAPI instance name for retained artifacts.",
        ),
        "default_endpoint": attr.string(
            default = "grpc://127.0.0.1:50051",
            doc = "Fallback NativeLink gRPC endpoint if NATIVELINK_ARTIFACTS_ENDPOINT is unset.",
        ),
        "use_zstd": attr.bool(
            default = True,
            doc = "Enable zstd wire compression when streaming from NativeLink CAS.",
        ),
        "fallback_url": attr.string(
            default = "",
            doc = "Optional Artifactory HTTP(S) URL used for read-through migration with automatic CAS backfill.",
        ),
        "_fetcher": attr.label(
            default = Label("//nativelink-artifacts:nativelink-artifacts-cli"),
            executable = True,
            cfg = "exec",
        ),
    },
    doc = "Runs a proximity regression test against a large checksum-addressed baseline stored in NativeLink CAS.",
)
