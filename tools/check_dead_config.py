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

"""Fail when a root config, dev-shell package, or kustomization resource is unused.

Rust and Nix already have unused-code lints. Those lints do not see a file
nothing reads, a package nothing invokes, or a kustomization path whose
target was deleted. This check covers those three.

A root config must be named by some other file, unless the tool that loads
it finds it by convention (the allowlist). A pkgs entry in devShells.default
must be named somewhere other than that package list and the shell inventory
in the Nix docs. A kustomization resources/bases/components path must exist
in the tree.

The checker and its test are not references. Mentioning a name there does
not keep it alive.
"""

from __future__ import annotations

import re
import subprocess
import sys
from collections.abc import Iterable, Mapping
from pathlib import Path

# path -> file text. Callers may pass any mapping.
Files = Mapping[str, str]
# Nix attribute, command token a caller would write.
PackageUse = tuple[str, str]
# Kustomization path, resource entry as written.
ResourceRef = tuple[str, str]

ROOT = Path(__file__).resolve().parent.parent

# Tools load these by convention and do not say the filename.
CONVENTION_CONFIGS: dict[str, str] = {
    ".bazelignore": "Bazel reads this from the workspace root.",
    ".bazelrc": "Bazel reads this from the workspace root.",
    ".bazelversion": "Bazelisk reads this from the workspace root.",
    ".config/nextest.toml": "cargo nextest reads this from .config/.",
    ".dockerignore": "Docker reads this from the build context.",
    ".envrc": "direnv reads this from the directory.",
    ".gitignore": "Git reads this from the work tree.",
    ".mailmap": "Git reads this when formatting authors.",
    ".rustfmt.toml": "rustfmt reads this from the crate root.",
    ".vale.ini": "Vale reads this from the working directory.",
    "Cargo.lock": "Cargo reads this from the crate root.",
    "Cargo.toml": "Cargo reads this from the crate root.",
    "MODULE.bazel": "Bazel reads this from the workspace root.",
    "MODULE.bazel.lock": "Bazel reads this from the workspace root.",
    "MODULE.bazel8.lock": "The Bazel 8 job keeps the lock Bazel 8 would write.",
    "cliff.toml": "git-cliff reads this from the working directory.",
    "clippy.toml": "cargo clippy reads this from the crate root.",
    "flake.lock": "Nix reads this from the flake directory.",
    "taplo.toml": "taplo reads this from the working directory.",
}

# On PATH for a person in the shell. Nothing in the repo invokes the command.
PACKAGE_ALLOW: dict[str, str] = {
    "playwright-test": "The web tests depend on Playwright. The shell package runs them.",
}

# Nix attribute -> the command name a caller would write.
PACKAGE_COMMAND: dict[str, str] = {
    "awscli2": "aws",
    "docker-client": "docker",
    "google-cloud-sdk": "gcloud",
    "nodejs_22": "node",
}

# The shell inventory repeats the package list. It is not an independent use.
PACKAGE_DOC = "web/apps/docs/content/docs/contribute/nix.mdx"
SELF: set[str] = {
    "tools/check_dead_config.py",
    "tools/test_check_dead_config.py",
}

ROOT_CONFIG: re.Pattern[str] = re.compile(
    r"^(?:[^/]+\.(?:toml|yaml|yml|ini|cfg|lock)|[^/]+\.bazelrc|\.[^/]+|MODULE\.bazel.*)$"
)
NESTED_CONFIG: re.Pattern[str] = re.compile(r"^\.config/[^/]+$")
PACKAGE_ENTRY: re.Pattern[str] = re.compile(r"^\s*pkgs\.((?:[\w-]+\.)*[\w-]+)\s*(?:#.*)?$")
RESOURCE_KEYS: set[str] = {"resources", "bases", "components"}
REMOTE_RESOURCE: re.Pattern[str] = re.compile(r"^[a-z][a-z0-9+.-]*://|^//")


def root_configs(paths: Iterable[str]) -> list[str]:
    found: list[str] = []
    for path in paths:
        if ROOT_CONFIG.match(path) or NESTED_CONFIG.match(path):
            found.append(path)
    return found


def packages_block(flake: str) -> str:
    marker = "devShells.default = pkgs.mkShell {"
    start = flake.find(marker)
    if start < 0:
        raise ValueError("devShells.default package list not found in flake.nix")
    hook = flake.find("shellHook", start)
    if hook < 0:
        raise ValueError("devShells.default shellHook not found in flake.nix")
    section = flake[start:hook]
    packages = section.find("packages")
    if packages < 0:
        raise ValueError("devShells.default packages not found in flake.nix")
    return section[packages:]


