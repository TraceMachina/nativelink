"""Pull request template and screenshot requirement checks."""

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

## Screenshots

<!-- Leave blank when not touching web/. -->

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

    def test_empty_body_with_web_changes_also_requests_screenshot(self):
        problems = check_pr_body.check("", ["web/apps/web/app/page.tsx"])
        self.assertEqual(len(problems), 2)
        self.assertIn("empty", problems[0])
        self.assertIn("Screenshots", problems[1])

    def test_complete_body_without_web_changes_passes(self):
        self.assertEqual(
            check_pr_body.check(COMPLETE_BODY, ["nativelink-store/src/lib.rs"]),
            [],
        )

    def test_complete_body_without_screenshots_heading_passes_for_non_web(self):
        body = COMPLETE_BODY.replace(
            "## Screenshots\n\n<!-- Leave blank when not touching web/. -->\n\n",
            "",
        )
        self.assertEqual(
            check_pr_body.check(body, ["README.md", "CONTRIBUTING.md"]),
            [],
        )

    def test_html_comments_do_not_count_toward_section_length(self):
        body = COMPLETE_BODY.replace(
            "Low. Documentation-only change with no runtime impact on NativeLink services.",
            "<!-- A very long comment that should not count toward the minimum length. -->\nLow.",
        )
        problems = check_pr_body.check(body)
        self.assertEqual(len(problems), 1)
        self.assertIn("**Risk**", problems[0])


class ScreenshotRequiredFilesTest(unittest.TestCase):
    def test_matches_website_docs_and_shared_web_packages(self):
        paths = [
            "web/apps/web/app/page.tsx",
            "web/apps/docs/content/docs/getting-started/quickstart.mdx",
            "web/packages/ui/src/button.tsx",
            "./web/apps/docs/content/docs/meta.json",
            "web/package.json",
        ]
        for path in paths:
            with self.subTest(path=path):
                self.assertEqual(
                    check_pr_body.screenshot_required_files([path]),
                    [path.removeprefix("./")],
                )

    def test_ignores_non_web_paths(self):
        paths = [
            "nativelink-store/src/memory_store.rs",
            "README.md",
            "CONTRIBUTING.md",
            "AGENTS.md",
            ".github/pull_request_template.md",
            "web_helper/foo.rs",
            "docs_old/notes.md",
            "",
        ]
        self.assertEqual(check_pr_body.screenshot_required_files(paths), [])


