"""Tests of workspace_lints.py. Run with `python3 -m unittest discover -s .github/scripts -p 'workspace_lints_test.py'`."""

import contextlib
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import workspace_lints

SCRIPT = Path(__file__).with_name("workspace_lints.py")

ROOT_LINTS = """
[workspace.lints.rust]
unsafe_code = "forbid"

[workspace.lints.clippy]
unwrap_used = "deny"
map_unwrap_or = "deny"
"""
# A single package's manifest names the same tables without `workspace.`, in any order.
PACKAGE_LINTS = """
[lints.clippy]
map_unwrap_or = "deny"
unwrap_used = "deny"

[lints.rust]
unsafe_code = "forbid"
"""


@contextlib.contextmanager
def repository(files):
    """The root of a repository of `files`, a path to its text. A file left out is one the
    workspaces agree on."""
    defaults = {
        "Cargo.toml": ROOT_LINTS,
        "prover/Cargo.toml": ROOT_LINTS,
        "seeder/Cargo.toml": PACKAGE_LINTS,
        "devtools/demo-wallet/signer/Cargo.toml": PACKAGE_LINTS,
        "clippy.toml": "allow-unwrap-in-tests = true\n",
        "prover/clippy.toml": "allow-unwrap-in-tests = true\n",
        "rustfmt.toml": 'edition = "2024"\n',
        "prover/rustfmt.toml": 'edition = "2024"\n',
    }
    with tempfile.TemporaryDirectory() as root:
        for path, text in (defaults | files).items():
            file = Path(root) / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(text)
        yield root


def findings(files):
    """What the check finds in a repository of `files`."""
    with repository(files) as root:
        return workspace_lints.findings(root)


class FindingsTest(unittest.TestCase):
    def test_workspaces_with_the_same_lints_and_settings_pass(self):
        self.assertEqual(findings({}), [])

    def test_a_lint_one_workspace_lacks_is_named_with_that_workspace(self):
        without = ROOT_LINTS.replace('map_unwrap_or = "deny"\n', "")
        self.assertEqual(
            findings({"prover/Cargo.toml": without}),
            ["clippy::map_unwrap_or is not set in prover/Cargo.toml and deny in Cargo.toml"],
        )
        # A lint the root lacks is a difference too.
        self.assertEqual(
            findings({"Cargo.toml": without}),
            [
                "clippy::map_unwrap_or is deny in prover/Cargo.toml and not set in Cargo.toml",
                "clippy::map_unwrap_or is deny in seeder/Cargo.toml and not set in Cargo.toml",
                "clippy::map_unwrap_or is deny in devtools/demo-wallet/signer/Cargo.toml and not set in Cargo.toml",
            ],
        )

    def test_a_lint_at_another_level_is_named_with_both_levels(self):
        warned = PACKAGE_LINTS.replace('unwrap_used = "deny"', 'unwrap_used = "warn"')
        self.assertEqual(
            findings({"devtools/demo-wallet/signer/Cargo.toml": warned}),
            ["clippy::unwrap_used is warn in devtools/demo-wallet/signer/Cargo.toml and deny in Cargo.toml"],
        )

    def test_a_workspace_with_no_lint_table_lacks_every_lint(self):
        self.assertEqual(
            findings({"prover/Cargo.toml": '[workspace]\nmembers = ["crates/*"]\n'}),
            [
                "clippy::map_unwrap_or is not set in prover/Cargo.toml and deny in Cargo.toml",
                "clippy::unwrap_used is not set in prover/Cargo.toml and deny in Cargo.toml",
                "rust::unsafe_code is not set in prover/Cargo.toml and forbid in Cargo.toml",
            ],
        )

    def test_a_settings_copy_may_differ_in_its_comments_and_not_in_what_it_sets(self):
        self.assertEqual(
            findings({"prover/clippy.toml": "# The prover's own words.\nallow-unwrap-in-tests = true\n"}), []
        )
        self.assertEqual(
            findings({"prover/clippy.toml": "allow-unwrap-in-tests = false\n"}),
            ["prover/clippy.toml does not set what clippy.toml sets"],
        )
        self.assertEqual(
            findings({"prover/rustfmt.toml": 'edition = "2021"\n'}),
            ["prover/rustfmt.toml does not set what rustfmt.toml sets"],
        )


class MainTest(unittest.TestCase):
    def run_script(self, files):
        with repository(files) as root:
            return subprocess.run([sys.executable, str(SCRIPT), root], capture_output=True, text=True)

    def test_main_exits_1_and_names_each_difference(self):
        without = ROOT_LINTS.replace('map_unwrap_or = "deny"\n', "")
        result = self.run_script({"prover/Cargo.toml": without, "prover/rustfmt.toml": 'edition = "2021"\n'})
        self.assertEqual(result.returncode, 1)
        self.assertEqual(
            result.stdout.splitlines(),
            [
                "::error::clippy::map_unwrap_or is not set in prover/Cargo.toml and deny in Cargo.toml",
                "::error::prover/rustfmt.toml does not set what rustfmt.toml sets",
                "Give every workspace the same lints and settings: no workspace inherits another's.",
            ],
        )

    def test_main_exits_0_and_prints_nothing_when_the_workspaces_agree(self):
        result = self.run_script({})
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, "", ""))


if __name__ == "__main__":
    unittest.main()
