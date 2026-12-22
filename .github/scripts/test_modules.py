#!/usr/bin/env python3
"""Fails when a Rust module's tests are not wired as `.claude/rules/testing.md` says.

A module's own tests live in `<module>_test.rs`, next to `<module>.rs`, which declares them as

    #[cfg(test)]
    #[path = "<module>_test.rs"]
    mod <module>_test;

so the tests of a module are found by its name, and a test module by its file's. Test-only code
written inline (`#[cfg(test)] mod tests { .. }`) and a module's tests declared under another name
or path (`mod tests;`) reached review more than once, and a reviewer can miss either. A
`<module>_test.rs` that `<module>.rs` does not declare leaves no trace at all: its tests may never
run. This finds all three. Test-only modules of other names in files of their own, such as shared
helpers in `<module>_test_support.rs`, are not a module's own tests and are left alone. So are the
test files themselves, all of whose code is test-only.

Usage: test_modules.py [repository root, default the current directory]. Exits 1 and names each
module.
"""

import os
import re
import subprocess
import sys
import traceback
from pathlib import Path

from test_selection import command_text, untrusted_block

TEST_FILE_SUFFIX = "_test.rs"
# The stems of files that hold only test code: a module's tests and their shared helpers.
TEST_FILE_STEMS = ("_test", "_test_support")

# An attribute, a line comment to its line's end, or a block comment to its first `*/`.
ATTRIBUTE_OR_COMMENT = r"#\[[^\]]*\]|//[^\n]*\n|/\*(?:[^*]|\*(?!/))*\*/"
# The attributes, comments and blank lines from a line's start, then the module declaration they
# precede, `mod name;` or `mod name {`, if one does. Each item starts with its own character and
# matches in one way only, and a run of them is taken whole even when no declaration follows, so
# the search passes each run once.
DECLARATION = re.compile(
    rf"^(?P<attributes>(?:{ATTRIBUTE_OR_COMMENT}|\s)*)"
    r"(?:(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>\w+)\s*(?P<end>[;{]))?",
    re.MULTILINE,
)
# The attributes and comments of a declaration, read from its start, so none is found inside a
# comment.
ATTRIBUTES_AND_COMMENTS = re.compile(ATTRIBUTE_OR_COMMENT)
CFG_ATTRIBUTE = re.compile(r"#\[\s*cfg\s*\((?P<predicate>.*)\)\s*\]", re.DOTALL)
ALL_PREDICATE = re.compile(r"all\s*\((?P<predicates>.*)\)", re.DOTALL)
PATH_ATTRIBUTE = re.compile(r'#\[path[ \t]*=[ \t]*"(?P<path>[^"]*)"\]')


def findings(root):
    """One line for each test module under `root` that is not wired as the rule says, and for
    each test file that its module does not declare."""
    paths = rust_files(root)
    tracked = set(paths)
    found = []
    for path in paths:
        found.extend(findings_in(path, read(root, path)))
        module = path.removesuffix(TEST_FILE_SUFFIX) + ".rs"
        if path.endswith(TEST_FILE_SUFFIX) and module in tracked:
            finding = undeclared(path, module, read(root, module))
            if finding:
                found.append(finding)
    return found


def findings_in(path, text):
    """One line for each test module of the file at `path`, holding `text`, that is not wired
    as the rule says."""
    stem = Path(path).stem
    if stem.endswith(TEST_FILE_STEMS):
        return []
    found = []
    for line, name, inline, test_path, test_only in modules(text):
        if not test_only:
            continue
        if inline:
            found.append(
                f"{path}:{line}: `mod {name}` holds test-only code inline; move it to a file of "
                f"its own, the module's tests to `{stem}{TEST_FILE_SUFFIX}` declared as "
                f"{wired(stem)}"
            )
            continue
        if own_tests(stem, name, test_path) and (test_path, name) != (
            f"{stem}{TEST_FILE_SUFFIX}",
            f"{stem}_test",
        ):
            declaration = f"mod {name};"
            if test_path is not None:
                declaration = f'#[path = "{test_path}"] {declaration}'
            found.append(f"{path}:{line}: `{declaration}` should be {wired(stem)}")
    return found


