"""Tests of test_selection.py. Run with `python3 -m unittest discover -s .github/scripts -p '*_test.py'`."""

import os
import subprocess
import tempfile
import unittest
import unittest.mock
from pathlib import Path

import test_selection as selection

PACKAGE_DIRS = {
    "core": "crates/core",
    "p2p": "crates/p2p",
    "net": "crates/net",
    "devnet": "crates/devnet",
    "discv5": "third_party/discv5",
}
# core <- p2p <- net <- devnet; devnet also dev-depends on core; discv5 stands alone.
DEPENDENCIES = {
    "core": set(),
    "p2p": {"core"},
    "net": {"p2p"},
    "devnet": {"net", "core"},
    "discv5": set(),
}
PROVER_ROOT_DEPS = {"core", "devnet"}
INPUTS = [("deploy/k8s/", "devnet"), ("crates/core/vectors/", "prover")]


def run(*changed):
    return selection.select(list(changed), PACKAGE_DIRS, DEPENDENCIES, PROVER_ROOT_DEPS, INPUTS)


class SelectTest(unittest.TestCase):
    def test_a_leaf_package_selects_itself_and_its_dependents(self):
        self.assertEqual(run("crates/net/src/lib.rs")[:3], ("some", ["devnet", "net"], True))

    def test_a_base_package_selects_every_package_that_depends_on_it(self):
        self.assertEqual(run("crates/core/src/gas.rs")[:3], ("some", ["core", "devnet", "net", "p2p"], True))

    def test_a_package_the_prover_does_not_reach_leaves_the_prover_out(self):
        self.assertEqual(run("third_party/discv5/src/lib.rs")[:3], ("some", ["discv5"], False))

    def test_prose_and_the_demo_wallet_select_nothing(self):
        self.assertEqual(run("README.md", "docs/agents/WORKING_DESIGN.md", "deploy/README.md", "devtools/x/app.ts", "seeder/src/main.rs")[:3], ("none", [], False))

    def test_an_unlisted_dockerfile_selects_everything(self):
        self.assertEqual(run("Dockerfile")[:3], ("all", sorted(PACKAGE_DIRS), True))

    def test_an_unlisted_deploy_or_script_file_selects_everything(self):
        for path in ["deploy/prover/prover.yaml", "scripts/devnet.sh"]:
            with self.subTest(path=path):
                self.assertEqual(run(path)[:3], ("all", sorted(PACKAGE_DIRS), True))

    def test_a_deploy_file_a_test_reads_selects_that_test_s_package(self):
        self.assertEqual(run("deploy/k8s/config.yaml")[:3], ("some", ["devnet"], True))

    def test_an_input_of_the_prover_selects_the_prover_and_its_package(self):
        self.assertEqual(run("crates/core/vectors/proof.bin")[:3], ("some", ["core", "devnet", "net", "p2p"], True))

    def test_a_prover_file_selects_only_the_prover(self):
        self.assertEqual(run("prover/crates/circuit/src/lib.rs")[:3], ("none", [], True))

    def test_a_global_file_selects_everything(self):
        for path in ["Cargo.lock", "Cargo.toml", "rust-toolchain.toml", ".github/workflows/ci.yml", ".cargo/config.toml"]:
            with self.subTest(path=path):
                self.assertEqual(run("crates/net/src/lib.rs", path)[:3], ("all", sorted(PACKAGE_DIRS), True))

    def test_a_file_on_no_list_selects_everything(self):
        tests, packages, prover, reasons = run("tools/new_thing.toml")
        self.assertEqual((tests, packages, prover), ("all", sorted(PACKAGE_DIRS), True))
        self.assertEqual(reasons, ["tools/new_thing.toml is in no package and on no list"])

    def test_a_package_s_own_manifest_selects_that_package(self):
        self.assertEqual(run("crates/p2p/Cargo.toml")[:3], ("some", ["devnet", "net", "p2p"], True))

    def test_an_input_naming_no_package_selects_everything(self):
        tests, _, _, reasons = selection.select(["deploy/x.yaml"], PACKAGE_DIRS, DEPENDENCIES, PROVER_ROOT_DEPS, [("deploy/", "gone")])
        self.assertEqual((tests, reasons), ("all", [".github/test-inputs.txt names gone, no package"]))

    def test_nothing_changed_selects_nothing(self):
        self.assertEqual(run()[:3], ("none", [], False))


