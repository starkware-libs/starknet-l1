# Reliability checklist

Checks to run on a change, chosen by what the change touches. Read the diff, find the rows whose
trigger matches, and run only those checks. Most changes match two or three rows.

This list is for authors before they push and for reviewers (people and bots) on every PR. It
does not replace `AGENTS.md` or `.claude/rules/`; it turns their rules, the design's and past
mistakes into questions a diff can answer.

| # | Trigger: the diff touches | Check | Why it is here |
|---|---|---|---|
| 1 | The fields or encoding of a transaction body, a block header or an account record | The tests that pin the encoding and the hash to exact bytes, and the round-trip tests, are updated; a structure that has neither gets them. Gas is still computed from every field that costs. `docs/agents/WORKING_DESIGN.md` describes the structure as changed. | `docs/agents/WORKING_DESIGN.md` (items 27 to 31 for the account record and the transaction kinds); `AGENTS.md` (update the design docs in the same PR as the behavior change) |
| 2 | A rule of block validity, admission to the pool, or execution | `docs/agents/WORKING_DESIGN.md` changes in the same PR. A test shows a block or transaction that breaks the rule being rejected, not only one that passes. | `docs/agents/WORKING_DESIGN.md`; `AGENTS.md` |
| 3 | Arithmetic or an integer conversion on amounts, gas, prices, fees, difficulty, times, heights or counts | The computation is exact: no floating point, no rounding that depends on evaluation order. A value that would make it overflow is refused with a typed error where it enters (a transaction, a block, a message, a stored row, a configuration). Past that point an overflow is a typed error naming the broken invariant or an `expect` naming the guarantee, never a saturated, clamped or wrapped value, nor `false`, `0`, `MAX` or `None` in its place (exceptions: `.claude/rules/code-style.md`). Tests pin the refusal where the value enters, not a substitute. | #38 (the replacement margin was not computed exactly); #124 and #133 (a release point past `u64::MAX` read as never due, fixed in #136); #127 (gas saturated at `u64::MAX`) |
| 4 | What `starknet-pq-storage` writes, or the layout of a stored record | A database written before the change still opens and yields the same state, or the change says that it does not and why. | A node restarts from its disk state (`docs/agents/WORKING_DESIGN.md`) |
| 5 | Applying a block to the state | Undoing the block restores the exact state before it, including records the block created. | `docs/agents/WORKING_DESIGN.md` item 27 (undo records) |
| 6 | A type that holds a secret key, a seed or signing randomness | It derives neither `Debug` nor `Display`, is never logged or put in an error, and nothing branches or indexes on its value. | `AGENTS.md` golden rules |
| 7 | Parsing bytes from a peer or a file | Lengths are checked before allocation, with an explicit cap. Truncated, oversized and non-canonical inputs have a rejecting test. | `.claude/rules/code-style.md` (untrusted input) |
| 8 | A message of the peer protocol, or the order in which messages are handled | A peer that sends the message at the wrong time, twice, or never cannot stall the node or grow its memory without bound. | `docs/agents/WORKING_DESIGN.md` |
| 9 | A CI workflow, a gate script, `deny.toml`, or a rule or instruction file | The PR description says so in its first line and gives the reason. A change that makes a check weaker is never bundled with the change the check would judge. | `AGENTS.md` (How changes land: a change merges once its gates pass, so it must not relax its own) |
| 10 | A test that waits on time, sockets or another process | It polls a condition with a deadline and has no retry around the assertion. A fixed wait appears only to show that something has not happened, with a comment saying so. | `.claude/rules/testing.md` (flaky tests) |
| 11 | Anything: every change, its title and its description | Nothing in them is private: no link to a page that is not public (shared chats or documents, a Claude Code session link, Slack, Google Docs, Notion, share sites, a private repository or its CI runs; the `pr-title` check refuses the known ones in a title or description), no name of a private repository or organization, no person named except by their public GitHub handle, no internal hostname, IP address or cloud project ID (the devnet cluster `dev-01` may be named), no credential, and no reference to an unpublished document beyond saying that it exists. The title and description are checked too, since they become the squash commit's message. | `AGENTS.md` (golden rules: `main` is published read-only, every merged commit included) |
| 12 | A change to `WORKING_DESIGN.md` or `ACCOUNT_TX_DESIGN.md` | Check each edit against the code, including which callers use it. Does it describe behavior implemented in this PR, correct an existing error or remove stale information? Corrections and removals need no code change. | `AGENTS.md` (golden rules) |
| 13 | A change to a format, API or project version before January 1, 2027 | Verify the change bumps no project or format version and adds no legacy decoder, compatibility alias or migration. Check that callers and fixtures use the current format and the PR explains any breakage or required reset. | `AGENTS.md` pre-release rule, expires January 1, 2027 |

