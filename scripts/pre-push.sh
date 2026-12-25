#!/usr/bin/env bash
# Check the committed tree with workspace formatting and Clippy when the CI selector
# finds root packages. Authors run focused tests during development. CI runs the
# selected suites, including dependents.
#
# Both agents pass the Bash tool call on stdin with --hook. Only standalone pushes
# with an explicit HEAD refspec start checks. Exit 2 blocks a rejected command or
# a failed check. Run without arguments to check the current tree before pushing.
# Linked worktrees reuse lint checks of the same tree, toolchain and build settings.
#
# This hook runs no tests. See AGENTS.md for prover checks and devnet verification.
set -euo pipefail
# Both clients expect exit 2 even for unexpected errors (including a failed detector).
trap 'status=$?; if (( status != 0 )); then exit 2; fi' EXIT

cd "$(dirname "$0")/.."
remote=origin
refspec=HEAD
if [ "${1:-}" = --hook ]; then
  # It refuses, with its reason, by exiting 2, which `set -e` passes on.
  verdict=$(python3 scripts/push_command.py)
  case "$verdict" in
    none) exit 0 ;;
    "push "*) read -r _ remote refspec <<<"$verdict" ;;
    *) echo "Unexpected push detector output" >&2; exit 2 ;;
  esac
fi

fail() {
  echo "pre-push checks: $*" >&2
  exit 2
}

check_clean() {
  local uncommitted
  uncommitted=$(git status --porcelain)
  if [ -n "$uncommitted" ]; then
    echo "$uncommitted" >&2
    fail "these files are uncommitted or untracked, so the checks would not judge the commit that is pushed. Commit those that belong to the change, in a command before the one that pushes (the checks run before the command starts). Stash the others, or list a local file that is no part of the repository in .git/info/exclude; delete nothing you did not create."
  fi
}

check_clean
tree=$(git rev-parse 'HEAD^{tree}')

if git rev-parse --verify --quiet origin/main >/dev/null; then
  base=$(python3 scripts/push_base.py "$remote" "$refspec")
  selection=$(python3 .github/scripts/test_selection.py select --base "$base" --head HEAD) ||
    fail "the test selection failed; its error is above."
else
  selection=$(python3 .github/scripts/test_selection.py select --all "there is no origin/main to compare with")
fi
scope=$(sed -n 's/^tests=//p' <<<"$selection")
prover=$(sed -n 's/^prover=//p' <<<"$selection")

case "$scope" in
  all|some|none) ;;
  *) fail "invalid test selection" ;;
esac

run() {
  echo "+ $*" >>"$log"
  if ! CARGO_TERM_COLOR=never "$@" >>"$log" 2>&1; then
    tail -n 80 "$log" >&2
    fail "\`$*\` failed; above is the end of its output, all of it is in $log."
  fi
}

if [ "$scope" != none ]; then
  tool_versions=$("${RUSTC:-rustc}" -vV && cargo --version && cargo fmt --version && cargo clippy --version) ||
    fail "could not identify the Rust toolchain."
  cache_dir="$(git rev-parse --path-format=absolute --git-common-dir)/pre-push-checks"
  cargo_home=${CARGO_HOME:-$HOME/.cargo}
  check_inputs=("$tree" "$tool_versions" "$cargo_home")
  # An explicitly empty RUSTFLAGS overrides flags in Cargo's configuration.
  while read -r name; do
    case "$name" in
      CARGO_TARGET_DIR|CARGO_BUILD_JOBS) continue ;;
      RUSTC|RUSTC_*|RUSTFLAGS|RUSTUP_TOOLCHAIN|CLIPPY_*|CARGO_BUILD_*|CARGO_ENCODED_*FLAGS|CARGO_PROFILE_*|CARGO_TARGET_*)
        check_inputs+=("$name=${!name}") ;;
    esac
  done < <(compgen -e | LC_ALL=C sort)

  # Linked worktrees can inherit different Cargo configuration from their parents.
  configs=("$cargo_home/config" "$cargo_home/config.toml")
  if [ -n "${CLIPPY_CONF_DIR:-}" ]; then
    configs+=("$CLIPPY_CONF_DIR/clippy.toml" "$CLIPPY_CONF_DIR/.clippy.toml")
  fi
  directory=$(pwd -P)
  while true; do
    configs+=("$directory/.cargo/config" "$directory/.cargo/config.toml")
    [ "$directory" != / ] || break
    directory=$(dirname "$directory")
  done
  for config in "${configs[@]}"; do
    if [ -f "$config" ]; then
      digest=$(git hash-object --no-filters -- "$config")
      check_inputs+=("$config" "$digest")
    fi
  done
  cache_key=$(printf '%s\0' "${check_inputs[@]}" | git hash-object --stdin)
  if [ ! -f "$cache_dir/$cache_key" ]; then
    log=$(mktemp "${TMPDIR:-/tmp}/pre-push.XXXXXX")
    run cargo fmt --all --check -- --color=never
    run cargo clippy --workspace --all-targets --locked -- -D warnings
    rm -f "$log"
  fi
fi

check_clean
[ "$(git rev-parse 'HEAD^{tree}')" = "$tree" ] || fail "HEAD changed while checking it."
if [ "$scope" != none ]; then
  mkdir -p "$cache_dir"
  touch "$cache_dir/$cache_key"
fi
if [ "$prover" = true ]; then
  printf '%s\n' \
    'pre-push checks: passed. CI selects the prover workspace.' \
    'In prover/, run cargo fmt --all --check, cargo clippy and cargo deny check (if installed).' \
    'Local prover tests are opt-in.' >&2
fi