class PathDependenciesTest(unittest.TestCase):
    def setUp(self):
        self.root = Path("/repo")
        self.package_dirs = {"core": "crates/core", "devnet": "crates/devnet"}

    def metadata(self, *paths):
        return {"packages": [{"name": "prover_member", "dependencies": [{"name": "x", "path": path} for path in paths]}]}

    def test_root_packages_at_any_depth_are_found(self):
        metadata = self.metadata("/repo/crates/core", "/repo/crates/devnet", "/repo/prover/crates/deep/nested/inner")
        self.assertEqual(selection.path_dependencies_on(self.root, metadata, self.package_dirs), {"core", "devnet"})

    def test_registry_dependencies_are_ignored(self):
        metadata = {"packages": [{"name": "m", "dependencies": [{"name": "serde"}, {"name": "core", "path": "/repo/crates/core"}]}]}
        self.assertEqual(selection.path_dependencies_on(self.root, metadata, self.package_dirs), {"core"})

    def test_a_path_dependency_on_no_root_package_exits(self):
        with self.assertRaises(SystemExit):
            selection.path_dependencies_on(self.root, self.metadata("/repo/tools/helper"), self.package_dirs)


class CommandTextTest(unittest.TestCase):
    def test_a_newline_cannot_start_another_workflow_command(self):
        self.assertEqual(selection.command_text("a.rs\n::notice::forged"), "a.rs%0A::notice::forged")

    def test_percent_and_carriage_return_are_escaped(self):
        self.assertEqual(selection.command_text("50% \r"), "50%25 %0D")

    def test_a_legacy_command_anywhere_is_broken(self):
        self.assertEqual(selection.command_text("x ##[error]y"), "x #\u200c#[error]y")


class UntrustedBlockTest(unittest.TestCase):
    def test_commands_are_stopped_around_the_text_under_a_fresh_token(self):
        first = selection.untrusted_block("  ::error::forged\nfatal: y\n").split("\n")
        token = first[0].removeprefix("::stop-commands::")
        self.assertEqual(len(token), 32)
        self.assertEqual(first[1:], ["  ::error::forged", "fatal: y", f"::{token}::"])
        second = selection.untrusted_block("z").split("\n")[0]
        self.assertNotEqual(second, first[0])

    def test_a_legacy_command_inside_is_broken_too(self):
        self.assertEqual(selection.untrusted_block("##[group]x").split("\n")[1], "#\u200c#[group]x")


class WriteOutputsTest(unittest.TestCase):
    def test_reasons_are_printed_inside_a_stopped_block(self):
        import io
        from contextlib import redirect_stdout
        out = io.StringIO()
        with redirect_stdout(out), unittest.mock.patch.dict("os.environ", {}, clear=True):
            selection.write_outputs("all", ["a"], True, ["a\n::notice::forged is in no package and on no list"])
        lines = out.getvalue().split("\n")
        self.assertEqual(lines[:3], ["tests=all", "packages=--workspace", "prover=true"])
        self.assertTrue(lines[3].startswith("::stop-commands::"))
        self.assertEqual(lines[4:6], ["reason: a", "::notice::forged is in no package and on no list"])
        self.assertEqual(lines[6], "::" + lines[3].removeprefix("::stop-commands::") + "::")


class GithubOutputTest(unittest.TestCase):
    def test_the_step_outputs_are_exactly_three_lines(self):
        import io
        from contextlib import redirect_stdout
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "github_output"
            with redirect_stdout(io.StringIO()), unittest.mock.patch.dict("os.environ", {"GITHUB_OUTPUT": str(output)}, clear=True):
                selection.write_outputs("some", ["core", "net"], False, ["changed: core\n::notice::x"])
            self.assertEqual(output.read_text(), "tests=some\npackages=-p core -p net\nprover=false\n")


class UnexpectedErrorTest(unittest.TestCase):
    def test_an_unexpected_error_is_printed_inside_a_stopped_block(self):
        import io
        from contextlib import redirect_stderr
        error = io.StringIO()
        with redirect_stderr(error), unittest.mock.patch.object(selection, "main", side_effect=ValueError("x ##[error]y z")):
            with self.assertRaises(SystemExit) as raised:
                selection.run()
        lines = error.getvalue().split("\n")
        self.assertTrue(lines[0].startswith("::stop-commands::"))
        self.assertIn("ValueError: x #\u200c#[error]y z", lines)
        self.assertEqual(raised.exception.code, "test_selection.py failed; its error is above")


class ChangedPathsTest(unittest.TestCase):
    def test_a_path_with_a_space_or_non_ascii_arrives_whole(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            def git(*arguments):
                subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *arguments], cwd=root, check=True, capture_output=True)
            git("init", "-q", "-b", "main")
            (root / "a.txt").write_text("a")
            git("add", "-A")
            git("commit", "-q", "-m", "base")
            (root / "my file.rs").write_text("x")
            (root / "crates").mkdir()
            (root / "crates/caf\u00e9.rs").write_text("y")
            git("add", "-A")
            git("commit", "-q", "-m", "change")
            self.assertEqual(sorted(selection.changed_paths(root, "HEAD~1", "HEAD")), ["crates/caf\u00e9.rs", "my file.rs"])

    def test_a_path_that_is_not_utf8_arrives_whole_and_prints(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            def git(*arguments):
                subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *arguments], cwd=root, check=True, capture_output=True)
            git("init", "-q", "-b", "main")
            (root / "a.txt").write_text("a")
            git("add", "-A")
            git("commit", "-q", "-m", "base")
            with open(os.path.join(os.fsencode(directory), b"bad\xff.rs"), "w") as handle:
                handle.write("x")
            git("add", "-A")
            git("commit", "-q", "-m", "change")
            paths = selection.changed_paths(root, "HEAD~1", "HEAD")
            self.assertEqual([os.fsencode(path) for path in paths], [b"bad\xff.rs"])
            self.assertEqual(selection.command_text(paths[0]), "bad\\udcff.rs")


