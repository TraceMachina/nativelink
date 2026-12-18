# syntax=docker/dockerfile:1

# Copyright 2022-2025 Trace Machina, Inc. All rights reserved.
#
# Licensed under the Functional Source License, Version 1.1, Apache 2.0 Future License (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#    See LICENSE file for details
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Current supported Ubuntu version, Noble Numbat aka 24.04 LTS
# Locked down to a specific revision to avoid issues with package versions
# Bazelisk (the Bazel launcher). Defaults are picked per build architecture
# (linux-amd64 vs linux-arm64) in the dependencies stage; override these to
# pin a specific binary.
ARG BAZELISK_URL
ARG BAZELISK_SHA256
# `--compilation_mode` to pass into bazel (eg: opt, dbg, fastbuild).
ARG OPT_LEVEL=opt
# Additional bazel flags.
ARG ADDITIONAL_BAZEL_FLAGS=
# Bash arguments may be passed in here to install any additional dependencies
# needed by the user. Useful if your worker needs specific dependencies installed.
ARG ADDITIONAL_SETUP_WORKER_CMD=

FROM ubuntu:noble-20250925@sha256:728785b59223d755e3e5c5af178fab1be7031f3522c5ccd7a0b32b80d8248123 AS dependencies
ARG BAZELISK_URL
ARG BAZELISK_SHA256
ARG TARGETARCH
COPY ./tools/bazel-retry.sh /usr/local/bin/bazel-retry
RUN ARCH_SUFFIX=amd64 \
    && if [ "$TARGETARCH" = "arm64" ]; then ARCH_SUFFIX=arm64; fi \
    && BAZELISK_URL="${BAZELISK_URL:-https://github.com/bazelbuild/bazelisk/releases/download/v1.25.0/bazelisk-linux-${ARCH_SUFFIX}}" \
    && if [ -z "$BAZELISK_SHA256" ]; then \
         if [ "$TARGETARCH" = "arm64" ]; then \
           BAZELISK_SHA256=4c8d966e40ac2c4efcc7f1a5a5cceef2c0a2f16b957e791fa7a867cce31e8fcb; \
         else \
           BAZELISK_SHA256=fd8fdff418a1758887520fa42da7e6ae39aefc788cf5e7f7bb8db6934d279fc4; \
         fi; \
       fi \
    && apt-get update \
    && DEBIAN_FRONTEND=noninteractive \
    apt-get install --no-install-recommends -y \
        git=1:2.43.0-1ubuntu7.5 \
        gcc=4:13.2.0-7ubuntu1 \
        g++=4:13.2.0-7ubuntu1 \
        python3=3.12.3-0ubuntu2.1 \
        ca-certificates=20261130ubuntu0.24.04.1 \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* \
    && python3 -c 'import hashlib, pathlib, stat, sys, urllib.request; data = urllib.request.urlopen(sys.argv[1], timeout=60).read(); digest = hashlib.sha256(data).hexdigest(); assert digest == sys.argv[2], f"sha256 mismatch: {digest}"; path = pathlib.Path("/usr/local/bin/bazel"); path.write_bytes(data); path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)' "$BAZELISK_URL" "$BAZELISK_SHA256" \
    && chmod +x /usr/local/bin/bazel-retry

# Build the binary.
FROM dependencies AS builder
WORKDIR /root/nativelink
COPY . .
ARG OPT_LEVEL
ARG ADDITIONAL_BAZEL_FLAGS
# --batch skips the long-lived Bazel server, which fails on ARM64.
# A separate --output_base makes rustc load one rlib through
# `/tmp/bazel_output/execroot/...` and another through `bazel-out/...`.
# It then rejects them as two versions of the same crate.
# CI's API key, read by .buildkite/docker-build-credentials.sh; optional, like the others.
RUN --mount=type=secret,id=nativelink-bazelrc,target=/root/nativelink/user.bazelrc \
    --mount=type=secret,id=ci-metadata,target=/root/nativelink/ci-metadata.bazelrc \
    --mount=type=secret,id=nativelink-api-key \
    bazel-retry \
    --batch \
    build -c ${OPT_LEVEL} ${ADDITIONAL_BAZEL_FLAGS} nativelink && \
    cp ./bazel-bin/nativelink /root/nativelink-bin

# Go back to a fresh ubuntu container and copy only the compiled binary.
FROM ubuntu:noble-20250925@sha256:728785b59223d755e3e5c5af178fab1be7031f3522c5ccd7a0b32b80d8248123 AS final
COPY --from=builder /root/nativelink-bin /usr/local/bin/nativelink

ARG ADDITIONAL_SETUP_WORKER_CMD

RUN apt-get update \
    && apt-get install -y --no-install-recommends curl=8.5.0-2ubuntu10.16 \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* \
    && bash -ueo pipefail -c "${ADDITIONAL_SETUP_WORKER_CMD}" \
    && mkdir -p /root/.cache/nativelink

EXPOSE 50051/tcp 50052/tcp
CMD ["nativelink"]