def own_tests(stem, name, path):
    """Whether the module `name`, read from `path` or None, is the tests of the module `stem`
    whose file declares it: named as them or read from a file named as them. Others are shared
    helpers, such as `<module>_test_support`, or the tests of another module, which that module's
    file is to declare."""
    return name in ("tests", f"{stem}_test") or Path(path or "").name == f"{stem}{TEST_FILE_SUFFIX}"


def undeclared(test_file, module, text):
    """The finding for `test_file` when the file of its module, `module`, holding `text`, does
    not declare the module's tests under `#[cfg(test)]`, or None. A declaration of them under
    another name or path is already a finding of `findings_in`."""
    stem = Path(module).stem
    gates = [
        test_only
        for _, name, inline, path, test_only in modules(text)
        if not inline and own_tests(stem, name, path)
    ]
    if any(gates):
        return None
    if gates:
        problem = "declares it without `#[cfg(test)]`"
    else:
        problem = "does not declare it, so its tests run only if another module declares it"
    return (
        f"{test_file}: `{Path(module).name}` {problem}; declare it there as {wired(stem)} "
        "under `#[cfg(test)]`"
    )


def modules(text):
    """`(line, name, inline, path, test_only)` for each module `text` declares: the line of its
    name, whether its body is inline, its `#[path]` or None, and whether a `cfg` gates it to
    test builds."""
    for declaration in DECLARATION.finditer(text):
        if declaration["name"] is None:
            continue
        attributes = [
            match[0] for match in ATTRIBUTES_AND_COMMENTS.finditer(declaration["attributes"])
        ]
        test_only = any(
            implies_test(cfg["predicate"])
            for cfg in map(CFG_ATTRIBUTE.fullmatch, attributes)
            if cfg
        )
        paths = [match["path"] for match in map(PATH_ATTRIBUTE.match, attributes) if match]
        line = text.count("\n", 0, declaration.start("name")) + 1
        inline = declaration["end"] == "{"
        yield line, declaration["name"], inline, paths[0] if paths else None, test_only


def implies_test(predicate):
    """Whether the `cfg` predicate `predicate` holds only in test builds: it is `test`, or an
    `all(..)` of which one predicate does. `any(test, ..)` and `not(test)` do not."""
    predicate = predicate.strip()
    if predicate == "test":
        return True
    all_of = ALL_PREDICATE.fullmatch(predicate)
    return all_of is not None and any(map(implies_test, predicates(all_of["predicates"])))


def predicates(text):
    """The predicates of the comma-separated list `text`, split at the commas outside
    parentheses. A comma in a string splits it into pieces that are neither `test` nor `all`."""
    found = []
    depth = 0
    start = 0
    for index, character in enumerate(text):
        if character == "(":
            depth += 1
        elif character == ")":
            depth -= 1
        elif character == "," and depth == 0:
            found.append(text[start:index])
            start = index + 1
    found.append(text[start:])
    return found


def wired(stem):
    return f'`#[path = "{stem}{TEST_FILE_SUFFIX}"] mod {stem}_test;`'


def read(root, path):
    return (Path(root) / path).read_text(encoding="utf-8", errors="replace")


def rust_files(root):
    """The tracked Rust files under `root`, relative to it."""
    # NUL-separated, so that a path with a newline in it arrives whole.
    listing = subprocess.run(
        ["git", "ls-files", "-z", "--", "*.rs"], cwd=root, capture_output=True, check=True
    ).stdout
    return [os.fsdecode(path) for path in listing.split(b"\0") if path]


def main():
    found = findings(sys.argv[1] if len(sys.argv) == 2 else ".")
    for line in found:
        print(f"::error::{command_text(line)}")
    if found:
        print(
            "A module's tests go in `<module>_test.rs`, declared in `<module>.rs` as "
            '`#[cfg(test)] #[path = "<module>_test.rs"] mod <module>_test;` '
            "(.claude/rules/testing.md)."
        )
        sys.exit(1)


def run():
    """`main`, with any error it did not expect printed inside a stopped block: a traceback can
    hold a path from the repository."""
    try:
        main()
    except SystemExit:
        raise
    except Exception:
        print(untrusted_block(traceback.format_exc()), file=sys.stderr)
        sys.exit("test_modules.py failed; its error is above")


if __name__ == "__main__":
    run()
