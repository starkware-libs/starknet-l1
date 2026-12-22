#!/usr/bin/env python3
"""Classify a Bash tool call without executing it.

Only a standalone push with a literal HEAD refspec can start checks. Detection of
other push attempts is conservative. A tool hook cannot see arbitrary actions
inside programs, aliases or dynamically generated shell code. CI remains required.
"""

import json
import os
import re
import subprocess
import sys

BRANCH = r"[A-Za-z0-9_][A-Za-z0-9_./-]*"

# Match the original command, never a shell-expanded or unquoted approximation.
# No operators, variables, extra refspecs, configuration overrides or wrappers.
STANDALONE = re.compile(
    r"git[ \t]+push[ \t]+(?:(?:-u|--set-upstream)[ \t]+)?"
    rf"[A-Za-z0-9_][A-Za-z0-9_.-]*[ \t]+HEAD(?::{BRANCH})?"
)
# Bind the lease to the exact destination. An all-zero ID would request branch creation.
PINNED_LEASE = re.compile(
    rf"git[ \t]+push[ \t]+--force-with-lease=(?P<ref>refs/heads/(?!main:){BRANCH}):"
    r"(?!0{40})[0-9a-f]{40}[ \t]+origin[ \t]+HEAD:(?P=ref)"
)
REFUSAL = (
    "unsupported shell syntax or push form. Please run a standalone push with an explicit HEAD refspec, for example "
    "git push -u origin HEAD:branch. For a rebased branch, see the pinned lease form in AGENTS.md."
)
# Match a literal or expanded subcommand only after consuming Git's global
# options and their values. In particular, -C "$DIR" is not a subcommand.
VALUE_OPTION = r"(?:-C|-c|--git-dir|--work-tree|--namespace|--config-env)"
GLOBAL_OPTION = rf"(?:{VALUE_OPTION}[ \t]+\S+|(?!{VALUE_OPTION}\s)-[^\s;&|]+)"
GIT = rf"(?<![\w.-])git[ \t]+(?:{GLOBAL_OPTION}[ \t]+)*"
TRANSPORT = r"(?:push|send-pack|http-push)"
TRANSPORT_WORD = re.compile(rf"(?<![\w./-]){TRANSPORT}(?![\w./-])")
DYNAMIC_SUBCOMMAND = re.compile(GIT + r"(?!-)[^\s;|&]*[{$`*?\[]")
UNQUOTE = str.maketrans("", "", "'\"\\")

# Recognize a small language of data-only commands instead of trying to
# interpret arbitrary Bash. Unrecognized syntax with a possible push is refused.
# Single quotes are literal. In double quotes allow escapes and a date
# stamp, but never an arbitrary executable, even one without arguments.
WORD = re.compile(
    r"""(?:--[\w-]+=)?(?:'[^']*'|"(?:[^"\\`$]|\\.|\$(?!\()|\$\(date\))*"|[\w./:@%+=,*?$~-]+)"""
)
DATA_COMMAND = re.compile(
    r"(?:echo|printf|grep|rg|ls|cat|git[ \t]+(?:commit|add|stash|help|notes|status|log|show|diff|grep)"
    r"|git[ \t]+-C[ \t]+[\w./-]+[ \t]+(?:stash|status|log|show|diff|grep)"
    r"|gh[ \t]+pr[ \t]+(?:create|edit|comment)|find[ \t]+[\w./-]+[ \t]+-(?:i?name|path))"
    r"(?=[ \t]|$)"
)
# A redirected here-document can write a script that a later command runs.
CAT_INPUT = re.compile(
    r"""cat[ \t]+<<(?P<tabs>-?)[ \t]*(?P<quote>['"]?)(?P<delimiter>[\w-]+)(?P=quote)[ \t]*"""
)


