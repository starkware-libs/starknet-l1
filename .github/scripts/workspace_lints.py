#!/usr/bin/env python3
"""Fails when the repository's Cargo workspaces do not lint and format alike.

The prover (`prover/`), the DNS seeder (`seeder/`) and the demo wallet's signer
(`devtools/demo-wallet/signer/`) are Cargo workspaces of their own, and Cargo shares no lint table
between workspaces, so each keeps a copy of the root's. A lint added to one copy alone is checked
in part of the code only. The prover also keeps its own `clippy.toml` and `rustfmt.toml`; the
others have neither and read the root's, the nearest above them.

Usage: workspace_lints.py [repository root, default the current directory]. Exits 1 and names
each difference.
"""

import sys
import tomllib
from pathlib import Path

# The root workspace's manifest, which the others are compared with.
ROOT_MANIFEST = "Cargo.toml"
OTHER_MANIFESTS = ["prover/Cargo.toml", "seeder/Cargo.toml", "devtools/demo-wallet/signer/Cargo.toml"]
# A settings file of the root, and the prover's copy of it. Their comments may differ.
SETTINGS_COPIES = [("clippy.toml", "prover/clippy.toml"), ("rustfmt.toml", "prover/rustfmt.toml")]


def read(root, path):
    with open(Path(root) / path, "rb") as file:
        return tomllib.load(file)


def lint_levels(manifest):
    """`{"clippy::unwrap_used": "deny", ...}` from the parsed `manifest`: its `[workspace.lints]`
    tables, or the `[lints]` tables of a manifest that has no workspace table of them."""
    tables = manifest.get("workspace", {}).get("lints") or manifest.get("lints", {})
    return {f"{tool}::{lint}": level for tool, lints in tables.items() for lint, level in lints.items()}


def findings(root):
    """One line for each lint or settings file that two workspaces under `root` do not share."""
    found = []
    expected = lint_levels(read(root, ROOT_MANIFEST))
    for path in OTHER_MANIFESTS:
        levels = lint_levels(read(root, path))
        for lint in sorted(expected.keys() | levels.keys()):
            if expected.get(lint) != levels.get(lint):
                found.append(
                    f"{lint} is {levels.get(lint, 'not set')} in {path}"
                    f" and {expected.get(lint, 'not set')} in {ROOT_MANIFEST}"
                )
    for path, copy in SETTINGS_COPIES:
        if read(root, path) != read(root, copy):
            found.append(f"{copy} does not set what {path} sets")
    return found


def main():
    found = findings(sys.argv[1] if len(sys.argv) == 2 else ".")
    for line in found:
        print(f"::error::{line}")
    if found:
        print("Give every workspace the same lints and settings: no workspace inherits another's.")
        sys.exit(1)


if __name__ == "__main__":
    main()
