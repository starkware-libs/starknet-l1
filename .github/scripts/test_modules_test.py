"""Tests of test_modules.py. Run with `python3 -m unittest discover -s .github/scripts -p 'test_modules_test.py'`."""

import contextlib
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import test_modules

SCRIPT = Path(__file__).with_name("test_modules.py")

WIRED = """\
pub fn chain() {}

#[cfg(test)]
#[path = "chain_test.rs"]
mod chain_test;
"""
CHAIN_WIRING = '`#[path = "chain_test.rs"] mod chain_test;`'


def inline(line, name, path="src/chain.rs"):
    """The finding for an inline test-only module `name` at `line` of `chain.rs`."""
    return (
        f"{path}:{line}: `mod {name}` holds test-only code inline; move it to a file of its own, "
        f"the module's tests to `chain_test.rs` declared as {CHAIN_WIRING}"
    )


def miswired(line, declaration):
    """The finding for a test module of `chain.rs` declared as `declaration` at `line`."""
    return f"src/chain.rs:{line}: `{declaration}` should be {CHAIN_WIRING}"


@contextlib.contextmanager
def repository(files, links=None):
    """The root of a git repository that tracks `files`, a path to its text, and `links`, a
    path to the target of a symbolic link."""
    with tempfile.TemporaryDirectory() as root:
        for path, text in files.items():
            file = Path(root) / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(text)
        for path, target in (links or {}).items():
            (Path(root) / path).parent.mkdir(parents=True, exist_ok=True)
            os.symlink(target, Path(root) / path)
        subprocess.run(["git", "init", "-q"], cwd=root, check=True)
        subprocess.run(["git", "add", "."], cwd=root, check=True)
        yield root


