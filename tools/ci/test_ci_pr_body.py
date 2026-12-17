"""Pull request template checks."""

import contextlib
import io
from pathlib import Path
import tempfile
import unittest

import check_pr_body


COMPLETE_BODY = """\
## What and why

Updates the quickstart guide so new contributors follow the current config path.

## How was this verified?

Ran the local docs server and checked every link and code block on the page.

## Risk

Low. Documentation-only change with no runtime impact on NativeLink services.

## AI assistance

None
"""


class RequiredSectionsTest(unittest.TestCase):
    def test_empty_body_fails(self):
        problems = check_pr_body.check("   \n")
        self.assertEqual(
            problems,
            ["The description is empty. Please fill in the template."],
        )

    def test_complete_body_passes(self):
        self.assertEqual(check_pr_body.check(COMPLETE_BODY), [])

    def test_missing_heading_fails(self):
        body = COMPLETE_BODY.replace("## Risk\n\nLow. Documentation-only change with no runtime impact on NativeLink services.\n\n", "")
        problems = check_pr_body.check(body)
        self.assertEqual(len(problems), 1)
        self.assertIn("**Risk**", problems[0])

    def test_html_comments_do_not_count_toward_section_length(self):
        body = COMPLETE_BODY.replace(
            "Low. Documentation-only change with no runtime impact on NativeLink services.",
            "<!-- A very long comment that should not count toward the minimum length. -->\nLow.",
        )
        problems = check_pr_body.check(body)
        self.assertEqual(len(problems), 1)
        self.assertIn("**Risk**", problems[0])


class MainCliTest(unittest.TestCase):
    def test_complete_body_exits_zero(self):
        with tempfile.TemporaryDirectory() as directory:
            body_path = Path(directory, "body.md")
            body_path.write_text(COMPLETE_BODY, encoding="utf-8")
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                exit_code = check_pr_body.main([str(body_path)])
        self.assertEqual(exit_code, 0)
        self.assertIn("complete", stdout.getvalue())

    def test_incomplete_body_exits_one(self):
        with tempfile.TemporaryDirectory() as directory:
            body_path = Path(directory, "body.md")
            body_path.write_text("", encoding="utf-8")
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                exit_code = check_pr_body.main([str(body_path)])
        self.assertEqual(exit_code, 1)
        self.assertIn("empty", stdout.getvalue())


if __name__ == "__main__":
    unittest.main()
