#!/usr/bin/env python3
"""Check that a pull request body has the template's sections filled in.

Shape only. Whether a section is empty is something a script can know;
whether it is honest is not, so nothing here tries to judge the content.

Usage: check_pr_body.py <path-to-body-file> [--changed-files <path-to-files>]

Exits 0 when the body is usable, 1 otherwise, printing what is missing in
markdown suitable for posting as a comment.
"""

from __future__ import annotations

import argparse
from collections.abc import Iterable
from html.parser import HTMLParser
import re
import sys

# Each section a reviewer cannot reconstruct from the diff or from CI, with
# the least content that counts as filled in.
REQUIRED_SECTIONS = (
    # Long enough to rule out "n/a" and "see title", short enough that one
    # real sentence clears it.
    ("What and why", 40),
    ("How was this verified?", 40),
    ("Risk", 40),
    # "None" is a complete and honest answer, so the bar is only that the
    # question was answered at all. CONTRIBUTING.md, "AI-assisted
    # contributions", is the rule this section exists for.
    ("AI assistance", 4),
)

# Changes to the website (`web/apps/web`) or documentation (`web/apps/docs`),
# including shared packages and workspace files under `web/`.
SCREENSHOT_REQUIRED_PREFIXES = ("web/",)

HTML_COMMENT = re.compile(r"<!--.*?-->", re.DOTALL)
FENCE_OPEN = re.compile(r"^ {0,3}(`{3,}|~{3,})")
INLINE_CODE = re.compile(r"(?<!`)(`+)(?!`)[^\n`]*?(?<!`)\1(?!`)")
HTTP_URL = re.compile(r"^https?://\S+$", re.IGNORECASE)
INLINE_MARKDOWN_IMAGE = re.compile(
    r"!\[(?:\\.|[^\\\]])*\]\(\s*"
    r"(?:<https?://[^\s>]+>|https?://(?:[^\s()]|\([^\s()]*\))+)"
    r"(?:\s[^)]*)?\)",
    re.IGNORECASE,
)
REFERENCE_DEFINITION = re.compile(
    r"^ {0,3}\[([^\]]+)\]:\s*(?:<(https?://[^\s>]+)>|(https?://\S+))",
    re.MULTILINE | re.IGNORECASE,
)
REFERENCE_IMAGE_FULL = re.compile(r"!\[(?:\\.|[^\\\]])*\]\[([^\]]+)\]")
REFERENCE_IMAGE_COLLAPSED = re.compile(r"!\[([^\]]+)\]\[\]")
REFERENCE_IMAGE_SHORTCUT = re.compile(r"!\[([^\]]+)\](?![(\[])")