class FindingsInTest(unittest.TestCase):
    def test_accepts_tests_in_their_own_file_under_the_module_name(self):
        self.assertEqual(test_modules.findings_in("src/chain.rs", WIRED), [])

    def test_rejects_inline_test_module(self):
        text = "pub fn chain() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n}\n"
        self.assertEqual(test_modules.findings_in("src/chain.rs", text), [inline(4, "tests")])

    def test_rejects_inline_test_module_under_comments_and_other_attributes(self):
        text = (
            "#[cfg(test)]\n"
            "// Helpers the tests share.\n"
            '#[expect(dead_code, reason = "Not every test uses them.")] #[rustfmt::skip]\n'
            "pub(crate) mod tests {}\n"
        )
        self.assertEqual(test_modules.findings_in("src/chain.rs", text), [inline(4, "tests")])

    def test_rejects_inline_test_only_module_of_any_name(self):
        text = '#[cfg(all(test, feature = "slow"))]\nmod helpers {}\n'
        self.assertEqual(test_modules.findings_in("src/chain.rs", text), [inline(2, "helpers")])

    def test_reads_test_anywhere_in_an_all_gate(self):
        for gate in [
            "#[cfg(all(unix, test))]",
            '#[cfg(all(feature = "a,b", not(windows), test))]',
            "#[cfg(all(unix, all(test, debug_assertions)))]",
        ]:
            with self.subTest(gate=gate):
                text = f"{gate}\nmod helpers {{}}\n"
                self.assertEqual(
                    test_modules.findings_in("src/chain.rs", text), [inline(2, "helpers")]
                )

    def test_reads_the_gate_across_blank_lines_and_block_comments(self):
        text = "#[cfg(test)]\n\n/* Helpers the\n   tests share. */\nmod helpers {}\n"
        self.assertEqual(test_modules.findings_in("src/chain.rs", text), [inline(5, "helpers")])

    def test_rejects_inline_test_module_inside_another_module(self):
        text = "mod inner {\n    #[cfg(test)]\n    mod tests {}\n}\n"
        self.assertEqual(test_modules.findings_in("src/chain.rs", text), [inline(3, "tests")])

    def test_accepts_inline_modules_that_are_not_test_only(self):
        text = (
            "mod inner {}\n\n"
            "#[cfg(not(test))]\nmod clock {}\n\n"
            '#[cfg(feature = "test")]\nmod fake {}\n\n'
            '#[cfg(any(test, feature = "testing"))]\nmod either {}\n\n'
            "#[cfg(all(unix, not(test)))]\nmod not_tests {}\n"
        )
        self.assertEqual(test_modules.findings_in("src/chain.rs", text), [])

    def test_reads_no_attribute_from_a_comment(self):
        # A comment that quotes a gate or a path neither makes a module test-only nor wires it.
        text = (
            "// #[cfg(test)]\n"
            "mod inner {}\n\n"
            "/* #[cfg(test)] */\n"
            "mod other {}\n\n"
            "#[cfg(test)]\n"
            '// #[path = "chain_test.rs"]\n'
            "mod tests;\n"
        )
        self.assertEqual(
            test_modules.findings_in("src/chain.rs", text), [miswired(9, "mod tests;")]
        )

    def test_rejects_test_file_declared_under_another_name(self):
        text = WIRED.replace("mod chain_test;", "mod tests;")
        self.assertEqual(
            test_modules.findings_in("src/chain.rs", text),
            [miswired(5, '#[path = "chain_test.rs"] mod tests;')],
        )

    def test_rejects_test_file_of_another_module(self):
        text = WIRED.replace('"chain_test.rs"', '"block_test.rs"')
        self.assertEqual(
            test_modules.findings_in("src/chain.rs", text),
            [miswired(5, '#[path = "block_test.rs"] mod chain_test;')],
        )

    def test_rejects_module_of_another_name_read_from_the_modules_test_file(self):
        text = WIRED.replace('"chain_test.rs"', '"sub/chain_test.rs"').replace(
            "mod chain_test;", "mod checks;"
        )
        self.assertEqual(
            test_modules.findings_in("src/chain.rs", text),
            [miswired(5, '#[path = "sub/chain_test.rs"] mod checks;')],
        )

    def test_accepts_the_test_file_of_another_module(self):
        # Whether its own module declares it is a finding of `undeclared`, not of this file.
        for text in [
            "#[cfg(test)]\nmod funded_account_test;\n",
            '#[cfg(test)]\n#[path = "funded_account_test.rs"]\nmod funded_account_test;\n',
        ]:
            with self.subTest(text=text):
                self.assertEqual(test_modules.findings_in("src/lib.rs", text), [])

    def test_rejects_module_named_as_tests_but_read_from_another_file(self):
        text = (
            '#[cfg(test)]\n#[path = "tests.rs"]\nmod tests;\n\n'
            '#[cfg(test)]\n#[path = "../tests/chain.rs"]\nmod chain_test;\n'
        )
        self.assertEqual(
            test_modules.findings_in("src/chain.rs", text),
            [
                miswired(3, '#[path = "tests.rs"] mod tests;'),
                miswired(7, '#[path = "../tests/chain.rs"] mod chain_test;'),
            ],
        )

    def test_rejects_misnamed_test_module_declared_on_one_line(self):
        text = '#[cfg(test)] #[path = "chain_test.rs"] mod tests;\n'
        self.assertEqual(
            test_modules.findings_in("src/chain.rs", text),
            [miswired(1, '#[path = "chain_test.rs"] mod tests;')],
        )

    def test_rejects_module_named_as_tests_but_declared_without_its_path(self):
        text = "#[cfg(test)]\nmod tests;\n\n#[cfg(test)]\nmod chain_test;\n"
        self.assertEqual(
            test_modules.findings_in("src/chain.rs", text),
            [miswired(2, "mod tests;"), miswired(5, "mod chain_test;")],
        )

    def test_accepts_test_only_modules_that_are_not_a_modules_own_tests(self):
        text = (
            "#[cfg(test)]\n"
            '#[path = "chain_test_support.rs"]\n'
            "pub(crate) mod chain_test_support;\n"
            "\n"
            "#[cfg(test)]\n"
            "mod test_world;\n"
        )
        self.assertEqual(test_modules.findings_in("src/chain.rs", text), [])

    def test_leaves_test_files_alone(self):
        text = "#[cfg(test)]\nmod tests {}\n"
        self.assertEqual(test_modules.findings_in("src/chain_test.rs", text), [])
        self.assertEqual(test_modules.findings_in("src/chain_test_support.rs", text), [])


