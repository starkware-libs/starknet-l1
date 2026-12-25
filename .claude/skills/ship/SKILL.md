---
name: ship
description: "Take a change of this repository (Starknet L1) from a finished diff to a pushed branch and an open or updated PR: self-review with the repository's review skills, the verification AGENTS.md asks for, the PR title and description, and the checks after the push. Use whenever you are about to push a branch, open a PR or update one, and when asked to ship, push or open a PR."
---

# Ship a change

Each step applies a file of the repository; read it when the step comes, do not work from
memory. The steps run in order, and a step that changes code sends you back to step 2.

1. **Scope.** Work on a branch off `main`, never on `main`. Fetch `origin main` and read the
   whole proposed diff (`git diff origin/main...HEAD`, plus anything not yet committed). Drop
   what is unrelated to the PR's purpose (AGENTS.md, "Scope and self-review").
2. **Self-review.** Apply `.claude/skills/simplicity-review/SKILL.md`, then
   `.claude/skills/reliability-review/SKILL.md`, to the whole diff. The second one walks you
   through `docs/agents/RELIABILITY_CHECKLIST.md`, `.claude/rules/code-style.md` and
   `.claude/rules/testing.md`. Fix each finding, or keep a one-line reason why it does not
   apply. Note the checklist rows whose trigger matched: the description names them.
3. **Design documents.** If behavior changed, update `docs/agents/WORKING_DESIGN.md` or
   `docs/agents/ACCOUNT_TX_DESIGN.md` in the same change (AGENTS.md, golden rules).
4. **Verify.** Run tests relevant to your change during development. Report the commands
   and results in the PR. Commit, then run `scripts/pre-push.sh`. The hook runs workspace
   formatting and Clippy when any root package is selected. CI runs the selected tests and
   doctests. Run the remaining checks where they apply.
   - Run heavy tests locally only on explicit request (`AGENTS.md`, "Verification").
     For changes in `prover/` or crates it uses by path, still run formatting, Clippy and,
     if installed, `cargo deny check` from `prover/`.
   - For changes to a crate used by a running node or to `scripts/`, follow the `verify` skill
     and run `scripts/verify-devnet.sh`.
   - Run `cargo deny check` if installed.

   A check that still fails after three rounds of fixing: stop and ask a person, with what you
   tried and what you saw. Never weaken the check.
5. **Push and open the PR.** Use a standalone `git push -u origin HEAD:topic`, replacing
   `topic` with the actual branch. The title is a conventional commit of at most 20
   words. The description has at most 100 words: what changes and why, then a line that starts
   with `Verified:` and names the commands run and the checklist rows that applied, or says
   "not verified" and why. A change to a gate, a rule or an instruction file says so in the
   description's first line (checklist row 9). Keep private details and session links out of
   the PR (checklist row 11). Omit agent attribution (AGENTS.md, "Golden rules").
6. **After the push.** Read the PR's checks; a skipped or pending check is not a pass. Answer
   each bot finding as AGENTS.md ("Golden rules", the bot review comments) says: fix and
   resolve, or reply why it is not a bug and resolve, then rerun Bugbot Gate and the
   gatekeeper.