class _ImageTagFinder(HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.found = False

    def handle_starttag(
        self, tag: str, attrs: list[tuple[str, str | None]]
    ) -> None:
        if tag.lower() != "img":
            return
        for name, value in attrs:
            if name.lower() == "src" and value and HTTP_URL.match(value.strip()):
                self.found = True


def _strip_fenced_code_blocks(text: str) -> str:
    """Removes CommonMark fenced code blocks without regex backtracking."""
    kept: list[str] = []
    fence_char = ""
    fence_len = 0
    for line in text.splitlines(keepends=True):
        if fence_char:
            close = re.match(
                rf"^ {{0,3}}{re.escape(fence_char)}{{{fence_len},}}[ \t]*\r?\n?$",
                line,
            )
            if close:
                fence_char = ""
                fence_len = 0
            continue
        open_match = FENCE_OPEN.match(line)
        if open_match:
            fence = open_match.group(1)
            # Backtick info strings cannot contain backticks in CommonMark.
            if fence[0] == "`" and "`" in line[open_match.end() :]:
                kept.append(line)
                continue
            fence_char = fence[0]
            fence_len = len(fence)
            continue
        kept.append(line)
    return "".join(kept)


def _visible_markdown(body: str) -> str:
    """Returns the parts of `body` rendered as prose/HTML, excluding comments and code."""
    without_comments = HTML_COMMENT.sub("", body)
    without_fences = _strip_fenced_code_blocks(without_comments)
    return INLINE_CODE.sub("", without_fences)


def _normalize_label(label: str) -> str:
    return " ".join(label.split()).lower()


def has_screenshot(body: str) -> bool:
    """Returns True when `body` embeds at least one image via Markdown or HTML."""
    visible = _visible_markdown(body)
    if INLINE_MARKDOWN_IMAGE.search(visible):
        return True

    definitions = {
        _normalize_label(match.group(1))
        for match in REFERENCE_DEFINITION.finditer(visible)
    }
    if definitions:
        for pattern in (
            REFERENCE_IMAGE_FULL,
            REFERENCE_IMAGE_COLLAPSED,
            REFERENCE_IMAGE_SHORTCUT,
        ):
            for match in pattern.finditer(visible):
                if _normalize_label(match.group(1)) in definitions:
                    return True

    finder = _ImageTagFinder()
    finder.feed(visible)
    finder.close()
    return finder.found


def screenshot_required_files(changed_files: Iterable[str]) -> list[str]:
    """Returns changed paths that touch the website or documentation."""
    matched: list[str] = []
    for raw in changed_files:
        path = raw.strip().removeprefix("./")
        if path and any(
            path.startswith(prefix) for prefix in SCREENSHOT_REQUIRED_PREFIXES
        ):
            matched.append(path)
    return matched


def section_body(body: str, heading: str) -> str | None:
    """Returns the text under `heading`, or None if the heading is absent."""
    pattern = re.compile(
        rf"^\#{{1,6}}\s*{re.escape(heading)}\s*$(.*?)(?=^\#{{1,6}}\s|\Z)",
        re.DOTALL | re.MULTILINE | re.IGNORECASE,
    )
    match = pattern.search(body)
    if match is None:
        return None
    # Comments are invisible to a reader, so they do not count as content.
    return HTML_COMMENT.sub("", match.group(1)).strip()


def _screenshot_problem() -> str:
    return (
        "**Screenshots** are required because this pull request changes "
        "the website or documentation (`web/`). Attach at least one "
        "screenshot of the rendered page in the description (for example, "
        "drag and drop an image into the **Screenshots** section)."
    )


def check(body: str, changed_files: Iterable[str] = ()) -> list[str]:
    needs_screenshot = bool(screenshot_required_files(changed_files))
    if not body.strip():
        problems = ["The description is empty. Please fill in the template."]
        if needs_screenshot:
            problems.append(_screenshot_problem())
        return problems

    problems = []
    for heading, min_chars in REQUIRED_SECTIONS:
        content = section_body(body, heading)
        if content is None:
            problems.append(
                f"**{heading}** is missing. Please keep the template's headings."
            )
        elif len(content) < min_chars:
            problems.append(
                f"**{heading}** needs a bit more detail "
                f"({len(content)} characters, {min_chars} expected)."
            )

    if needs_screenshot and not has_screenshot(body):
        problems.append(_screenshot_problem())

    return problems


def _parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="check_pr_body.py",
        description="Check that a pull request body satisfies the template.",
    )
    parser.add_argument("body_file", help="Path to the pull request body file.")
    parser.add_argument(
        "--changed-files",
        dest="changed_files_path",
        help="Optional path to a newline-delimited list of changed files.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(argv)

    with open(args.body_file, encoding="utf-8") as handle:
        body = handle.read()

    changed_files: list[str] = []
    if args.changed_files_path is not None:
        with open(args.changed_files_path, encoding="utf-8") as handle:
            changed_files = handle.read().splitlines()

    problems = check(body, changed_files)
    if not problems:
        print("Pull request description looks complete.")
        return 0

    print("Some of the pull request description still needs filling in:\n")
    for problem in problems:
        print(f"- {problem}")
    print(
        "\nEdit the description and this check re-runs on its own. "
        "The sections exist because they are the parts a reviewer cannot get "
        "from the diff: why the change is needed, how you know it works, "
        "what breaks if it is wrong, which AI tools helped (\"None\" is "
        "a complete answer), and a rendered screenshot for website or "
        "documentation changes."
    )
    return 1


if __name__ == "__main__":
    sys.exit(main())