def only_data(command):
    """Every command must be known to consume its arguments as data."""
    lines = iter(command.split("\n"))
    for line in lines:
        line = line.strip(" \t")
        if not line or line.startswith("#"):
            continue
        # A final quoted message/body supplied by cat with a literal delimiter.
        message = re.fullmatch(
            r"""((?:git[ \t]+commit|gh[ \t]+pr[ \t]+(?:create|edit|comment)) .*) "\$\(cat[ \t]+<<'([\w-]+)'""",
            line,
        )
        if message and data_line(message[1]):
            for body in lines:
                if body == message[2]:
                    break
            if next(lines, None) != ')"':
                return False
        elif here := CAT_INPUT.fullmatch(line):
            for body in lines:
                if (body.lstrip("\t") if here["tabs"] else body) == here["delimiter"]:
                    break
                if not here["quote"] and ("`" in body or "$(" in body or body.endswith("\\")):
                    return False
            else:
                return False
        elif not data_line(line):
            return False
    return True


def data_line(line):
    """Allow complete data commands joined by && or piped to a search."""
    if re.fullmatch(r"man[ \t]+git-" + TRANSPORT, line):
        return True
    while match := DATA_COMMAND.match(line):
        if line.startswith("rg ") or line.startswith("rg\t"):
            # Ripgrep can launch an external command with --pre.
            if "--pre" in line or "$" in line:
                return False
        # The `find` command can execute its remaining arguments. Allow just one pattern.
        if line.startswith("find"):
            return WORD.fullmatch(line[match.end():].strip()) is not None
        index = match.end()
        while index < len(line):
            if line[index] not in " \t":
                return False
            index += 1
            if index == len(line) or line[index] == "#":
                return True
            if re.match(r"\|[ \t]*(?:grep|rg)[ \t]", line[index:]):
                line = line[index + 1:].lstrip(" \t")
                break
            if line.startswith("&&", index):
                line = line[index + 2:].lstrip(" \t")
                break
            if line[index] in " \t":
                continue
            word = WORD.match(line, index)
            if not word:
                return False
            index = word.end()
        else:
            return True
    return False


def possible_push(text):
    literal = text.translate(UNQUOTE)
    if DYNAMIC_SUBCOMMAND.search(literal) or re.search(r"\bgit[{$`]", literal):
        return True
    # Git also installs dashed executables for its transport commands.
    if re.search(rf"\bgit-{TRANSPORT}\b", literal):
        return True
    # A program name, option value or word separator may be computed. Look
    # across the whole input rather than guessing where that expansion ends.
    if not TRANSPORT_WORD.search(literal):
        return False
    return bool(re.search(r"\bgit\b|[{$`*?\[]", literal))


def verdict(command, cwd, project_dir, work_tree_of):
    command = command.strip(" \t\n")
    if STANDALONE.fullmatch(command) or PINNED_LEASE.fullmatch(command):
        if work_tree_of(cwd) != project_dir:
            return REFUSAL
        return "push"

    # Detection can only reject. The full match above is the single path
    # to running checks and accepting a push.
    # Check physical lines too. A backslash in a comment or a pair of
    # backslashes before a newline does not join the next shell command.
    for text in (command, command.replace("\\\n", "")):
        if possible_push(text):
            return "none" if only_data(command) else REFUSAL
    return "none"


def work_tree_of(directory):
    result = subprocess.run(
        ["git", "-C", directory, "rev-parse", "--show-toplevel"], capture_output=True, text=True
    )
    return os.path.realpath(result.stdout.rstrip("\n")) if result.returncode == 0 else None


def main():
    hook_input = json.load(sys.stdin)
    command = hook_input["tool_input"]["command"]
    project = os.getcwd()
    result = verdict(command, hook_input.get("cwd") or project, project, work_tree_of)
    if result == REFUSAL:
        print(f"pre-push checks: {result}", file=sys.stderr)
        sys.exit(2)
    # Only the two accepted literal forms reach this point with a push verdict.
    # Both end in the actual remote and HEAD refspec, even for a pinned lease.
    if result == "push":
        print(result, *command.split()[-2:])
    else:
        print(result)


if __name__ == "__main__":
    main()
