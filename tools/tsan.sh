#!/bin/bash
# Copyright 2022 Trace Machina, Inc. All rights reserved.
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

set -euo pipefail

sanitizer=$1
shift

if [[ $OSTYPE == darwin* ]]; then
    shopt -s failglob
    runtime=("${TEST_SRCDIR:-$0.runfiles}"/*/rustc/*/lib/rustlib/*/lib/librustc-nightly_rt."$sanitizer".dylib)
    export DYLD_LIBRARY_PATH="${runtime[0]%/*}${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}"
fi

if [[ $sanitizer == asan ]]; then
    exec "$@"
fi

export TMPDIR="${TEST_TMPDIR:-${TMPDIR:-/tmp}}"
tsan_suppressions_file=$(mktemp -t tsan_suppressions.XXXXXX)
trap 'rm -f "$tsan_suppressions_file"' EXIT

cat << EOF > "$tsan_suppressions_file"
race:std::rt::lang_start_internal
EOF

export TSAN_OPTIONS="suppressions=$tsan_suppressions_file"
export RUST_TEST_THREADS=1
# Note: We cannot use `exec` here or else our `trap` cleanup will not run.
"$@"
