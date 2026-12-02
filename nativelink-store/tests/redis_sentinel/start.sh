#!/bin/sh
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

# Runs inside the harness container: a master, a replica and three
# sentinels, each server under a uid of its own so that cut.sh can tell
# their connections apart on the loopback interface they share.
set -e
apk add --no-cache iptables >/dev/null
MASTER=17301
REPLICA=17302
uid=1000
for port in $MASTER $REPLICA; do
  uid=$((uid + 1))
  extra=""
  [ "$port" = "$REPLICA" ] && extra="--replicaof 127.0.0.1 $MASTER"
  # shellcheck disable=SC2086
  setpriv --reuid=$uid --regid=$uid --clear-groups redis-server --port "$port" \
    --protected-mode no --save '' --appendonly no --dir /tmp \
    --dbfilename "dump-$port.rdb" --daemonize yes $extra
done
sh /harness/cut.sh sentinels "$MASTER"
exec sleep infinity
