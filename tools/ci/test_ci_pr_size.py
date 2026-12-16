"""Pull request size labels."""

import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import ci_pr_size


REPO = "TraceMachina/nativelink"


class LabelForTest(unittest.TestCase):
    def test_boundaries(self):
        cases = (
            (0, 0, "size:XS"),
            (9, 0, "size:XS"),
            (5, 4, "size:XS"),
            (6, 4, "size:S"),
            (10, 0, "size:S"),
            (29, 0, "size:S"),
            (20, 10, "size:M"),
            (30, 0, "size:M"),
            (99, 0, "size:M"),
            (50, 50, "size:L"),
            (100, 0, "size:L"),
            (499, 0, "size:L"),
            (250, 250, "size:XL"),
            (500, 0, "size:XL"),
            (999, 0, "size:XL"),
            (400, 600, "size:XXL"),
            (1000, 0, "size:XXL"),
            (5000, 5000, "size:XXL"),
        )
        for additions, deletions, name in cases:
            with self.subTest(additions=additions, deletions=deletions):
                self.assertEqual(ci_pr_size.label_for(additions, deletions), name)

    def test_rejects_negative_and_bool_counts(self):
        with self.assertRaises(ValueError):
            ci_pr_size.label_for(-1, 0)
        with self.assertRaises(ValueError):
            ci_pr_size.label_for(0, True)


class PlanTest(unittest.TestCase):
    def setUp(self):
        self.repo_labels = [size.name for size in ci_pr_size.SIZES]

    def test_already_labeled_is_a_no_op(self):
        commands = ci_pr_size.plan(
            ["size:M", "docs"], self.repo_labels, 40, 5, 12, REPO
        )
        self.assertEqual(commands, [])

    def test_replaces_other_size_and_keeps_unrelated_labels(self):
        commands = ci_pr_size.plan(
            ["size:S", "size:XL", "docs"], self.repo_labels, 40, 5, 12, REPO
        )
        self.assertEqual(
            commands,
            [[
                "pr", "edit", "12", "--repo", REPO, "--add-label", "size:M",
                "--remove-label", "size:S", "--remove-label", "size:XL",
            ]],
        )
        flat = [arg for command in commands for arg in command]
        self.assertNotIn("docs", flat)

    def test_creates_missing_labels_before_applying_one(self):
        commands = ci_pr_size.plan([], ["bug"], 0, 0, 3, REPO)
        creates = [command for command in commands if command[0] == "label"]
        self.assertEqual(
            [command[2] for command in creates],
            [size.name for size in ci_pr_size.SIZES],
        )
        self.assertEqual(commands[-1], [
            "pr", "edit", "3", "--repo", REPO, "--add-label", "size:XS",
        ])
        # The color is part of the contract: green for the smallest diff.
        self.assertIn("009900", creates[0])
        self.assertIn("ee0000", creates[-1])

    def test_creates_a_missing_label_without_editing_a_correct_pull_request(self):
        known = [name for name in self.repo_labels if name != "size:XXL"]
        commands = ci_pr_size.plan(["size:M"], known, 30, 0, 9, REPO)
        self.assertEqual(len(commands), 1)
        self.assertEqual(commands[0][0], "label")
        self.assertIn("size:XXL", commands[0])


class MainTest(unittest.TestCase):
    def test_missing_environment_does_not_call_gh(self):
        def fail(args):
            raise AssertionError(args)

        with patch.dict(os.environ, {}, clear=True):
            self.assertEqual(ci_pr_size.main(run=fail), 2)

    def test_applies_the_label_from_the_event(self):
        event = {"pull_request": {"number": 12, "additions": 40, "deletions": 5}}
        calls = []
        replies = iter((
            json.dumps({"labels": [{"name": "size:S"}, {"name": "docs"}]}),
            json.dumps([{"name": size.name} for size in ci_pr_size.SIZES]),
            "",
        ))

        def run(args):
            calls.append(args)
            return next(replies)

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory, "event.json")
            path.write_text(json.dumps(event), encoding="utf-8")
            env = {"GITHUB_EVENT_PATH": str(path), "GITHUB_REPOSITORY": REPO}
            with patch.dict(os.environ, env, clear=True):
                self.assertEqual(ci_pr_size.main(run=run), 0)

        self.assertEqual(calls[0][:3], ["pr", "view", "12"])
        self.assertEqual(calls[1][0], "label")
        self.assertIn("size:M", calls[2])
        self.assertIn("size:S", calls[2])
        self.assertNotIn("docs", calls[2])

    def test_event_without_a_pull_request(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory, "event.json")
            path.write_text("{}", encoding="utf-8")
            env = {"GITHUB_EVENT_PATH": str(path), "GITHUB_REPOSITORY": REPO}
            with patch.dict(os.environ, env, clear=True):
                self.assertEqual(ci_pr_size.main(run=lambda args: ""), 2)


if __name__ == "__main__":
    unittest.main()
