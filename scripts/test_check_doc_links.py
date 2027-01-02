#!/usr/bin/env python3
"""Tests for check-doc-links.py. Standard library only.

    python3 -m unittest discover -s scripts -p "test_*.py"
"""
import contextlib
import importlib.util
import io
import pathlib
import sys
import tempfile
import unittest
from unittest import mock

SCRIPT = pathlib.Path(__file__).resolve().parent / "check-doc-links.py"
spec = importlib.util.spec_from_file_location("check_doc_links", SCRIPT)
check_doc_links = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_doc_links)


class SlugTests(unittest.TestCase):
    def test_inline_code_keeps_the_words_and_drops_the_backticks(self):
        self.assertEqual(
            check_doc_links.slug("Run `cargo test` first"), "run-cargo-test-first"
        )

    def test_link_text_is_kept_and_the_target_is_dropped(self):
        self.assertEqual(
            check_doc_links.slug("See [the guide](docs/guide.md) for details"),
            "see-the-guide-for-details",
        )

    def test_punctuation_is_dropped_and_spaces_become_hyphens(self):
        self.assertEqual(
            check_doc_links.slug("What's new: v0.3.0 (2026)!"),
            "whats-new-v030-2026",
        )

    def test_non_ascii_letters_are_folded_to_ascii(self):
        self.assertEqual(check_doc_links.slug("Café niño"), "cafe-nino")


class AnchorsOfTests(unittest.TestCase):
    def anchors(self, text):
        with tempfile.NamedTemporaryFile(
            "w", suffix=".md", encoding="utf-8", delete=False
        ) as handle:
            handle.write(text)
            path = pathlib.Path(handle.name)
        self.addCleanup(path.unlink)
        return check_doc_links.anchors_of(path)

    def test_a_repeated_heading_gets_a_numbered_anchor(self):
        anchors = self.anchors("# Setup\n\n## Setup\n\n## Setup\n")
        self.assertEqual(anchors, {"setup", "setup-1", "setup-2"})

    def test_a_heading_in_a_fenced_block_gets_no_anchor(self):
        anchors = self.anchors("# Real\n\n```\n# Not a heading\n```\n")
        self.assertEqual(anchors, {"real"})


class StripCodeTests(unittest.TestCase):
    def test_links_in_code_are_not_read_as_links(self):
        text = (
            "A [real link](real.md) counts.\n"
            "An inline `[code link](inline.md)` does not.\n"
            "```\n"
            "A [fenced link](fenced.md) does not either.\n"
            "```\n"
        )
        stripped = check_doc_links.strip_code(text)
        self.assertEqual(check_doc_links.INLINE_LINK.findall(stripped), ["real.md"])


class MainTests(unittest.TestCase):
    def run_main(self, text):
        # main() prints each path relative to the repository root, so the
        # file under test has to live inside the repository.
        handle = tempfile.NamedTemporaryFile(
            "w",
            suffix=".md",
            encoding="utf-8",
            dir=check_doc_links.ROOT,
            delete=False,
        )
        with handle:
            handle.write(text)
        path = pathlib.Path(handle.name)
        self.addCleanup(path.unlink)
        output = io.StringIO()
        with mock.patch.object(sys, "argv", ["check-doc-links.py", str(path)]):
            with contextlib.redirect_stdout(output):
                status = check_doc_links.main()
        return status, output.getvalue()

    def test_a_broken_link_exits_with_status_1(self):
        status, output = self.run_main("# Title\n\n[missing](no-such-file.md)\n")
        self.assertEqual(status, 1)
        self.assertIn("no-such-file.md", output)
        self.assertIn("1 broken link(s)", output)

    def test_a_resolving_link_exits_with_status_0(self):
        status, output = self.run_main("# Title\n\n[readme](README.md)\n")
        self.assertEqual(status, 0)
        self.assertIn("0 broken link(s)", output)


if __name__ == "__main__":
    unittest.main()
