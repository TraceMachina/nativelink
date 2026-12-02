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

# Cuts inside the harness container with iptables DROP, so nothing gets a
# reset. Every server runs under its own uid (start.sh):
#   all <port>       every packet to and from that Redis
#   peers <port>     that Redis from the other servers and the sentinels;
#                    the client outside still reaches it
#   minority <port>  that Redis and sentinel 27301 from the rest, and the
#                    client from the rest: the client sees only the
#                    minority side
#   ask <port>       print the master port the sentinel on <port> names
#   epoch            print the configuration epoch sentinel 27301 holds
#   failover         ask sentinel 27301 for a failover, print its answer
#   sentinels <port> start the three sentinels afresh, with no saved state,
#                    watching the master on <port>
#   heal             remove every cut
uid_of() {
  case $1 in
    17301) echo 1001 ;; 17302) echo 1002 ;;
    27301) echo 1003 ;; 27302) echo 1004 ;; 27303) echo 1005 ;;
  esac
}
case $1 in
  all)
    iptables -I INPUT -p tcp --dport "$2" -j DROP
    iptables -I OUTPUT -p tcp --sport "$2" -j DROP
    ;;
  peers)
    iptables -I INPUT -i lo -p tcp --dport "$2" -j DROP
    iptables -I OUTPUT -o lo -p tcp --sport "$2" -j DROP
    ;;
  minority)
    other=17301
    [ "$2" = 17301 ] && other=17302
    for port in "$other" 27302 27303; do
      iptables -I OUTPUT -o lo -m owner --uid-owner "$(uid_of "$port")" -p tcp \
        -m multiport --dports "$2,27301" -j DROP
    done
    for port in "$2" 27301; do
      iptables -I OUTPUT -o lo -m owner --uid-owner "$(uid_of "$port")" -p tcp \
        -m multiport --dports "$other,27302,27303" -j DROP
    done
    iptables -I INPUT ! -i lo -p tcp -m multiport --dports "$other,27302,27303" -j DROP
    ;;
  ask)
    redis-cli -p "$2" sentinel get-master-addr-by-name mymaster | tail -1
    ;;
  epoch)
    redis-cli -p 27301 sentinel master mymaster | grep -A1 '^config-epoch$' | tail -1
    ;;
  failover)
    redis-cli -p 27301 sentinel failover mymaster
    ;;
  sentinels)
    for port in 27301 27302 27303; do
      redis-cli -p "$port" shutdown nosave >/dev/null 2>&1 || true
      while redis-cli -p "$port" ping >/dev/null 2>&1; do sleep 0.1; done
    done
    for port in 27301 27302 27303; do
      printf 'port %s\nprotected-mode no\ndir /tmp\nsentinel monitor mymaster 127.0.0.1 %s 2\nsentinel down-after-milliseconds mymaster 3000\nsentinel failover-timeout mymaster 10000\n' "$port" "$2" > "/tmp/sentinel-$port.conf"
      chown "$(uid_of "$port"):$(uid_of "$port")" "/tmp/sentinel-$port.conf"
      setpriv --reuid="$(uid_of "$port")" --regid="$(uid_of "$port")" --clear-groups \
        redis-sentinel "/tmp/sentinel-$port.conf" --daemonize yes
    done
    ;;
  heal)
    iptables -F INPUT
    iptables -F OUTPUT
    ;;
esac
