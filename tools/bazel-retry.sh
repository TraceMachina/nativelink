#!/bin/bash
set -o pipefail
BAZEL_LOG=$(mktemp -t bazel-retry.XXXXXX)
trap 'rm -f "${BAZEL_LOG}"' EXIT
# Bazel's downloader retry only covers truncated downloads, not HTTP 5xx/403 failures,
# so a flaky fetch aborts the build with no retry. We retry the download in this case.
# The gRPC remote cache/exec endpoint has the same gap: a transient
# connection-refused or UNAVAILABLE during the capabilities query fails the
# build outright (2026-10-01: "Failed to query remote execution capabilities:
# ... Connection refused: cas-*:443" turned an unrelated merge red), so those
# ERROR patterns are retried too, as is a remote action that gets UNAVAILABLE
# (2026-12-03: an HTTP 502 from the endpoint failed build 188's Bazel test).
delay=5
remote_retried=0
for attempt in 1 2 3; do
    if exec bazel "$@" 2>&1 | tee "${BAZEL_LOG}"; then
        exit 0
    fi
    # Missing blobs cannot be repaired by repeating the same remote request:
    # go local at once, keeping genuine compiler/test failures visible. An
    # unreachable remote is different: a blip is far more common than an
    # outage, so it gets one cached retry first and goes local only if the
    # capabilities query still fails. Both match remote errors specifically,
    # not generic warnings or connection failures from the application under
    # test.
    missing='^ERROR:.*lost input too many times'
    unreachable='^ERROR:.*(Failed to query remote execution capabilities:.*(Connection refused|Connection reset|Connection timed out|UNAVAILABLE|DEADLINE_EXCEEDED|deadline exceeded)|Failed to fetch blobs because of a remote cache error|Remote download idle timeout exceeded|\(Exit 34\): .*UNAVAILABLE)'
    # Judged per attempt: THIS log's failure decides what happens next.
    # remote_retried only records that an earlier attempt already spent the
    # cached retry on an unreachable remote.
    unreachable_now=0
    if grep -Eq "${unreachable}" "${BAZEL_LOG}"; then
        unreachable_now=1
    fi
    # Go local for a lost input, or for an unreachable remote that already
    # had its cached retry, or that shows up on the last attempt when no
    # retry is left.
    if grep -Eq "${missing}" "${BAZEL_LOG}" || { [ "${unreachable_now}" = 1 ] && { [ "${remote_retried}" = 1 ] || [ "${attempt}" -ge 3 ]; }; }; then
        case "${1:-}" in
        build | test | run)
            bazel_command=$1
            shift
            echo "Remote cache is unavailable or missing inputs; retrying once without remote cache or execution."
            # Insert options before any '--' separating a run target's args.
            # Return this attempt's status, including genuine test failures.
            bazel "$bazel_command" --remote_cache= --remote_executor= "$@"
            exit $?
            ;;
        esac
    fi
    # Anything that is not an unreachable remote must still look transient
    # in its own right, or it is a real failure and stops here.
    transient='GET returned (403|429|5[0-9][0-9])|Bad Gateway|Connection (reset|timed out)|read timed out|Could not resolve host|TLS handshake timeout'
    # Go modules are fetched by gazelle's fetch_repo, not Bazel's downloader,
    # so a dropped connection to the module proxy is reported in Go's own
    # words, most often an HTTP/2 stream reset. Matched only on a fetch_repo
    # failure, so a test's own network errors still fail the build; a missing
    # module or a checksum mismatch matches none of these.
    go_fetch='fetch_repo: .*(stream error|server sent GOAWAY|connection reset by peer|i/o timeout|unexpected EOF|: 5[0-9][0-9] )'
    [ "${unreachable_now}" = 1 ] ||
        grep -E '^ERROR:' "${BAZEL_LOG}" |
        grep -Eq "${transient}|${go_fetch}" || {
        echo "Bazel failed (non-transient); not retrying"
        exit 1
    }
    [ "$attempt" -lt 3 ] || break
    if [ "${unreachable_now}" = 1 ]; then
        remote_retried=1
    fi
    echo "Transient fetch error (attempt ${attempt}); retrying in ${delay}s..."
    sleep "$delay"
    delay=$((delay * 2))
done
echo "Bazel still failing after 3 attempts."
exit 1
