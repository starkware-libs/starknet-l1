#!/usr/bin/env python3
"""Which tests a change needs, from the files it changes and cargo's own dependency graph.

`select` writes three GitHub step outputs (to `$GITHUB_OUTPUT`, and prints them):
  tests     `all`, `some` or `none`: what the root workspace runs
  packages  the cargo package arguments for `some` (`-p a -p b`), `--workspace` for `all`
  prover    `true` when the prover workspace has to be built and tested
A changed file selects the package whose directory holds it, then every package that depends on
that one, by any kind of dependency. Anything the rules do not place selects everything: a run
can only test too much, never too little.

`check-inputs` fails when a Rust file that can build a path to read (it names
`CARGO_MANIFEST_DIR`, or has a string starting with `../`) is not listed as a `source` in
`.github/test-inputs.txt`, or a listed source no longer exists. A listed source's reads outside
its crate are listed in the same file, so a change to one runs its tests; reviewers check that
list, since no text search can follow every way code builds a path. Only files no test
plausibly reads are exempt (Markdown, `docs/`, `devtools/`, `seeder/`): any other file outside the
packages runs everything unless listed, and the nightly run tests everything whatever changed.
"""

import argparse
import json
import os
import re
import secrets
import subprocess
import sys
import traceback
from pathlib import Path

INPUTS_FILE = ".github/test-inputs.txt"
PROVER_DIR = "prover/"
PROVER = "prover"

# A change here can change the result of any test: run everything.
GLOBAL_FILES = {
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
    "rustfmt.toml",
    ".rustfmt.toml",
}
GLOBAL_DIRS = (".github/", ".cargo/", ".config/")
# No Rust test of these workspaces reads these: prose, and the demo wallet and the DNS seeder,
# which have their own workflows. A path a test does read is listed in INPUTS_FILE, which is
# consulted first. Everything else outside the packages (`deploy/`, `scripts/`, ...) runs every test unless INPUTS_FILE lists it.
INERT_DIRS = ("docs/", "devtools/", "seeder/")
INERT_FILES = {"LICENSE", ".dockerignore", ".gitignore", "deny.toml"}
INERT_SUFFIX = ".md"


def load_inputs(text):
    """The (path, reader) pairs of INPUTS_FILE's text, in file order."""
    return [tuple(line.split()) for line in _entries(text) if not line.startswith("source ")]


def load_sources(text):
    """The Rust files INPUTS_FILE lists as building paths to read."""
    return {line.split()[1] for line in _entries(text) if line.startswith("source ")}


def _entries(text):
    for line in text.splitlines():
        line = line.strip()
        if line and not line.startswith("#"):
            if len(line.split()) != 2:
                raise ValueError(f"{INPUTS_FILE}: expected two words in {line!r}")
            yield line


def covers(entry_path, path):
    """Whether an INPUTS_FILE path (a file, or a directory ending in `/`) covers `path`."""
    if entry_path.endswith("/"):
        return path.startswith(entry_path) or path + "/" == entry_path
    return path == entry_path


def package_of(path, package_dirs):
    """The package whose directory holds `path` (the deepest one), or None."""
    best = None
    for name, directory in package_dirs.items():
        if path.startswith(directory + "/") and (best is None or len(directory) > len(package_dirs[best])):
            best = name
    return best


def classify(path, package_dirs, inputs):
    """What a change to `path` selects: ("all", reason), ("package", name), ("prover", None) or
    ("inert", None). An input listed in INPUTS_FILE can select several readers, so this returns
    a list of such pairs."""
    if path in GLOBAL_FILES or path.startswith(GLOBAL_DIRS):
        return [("all", f"{path} can change any test")]
    readers = [reader for entry, reader in inputs if covers(entry, path)]
    selected = [("prover", None) if reader == PROVER else ("package", reader) for reader in readers]
    package = package_of(path, package_dirs)
    if package is not None:
        selected.append(("package", package))
    elif path.startswith(PROVER_DIR):
        selected.append(("prover", None))
    if selected:
        return selected
    if path in INERT_FILES or path.endswith(INERT_SUFFIX) or path.startswith(INERT_DIRS):
        return [("inert", None)]
    return [("all", f"{path} is in no package and on no list")]