## Adding and removing rows

- The rows above are the starting set. Rows 1 to 9 restate rules the repository already had,
  row 10 the rule on flaky tests that was added with this list, and row 11 the rule that
  nothing private is published; each names its source in the last column. Only row 3 comes
  from a mistake that happened.
- A row is also added when a rule of `AGENTS.md` asks reviewers for a check a diff can show;
  its last column names the rule.
- From here on, a row is added when the same kind of mistake reached review or `main` in two
  PRs and its trigger can be read from a diff. Its last column names those PRs. A mistake seen
  once gets a test, not a row.
- A row whose check has become a test or a CI check that fails on the mistake is deleted: the
  machine now does it.
- Keep the list short enough to read in a minute. When a row is added, look for one to remove.

## Rows for the bridge

The bridge's code goes in `bridge/`: Cairo contracts for SNL2 and a signer in TypeScript, built to
`docs/agents/BRIDGE_DESIGN.md`. The rows above apply to it where their trigger matches, and these
add the bridge's own. They are a starting set, added to and pruned by the rules above. The last
column names each row's source: a rule of this repository, or an item of the design, whose D6,
item 3 names the failure classes it was checked against.

`.claude/rules/code-style.md` and `.claude/rules/testing.md` were written for Rust. In `bridge/` a
rule of theirs holds where it names no Rust construct: naming, simplicity, untrusted input,
out-of-range values, documentation, and what a test must show. Files and tests keep the layout
their directory has, and what its formatter and linter check is theirs to report.

| # | Trigger: the diff touches | Check | Why it is here |
|---|---|---|---|
| B1 | A directory brought into `bridge/` from another repository | The files come in unchanged, with a `SOURCE.md` that names the commit they come from, and the PR says so. Read row 11 against every one of them: no credential, no deployment state or output, no internal hostname or cloud project comes in. `.claude/rules/` and rows B2 to B6 are not read against these files: they are read against the changes that follow. What the PR holds beside them is reviewed as any change. | `AGENTS.md` (golden rules: nothing private goes into a change). A review cannot compare the files with their source, so it reads them for what must not be published |
| B2 | What a signer signs or attests: the body of a release or of a NOP, an attestation of a lock | Every field comes from the SNBL2's record and config, and for a lock from final SNL1 blocks, so that every signer builds the same bytes: no clock, no local state, no order of an unordered collection, and no SNL1 read for a release. A test builds the bytes from a fixed record and compares them to exact bytes. Where the signer encodes, hashes or signs an SNL1 transaction, its tests are held to the vectors kept for another implementation to match, `docs/transaction_vectors.json` and `docs/signed_transaction_vectors.json`. | Design D3, item 1, and D4; D6, item 3 (an id or an order derived off chain, a place lost at a restart) |
| B3 | A step that moves funds or counts toward moving them: taking a burn, an attestation, a mint, a posted signature, a release | It counts once for its key, which is the design's: the burn's `burn_seq` or the lock's hash, with the signer for an attestation or a signature. A test repeats the step and sees it refused. The signer takes the step on final state only, and where a read or a check fails it does not take it: no error is read as a pass. | Design D1, item 4; D2, item 3; D6, item 1; D6, item 3 (an attestation that counts twice) |
| B4 | An external function, an event or a view of a contract | A function that changes state admits the callers the design names for it and refuses any other, and a test shows the refusal. A call that sets a value checks it and emits the old and the new one. A change to an event, a view or a function's signature changes what the signer reads of it in the same PR. | Design D2, items 3 to 5; D6, item 3 (a setter without a check or an event) |
| B5 | An amount, a fee, a price, an SNBL1 nonce, a `burn_seq` or a height in the bridge's code | In TypeScript it is a `bigint` from where it is read to where it is written, parsed from a decimal string or from bytes by a parser that refuses a malformed or out-of-range value: never a `number`, since a JSON number is exact only up to 2^53. In Cairo it has an unsigned integer type and no arithmetic is done on a `felt252`, which wraps, and a conversion that can fail is handled where it is made. | Row 3. Design D3, item 5 (an amount fits 128 bits) |
| B6 | What the signer reads from outside itself: the answer of a node or of a contract, its configuration | It is checked for its shape and its ranges where it is read, and what fails the check is a typed error: no `as` and no `any` carries it further unchecked. | `.claude/rules/code-style.md` (untrusted input). Design D6, item 2: the node a signer reads can show it what is not on the chain |
