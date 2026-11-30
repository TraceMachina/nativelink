#!/usr/bin/env python3
"""Label a pull request by how many lines it changes.

The sizes are the scale Kubernetes and Bazel use. The count is additions
plus deletions, the total GitHub already shows on the pull request.

    size/XS    0-9 lines
    size/S     10-29 lines
    size/M     30-99 lines
    size/L     100-499 lines
    size/XL    500-999 lines
    size/XXL   1000 lines or more

Colors run from green to red, matching the Kubernetes size labels, so the
size is readable in the sidebar without opening the diff.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
from collections.abc import Callable


class Size:
    def __init__(self, name: str, below: int | None, color: str, description: str):
        self.name = name
        # Exclusive upper bound on lines changed. None means no upper bound.
        self.below = below
        self.color = color
        self.description = description


SIZES = (
    Size("size/XS", 10, "009900", "0-9 lines changed"),
    Size("size/S", 30, "77bb00", "10-29 lines changed"),
    Size("size/M", 100, "eebb00", "30-99 lines changed"),
    Size("size/L", 500, "ee9900", "100-499 lines changed"),
    Size("size/XL", 1000, "ee5500", "500-999 lines changed"),
    Size("size/XXL", None, "ee0000", "1000 or more lines changed"),
)


def lines_changed(additions: int, deletions: int) -> int:
    for name, value in (("additions", additions), ("deletions", deletions)):
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            raise ValueError(f"{name} must be a non-negative integer")
    return additions + deletions


def label_for(additions: int, deletions: int) -> str:
    changed = lines_changed(additions, deletions)
    for size in SIZES:
        if size.below is None or changed < size.below:
            return size.name
    raise AssertionError("size/XXL has no upper bound")


def plan(
    current: list[str],
    repo_labels: list[str],
    additions: int,
    deletions: int,
    number: int,
    repo: str,
) -> list[list[str]]:
    """gh argument lists that leave the pull request with exactly one size label.

    Missing size labels are created first, so the whole scale exists the
    first time a pull request needs one of them. A pull request that already
    wears the right label, and no other size label, produces no edit.
    """
    want = label_for(additions, deletions)
    known = set(repo_labels)
    commands = []
    for size in SIZES:
        if size.name in known:
            continue
        commands.append(
            [
                "label",
                "create",
                size.name,
                "--repo",
                repo,
                "--color",
                size.color,
                "--description",
                size.description,
            ]
        )

    present = set(current)
    remove = [size.name for size in SIZES if size.name in present and size.name != want]
    if want in present and not remove:
        return commands

    edit = ["pr", "edit", str(number), "--repo", repo, "--add-label", want]
    for name in remove:
        edit.extend(["--remove-label", name])
    commands.append(edit)
    return commands


def gh(args: list[str]) -> str:
    result = subprocess.run(
        ["gh", *args], check=False, capture_output=True, text=True
    )
    if result.returncode != 0:
        sys.stderr.write(result.stderr)
        raise SystemExit(result.returncode)
    return result.stdout


def _names(payload: str) -> list[str]:
    data = json.loads(payload)
    # `gh pr view --json labels` wraps the array. `gh label list` does not.
    if isinstance(data, dict):
        data = data["labels"]
    return [item["name"] for item in data]


def main(run: Callable[[list[str]], str] | None = None) -> int:
    run = gh if run is None else run
    event_path = os.environ.get("GITHUB_EVENT_PATH")
    repo = os.environ.get("GITHUB_REPOSITORY")
    if not event_path or not repo:
        print(
            "GITHUB_EVENT_PATH and GITHUB_REPOSITORY are required", file=sys.stderr
        )
        return 2

    event = json.loads(Path(event_path).read_text(encoding="utf-8"))
    pull_request = event.get("pull_request")
    if not isinstance(pull_request, dict):
        print("event has no pull request", file=sys.stderr)
        return 2

    number = pull_request["number"]
    additions = pull_request["additions"]
    deletions = pull_request["deletions"]
    current = _names(
        run(["pr", "view", str(number), "--repo", repo, "--json", "labels"])
    )
    repo_labels = _names(
        run(
            [
                "label",
                "list",
                "--repo",
                repo,
                "--limit",
                "1000",
                "--json",
                "name",
            ]
        )
    )
    for command in plan(current, repo_labels, additions, deletions, number, repo):
        print("gh " + shlex.join(command))
        run(command)

    changed = lines_changed(additions, deletions)
    print(f"{label_for(additions, deletions)} ({changed} lines changed)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
