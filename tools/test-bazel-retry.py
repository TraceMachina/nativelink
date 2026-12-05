"""Exercise cache recovery without needing a live Bazel cache."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

WRAPPER = Path(__file__).with_name("bazel-retry.sh")


class BazelRetryTest(unittest.TestCase):
    def run_wrapper(self, outcomes, args):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            calls = root / "calls.jsonl"
            mock = root / "bazel"
            mock.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, pathlib, sys\n"
                "calls = pathlib.Path(os.environ['RETRY_TEST_CALLS'])\n"
                "count = len(calls.read_text().splitlines()) if calls.exists() else 0\n"
                "with calls.open('a') as f: f.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                "code, output = json.loads(os.environ['RETRY_TEST_OUTCOMES'])[count]\n"
                "print(output)\n"
                "sys.exit(code)\n"
            )
            mock.chmod(0o755)
            sleeper = root / "sleep"
            sleeper.write_text("#!/bin/sh\nexit 0\n")
            sleeper.chmod(0o755)
            env = dict(os.environ)
            env.update(
                PATH=f"{root}:{env['PATH']}",
                RETRY_TEST_CALLS=str(calls),
                RETRY_TEST_OUTCOMES=json.dumps(outcomes),
            )
            result = subprocess.run(
                ["bash", str(WRAPPER), *args], env=env, capture_output=True, text=True
            )
            invocations = [json.loads(line) for line in calls.read_text().splitlines()]
            return result.returncode, invocations

    def test_success_keeps_cache_and_arguments(self):
        args = ["test", "//...", "--lockfile_mode=error"]
        self.assertEqual(self.run_wrapper([(0, "passed")], args), (0, [args]))

    def test_cache_recovery_preserves_run_arguments_and_exit_status(self):
        for status in (0, 3):
            with self.subTest(status=status):
                args = ["run", "//:gazelle", "--", "-repo_root", "."]
                outcomes = [(1, "ERROR: lost input too many times (#21)"), (status, "done")]
                code, calls = self.run_wrapper(outcomes, args)
                self.assertEqual(code, status)
                local_args = ["run", "--remote_cache=", "--remote_executor=", *args[1:]]
                self.assertEqual(calls, [args, local_args])

    def test_cache_recovery_is_bounded(self):
        error = (1, "ERROR: lost input too many times (#21)")
        code, calls = self.run_wrapper([error, error], ["test", "//..."])
        self.assertEqual(code, 1)
        self.assertEqual(len(calls), 2)

    def test_real_failure_with_upload_warning_is_not_retried(self):
        output = "ERROR: compilation failed\nWARNING: Remote Cache: Received out of order data"
        code, calls = self.run_wrapper([(1, output)], ["test", "//..."])
        self.assertEqual(code, 1)
        self.assertEqual(len(calls), 1)

    UNREACHABLE = (
        "ERROR: compiler-rt/BUILD.bazel:533:11: Compiling floatuntidf.c failed: "
        "Failed to query remote execution capabilities: finishConnect(..) failed: "
        "Connection refused: cas-dev-builds.uc1.scdev.nativelink.net/35.238.66.93:443"
    )
    MISSING_BLOBS = (
        "ERROR: GoCompilePkg failed: Failed to fetch blobs because of a remote "
        "cache error.: Multiple errors during bulk transfer:"
    )
    STALLED_DOWNLOAD = (
        "ERROR: compiler-rt/BUILD.bazel:533:11: Compiling cmpdi2.c failed: (Exit 34): "
        "io.grpc.StatusRuntimeException: DEADLINE_EXCEEDED: Remote download idle "
        "timeout exceeded after PT1M for google.bytestream.ByteStream/Read"
    )
    BAD_GATEWAY = (
        "ERROR: nativelink-sim/BUILD.bazel:67:16: Testing "
        "//nativelink-sim:integration_tests/sim_catalogue_test_test failed: "
        "(Exit 34): UNAVAILABLE: HTTP status code 502"
    )

    def test_unreachable_remote_gets_one_cached_retry_then_goes_local(self):
        # A generic blob-fetch failure is a transfer problem, not a missing
        # input: it takes the same cached retry as an unreachable remote.
        args = ["test", "//...", "--test_output=errors", "--lockfile_mode=error"]
        local_args = ["test", "--remote_cache=", "--remote_executor=", *args[1:]]
        for error in (self.UNREACHABLE, self.MISSING_BLOBS, self.STALLED_DOWNLOAD, self.BAD_GATEWAY):
            for status in (0, 3):
                with self.subTest(error=error[:40], status=status):
                    outcomes = [(1, error), (1, error), (status, "finished")]
                    self.assertEqual(self.run_wrapper(outcomes, args), (status, [args, args, local_args]))

    def test_real_failure_after_a_remote_blip_is_not_retried(self):
        # The retry flag must not blind the wrapper to a genuine failure on
        # the attempt after an unreachable remote.
        args = ["test", "//..."]
        outcomes = [(1, self.UNREACHABLE), (1, "ERROR: compilation failed")]
        self.assertEqual(self.run_wrapper(outcomes, args), (1, [args, args]))

    def test_unreachable_remote_on_the_last_attempt_goes_local(self):
        # Two downloader blips used the retries; the remote's first failure
        # lands on the final attempt, where a local build is the only option.
        args = ["test", "//..."]
        local_args = ["test", "--remote_cache=", "--remote_executor=", *args[1:]]
        outcomes = [(1, "ERROR: GET returned 503"), (1, "ERROR: GET returned 503"), (1, self.UNREACHABLE), (0, "done")]
        self.assertEqual(self.run_wrapper(outcomes, args), (0, [args, args, args, local_args]))

    def test_cached_retry_is_keyed_on_the_remote_not_the_attempt(self):
        # A downloader blip first, then the first unreachable remote: the
        # remote still gets its cached retry rather than an uncached rebuild.
        args = ["test", "//..."]
        outcomes = [(1, "ERROR: GET returned 503"), (1, self.UNREACHABLE), (0, "passed")]
        self.assertEqual(self.run_wrapper(outcomes, args), (0, [args, args, args]))

    def test_unreachable_remote_blip_keeps_the_cache(self):
        args = ["test", "//..."]
        for error in (
            self.UNREACHABLE,
            "ERROR: Failed to query remote execution capabilities: DEADLINE_EXCEEDED: deadline exceeded after 59.9s",
        ):
            with self.subTest(error=error[:40]):
                self.assertEqual(self.run_wrapper([(1, error), (0, "passed")], args), (0, [args, args]))

    def test_application_connection_failure_is_not_retried(self):
        args = ["test", "//github-app/api:api_test"]
        error = "ERROR: api_test failed: Connection refused: localhost:5432"
        self.assertEqual(self.run_wrapper([(1, error)], args), (1, [args]))

    def test_test_failing_with_its_own_unavailable_is_not_retried(self):
        # Only Exit 34, a remote execution failure, marks UNAVAILABLE as the remote's.
        args = ["test", "//nativelink-store:unit_test"]
        error = "ERROR: Testing //nativelink-store:unit_test failed: (Exit 1): UNAVAILABLE: HTTP status code 502"
        self.assertEqual(self.run_wrapper([(1, error)], args), (1, [args]))

    def test_fetch_retry_keeps_cache(self):
        args = ["test", "//..."]
        outcomes = [(1, "ERROR: GET returned 503"), (0, "passed")]
        self.assertEqual(self.run_wrapper(outcomes, args), (0, [args, args]))

    GO_FETCH = (
        "ERROR: no such package '@@gazelle++go_deps+com_github_casbin_casbin_v2//': "
        "gazelle++go_deps+com_github_casbin_casbin_v2: fetch_repo: "
        "github.com/casbin/casbin/v2@v2.105.0: "
        'read "https://proxy.golang.org/github.com/casbin/casbin/v2/@v/v2.105.0.zip": '
    )

    def test_go_module_proxy_blip_is_retried_with_cache(self):
        # The module proxy resetting a stream is what broke CI repeatedly;
        # Go words it differently from Bazel's own downloader.
        args = ["test", "//...", "--lockfile_mode=error"]
        for cause in (
            "stream error: stream ID 5; INTERNAL_ERROR; received from peer",
            "http2: server sent GOAWAY and closed the connection",
            "read tcp 10.1.0.4:41234->142.250.72.17:443: read: connection reset by peer",
            "dial tcp 142.250.72.17:443: i/o timeout",
            "unexpected EOF",
            "net/http: TLS handshake timeout",
        ):
            with self.subTest(cause=cause[:40]):
                outcomes = [(1, self.GO_FETCH + cause), (0, "passed")]
                self.assertEqual(self.run_wrapper(outcomes, args), (0, [args, args]))

    def test_go_module_proxy_5xx_is_retried(self):
        args = ["run", "//:gazelle", "--", "-repo_root", "."]
        error = (
            "ERROR: no such package '@@gazelle++go_deps+org_golang_google_grpc//': "
            "gazelle++go_deps+org_golang_google_grpc: fetch_repo: google.golang.org/grpc@v1.83.2: "
            "reading https://proxy.golang.org/google.golang.org/grpc/@v/v1.83.2.zip: 503 Service Unavailable"
        )
        self.assertEqual(self.run_wrapper([(1, error), (0, "done")], args), (0, [args, args]))

    def test_go_module_proxy_blip_is_bounded(self):
        args = ["test", "//..."]
        error = (1, self.GO_FETCH + "stream error: stream ID 5; INTERNAL_ERROR; received from peer")
        self.assertEqual(self.run_wrapper([error] * 3, args), (1, [args, args, args]))

    def test_go_module_permanent_failure_is_not_retried(self):
        args = ["test", "//..."]
        for cause in (
            "reading https://proxy.golang.org/x/@v/v9.9.9.zip: 404 Not Found",
            "verifying github.com/casbin/casbin/v2@v2.105.0: checksum mismatch",
        ):
            with self.subTest(cause=cause[:40]):
                self.assertEqual(self.run_wrapper([(1, self.GO_FETCH + cause)], args), (1, [args]))

    def test_application_stream_error_is_not_retried(self):
        # Go's network wording only counts on a fetch_repo failure.
        args = ["test", "//github-app/api:api_test"]
        error = "ERROR: api_test failed: read: connection reset by peer; stream error: stream ID 3"
        self.assertEqual(self.run_wrapper([(1, error)], args), (1, [args]))


if __name__ == "__main__":
    unittest.main()
