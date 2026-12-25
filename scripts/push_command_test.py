"""Tests of push_command.py, push_base.py and pre-push.sh.

Run with `python3 -B -m unittest discover -s scripts -p 'push_command_test.py'`.
"""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import push_command

SCRIPT = Path(__file__).with_name("push_command.py")
# The work trees of the fixture: this repository in /repo, another one in /other.
WORK_TREES = ("/repo", "/other")


def work_tree_of(directory):
    directory = os.path.normpath(directory)
    return next(
        (tree for tree in WORK_TREES if directory == tree or directory.startswith(tree + "/")),
        None,
    )


def verdict(command, cwd="/repo"):
    return push_command.verdict(command, cwd, "/repo", work_tree_of)


class VerdictTest(unittest.TestCase):
    def test_standalone_explicit_head_push(self):
        for command in [
            "git push origin HEAD", "git push -u origin HEAD:work",
            "git push --set-upstream upstream HEAD:refs/heads/topic/sub",
            "  git push origin HEAD:topic-1.2\n",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), "push")

    def test_pinned_lease_runs_checks_in_the_current_worktree(self):
        ref = "refs/heads/topic/sub-1.2"
        command = f"git push --force-with-lease={ref}:{'ab' * 20} origin HEAD:{ref}"
        self.assertEqual(verdict(command), "push")
        self.assertEqual(verdict(command, "/other"), push_command.REFUSAL)

    def test_lease_requires_a_full_expected_commit(self):
        ref = "refs/heads/topic"
        for lease in [
            "", f"={ref}", f"={ref}:", f"={ref}:HEAD", f"={ref}:$SHA", f"={ref}:{'A' * 40}",
            f"={ref}:{'a' * 39}", f"={ref}:{'a' * 41}", f"={ref}:{'g' * 40}", f"={ref}:{'0' * 40}",
        ]:
            command = f"git push --force-with-lease{lease} origin HEAD:{ref}"
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_lease_only_covers_one_matching_topic_branch(self):
        ref = "refs/heads/topic"
        push = f"git push --force-with-lease={ref}:{'ab' * 20} origin"
        command = f"{push} HEAD:{ref}"
        for refused in [
            command.replace(ref, "refs/heads/main"), command.replace(ref, "refs/tags/topic"),
            command.replace(ref, "topic", 1), command.replace("origin", "upstream"),
            f"{push} HEAD:refs/heads/other", f"{push} HEAD:topic", f"{push} HEAD",
            f"{push} other:{ref}", f"{push} +HEAD:{ref}", f"{command} HEAD:other",
            f"{command} --force", f"git push --force origin HEAD:{ref}", f"{command} && true",
        ]:
            with self.subTest(command=refused):
                self.assertEqual(verdict(refused), push_command.REFUSAL)

    def test_ambiguous_pushes_are_refused(self):
        for command in [
            "git push origin HEAD:work other", "git push origin HEAD && git push origin HEAD",
            "git push -u origin HEAD:work | tail", "git push origin HEAD:$(branch)",
            "git push origin HEAD # comment", "git push origin HEAD; true",
            "git push origin HEAD:$BRANCH", "git push origin HEAD:work >out",
            "git push origin HEAD:work --force", "git push origin +HEAD:work",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_shell_syntax_keeps_the_push_visible(self):
        for command in [
            "git push>log", "git push origin work>log", "git push origin work # upstream",
            "git stash list && git push", "git stash show && git push", "echo `git push`",
            "while ! git push; do sleep 1; done", "until git push; do sleep 1; done",
            "sudo -u user git push", "env -i git push", "xargs git push",
            "git \\\npush", "git push origin \\\nwork", "echo $'it\\'s' && git push",
            "cat <<<word\ngit push", "echo $((1<<n))\ngit push",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_rejects_indirect_or_ambiguous_pushes(self):
        for command in [
            "sh -c 'git push --all'", 'bash -c "git push origin work"', "eval 'git push'",
            "echo 'git push --all' | sh", ". /dev/stdin <<'EOF'\ngit push --all\nEOF",
            'echo "$(echo "x"; git push --all)"', "git push origin `cat refs`",
            "git push origin $(cat refs)", "git push 2>&1 origin other",
            "git update-ref HEAD work && git push", "git symbolic-ref HEAD refs/heads/x && git push",
            "git -C ~/sub push", 'git -C "$REPO" push', "git --git-dir=/other/.git push",
            "GIT_DIR=/other/.git git push", "git push origin :", "git push origin +:",
            "git -c push.default=matching push", "git --config-env=push.default=MODE push",
            "git commit -m $'fix\\'s' && git push",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_literal_backticks_and_text_near_substitutions_are_data(self):
        for command in [
            r'git commit -m "docs: run \`git push --all\` to sync"',
            'git commit -m "build $(date) && git push --all"',
        ]:
            self.assertEqual(verdict(command), "none")

    def test_refuses_deletions(self):
        for command in ["git push --delete origin other", "git push origin -d other work"]:
            self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_each_nested_shell_is_checked(self):
        for command in [
            ". /dev/stdin <<< 'git push --all'",
            ". /dev/fd/3 3<<'EOF'\ngit push --all\nEOF",
            "x='git push --all'; env A=1 $x", "x='git push --all'; command env A=1 B=2 $x",
            "echo 'git push --all' >/tmp/s; . /tmp/s",
            "echo 'git push --all' | fish", "echo 'git push --all' | csh",
            "eval git push --all", "echo git push --all | sh", "x='git push --all'; env $x",
            "sudo sh -c 'git push --all'", "env sh -c 'git push --all'",
            "x='git push'; $x", "git push origin work && sh -c 'git push --all'",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_shell_positions_and_quoting_expose_the_push(self):
        for command in [
            'git "push" --all', '"git" push --all', r'\git push --all',
            "case x in y) git push --all;; esac", r"find . -name x -exec git push --all \;",
            "ls # done " + "\\" + "\ngit push --all", "echo a" + "\\\\" + "\ngit push --all",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_expanded_git_commands_are_not_evaluated(self):
        for command in [
            'P=push; git $P --all', 'git "$P" --all', 'git p${suffix} --all',
            'g{,i}t push --all', '$GIT push --all',
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_sourcing_after_a_keyword_reads_the_here_document(self):
        for prefix in (
            "if", "elif", "while", "until", "{", "!", "command", "then", "else", "do",
            "time", "builtin", "A=1", "coproc", "time -p", "command -p", r"A=a\ b", "2>/dev/null",
        ):
            command = f"{prefix} . /dev/stdin <<'EOF'\ngit push --all\nEOF"
            self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_push_and_dollar_in_prose_do_not_create_an_indirect_command(self):
        for command in [
            "git commit -m 'docs: $var and git push'",
            'git commit -m "docs: $var and git push"',
            "git status # $var and git push", "cat <<'EOF'\n$var and git push\nEOF",
        ]:
            self.assertEqual(verdict(command), "none")

    def test_dot_path_does_not_execute_search_text(self):
        for command in [
            "find . -name 'git push --all'", "grep -r 'git push' . --include='*.md'",
            "git add . && git commit -m 'docs: git push'",
        ]:
            self.assertEqual(verdict(command), "none")

    def test_wrappers_do_not_hide_an_expanded_program(self):
        for command in ["x=git; env $x push --all", "x=git; FOO=1 $x push --all"]:
            self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_escaped_space_and_dollar_leave_following_push_live(self):
        for command in [r"echo a\ #b && git push --all", r"echo \$'x\' && git push --all"]:
            self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_quoted_delimiter_and_tab_rules(self):
        for command in [
            "cat <<\\EOF\n'\nEOF\ngit push --all",
            "cat <<EOF\n\tEOF\n'\nEOF\ngit push --all",
            "cat <<-\\EOF\n'\n\tEOF\ngit push --all",
        ]:
            self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_shell_input_includes_quoted_and_later_shells(self):
        for command in [
            "echo 'git push --all' | yash",
            "cat <<'EOF' | \"bash\"\ngit push --all\nEOF",
            "cat <<'EOF' >/tmp/s\n$tool push --all\nEOF\nsh /tmp/s",
            'echo "$(case x in x) git push --all;; esac)"',
        ]:
            self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_unrelated_expansion_does_not_execute_quoted_prose(self):
        self.assertEqual(verdict('git commit -m "explain git push" && echo $HOME'), "none")

    def test_ambiguous_shell_input_is_never_assumed_to_be_prose(self):
        for command in [
            "cat <<'END OF TEXT'\ntext\nEND OF TEXT\ngit push --all",
            "echo $((1<<n))\ngit push --all", "let 'n=1<<2'\ngit push --all",
            "$SHELL -c 'git push --all'", '"${SHELL}" -c "git push --all"',
            r"""echo "$(echo $'it\'s )'; git push --all)" """,
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_spaces_in_git_options_do_not_hide_a_push(self):
        for command in [
            'git -C "/repo/path with spaces" push origin HEAD',
            "git -c 'user.name=A B' push --all",
            r"git -C /repo/path\ with\ spaces push origin HEAD",
            'git -c user.name="A B" push --all',
            'git -C "" push origin HEAD',
            'git -C $(git rev-parse --show-toplevel) push --all',
            'git -c user.name=`printf user` push --all',
            'git --git-dir=$(git rev-parse --git-dir) push origin HEAD',
            'git -C $(cat "$(pwd)/path") push origin HEAD',
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_expanded_option_values_are_distinct_from_the_subcommand(self):
        for prefix in ['git -C "$DIR"', 'git -c user.email="$EMAIL"', 'git --git-dir=$REPO']:
            with self.subTest(prefix=prefix):
                self.assertEqual(verdict(prefix + " status"), "none")
                self.assertEqual(verdict(prefix + " commit"), "none")
                self.assertEqual(verdict(prefix + " push origin HEAD"), push_command.REFUSAL)
                self.assertEqual(verdict(prefix + " $P"), push_command.REFUSAL)

    def test_only_literal_message_bodies_are_exempt(self):
        for prefix in ["git commit -m", "gh pr create --body", "gh pr comment 5 --body"]:
            command = prefix + """ "$(cat <<'EOF'
Document git push --all
EOF
)" """
            self.assertEqual(verdict(command), "none")
            self.assertEqual(verdict(command.replace("'EOF'", "EOF")), push_command.REFUSAL)
            self.assertEqual(verdict(command + " && git push"), push_command.REFUSAL)

    def test_executable_search_options_and_expanded_words_are_refused(self):
        for command in [
            "rg --pre 'git push --all' src", "rg --pre='git push --all' src",
            "git${IFS}push --all", "git$IFS push --all",
        ]:
            self.assertEqual(verdict(command), push_command.REFUSAL)
        self.assertEqual(verdict("rg 'git push' src"), "none")

    def test_lower_level_transports_are_not_approved_pushes(self):
        for transport in ["send-pack", "http-push"]:
            for program in ["git ", "git -C . ", "git-"]:
                command = f"{program}{transport} origin HEAD:refs/heads/work"
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_program_and_separator_expansions_are_refused(self):
        for command in [
            "$(echo git) push origin HEAD", "G=git; $G -C . push origin HEAD",
            "IFS=:; c='git:push:origin:HEAD:work'; $c", "g?t push --all", "g[i]t push --all",
            "git p*sh --all", "`echo git` push --all",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_local_stash_push_is_not_a_transport(self):
        for command in ["git stash push", "git stash push -u -m 'save work'", "git -C . stash push"]:
            self.assertEqual(verdict(command), "none")
        self.assertEqual(verdict("git stash push && git push --all"), push_command.REFUSAL)
        self.assertEqual(verdict('git stash push -m "$(git push)"'), push_command.REFUSAL)

    def test_script_writes_and_substitutions_are_not_inert(self):
        for command in [
            'git commit -m "$(/usr/lib/git-core/git-push)"', 'echo "$(git-send-pack)"',
            "cat > notes.md <<'EOF'\nrun it && git push --all\nEOF",
            "cat <<EOF > notes.md\ngit push --all\nEOF\nls",
            "cat >/tmp/s <<EOF\ngit push --all\nEOF",
            "git log | grep push | sh", "git help push && git push --all",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_split_subcommands_are_still_refused(self):
        self.assertEqual(verdict("U=us; git${IFS}p${U}sh --all"), push_command.REFUSAL)
        self.assertEqual(verdict("git p\\\nush --all"), push_command.REFUSAL)

    def test_pushes_nothing(self):
        for command in [
            "git help push", "man git-push", "git log | grep push", "git log push~1",
            "git notes add -m 'push'", "git status",
            "git -C repo log --format=pushed",
            "git log --grep push",
            "git -c push.autoSetupRemote=true checkout main",
            "git -C push status",
            "echo git push",
            "grep -rn 'git push' docs",
            "cargo test",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), "none")

    def test_reads_no_push_from_text_that_only_mentions_one(self):
        for command in [
            'echo "built && git push --all"',
            "git commit -m 'fix; git push --all'",
            'git commit -m "say \\"x\\" && git push --all"',
            "ls  # then git push --all",
            "cat <<-EOF\n\tgit push --all\n\tEOF",
            "echo '$(git push --all)'",
            "cat <<'EOF'\n$(git push --all)\nEOF",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), "none")

    def test_reads_a_push_the_shell_runs_from_quotes_or_a_here_document(self):
        for command in [
            'echo "$(git push --all)"',
            'echo "`git push --all`"',
            "echo `git push --all`",
            "cat <<EOF\n$(git push --all)\nEOF",
            "bash <<'EOF'\ngit push --all\nEOF",
            "cat <<'EOF' | sh\ngit push --all\nEOF",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_reads_the_commands_after_a_here_document(self):
        for command in [
            "cat <<EOF\ntext\nEOF\ngit push --all",
            "cat <<-EOF\n\ttext\n\tEOF\ngit push --all",
            "cat <<ONE <<-TWO\none\nONE\n\ttwo\n\tTWO\ngit push --all",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_rejects_implicit_or_compound_pushes(self):
        for command in [
            "git push",
            "git push -u origin work",
            "git push --force-with-lease origin +work:work",
            "git push -o ci.skip origin work",
            "git push origin :old-branch",
            "git push -u origin work 2>&1 | tail -3",
            'git push origin "work"',
            "cd repo && git push",
            "git -C sub push",
            "git -c http.extraHeader=x push origin work",
            "git -c push.default=current push",
            "git --no-pager push",
            "git --git-dir .git push",
            "git --git-dir=.git push",
            "FOO=1 git push",
            'GIT_SSH_COMMAND="ssh -i key" git push',
            "timeout 900 git push",
            "nohup git push",
            "sudo git push",
            "env git push",
            "for i in 1 2 3; do git push -u origin work && break; sleep 2; done",
            "git status && git push",
            "git merge-base --is-ancestor origin/main HEAD && git push",
            "cat > notes.md <<'EOF'\ntext\nEOF\ngit push",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_refuses_a_command_that_changes_head_before_it_pushes(self):
        for command in [
            "git rebase origin/main && git push --force-with-lease",
            "git pull && git push",
            "git commit -am fix && git push",
            "git -C repo cherry-pick abc; git -C repo push",
            "git bisect start bad good && git push origin HEAD:refs/heads/x",
            "git checkout other\ngit push",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_rejects_other_refs_and_multiple_pushes(self):
        for command in [
            "git push origin work other:other", 'git push origin "other"', "git push origin missing",
            "git push --repo=origin other", "git push --repo origin other", "git push origin wo\\",
            "git push origin work && git push origin other", "git push --branches",
            "git push --all", "git push --mirror", "git push --tags", "git push origin --delete other",
            "git push &>log origin other", "git push &>>log origin other",
            "{ git push --all; }", "git fetch && { git push; }",
        ]:
            with self.subTest(command=command):
                self.assertEqual(verdict(command), push_command.REFUSAL)

    def test_arithmetic_shifts_leave_later_commands_visible(self):
        for arithmetic in ["echo $[1<<n]", "echo $((1<<n))", "((1<<n))"]:
            self.assertEqual(verdict(arithmetic + "\ngit push --all"), push_command.REFUSAL)

    def test_repository_selection(self):
        for path in ["/other", "../other", '"/other"']:
            self.assertEqual(verdict(f"git -C {path} push --all"), push_command.REFUSAL)
            self.assertEqual(verdict(f"git -C {path} push origin HEAD"), push_command.REFUSAL)
        self.assertEqual(verdict("git -C /repo push", "/other"), push_command.REFUSAL)
        self.assertEqual(verdict("git push origin HEAD", "/other"), push_command.REFUSAL)


LINT_CHECKS = [
    "fmt --all --check -- --color=never",
    "clippy --workspace --all-targets --locked -- -D warnings",
]


def pull_request(base, branch="topic", base_name="parent"):
    return {
        "headRefName": branch, "isCrossRepository": False,
        "baseRef": {"name": base_name, "target": {"oid": base}},
    }


class PrePushTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.root = self.directory / "repo"
        (self.root / "scripts").mkdir(parents=True)
        for name in ("pre-push.sh", "push_command.py", "push_base.py"):
            (self.root / "scripts" / name).write_bytes(SCRIPT.with_name(name).read_bytes())
        self.selected_base = self.directory / "base"
        self.gh_arguments = self.directory / "gh-arguments"
        gh = self.directory / "gh"
        gh.write_text(
            '#!/bin/sh\nprintf "%s\\n" "$@" > "$GH_ARGUMENTS"\n'
            'test -n "$GH_RESPONSE" && echo "$GH_RESPONSE"\n'
        )
        gh.chmod(0o755)
        selector = self.root / ".github/scripts/test_selection.py"
        selector.parent.mkdir(parents=True)
        selector.write_text(
            "import os\nimport sys\nfrom pathlib import Path\n"
            "base = sys.argv[sys.argv.index('--base') + 1]\n"
            "Path(os.environ['SELECTED_BASE']).write_text(base)\n"
            "packages = os.environ['TEST_PACKAGES'] if base == 'origin/main' else ''\n"
            "print('tests=some' if packages else 'tests=none')\n"
            "print('packages=' + packages)\n"
            "print('prover=' + os.environ['TEST_PROVER'])\n"
        )
        for name in ("cargo", "rustc"):
            tool = self.directory / name
            tool.write_text(
                "#!/bin/sh\n"
                'if [ -z "$TEST_PACKAGES" ]; then echo "$0" >> "$CHECKS"; exit 1; fi\n'
                'if [ "$1" = clippy ] && [ "$2" = --workspace ]; then\n'
                '  case "$DURING_CLIPPY" in\n'
                '    dirty) touch untracked ;;\n'
                '    commit) touch change && git add change && git commit -qm change || exit 1 ;;\n'
                '  esac\n'
                'fi\n'
                'case "$*" in\n'
                '  nextest*|test*) exit 1 ;;\n'
                '  -vV) echo "$TEST_COMPILER" ;;\n'
                '  *--version) echo "$*" ;;\n'
                '  *) echo "$*" >> "$CHECKS" && test "$1" != "$FAIL_CHECK" ;;\n'
                'esac\n'
            )
            tool.chmod(0o755)
        self.git("init", "-q", "-b", "topic")
        self.git("config", "user.name", "test")
        self.git("config", "user.email", "test@example.com")
        self.git("add", ".")
        self.git("commit", "-qm", "fixture")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.cache = self.root / ".git/pre-push-checks"

    def git(self, *arguments):
        return subprocess.check_output(["git", *arguments], cwd=self.root, text=True).strip()

    def check(self, root=None, status=0, command=None, pulls=None, **overrides):
        checks = self.directory / "checks"
        checks.write_text("")
        self.selected_base.write_text("")
        self.gh_arguments.write_text("")
        response = {"data": {"repository": {"pullRequests": {"nodes": pulls}}}}
        hook = ["--hook"] if command else []
        # Exercise the hook with no Cargo profile or target variables, even on a configured host.
        environment = {
            name: value for name, value in os.environ.items()
            if name not in {"RUSTFLAGS", "RUSTC_WRAPPER"}
            and not name.startswith(("CARGO_PROFILE_", "CARGO_TARGET_", "CLIPPY_"))
        }
        result = subprocess.run(
            ["bash", "scripts/pre-push.sh", *hook], cwd=root or self.root, capture_output=True, text=True,
            input=json.dumps({"tool_input": {"command": command}}) if command else None,
            env={
                **environment, "PATH": str(self.directory) + os.pathsep + os.environ["PATH"],
                "GH_ARGUMENTS": str(self.gh_arguments), "SELECTED_BASE": str(self.selected_base),
                "GH_RESPONSE": json.dumps(response) if pulls is not None else "",
                "TMPDIR": str(self.directory), "CHECKS": str(checks), "FAIL_CHECK": "",
                "TEST_PACKAGES": "-p core -p net", "TEST_COMPILER": "rustc 1", "RUSTC": "rustc", "DURING_CLIPPY": "",
                "CARGO_HOME": str(self.directory / "cargo-home"),
                "TEST_PROVER": "false",
                **overrides,
            },
        )
        self.assertEqual(result.returncode, status, result.stderr)
        self.hook_stderr = result.stderr
        return checks.read_text().splitlines()

    def prepare_stack(self):
        self.git("remote", "add", "origin", "https://github.com/team/project.git")
        self.git("commit", "--allow-empty", "-qm", "parent")
        self.git("commit", "--allow-empty", "-qm", "topic")
        return self.git("rev-parse", "HEAD~1")

    def test_selection_uses_the_open_pr_for_the_push_destination(self):
        parent = self.prepare_stack()
        lease = f"git push --force-with-lease=refs/heads/topic:{parent} origin HEAD:refs/heads/topic"
        for command, branch in [(None, "topic"), ("git push origin HEAD:other", "other"), (lease, "topic")]:
            with self.subTest(command=command):
                checks = self.check(command=command, pulls=[pull_request(parent, branch)])
                self.assertEqual(checks, [])
                self.assertEqual(self.selected_base.read_text(), parent)
                self.assertLessEqual(
                    {"api", "graphql", "--hostname", "github.com", "owner=team", "name=project", f"branch={branch}"},
                    set(self.gh_arguments.read_text().splitlines()),
                )
        # Retargeting the wallet-only diff to main must check the inherited Rust changes.
        retargeted = pull_request(self.git("rev-parse", "origin/main"), base_name="main")
        self.assertEqual(self.check(pulls=[retargeted]), LINT_CHECKS)
        self.assertEqual(self.selected_base.read_text(), "origin/main")

    def test_an_implicit_destination_with_a_push_mapping_falls_back_to_main(self):
        parent = self.prepare_stack()
        self.git("config", "remote.origin.push", "refs/heads/topic:refs/heads/other")
        self.assertEqual(self.check(command="git push origin HEAD", pulls=[pull_request(parent)]), LINT_CHECKS)
        self.assertEqual(self.selected_base.read_text(), "origin/main")
        self.assertEqual(self.gh_arguments.read_text(), "")

    def test_unverified_bases_fall_back_to_main(self):
        parent = self.prepare_stack()
        request = pull_request(parent)
        unrelated = self.git("commit-tree", "HEAD^{tree}", "-m", "unrelated")
        for pulls in [
            None, [], [request, request], [dict(request, isCrossRepository=True)],
            [pull_request(parent, "other")], [pull_request(self.git("rev-parse", "HEAD"))],
            [pull_request(unrelated)],
        ]:
            with self.subTest(pulls=pulls):
                self.check(pulls=pulls)
                self.assertEqual(self.selected_base.read_text(), "origin/main")
        self.check(command="git push upstream HEAD:topic", pulls=[request])
        self.assertEqual(self.selected_base.read_text(), "origin/main")
        self.git("switch", "-q", "--detach")
        self.check(pulls=[request])
        self.assertEqual(self.selected_base.read_text(), "origin/main")

    def test_empty_selection_needs_no_tools_log_or_cache(self):
        self.assertEqual(self.check(TEST_PACKAGES="", TMPDIR=str(self.directory / "absent")), [])
        self.assertNotIn("Local prover tests", self.hook_stderr)
        self.assertFalse(self.cache.exists())

    def test_prover_selection_leaves_local_tests_opt_in_and_keeps_root_lints(self):
        for packages, expected in [("", []), ("-p core", LINT_CHECKS)]:
            with self.subTest(packages=packages):
                self.assertEqual(self.check(TEST_PACKAGES=packages, TEST_PROVER="true"), expected)
                self.assertIn(
                    "In prover/, run cargo fmt --all --check, cargo clippy and cargo deny check (if installed).",
                    self.hook_stderr,
                )
                self.assertIn("Local prover tests are opt-in", self.hook_stderr)

    def test_clean_worktrees_share_success_for_the_same_tree(self):
        linked = self.directory / "linked"
        self.git("worktree", "add", "-q", "--detach", linked)
        self.git("commit", "--allow-empty", "-qm", "same tree")
        self.assertEqual(self.check(), LINT_CHECKS)
        self.assertEqual(self.check(linked), [])
        (linked / "untracked").touch()
        self.assertEqual(self.check(linked, status=2), [])

    def test_lint_cache_depends_on_tree_and_build_settings_but_not_package_list(self):
        self.assertEqual(self.check(), LINT_CHECKS)
        self.assertEqual(self.check(TEST_PACKAGES="-p other"), [])
        self.assertEqual(self.check(), [])
        self.assertEqual(self.check(TEST_COMPILER="rustc 2"), LINT_CHECKS)
        self.assertEqual(self.check(RUSTFLAGS="-Copt-level=1"), LINT_CHECKS)
        self.assertEqual(self.check(RUSTFLAGS=""), LINT_CHECKS)
        self.assertEqual(self.check(CARGO_PROFILE_TEST_OVERFLOW_CHECKS="false"), LINT_CHECKS)
        self.assertEqual(self.check(CARGO_TARGET_DIR="another-build-directory"), [])
        (self.root / "change").touch()
        self.git("add", "change")
        self.git("commit", "-qm", "different tree")
        self.assertEqual(self.check(), LINT_CHECKS)

    def test_worktrees_with_different_lint_settings_repeat_the_checks(self):
        linked = self.directory / "nested/linked"
        self.git("worktree", "add", "-q", "--detach", linked)
        self.assertEqual(self.check(), LINT_CHECKS)
        self.assertEqual(self.check(linked, RUSTC_WRAPPER="wrapper"), LINT_CHECKS)
        self.assertEqual(self.check(linked, CARGO_HOME=str(self.directory / "other")), LINT_CHECKS)
        clippy = self.directory / "clippy"
        clippy.mkdir()
        self.assertEqual(self.check(linked, CLIPPY_CONF_DIR=str(clippy)), LINT_CHECKS)
        for limit in (5, 6):
            (clippy / "clippy.toml").write_text(f"too-many-arguments-threshold = {limit}\n")
            self.assertEqual(self.check(linked, CLIPPY_CONF_DIR=str(clippy)), LINT_CHECKS)
            self.assertEqual(self.check(linked, CLIPPY_CONF_DIR=str(clippy)), [])
        self.assertEqual(self.check(linked), [])
        for config in (self.directory / "cargo-home/config.toml", linked.parent / ".cargo/config"):
            config.parent.mkdir()
            for level in (1, 2):
                config.write_text(f"[profile.test]\nopt-level = {level}\n")
                self.assertEqual(self.check(linked), LINT_CHECKS)
                self.assertEqual(self.check(linked), [])

    def test_changes_during_checks_block_the_push_and_leave_no_marker(self):
        for change in ("commit", "dirty"):
            with self.subTest(change=change):
                self.assertEqual(self.check(DURING_CLIPPY=change, status=2), LINT_CHECKS)
                self.assertEqual(list(self.cache.glob("*")), [])

    def test_failed_checks_are_retried(self):
        self.assertEqual(self.check(FAIL_CHECK="clippy", status=2), LINT_CHECKS)
        self.assertEqual(list(self.cache.glob("*")), [])
        self.assertEqual(self.check(), LINT_CHECKS)


class HookConfigTest(unittest.TestCase):
    def test_detector_reads_the_hook_payload_from_a_subdirectory(self):
        root = SCRIPT.resolve().parents[1]
        ref = "refs/heads/topic"
        for command, expected in [
            ("git status", "none"),
            ("git push origin HEAD:work", "push origin HEAD:work"),
            (f"git push --force-with-lease={ref}:{'ab' * 20} origin HEAD:{ref}", f"push origin HEAD:{ref}"),
        ]:
            result = subprocess.run(
                ["python3", "-B", SCRIPT], cwd=root,
                input=json.dumps({"cwd": str(root / "scripts"), "tool_input": {"command": command}}),
                capture_output=True, text=True, check=True,
            )
            self.assertEqual(result.stdout, expected + "\n")

    def test_invalid_input_blocks_instead_of_skipping_the_checks(self):
        result = subprocess.run(
            [SCRIPT.with_name("pre-push.sh"), "--hook"], input="{}", text=True, capture_output=True
        )
        self.assertEqual(result.returncode, 2)

    def test_both_agents_block_a_non_head_push_from_a_subdirectory(self):
        root = SCRIPT.resolve().parents[1]
        for config in [".claude/settings.json", ".codex/hooks.json"]:
            with self.subTest(config=config):
                rules = json.loads((root / config).read_text())["hooks"]["PreToolUse"]
                rule = next(rule for rule in rules if rule["matcher"] == "Bash")
                hook = rule["hooks"][0]
                self.assertEqual(hook["type"], "command")
                result = subprocess.run(
                    ["sh", "-c", hook["command"]],
                    cwd=root / "scripts",
                    env={**os.environ, "CLAUDE_PROJECT_DIR": str(root)} if config.startswith(".claude")
                    else os.environ,
                    input=json.dumps({"cwd": str(root / "scripts"), "tool_input": {"command": "git push --all"}}),
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(push_command.REFUSAL, result.stderr)


if __name__ == "__main__":
    unittest.main()