def dependents(packages, dependencies):
    """`packages` and every package that depends on one of them, directly or not."""
    reverse = {name: set() for name in dependencies}
    for name, deps in dependencies.items():
        for dep in deps:
            reverse.setdefault(dep, set()).add(name)
    selected = set(packages)
    pending = list(packages)
    while pending:
        for dependent in reverse.get(pending.pop(), ()):
            if dependent not in selected:
                selected.add(dependent)
                pending.append(dependent)
    return selected


def select(changed, package_dirs, dependencies, prover_root_deps, inputs):
    """The selection for the changed paths: (tests, packages, prover, reasons)."""
    marked = set()
    prover = False
    for path in changed:
        for kind, value in classify(path, package_dirs, inputs):
            if kind == "all":
                return "all", sorted(package_dirs), True, [value]
            if kind == "package":
                if value not in package_dirs:
                    return "all", sorted(package_dirs), True, [f"{INPUTS_FILE} names {value}, no package"]
                marked.add(value)
            elif kind == "prover":
                prover = True
    selected = dependents(marked, dependencies)
    if selected & prover_root_deps:
        prover = True
    reasons = [f"changed: {', '.join(sorted(marked))}" if marked else "no package changed"]
    return ("some" if selected else "none"), sorted(selected), prover, reasons


# Text from the repository (paths, manifest values, a tool's error output) is printed so that the
# Actions runner reads no workflow command in it: the runner reads one in a line that starts with
# `::`, leading whitespace trimmed, and in one that holds `##[` anywhere.


def printable(text):
    """`text` with what cannot be written as UTF-8 (the bytes of a path that is not UTF-8, as
    `os.fsdecode` keeps them) written as backslash escapes."""
    return text.encode("utf-8", "backslashreplace").decode("utf-8")


def command_text(text):
    """`text` made safe as the message of a workflow command on one line (`::error::...`): `%`,
    CR and LF escaped as the runner unescapes them, and `##[` broken by an invisible joiner."""
    escaped = printable(text).replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
    return escaped.replace("##[", "#\u200c#[")


def untrusted_block(text):
    """`text` between `::stop-commands::` and its end, under a random token, so the runner reads
    no command in it whatever it holds. `##[` is broken as well."""
    token = secrets.token_hex(16)
    body = printable(text).replace("##[", "#\u200c#[").rstrip("\n")
    return f"::stop-commands::{token}\n{body}\n::{token}::"


def output_of(command, cwd=None, binary=False):
    """The standard output of `command`, as text or, with `binary`, as bytes. A failure exits
    with the command and its own error output, which `CalledProcessError` alone would not show."""
    result = subprocess.run(command, cwd=cwd, capture_output=True)
    if result.returncode != 0:
        print(untrusted_block(result.stderr.decode("utf-8", "replace")), file=sys.stderr)
        sys.exit(f"{command_text(' '.join(command))} failed ({result.returncode}); its error output is above")
    return result.stdout if binary else result.stdout.decode("utf-8")


def workspace(root):
    """The root workspace's packages: {name: directory} and {name: workspace packages it depends on}."""
    metadata = json.loads(output_of(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=root))
    workspace_root = Path(metadata["workspace_root"])
    package_dirs = {
        package["name"]: Path(package["manifest_path"]).parent.relative_to(workspace_root).as_posix()
        for package in metadata["packages"]
    }
    dependencies = {
        package["name"]: {dep["name"] for dep in package["dependencies"] if dep["name"] in package_dirs}
        for package in metadata["packages"]
    }
    return package_dirs, dependencies


def prover_dependencies(root, package_dirs):
    """The root workspace packages the prover workspace depends on by path, from its own
    `cargo metadata`, so every member counts wherever it sits."""
    metadata = json.loads(
        output_of(["cargo", "metadata", "--no-deps", "--format-version", "1", "--manifest-path", "prover/Cargo.toml"], cwd=root)
    )
    return path_dependencies_on(root, metadata, package_dirs)


def path_dependencies_on(root, metadata, package_dirs):
    """The packages of `package_dirs` that the members of `metadata` depend on by path. A path
    dependency outside the prover workspace that is no such package exits with an error, rather
    than leave the prover out of a run it needs."""
    prover_dir = (root / PROVER_DIR).resolve()
    dir_to_package = {(root / directory).resolve(): name for name, directory in package_dirs.items()}
    names = set()
    for package in metadata["packages"]:
        for dependency in package["dependencies"]:
            if not dependency.get("path"):
                continue
            target = Path(dependency["path"]).resolve()
            if target in dir_to_package:
                names.add(dir_to_package[target])
            elif target != prover_dir and prover_dir not in target.parents:
                sys.exit(command_text(f"{package['name']} depends on {target} by path, which is no package of the root workspace"))
    return names