class ScreenshotDetectionTest(unittest.TestCase):
    def _body_with_screenshot(self, snippet: str) -> str:
        return COMPLETE_BODY.replace(
            "<!-- Leave blank when not touching web/. -->",
            snippet,
        )

    def test_web_change_without_screenshot_fails(self):
        problems = check_pr_body.check(
            COMPLETE_BODY,
            ["web/apps/docs/content/docs/getting-started/quickstart.mdx"],
        )
        self.assertEqual(len(problems), 1)
        self.assertIn("**Screenshots**", problems[0])
        self.assertIn("`web/`", problems[0])

    def test_accepts_markdown_and_html_screenshots(self):
        valid_snippets = (
            "![Rendered page](https://github.com/user-attachments/assets/1234-5678)",
            r"![Escaped \] bracket](https://github.com/user-attachments/assets/escaped)",
            "![](https://user-images.githubusercontent.com/12345/image.png)",
            '![After](https://example.com/after.png "After change")',
            "![Parens](https://example.com/img(1).png)",
            "![Angle](<https://example.com/rendered.png>)",
            '<img width="1440" height="900" alt="Image" src="https://github.com/user-attachments/assets/abc-123" />',
            "<img alt='Screenshot' src='https://example.com/shot.webp'>",
            '<IMG SRC="https://example.com/UPPER.PNG">',
            "<img\n  width=\"800\"\n  src=\"https://github.com/user-attachments/assets/multiline\"\n/>",
            "<details><summary>After</summary>\n\n![After](https://github.com/user-attachments/assets/nested)\n</details>",
            "![Rendered page][shot]\n\n[shot]: https://github.com/user-attachments/assets/ref-1",
            "![shot][]\n\n[SHOT]: https://github.com/user-attachments/assets/ref-2",
            "![shot]\n\n[shot]: <https://github.com/user-attachments/assets/ref-3>",
        )
        for snippet in valid_snippets:
            with self.subTest(snippet=snippet):
                body = self._body_with_screenshot(snippet)
                self.assertEqual(
                    check_pr_body.check(body, ["web/apps/web/app/page.tsx"]),
                    [],
                )

    def test_accepts_screenshot_in_another_section(self):
        body = COMPLETE_BODY.replace(
            "Ran the local docs server and checked every link and code block on the page.",
            "Ran the local docs server and verified the rendered page:\n\n"
            "![Docs page](https://github.com/user-attachments/assets/in-verified)",
        )
        self.assertEqual(
            check_pr_body.check(body, ["web/apps/docs/app/page.tsx"]),
            [],
        )

    def test_rejects_commented_code_or_placeholder_images(self):
        invalid_snippets = (
            "<!-- ![Hidden](https://github.com/user-attachments/assets/commented) -->",
            "<!-- <img src=\"https://github.com/user-attachments/assets/commented\" /> -->",
            "```markdown\n![Example](https://example.com/in-code-block.png)\n```",
            "~~~\n<img src=\"https://example.com/in-tilde-block.png\" />\n~~~",
            "Inline example: `![Alt](https://example.com/inline.png)`",
            "Inline html: `<img src=\"https://example.com/inline.png\" />`",
            "[Not an image](https://github.com/user-attachments/assets/just-a-link)",
            "![Placeholder](screenshot.png)",
            "![Empty]()",
            '<img src="" alt="Empty" />',
            '<img src="local/path.png" alt="Local" />',
            '<img alt="src=https://example.com/not-src.png" />',
            "![Unresolved][missing]",
            "![Local ref][local]\n\n[local]: ./relative.png",
            "![" + "\\" * 2000,
            "![Unclosed](https://example.com/a.png" + " " * 2000,
            "`" * 2000,
        )
        for snippet in invalid_snippets:
            with self.subTest(snippet=snippet):
                body = self._body_with_screenshot(snippet)
                problems = check_pr_body.check(
                    body, ["web/apps/web/app/page.tsx"]
                )
                self.assertEqual(len(problems), 1)
                self.assertIn("**Screenshots**", problems[0])


class MainCliTest(unittest.TestCase):
    def test_single_argument_cli_remains_backwards_compatible(self):
        with tempfile.TemporaryDirectory() as directory:
            body_path = Path(directory, "body.md")
            body_path.write_text(COMPLETE_BODY, encoding="utf-8")
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                exit_code = check_pr_body.main([str(body_path)])
        self.assertEqual(exit_code, 0)
        self.assertIn("complete", stdout.getvalue())

    def test_changed_files_flag_enforces_screenshot_for_web(self):
        with tempfile.TemporaryDirectory() as directory:
            body_path = Path(directory, "body.md")
            files_path = Path(directory, "files.txt")
            body_path.write_text(COMPLETE_BODY, encoding="utf-8")
            files_path.write_text(
                "nativelink-util/src/lib.rs\nweb/apps/docs/content/docs/index.mdx\n",
                encoding="utf-8",
            )

            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                exit_code = check_pr_body.main(
                    [str(body_path), "--changed-files", str(files_path)]
                )
            self.assertEqual(exit_code, 1)
            self.assertIn("**Screenshots**", stdout.getvalue())

            body_path.write_text(
                COMPLETE_BODY.replace(
                    "<!-- Leave blank when not touching web/. -->",
                    '<img width="1200" alt="Docs" src="https://github.com/user-attachments/assets/ok" />',
                ),
                encoding="utf-8",
            )
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                exit_code = check_pr_body.main(
                    [str(body_path), "--changed-files", str(files_path)]
                )
            self.assertEqual(exit_code, 0)


if __name__ == "__main__":
    unittest.main()
