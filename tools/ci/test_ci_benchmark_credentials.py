"""The credential helper test-bazel.sh uses only ever sends the key to the cache endpoint."""

import os
from pathlib import Path
import subprocess
import sys
import unittest

import benchmark_credentials


class CredentialsTest(unittest.TestCase):
    def test_helper_never_sends_key_to_other_hosts_ports_or_cleartext(self):
        endpoint = "grpcs://cache.example:443"
        for uri in ["https://evil.example", "https://cache.example.evil.example",
                    "https://cache.example:444", "http://cache.example"]:
            self.assertEqual(benchmark_credentials.credentials(uri, endpoint, "secret"), {})
        self.assertEqual(benchmark_credentials.credentials("https://cache.example", endpoint, "secret"),
                         {"headers": {"x-nativelink-api-key": ["secret"]}})

    def test_missing_key_fails_without_echoing_request(self):
        helper = Path(__file__).with_name("benchmark_credentials.py")
        result = subprocess.run([sys.executable, str(helper), "get"],
                                input='{"uri":"https://cache.example/private"}', text=True,
                                capture_output=True, env={**os.environ, "NL_ENDPOINTS": "grpcs://cache.example",
                                                         "NL_API_KEY": ""})
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertNotIn("private", result.stderr)


if __name__ == "__main__":
    unittest.main()
