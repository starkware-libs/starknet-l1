"""Tests of bugbot-gate-check.sh, with a stub in place of `gh`.

Run with `python3 -m unittest discover -s .github/scripts -p 'bugbot_gate_check_test.py'`.
"""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("bugbot-gate-check.sh")

# Answers the one request the script makes, for the PR's review threads, from a file.
GH_STUB = """#!/usr/bin/env bash
set -euo pipefail
case "$*" in
  "api graphql "*) cat "$STUB_DIR/page" ;;
  *) echo "unexpected call: gh $*" >&2; exit 1 ;;
esac
"""


def thread(login, body, resolved=False, outdated=False):
    comment = {"author": {"login": login}, "body": body, "url": "https://example.com/thread"}
    return {"isResolved": resolved, "isOutdated": outdated, "comments": {"nodes": [comment]}}


def bugbot_finding(severity_line):
    return f"### A finding\n\n{severity_line}\n\nWhat is wrong."


class BugbotGateCheckTest(unittest.TestCase):
    def exit_code(self, *threads):
        """Runs the script on a PR with these review threads and returns its exit code."""
        review_threads = {"pageInfo": {"hasNextPage": False, "endCursor": None}, "nodes": threads}
        page = {"data": {"repository": {"pullRequest": {"reviewThreads": review_threads}}}}
        with tempfile.TemporaryDirectory() as directory:
            stub_dir = Path(directory)
            (stub_dir / "gh").write_text(GH_STUB)
            (stub_dir / "gh").chmod(0o755)
            (stub_dir / "page").write_text(json.dumps(page))
            finished = subprocess.run(
                ["bash", str(SCRIPT)], capture_output=True, text=True, timeout=30,
                env={
                    "PATH": f"{stub_dir}{os.pathsep}{os.environ['PATH']}",
                    "STUB_DIR": str(stub_dir), "OWNER": "owner", "REPO": "repo", "PR_NUMBER": "7",
                    "GITHUB_STEP_SUMMARY": str(stub_dir / "summary"),
                },
            )
            self.assertEqual(finished.stderr, "")
            return finished.returncode

    def test_a_bugbot_thread_blocks_unless_its_severity_reads_low(self):
        for severity_line, exit_code in [
            ("**Low Severity**", 0),
            ("**Medium Severity**", 1),
            ("**High Severity**", 1),
            ("**Critical Severity**", 1),
            # A wording the gate does not know must not pass for Low.
            ("Severity: High", 1),
            ("", 1),
            # Nor a finding that quotes the marker of another severity than its own.
            ("**Medium Severity**\n\nThe gate passes a body that holds `**Low Severity**`.", 1),
            ("**Low Severity**\n\nThe gate blocks a body that holds `**High Severity**`.", 1),
        ]:
            with self.subTest(severity_line=severity_line):
                threads = [thread("cursor", bugbot_finding(severity_line))]
                self.assertEqual(self.exit_code(*threads), exit_code)

    def test_a_starky_thread_blocks_until_it_is_resolved_or_outdated(self):
        for resolved, outdated, exit_code in [(False, False, 1), (True, False, 0), (False, True, 0)]:
            with self.subTest(resolved=resolved, outdated=outdated):
                threads = [thread("starky-lib-bot", "**A finding**", resolved, outdated)]
                self.assertEqual(self.exit_code(*threads), exit_code)

    def test_a_thread_of_another_author_does_not_block(self):
        self.assertEqual(self.exit_code(thread("a-person", "**High Severity**")), 0)


if __name__ == "__main__":
    unittest.main()
