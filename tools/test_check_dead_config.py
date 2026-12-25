#!/usr/bin/env python3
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

"""The dead-config check against a fake tree and against this repo."""

import unittest
from pathlib import Path

import check_dead_config as check

FLAKE = """
devShells.default = pkgs.mkShell {
  packages =
    [
      pkgs.git
      pkgs.pulumi
      pkgs.kubectl
    ]
    ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
      pkgs.apple-sdk_14
    ];

  shellHook = ''
    export PLAYWRIGHT_NODEJS_PATH=${pkgs.nodejs}
  '';
};
"""


class ConfigTest(unittest.TestCase):
    def test_unreferenced_root_config_fails(self):
        files = {
            ".golangci.yaml": "version: 2\n",
            "README.md": "Nothing names the linter file.\n",
        }
        self.assertEqual(check.unreferenced_configs(files), [".golangci.yaml"])

    def test_a_mention_in_another_file_passes(self):
        files = {
            "typos.toml": "[default]\n",
            "tools/pre-commit/hooks.nix": 'settings.configPath = "typos.toml";\n',
        }
        self.assertEqual(check.unreferenced_configs(files), [])

    def test_convention_configs_are_allowlisted(self):
        files = {name: "" for name in check.CONVENTION_CONFIGS}
        self.assertEqual(check.unreferenced_configs(files), [])

    def test_the_checker_does_not_count_as_a_reference(self):
        files = {
            ".golangci.yaml": "version: 2\n",
            "tools/check_dead_config.py": "example .golangci.yaml\n",
        }
        self.assertEqual(check.unreferenced_configs(files), [".golangci.yaml"])


class PackageTest(unittest.TestCase):
    def test_package_list_is_not_a_use(self):
        files = {"flake.nix": FLAKE}
        missing = check.unreferenced_packages(files)
        self.assertIn(("pulumi", "pulumi"), missing)
        self.assertIn(("git", "git"), missing)

    def test_shell_hook_and_other_files_count(self):
        files = {
            "flake.nix": FLAKE,
            "deploy/run.sh": "kubectl get pods\n",
        }
        missing = dict(check.unreferenced_packages(files))
        self.assertNotIn("kubectl", missing)
        self.assertIn("pulumi", missing)

    def test_the_shell_inventory_doc_does_not_count(self):
        files = {
            "flake.nix": FLAKE,
            check.PACKAGE_DOC: "The shell includes `pulumi` and `kubectl`.\n",
        }
        missing = dict(check.unreferenced_packages(files))
        self.assertIn("pulumi", missing)
        self.assertIn("kubectl", missing)

    def test_allowlisted_packages_pass(self):
        files = {"flake.nix": FLAKE.replace("pkgs.pulumi", "pkgs.playwright-test")}
        missing = dict(check.unreferenced_packages(files))
        self.assertNotIn("playwright-test", missing)

    def test_real_devshell_dropped_the_cluster_clis(self):
        flake = (check.ROOT / "flake.nix").read_text(encoding="utf-8")
        tokens = dict(check.package_tokens(flake))
        self.assertIn("kubectl", tokens)
        self.assertNotIn("pulumi", tokens)
        self.assertNotIn("kustomize", tokens)
        self.assertNotIn("kind", tokens)


class ResourceTest(unittest.TestCase):
    def test_missing_relative_resource_fails(self):
        files = {
            "deploy/dev/kustomization.yaml": "resources:\n  - ../../kubernetes/resources/flux\n",
        }
        self.assertEqual(
            check.missing_resources(files),
            [("deploy/dev/kustomization.yaml", "../../kubernetes/resources/flux")],
        )

    def test_existing_directory_and_remote_resource_pass(self):
        files = {
            "deploy/dev/kustomization.yaml":
                "resources:\n  - ./worker.yaml\n  - https://example.com/base\n",
            "deploy/dev/worker.yaml": "apiVersion: v1\n",
        }
        self.assertEqual(check.missing_resources(files), [])


class RepoTest(unittest.TestCase):
    def test_this_repo_is_clean(self):
        files = check.load_files(check.ROOT)
        self.assertEqual(check.unreferenced_configs(files), [])
        self.assertEqual(check.unreferenced_packages(files), [])
        self.assertEqual(check.missing_resources(files), [])


if __name__ == "__main__":
    unittest.main()