class CoversTest(unittest.TestCase):
    def test_a_directory_entry_covers_its_files_and_itself(self):
        self.assertTrue(selection.covers("deploy/k8s/", "deploy/k8s/config.yaml"))
        self.assertTrue(selection.covers("deploy/k8s/", "deploy/k8s"))
        self.assertFalse(selection.covers("deploy/k8s/", "deploy/k8s2/config.yaml"))

    def test_a_file_entry_covers_only_that_file(self):
        self.assertTrue(selection.covers("deploy/a.yaml", "deploy/a.yaml"))
        self.assertFalse(selection.covers("deploy/a.yaml", "deploy/a.yaml.bak"))


class LoadInputsTest(unittest.TestCase):
    def test_comments_and_blank_lines_are_skipped(self):
        self.assertEqual(selection.load_inputs("# x\n\ndeploy/k8s/ devnet\n"), [("deploy/k8s/", "devnet")])


class LoadSourcesTest(unittest.TestCase):
    def test_source_lines_are_apart_from_inputs(self):
        text = "deploy/k8s/ devnet\nsource crates/devnet/tests/k8s.rs\n"
        self.assertEqual(selection.load_inputs(text), [("deploy/k8s/", "devnet")])
        self.assertEqual(selection.load_sources(text), {"crates/devnet/tests/k8s.rs"})

    def test_a_line_of_the_wrong_shape_is_refused(self):
        with self.assertRaises(ValueError):
            selection.load_inputs("deploy/k8s/\n")


class CheckInputsTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.root = Path(self.directory.name)
        (self.root / "crates/devnet/src").mkdir(parents=True)
        (self.root / "crates/devnet/target/debug").mkdir(parents=True)

    def tearDown(self):
        self.directory.cleanup()

    def write(self, path, text):
        (self.root / path).write_text(text)

    def test_a_file_naming_the_manifest_dir_must_be_listed(self):
        self.write("crates/devnet/src/a_test.rs", 'let p = Path::new(env!("CARGO_MANIFEST_DIR"));\n')
        self.assertEqual(
            selection.check_inputs(self.root, set()),
            [
                "crates/devnet/src/a_test.rs builds a path to read; add `source crates/devnet/src/a_test.rs` "
                "to .github/test-inputs.txt, and each file it reads outside its crate above it"
            ],
        )
        self.assertEqual(selection.check_inputs(self.root, {"crates/devnet/src/a_test.rs"}), [])

    def test_a_string_starting_with_dot_dot_slash_must_be_listed(self):
        for text in ['include_str!("../vectors/v.txt")', 'const D: &str = "../../deploy";', 'fs::read("../x")']:
            with self.subTest(text=text):
                self.write("crates/devnet/src/b_test.rs", text + "\n")
                self.assertEqual(len(selection.check_inputs(self.root, set())), 1)

    def test_a_file_that_builds_no_path_needs_no_entry(self):
        self.write("crates/devnet/src/c_test.rs", 'let s = "a/b"; // see ../README\n')
        self.assertEqual(selection.check_inputs(self.root, set()), [])

    def test_rust_outside_the_selected_workspaces_is_not_scanned(self):
        (self.root / "devtools/wallet/signer/src").mkdir(parents=True)
        self.write("devtools/wallet/signer/src/v_test.rs", 'include_str!("../../../../docs/v.json")\n')
        (self.root / "seeder/tests").mkdir(parents=True)
        self.write("seeder/tests/flow.rs", '#[path = "../../crates/net/tests/common/peer.rs"]\n')
        self.assertEqual(selection.check_inputs(self.root, set()), [])

    def test_build_output_is_not_scanned(self):
        self.write("crates/devnet/target/debug/gen.rs", 'env!("CARGO_MANIFEST_DIR")\n')
        self.assertEqual(selection.check_inputs(self.root, set()), [])

    def test_a_listed_source_that_is_gone_fails(self):
        self.assertEqual(
            selection.check_inputs(self.root, {"crates/devnet/src/gone.rs"}),
            [".github/test-inputs.txt lists `source crates/devnet/src/gone.rs`, which does not exist"],
        )


if __name__ == "__main__":
    unittest.main()