class FindingsTest(unittest.TestCase):
    def test_checks_tracked_rust_files(self):
        files = {
            "crates/a/src/chain.rs": "#[cfg(test)]\nmod tests {}\n",
            "crates/a/src/block.rs": WIRED.replace("chain", "block"),
            "crates/a/src/block_test.rs": "",
            "crates/a/notes.md": "#[cfg(test)]\nmod tests {}\n",
        }
        with repository(files) as root:
            self.assertEqual(
                test_modules.findings(root), [inline(2, "tests", path="crates/a/src/chain.rs")]
            )

    def test_rejects_test_file_its_module_does_not_declare(self):
        files = {
            "src/chain.rs": "pub fn chain() {}\n",
            "src/chain_test.rs": "#[test]\nfn chain_runs() {}\n",
            # A test file of no module of its own, such as a test of the whole crate, is left
            # alone.
            "src/lib.rs": (
                '#[cfg(test)]\n#[path = "funded_account_test.rs"]\nmod funded_account_test;\n'
            ),
            "src/funded_account_test.rs": "",
        }
        with repository(files) as root:
            self.assertEqual(
                test_modules.findings(root),
                [
                    "src/chain_test.rs: `chain.rs` does not declare it, so its tests run only if "
                    f"another module declares it; declare it there as {CHAIN_WIRING} under "
                    "`#[cfg(test)]`"
                ],
            )

    def test_accepts_a_test_file_declared_under_a_gate_that_implies_test(self):
        files = {
            "src/chain.rs": WIRED.replace("#[cfg(test)]", "#[cfg(all(unix, test))]"),
            "src/chain_test.rs": "",
        }
        with repository(files) as root:
            self.assertEqual(test_modules.findings(root), [])

    def test_rejects_test_file_declared_without_the_test_gate(self):
        files = {
            "src/chain.rs": WIRED.replace("#[cfg(test)]\n", ""),
            "src/chain_test.rs": "",
        }
        with repository(files) as root:
            self.assertEqual(
                test_modules.findings(root),
                [
                    "src/chain_test.rs: `chain.rs` declares it without `#[cfg(test)]`; declare it "
                    f"there as {CHAIN_WIRING} under `#[cfg(test)]`"
                ],
            )

    def test_reports_a_miswired_declaration_of_the_test_file_once(self):
        for text, finding in [
            (
                WIRED.replace("mod chain_test;", "mod tests;"),
                miswired(5, '#[path = "chain_test.rs"] mod tests;'),
            ),
            (WIRED.replace('#[path = "chain_test.rs"]\n', ""), miswired(4, "mod chain_test;")),
            (
                WIRED.replace('#[path = "chain_test.rs"]\nmod chain_test;', "mod tests;"),
                miswired(4, "mod tests;"),
            ),
            (
                WIRED.replace('"chain_test.rs"', '"./chain_test.rs"'),
                miswired(5, '#[path = "./chain_test.rs"] mod chain_test;'),
            ),
            (
                WIRED.replace('"chain_test.rs"', '"sub/chain_test.rs"').replace(
                    "mod chain_test;", "mod checks;"
                ),
                miswired(5, '#[path = "sub/chain_test.rs"] mod checks;'),
            ),
        ]:
            with self.subTest(text=text):
                with repository({"src/chain.rs": text, "src/chain_test.rs": ""}) as root:
                    self.assertEqual(test_modules.findings(root), [finding])


class MainTest(unittest.TestCase):
    def run_script(self, files, links=None):
        with repository(files, links) as root:
            return subprocess.run(
                [sys.executable, "-B", SCRIPT, root], capture_output=True, text=True
            )

    def test_passes_a_repository_whose_tests_are_wired_by_the_rule(self):
        result = self.run_script({"src/chain.rs": WIRED, "src/chain_test.rs": ""})
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, "", ""))

    def test_fails_and_annotates_each_misplaced_test_module(self):
        result = self.run_script({"src/chain.rs": WIRED.replace("mod chain_test;", "mod tests;")})
        self.assertEqual(result.returncode, 1)
        self.assertEqual(
            result.stdout.splitlines(),
            [
                "::error::" + miswired(5, '#[path = "chain_test.rs"] mod tests;'),
                "A module's tests go in `<module>_test.rs`, declared in `<module>.rs` as "
                '`#[cfg(test)] #[path = "<module>_test.rs"] mod <module>_test;` '
                "(.claude/rules/testing.md).",
            ],
        )

    def test_prints_an_unexpected_error_where_the_runner_reads_no_command(self):
        # A tracked link to no file fails the read with the link's path in the error.
        result = self.run_script({}, links={"src/::warning::chain.rs": "missing.rs"})
        self.assertEqual((result.returncode, result.stdout), (1, ""))
        error_lines = result.stderr.splitlines()
        self.assertRegex(error_lines[0], r"^::stop-commands::[0-9a-f]{32}$")
        token = error_lines[0].removeprefix("::stop-commands::")
        self.assertEqual(
            error_lines[-2:], [f"::{token}::", "test_modules.py failed; its error is above"]
        )
        self.assertIn("::warning::chain.rs", result.stderr)


if __name__ == "__main__":
    unittest.main()
