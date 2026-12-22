# Testing

- Every code change adds or updates tests, unless clearly not applicable (docs, CI config).
- Never skip tests: no commented-out tests, and no `#[ignore]` but on a test of the prover
  workspace that proves, since each takes minutes on a CI runner, or that needs more memory than
  a CI runner's 7 GB, such as one that builds or commits to circuits on a 2^25-row trace. It
  carries `#[ignore = "<why>"]`, with the memory it takes if that is the reason. For now CI
  skips every one, the merge queue included, until a larger runner is ready, so its author runs
  every one before pushing (`--run-ignored all`); no CI runner holds one that needs more memory.
  Fix the root cause of a failure.
- There are no "pre-existing" failures. A failing test blocks done until it is fixed or proven
  unrelated with evidence.
- Crypto primitives implemented in this repo (KEMs, signatures, hashes, encodings) need
  known-answer tests from the official source: NIST FIPS / ACVP vectors, or the reference
  implementation's KAT files. Commit the vectors (or a pinned, checksummed fetch) and record
  where they came from. If none exist, stop and ask instead of inventing vectors. A primitive
  taken from a dependency (for example BLAKE2s from `blake2`) relies on that dependency's own
  vectors; test only how this repo uses it, such as exact preimages and framing.
- Test failure modes, not just the happy path: malformed and truncated encodings, wrong lengths,
  out-of-range values, tampered signatures and ciphertexts, and empty inputs.
- An out-of-range value is tested where it is refused: the largest value within the bound is
  accepted, and the first past it gets the typed error and changes nothing. A broken invariant
  is tested on a state seeded to break it, asserting the typed error. No test pins a substitute
  value for an input the code calls impossible.
- Use the smallest fixture that reproduces the behavior. Keep the steps that make a regression
  observable, including any required setup and failure checks.
- Name a test for the condition and expected outcome. For example,
  `rejects_truncated_header` distinguishes a short header from other decoding failures.
- Assert only what the fixture guarantees. If a test needs a record, seed it explicitly and
  check the exact result. An empty result must never let the assertions pass without running.
- Assertions must check exact values. `assert_ne!` or "is not empty" gives false confidence.
- For serialization and encoding, add round-trip tests, ideally property-based.

## Tests that check more than the cases you thought of

Example tests carry the author's assumptions. These three kinds do not, so prefer them where
they apply.

- **Property tests** (`proptest`): state something that must hold for every input and let the
  library look for a counterexample. The properties this ledger has:
  - round trip: decoding an encoding gives back the value, and every other byte string is
    rejected or decodes to a value that encodes to the same bytes;
  - invariants: executing a block changes the total supply by exactly the block subsidy; a nonce never decreases; a valid block has no transaction that fails;
  - undo: applying a block and undoing it leaves the state exactly as it was.
- **Differential tests**: run two implementations of one thing on the same generated inputs and
  compare. Where this repo has two: a signature scheme of ours against the dependency's or the
  circuit's, and the in-memory `Storage` against the one on disk.
- **Flows on the running system**: `crates/starknet-pq-devnet/tests`,
  `crates/starknet-pq-tx-simulator/tests` and the `verify` skill
  (`.claude/skills/verify/SKILL.md`). A unit test can pass while the node is broken.

## Flaky and slow tests

- A test that fails sometimes is a defect in the test or in the code. Find which. Do not skip
  it, add a sleep, widen a timeout or retry until it passes.
- A test that waits for something to happen polls the condition with a deadline; it does not
  sleep for a fixed time and then assert. The one use of a fixed wait is to show that
  something has not happened within that time, and a comment says so.
- If the root cause cannot be found, delete the test and say why in the PR description. A test
  nobody trusts teaches everyone to rerun instead of reading the failure.
- Keep the suite fast: a slow suite is run less often. A flow that needs many seconds must earn
  its place, and its failure message must say which step failed and what was seen.

## Where tests go

- A module's own tests live in `src/<module>_test.rs`, next to `src/<module>.rs`, wired with
  `#[cfg(test)] #[path = "<module>_test.rs"] mod <module>_test;`. They may use private items.
  CI checks this (`.github/scripts/test_modules.py`).
- `tests/` holds only flows run through the public API, each file named after the flow it drives
  (`three_producers.rs`, `restart_on_disk.rs`), never after a module, so no module has tests in
  two places.
- A test double stays in the test that uses it; fake accounts and signed transactions live in
  `starknet-pq-test-utils`.
