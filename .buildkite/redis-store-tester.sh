#!/usr/bin/env bash
# CI / Bazel's Redis store tester, against local Redis servers in place of its
# Docker Compose file: standard with a replica, sentinel, and a 6-node cluster.
set -euo pipefail

# The Redis 8.4 GitHub's Compose file runs, with the modules its image loads
# (the tester needs search's FT.* commands), taken from the image without Docker.
image=docker.io/library/redis@sha256:0a0f28c99ae50da4e0504499d2cd5b41746135c64f28ec42c88dafad93f60d41 # 8.4-bookworm, linux/amd64
redis=$HOME/.cache/redis-${image##*:}
if [[ ! -x $redis/usr/local/bin/redis-server ]]; then
    echo "--- :redis: Extracting Redis from $image"
    crane=$(nix build --no-link --print-out-paths --no-write-lock-file --inputs-from . nixpkgs#crane)
    rm -rf "$redis.partial"
    mkdir -p "$redis.partial"
    "$crane/bin/crane" export "$image" - | tar -x -C "$redis.partial" usr/local/bin usr/local/lib/redis/modules
    rm -rf "$redis"
    mv "$redis.partial" "$redis"
fi
modules=()
shopt -s nullglob
for module in "$redis"/usr/local/lib/redis/modules/*.so; do modules+=(--loadmodule "$module"); done
shopt -u nullglob
if [[ ${#modules[@]} -eq 0 ]]; then
    echo "No Redis modules in $redis; the tester needs search's FT.* commands." >&2
    exit 1
fi
redis=$redis/usr/local

echo "--- :redis: Starting Redis"
ports=(6379 6380 26379 7000 7001 7002 7003 7004 7005)
# Servers from a job killed before its cleanup still hold the ports, and an
# old cluster node fails --cluster create.
for port in "${ports[@]}"; do
    "$redis/bin/redis-cli" -p "$port" shutdown nosave > /dev/null 2>&1 || true
done
for port in "${ports[@]}"; do
    for _ in $(seq 50); do
        "$redis/bin/redis-cli" -p "$port" ping > /dev/null 2>&1 || break
        sleep 0.2
    done
done
work=$(mktemp -d)
cleanup() {
    local pids=()
    for pid in "$work"/*.pid; do
        if [[ -e $pid ]]; then pids+=("$(cat "$pid")"); fi
    done
    kill "${pids[@]}" 2> /dev/null || true
    # They keep writing to their directories until they exit.
    for pid in "${pids[@]}"; do
        for _ in $(seq 50); do
            kill -0 "$pid" 2> /dev/null || break
            sleep 0.2
        done
    done
    rm -rf "$work" || true
}
trap cleanup EXIT

start() {
    local name=$1
    shift
    mkdir "$work/$name"
    "$redis/bin/redis-server" "$@" --dir "$work/$name" --daemonize yes \
        --pidfile "$work/$name.pid" --logfile "$work/$name.log" --save "" --enable-debug-command yes "${modules[@]}"
}
# wait_for <text> <port> <command...>: until the command's output contains text.
wait_for() {
    for _ in $(seq 60); do
        if "$redis/bin/redis-cli" -p "$2" "${@:3}" 2> /dev/null | grep -q "$1"; then return; fi
        sleep 1
    done
    echo "Redis on port $2 did not become ready" >&2
    tail -n 20 "$work"/*.log >&2
    exit 1
}

start primary --port 6379
start replica --port 6380 --replicaof 127.0.0.1 6379
cat > "$work/sentinel.conf" << CONF
port 26379
sentinel monitor master 127.0.0.1 6379 1
sentinel down-after-milliseconds master 1000
sentinel failover-timeout master 5000
sentinel parallel-syncs master 1
CONF
mkdir "$work/sentinel"
"$redis/bin/redis-server" "$work/sentinel.conf" --sentinel --dir "$work/sentinel" --daemonize yes \
    --pidfile "$work/sentinel.pid" --logfile "$work/sentinel.log"

nodes=()
for port in 7000 7001 7002 7003 7004 7005; do
    start "cluster-$port" --port "$port" --cluster-enabled yes --cluster-node-timeout 5000 \
        --cluster-config-file "$work/nodes-$port.conf"
    nodes+=("127.0.0.1:$port")
done
wait_for PONG 7005 ping
"$redis/bin/redis-cli" --cluster create "${nodes[@]}" --cluster-replicas 1 --cluster-yes
wait_for cluster_state:ok 7000 cluster info
wait_for connected_slaves:1 6379 info replication
wait_for 6379 26379 sentinel get-master-addr-by-name master

export RUST_LOG=trace REDIS_HOST=localhost MAX_LOOPS=10
for mode in sentinel standard cluster; do
    echo "+++ :redis: Store tester, $mode"
    .buildkite/test-bazel.sh run //:redis_store_tester --verbose_failures -- \
        --redis-mode "$mode" --mode sequential
done
