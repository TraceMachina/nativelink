#!/usr/bin/env bash
# Copyright 2026 Trace Machina, Inc. All rights reserved.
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

# Runs tests/redis_sentinel_failover_test.rs against a real sentinel set on
# Docker: a master, a replica and three sentinels in one container
# (start.sh), so every address the sentinels hand out (127.0.0.1:<port>)
# means the same inside it and on this machine through the published ports.
# Cuts are iptables DROP rules inside that container (cut.sh): no reset
# reaches anyone.
#
# Usage: run.sh [redis image] [extra cargo test arguments...]
#   e.g. run.sh redis:7.4-alpine
#        run.sh redis:6.2-alpine
set -euo pipefail

IMAGE="${1:-redis:7.4-alpine}"
shift || true
NAME="nativelink-sentinel-test-$$"
SENTINELS="27301 27302 27303"
cd "$(dirname "$0")/../../.."

cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }
trap cleanup EXIT

PUBLISH=()
for port in 17301 17302 $SENTINELS; do PUBLISH+=(-p "127.0.0.1:$port:$port"); done

docker run -d --name "$NAME" --cap-add NET_ADMIN "${PUBLISH[@]}" \
  -v "$PWD/nativelink-store/tests/redis_sentinel:/harness:ro" "$IMAGE" sh /harness/start.sh >/dev/null

# Ready once every sentinel knows the other two and the replica.
for _ in $(seq 1 60); do
  ok=1
  for port in $SENTINELS; do
    peers=$(docker exec "$NAME" redis-cli -p "$port" sentinel sentinels mymaster 2>/dev/null | grep -c '^name$' || true)
    replicas=$(docker exec "$NAME" redis-cli -p "$port" sentinel replicas mymaster 2>/dev/null | grep -c '^name$' || true)
    [ "$peers" = 2 ] && [ "$replicas" = 1 ] || ok=0
  done
  [ "$ok" = 1 ] && break
  sleep 1
done
[ "$ok" = 1 ] || { echo "sentinel set did not come up"; docker logs "$NAME"; exit 1; }
echo "sentinel set up on $IMAGE ($(docker exec "$NAME" redis-server --version | cut -d' ' -f3))"

export NATIVELINK_TEST_REDIS_SENTINEL="redis+sentinel://127.0.0.1:27301/?sentinelServiceName=mymaster"
export NATIVELINK_TEST_REDIS_CUT="docker exec $NAME sh /harness/cut.sh"
cargo test -p nativelink-store --test redis_sentinel_failover_test -- --test-threads=1 --nocapture "$@"