def changed_paths(root, base, head):
    """Every path the change touches, a renamed file's old path included."""
    merge_base = output_of(["git", "merge-base", base, head], cwd=root).strip()
    # NUL-separated, unquoted and as bytes, so a path with a space, a CR or bytes that are not
    # UTF-8 arrives whole.
    listing = output_of(["git", "diff", "-z", "--name-only", "--no-renames", merge_base, head], cwd=root, binary=True)
    return [os.fsdecode(path) for path in listing.split(b"\0") if path]


def write_outputs(tests, packages, prover, reasons):
    arguments = "--workspace" if tests == "all" else " ".join(f"-p {name}" for name in packages)
    lines = [f"tests={tests}", f"packages={arguments}", f"prover={'true' if prover else 'false'}"]
    print("\n".join(lines))
    print(untrusted_block("\n".join(f"reason: {reason}" for reason in reasons)))
    if "GITHUB_OUTPUT" in os.environ:
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            output.write("\n".join(lines) + "\n")


BUILDS_PATH = re.compile(r'CARGO_MANIFEST_DIR|"\.\./')


# Rust outside the workspaces this selection runs: the demo wallet's signer and the DNS seeder are
# workspaces of their own, tested by `demo-wallet.yml` and `seeder.yml`, whose `paths` filters
# list the files they read.
UNSELECTED_RUST = ("devtools/", "seeder/")


def path_builders(root):
    """The Rust files under `root` that can build a path to read, relative to `root`; those
    under UNSELECTED_RUST are left out."""
    found = set()
    for source in root.rglob("*.rs"):
        relative = source.relative_to(root)
        if "target" in relative.parts or relative.as_posix().startswith(UNSELECTED_RUST):
            continue
        if BUILDS_PATH.search(source.read_text(encoding="utf-8", errors="replace")):
            found.add(relative.as_posix())
    return found


def check_inputs(root, sources):
    """What is wrong with INPUTS_FILE's `source` lines, as messages."""
    builders = path_builders(root)
    missing = [
        f"{path} builds a path to read; add `source {path}` to {INPUTS_FILE}, and each file it "
        f"reads outside its crate above it"
        for path in sorted(builders - sources)
    ]
    stale = [f"{INPUTS_FILE} lists `source {path}`, which does not exist" for path in sorted(sources) if not (root / path).is_file()]
    return missing + stale


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    select_parser = commands.add_parser("select")
    select_parser.add_argument("--base")
    select_parser.add_argument("--head")
    select_parser.add_argument("--all", metavar="REASON", help="select everything, for this reason")
    commands.add_parser("check-inputs")
    arguments = parser.parse_args()

    root = Path(output_of(["git", "rev-parse", "--show-toplevel"]).strip())
    package_dirs, dependencies = workspace(root)
    inputs_text = (root / INPUTS_FILE).read_text()
    inputs = load_inputs(inputs_text)

    if arguments.command == "check-inputs":
        missing = check_inputs(root, load_sources(inputs_text))
        for message in missing:
            print(f"::error::{command_text(message)}")
        sys.exit(1 if missing else 0)

    if arguments.all or not (arguments.base and arguments.head):
        write_outputs("all", sorted(package_dirs), True, [arguments.all or "no base and head to compare"])
        return
    changed = changed_paths(root, arguments.base, arguments.head)
    tests, packages, prover, reasons = select(changed, package_dirs, dependencies, prover_dependencies(root, package_dirs), inputs)
    write_outputs(tests, packages, prover, reasons)


def run():
    """`main`, with any error it did not expect printed inside a stopped block: a traceback can
    hold a line of `.github/test-inputs.txt` or a path."""
    try:
        main()
    except SystemExit:
        raise
    except Exception:
        print(untrusted_block(traceback.format_exc()), file=sys.stderr)
        sys.exit("test_selection.py failed; its error is above")


if __name__ == "__main__":
    run()