def package_tokens(flake: str) -> list[PackageUse]:
    tokens: list[PackageUse] = []
    seen: set[str] = set()
    for line in packages_block(flake).splitlines():
        match = PACKAGE_ENTRY.match(line)
        if not match:
            continue
        last = match.group(1).split(".")[-1]
        token = PACKAGE_COMMAND.get(last, last)
        if token not in seen:
            seen.add(token)
            tokens.append((last, token))
    return tokens


def mentioned(text: str, needle: str) -> bool:
    return re.search(r"(?<![A-Za-z0-9_])" + re.escape(needle) + r"(?![A-Za-z0-9_])", text) is not None


def unreferenced_configs(files: Files) -> list[str]:
    missing: list[str] = []
    for path in root_configs(files):
        if path in CONVENTION_CONFIGS:
            continue
        name = path.rsplit("/", 1)[-1]
        if any(mentioned(text, name) for other, text in files.items() if other != path and other not in SELF):
            continue
        missing.append(path)
    return missing


def unreferenced_packages(files: Files) -> list[PackageUse]:
    flake = files.get("flake.nix")
    if flake is None:
        return []
    block = packages_block(flake)
    searchable = dict(files)
    searchable["flake.nix"] = flake.replace(block, "\n", 1)
    searchable.pop(PACKAGE_DOC, None)
    for path in SELF:
        searchable.pop(path, None)
    corpus = "\n".join(searchable.values())
    missing: list[PackageUse] = []
    for attr, token in package_tokens(flake):
        if attr in PACKAGE_ALLOW or token in PACKAGE_ALLOW:
            continue
        if not mentioned(corpus, token):
            missing.append((attr, token))
    return missing


def normalize(path: str) -> str | None:
    parts: list[str] = []
    for part in path.split("/"):
        if part in ("", "."):
            continue
        if part == "..":
            if not parts:
                return None
            parts.pop()
            continue
        parts.append(part)
    return "/".join(parts)


def resource_entries(text: str) -> list[str]:
    key: str | None = None
    entries: list[str] = []
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].rstrip()
        if not line.strip():
            continue
        header = re.match(r"^([A-Za-z]+):\s*(.*)$", line)
        if header:
            key = header.group(1) if header.group(1) in RESOURCE_KEYS else None
            inline = header.group(2).strip().strip("'\"")
            if key and inline and inline not in ("|", ">", "[", "]"):
                entries.append(inline)
            continue
        if key is None:
            continue
        item = re.match(r"^\s*-\s+(\S.*?)\s*$", line)
        if item:
            value = item.group(1).strip().strip("'\"")
            if value and not value.startswith(("{", "[")):
                entries.append(value)
            continue
        if not line.startswith((" ", "\t", "-")):
            key = None
    return entries


def path_exists(files: Files, rel: str) -> bool:
    if rel in files:
        return True
    prefix = rel + "/"
    return any(path.startswith(prefix) for path in files)


def missing_resources(files: Files) -> list[ResourceRef]:
    missing: list[ResourceRef] = []
    for path, text in files.items():
        if path.rsplit("/", 1)[-1] not in ("kustomization.yaml", "kustomization.yml"):
            continue
        parent = path.rsplit("/", 1)[0] if "/" in path else ""
        for entry in resource_entries(text):
            if REMOTE_RESOURCE.match(entry):
                continue
            resolved = normalize(f"{parent}/{entry}" if parent else entry)
            if resolved is None or not path_exists(files, resolved):
                missing.append((path, entry))
    return missing


def load_files(root: Path) -> dict[str, str]:
    listed = subprocess.check_output(["git", "ls-files", "-z"], cwd=root)
    files: dict[str, str] = {}
    for raw in listed.split(b"\0"):
        if not raw:
            continue
        rel = raw.decode()
        path = root / rel
        if not path.is_file():
            continue
        try:
            files[rel] = path.read_text(encoding="utf-8")
        except (UnicodeDecodeError, OSError):
            continue
    return files


def report(configs: list[str], packages: list[PackageUse], resources: list[ResourceRef]) -> int:
    for path in configs:
        print(f"{path}: no other file names this config. "
              "A tool that loads it by convention belongs in CONVENTION_CONFIGS.",
              file=sys.stderr)
    for attr, token in packages:
        print(f"dev shell package {attr}: nothing outside the package list "
              f"and {PACKAGE_DOC} mentions {token}.",
              file=sys.stderr)
    for path, entry in resources:
        print(f"{path}: resource {entry} does not exist.", file=sys.stderr)
    return 1 if configs or packages or resources else 0


def main() -> int:
    files = load_files(ROOT)
    return report(
        unreferenced_configs(files),
        unreferenced_packages(files),
        missing_resources(files),
    )


if __name__ == "__main__":
    sys.exit(main())
