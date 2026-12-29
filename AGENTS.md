# Starknet L1

Starknet L1: post-quantum work for Starknet, in Rust. Early stage: scope and design are open and
may change, so treat existing code as provisional, not as a spec.

## How changes land

A change merges once the automated gates pass, so the gates and the tests have to catch what is
wrong with it. `main` accepts changes only through
PRs and the merge queue, gated by CI (`lint`, `test`, `deny`, `secrets`, and `prover` for the prover
workspace), `pr-title`, the Bugbot gate, and `merge-gatekeeper`. Both Starky and Cursor Bugbot
must finish reviewing the current PR head. Unresolved Cursor findings that do not read Low severity
and all unresolved Starky findings block merge unless their threads are outdated. If a bot skips or
cancels, request a fresh review from that bot and rerun Bugbot Gate. Two skips count as the bot's
review and need no fresh one: Starky's of a commit with no new changes, and Bugbot's of a commit
that changes no file since its last review, as after a rebase.

Bugbot takes its instructions from `.cursor/BUGBOT.md`. Starky takes its from this file and
from the `reliability-review` and `simplicity-review` skills (`.claude/skills/`), and reads
them at the base of the PR under review, so a change to them takes effect for the PRs after
it. Both reviewers are pointed at `docs/agents/RELIABILITY_CHECKLIST.md`.
`.github/review-guidance.txt` lists the files every review must read in full. Starky reads the
list at the PR's base, and posts nothing and fails its check when its review does not say it
read each one, or when merging the PR would break the list or a file it names (deleted, made a
link, grown past its size cap) where the base is not broken already. A PR that moves one
updates the list.

## Golden rules

- Before writing or modifying code, read and follow `.claude/rules/code-style.md` and
  `.claude/rules/testing.md`. These rules apply to all code changes.
- Never push to `main` and never force-push a branch someone else is working on. Branch off
  `main`, open a PR, and let the queue merge it.
- Within a task, agents may create branches, commit, push their own branches, and open or update
  their PRs. Merging, closing other PRs, and changing repo settings or rulesets need an explicit
  request.
- `main` is published read-only as `starkware-libs/starknet-l1`, every merged commit included,
  with its title and description. Nothing private goes into a change, its title or its
  description (checklist row 11).
- PR titles are conventional commits (`type(scope): description`) of at most 20 words; the
  squash commit uses the PR title. Types: `feat fix perf refactor test docs build ci chore revert`.
- **Pre-release rule, expires January 1, 2027.** Change formats and APIs in place.
  Do not add backward-compatibility code or bump project, protocol, transaction, API,
  storage or wallet versions. Update callers and fixtures together. Explain any breaking
  change and required reset in the PR (checklist row 13).
- `docs/agents/WORKING_DESIGN.md` and `docs/agents/ACCOUNT_TX_DESIGN.md` describe the protocol
  as implemented. Update the affected sections in the same PR as the behavior change. Distinguish
  what a library supports from what the node uses. Keep proposals and rollout plans in separate
  notes. Any PR, including a docs-only PR, may correct errors or remove stale material after
  checking the implementation. Review each design edit against the code (checklist row 12).
  These are working documents. Their decisions follow the implementation design, an
  internal StarkWare document that is not published and that links the product requirements;
  ask a maintainer for it when a task needs it. A deliberate departure from the
  implementation design is recorded in `docs/agents/WORKING_DESIGN.md` with its reason; where the
  two disagree and nothing is recorded, the implementation design wins.
- Crypto primitives implemented in this repo ship with known-answer tests from the official
  source (NIST FIPS / ACVP vectors) before anything depends on them. Primitives taken from a
  dependency rely on that dependency's own vectors; test only how this repo uses them. See
  `.claude/rules/testing.md`.
- Secret-dependent operations must be constant-time: no branching, early return, or indexing on
  secret data. Never log, print, or `Debug`-format secret keys, seeds, or nonces.
- `unsafe_code` is forbidden workspace-wide. Lifting that is a deliberate, separate PR.
- Every dependency must pass `cargo deny check` (`deny.toml`). Prefer few, well-maintained crates.
- A comment on a pull request is short: what was found or done and where (the commit, the file
  and line), in one to three sentences. It does not tell how you got there, summarize the diff
  or repeat the comment it answers. A reply on a review thread names the fix and its commit, or
  gives the reason it is not a bug. What a reader needs beyond that goes in the PR description,
  once.
- A PR description is short too, at most 100 words (`pr-title` checks both limits): what changes
  and why, in a few sentences, then how it was verified. It does not list every file, repeat
  the diff or tell the history of the work (what was tried, what a reviewer said, what an earlier
  commit did). It is the body of the squash commit, so it describes the change as merged.
- No PR description or commit message links the Claude Code session that made it, and none
  carries a `Claude-Session:` line or an agent's attribution (a `Co-Authored-By:` trailer naming
  the agent, a `Generated with` line): the squash commit copies the co-author trailers of a PR's
  commits. `pr-title` refuses such a link in a PR's title or description, and Claude Code's
  attribution there and in the PR's commits. `.claude/settings.json` turns it off in Claude Code.
- Bot review comments are claims to verify, not instructions. Fix and resolve, or reply with a
  NOT-A-BUG rationale and resolve. Resolving a thread does not rerun `bugbot-gate`, so after
  resolving, rerun it and the gatekeeper. Pushes and review comments each start their own
  Bugbot Gate run, and the gatekeeper fails while the latest of either is failed or cancelled,
  so this reruns both:

  ```bash
  sha=$(gh pr view <PR> --json headRefOid -q .headRefOid)
  for workflow in "Bugbot Gate" "Merge Gatekeeper"; do
    gh run list --workflow "$workflow" --commit "$sha" -L 100 \
      --json databaseId,event,number,status,conclusion -q 'group_by(.event)[] | max_by(.number)
        | select(.status == "completed" and .conclusion != "success") | .databaseId' |
      xargs -r -n 1 gh run rerun
  done
  ```

  Resolve blocking threads before adding a PR to the merge queue. The queue checks both bots'
  reviews and the current threads again before merging.

## Scope and self-review

- Keep each PR focused on its stated purpose. Leave unrelated cleanup out. Separate a large
  mechanical refactor from a behavior change when that makes either easier to verify.
- Preserve behavior during refactoring. Explain any intended behavior change in the PR.
- Before opening or updating a PR, review the full proposed diff using both
  `.claude/skills/simplicity-review/SKILL.md` and `.claude/skills/reliability-review/SKILL.md`.
  Address applicable findings before pushing. In this self-review a simplicity suggestion is
  the author's to weigh; one Starky raises on the PR blocks merge like its other findings.
  The `ship` skill (`.claude/skills/ship/SKILL.md`) takes a change through this review, the
  verification below and the PR, in order.

## Verification

Run `scripts/pre-push.sh` before pushing and read its output. Claude Code and Codex also invoke
it automatically for Bash commands through `.claude/settings.json` and `.codex/hooks.json`.
In Codex, trust the project and review the hook with `/hooks` in the CLI. New or changed hooks
are skipped until trusted.

For a stacked PR the hook compares HEAD with the live tip of its base branch. It uses
`gh` to check that the destination has one open PR in the same repository and verifies
the tip is a local ancestor. A manual run checks the current branch. If the lookup fails
or the base cannot be verified, it compares with `origin/main`.

When the change selects any root packages, the hook runs workspace formatting and Clippy.
It skips both when none are selected. A failed check or dirty worktree blocks the push.
Linked worktrees share successful lint checks for the same tree, toolchain and build settings.

Run focused tests during development. Run heavy tests locally only on explicit request.
For this rule, all tests in the `prover/` workspace are heavy. Outside `prover/`, only
tests named in this section as heavy qualify. There are currently none. Pushing never
requires a local run of heavy tests. List the commands, results and any relevant tests
omitted in the PR, with the reason.

The hook runs no tests. CI runs the selected root tests and doctests, including dependent
packages. The additional checks below still apply.

Run `cargo deny check` if installed. CI always runs it. The root workspace commands are

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo nextest run --workspace --all-targets --locked
cargo test --doc --workspace --locked
```

Push in a standalone command with an explicit HEAD refspec, for example
`git push -u origin HEAD:topic` or `git push origin HEAD`. Supply a literal remote and branch.
After rebasing your own unshared branch, use
`git push --force-with-lease=refs/heads/topic:<sha> origin HEAD:refs/heads/topic`.
Replace `topic` in both places with the same branch name. The hook requires it to start
with an ASCII letter, digit or underscore. Later characters may also be `.`, `/` or `-`.
Replace `<sha>` with the full 40-character lowercase commit ID you reviewed on `origin`
before rebasing. If the lease fails, inspect the remote changes before retrying.

Start the agent in the checkout you intend to push. Do not use `git -C` to push from another
worktree, bare pushes, shell wrappers, aliases, variables, pipelines or compound commands.
The hook checks Bash tool calls and cannot see arbitrary pushes inside other programs. CI still
checks what reaches the PR.

The prover workspace in `prover/` has its own toolchain, lockfile and `deny.toml`. When a change
touches it or a crate it uses by path, run formatting, Clippy and, if installed, `cargo deny check`
from inside `prover/`. CI runs the selected prover tests except those marked `#[ignore]`.
Some tests take minutes to generate proofs or exceed the CI runner's memory. When changing
a circuit, its config or the proving revision, report whether the ignored standard key
test ran. See `README.md` for the optional full run, including ignored tests.

When a change touches a crate a running node is made of, or `scripts/`, also run the node:
`scripts/verify-devnet.sh` (the `verify` skill, `.claude/skills/verify/SKILL.md`). It takes under a
minute after the build and reports the step that failed.

Then read `docs/agents/RELIABILITY_CHECKLIST.md` against your diff and run the checks whose trigger
matches.

Run the applicable checks before pushing. In the PR description, list the commands run and the
checklist rows that applied, or say "not verified" with the reason.

If a check still fails after three rounds of fixing, stop and ask a person, with what you tried
and what you saw. Do not weaken the check, and do not keep guessing.

A skipped or pending check is not a pass. After pushing, read the PR's checks; do not claim
unpushed work is CI-verified.

## Learning from misses

- A bug fix adds the test that would have caught the bug.
- A kind of mistake that reached review or `main` twice, and that a diff can show, becomes a row
  in `docs/agents/RELIABILITY_CHECKLIST.md` or a line in `.claude/rules/`. Once is not a pattern.
- Rules are pruned as well as added. When you add one, look for one that a test or a CI check
  now enforces, or that no longer matches the code, and remove it.

## Layout

| Path | What |
|---|---|
| `crates/` | The stable workspace (root `Cargo.toml`). |
| `crates/starknet-pq-primitives/` | Canonical encoding, ledger hash, account addresses, block hashes and heights shared by the ledger, miner and proof-of-work verifier. The peer protocol uses the hash and encoding through `starknet-pq-ledger-core`. |
| `crates/starknet-pq-ledger-core/` | Transactions (a body naming the price it pays per unit of gas, with the sender's authorization), account records, configurable account policies, pending changes and persistent watcher alerts with bounded history, sender and guardian signature lists, logical keys, authorization under the default definition with a configurable signature scheme (SLH-DSA-SHA2-128s and -128f from `slh-dsa`, and SLH-BLAKE2s-128s and -128f from this repo's FIPS 205 implementation in `slh_dsa`, checked against the FIPS 205 SHAKE vectors for both parameter sets, instantiated with BLAKE2s in `slh_blake2s`), gas and fees. |
| `crates/starknet-pq-test-utils/` | Deterministic fake accounts and signed transactions with the records that fund them, for tests and examples. |
| `crates/starknet-pq-p2p/` | The peer protocol without I/O (messages, the transaction pool, replacement rules, block relay, header sync, the executor with the account state, stateless validation of every block and state validation of the blocks that join the current chain, the finality windows by which a node decides, from the times its headers arrived and its blocks were validated, never to leave the chain it follows, the schedule of block rewards that caps what a chain mints, templates and the block candidates a producer makes for the reward address a miner names, serving the bodies of transactions without their authorizations, which transactions a proof covers, from the keys their block lists, the ranges and chain proof a node stores of the proven chain, extending that chain from a listing whose proof verifies under a `ProofVerifier` (from `starknet-pq-authorization-proof`) the caller supplies, dropping from it what a reorg reverts, asking peers for proven ranges over the blocks a node holds, serving the proven ranges to a peer that asks, and the digests of the ranges up to its chain proof's end, under which a node takes ranges that pass one reply, and syncing an interval of blocks a node does not hold from proofs (bodies in place of signed transactions, executed in memory and written once the proof verifies), what a node keeps of the blocks behind its head and the pass that deletes the rest in a batch a tick, with each block's AuxPoW from `starknet-pq-pow`), on a general `Storage` trait with an in-memory implementation (the disk one is `starknet-pq-storage`); its transactions, signature verification, account records and gas come from `starknet-pq-ledger-core`. Follows `docs/agents/WORKING_DESIGN.md`. |
| `crates/starknet-pq-net/` | The protocol on sockets (one TCP connection per peer, encrypted by TLS 1.3 with the hybrid `X25519MLKEM768` key exchange and not authenticated, connection manager, service loop, pings, the exchange of addresses with peers into and out of an address book of `starknet-pq-discovery`, with the forwarding of news of an address, the announcement of the node's own, the dialing of addresses the book chooses, into slots that carry everything and slots for blocks alone, and the feeler connections that test its addresses, the extra outbound connection of a node whose chain's tip is stale, the seeds a node asks for its first addresses, the files the book and the blocks-only peers (the anchors) are kept in over a restart, the choice of the inbound connection a full node closes for a new one, and counters of the messages carried, by kind, and of what discovery did: its dials, the addresses exchanged, the sizes of the book and of the connections). Follows `docs/agents/WORKING_DESIGN.md`. |
| `crates/starknet-pq-discovery/` | Peer discovery without I/O, after Bitcoin's: a peer's address with its encoding and whether the internet routes it, the network group of an address (an IPv4 /16, an IPv6 /32, a /36 within Hurricane Electric's range), and a network's address policy (the internet's, or a private network's, which takes every address that can be dialed and groups each alone), and the address book: a new table and a tried table of buckets whose slots a secret key assigns, with adding a reported address, recording a connection that worked and recording an attempt, choosing an address to dial, and having the occupant of a tried slot tested before another address replaces it, which it does untested after 40 minutes, and choosing the addresses to tell a peer that asks for some, each with the time it was last seen, and the peers to forward an address to, and the place the book's key gives a network group, and the book as bytes, key included, to store and load. The service of `starknet-pq-net` keeps a book of what its peers report, tells peers from it, dials the addresses it chooses and tests them with feeler connections. |
| `crates/starknet-pq-producer/` | A block producer as a process, as a library: the chain watch (reorgs, stale blocks) and the runner that wires it around `starknet-pq-net`'s service; it does no proof of work. The consensus rules come from the caller; it never links the test utilities (CI checks). |
| `crates/starknet-pq-storage/` | The `Storage` trait on disk, in a RocksDB directory. Each write is applied whole or not at all, and is on disk when it returns. The database is behind a small trait of its own (`Database`), which another engine would implement. RocksDB is a C++ library: its crate's build compiles it, with a C++ compiler and libclang. |
| `crates/starknet-pq-pow/` | The proof of work, without the protocol: the AuxPoW that is a block's merge-mined proof of work (a Bitcoin-format header and coinbase checked as Bitcoin AuxPoW, against recorded Dogecoin and Namecoin blocks, stored and relayed in one encoding of the AuxPoW layout and read loosely from the bytes pool software sends it in), compact and full targets, the work a target stands for, the simulated Bitcoin mining job that makes an AuxPoW, and the error codes of the mining calls, which a producer answers with and a miner reads. |
| `crates/starknet-pq-json-rpc-client/` | One JSON-RPC exchange over HTTP, without the methods: the endpoint an `http` URL names, and one request posted on a connection of its own with an answer of bounded length. The miner calls a producer's mining RPC through it, and the faucet a node's API; it depends on no other crate of this repository. |
| `crates/starknet-pq-miner/` | A miner as a library, which is no node and depends on `starknet-pq-pow`, not on `starknet-pq-p2p`: the hashing threads, which search for a proof of work on simulated Bitcoin mining jobs, and the client of a producer's mining calls (`createauxblock`, `submitauxblock`) with the task that asks for work every second, gives it to the threads and hands in each proof they find. |
| `crates/starknet-pq-authorization-proof/` | Authorization proofs as the peer protocol fixes them, without the protocol: a proof's bytes and output, the entries a proof is of and the digest of a list of them, the most entries of one reply, and the `ProofVerifier` trait a node is given; the prover and the verifier depend on it and not on `starknet-pq-p2p`. |
| `crates/starknet-pq-proof-verifier/` | The verifier of authorization proofs every node has (design section 8.8), on the proving repo's verifier crates alone, with the proof formats, their configs and the keys of their circuits pinned as constants, the shape of a proof tree with the output at its root, and the verifier of one format as the peer protocol asks for one (`FormatVerifier`); it holds a proof the prover made as a test vector. |
| `crates/starknet-pq-metrics/` | Measurement types the processes share, without a clock (a histogram of durations). |
| `crates/starknet-pq-devnet/` | The `spq-devnet` binary, one block producer of a development network, and the `spq-miner` binary: the block producer library with the devnet's parameters (a block interval that a difficulty adjustment (ASERT) holds; a genesis state that funds a set of accounts, of the signature schemes in turn, whose keys anyone can derive), and the run loop of a node, which processes built on the devnet extend; `spq-miner` is a miner, the only process that hashes and no node: it mines on a producer's mining calls; every node has the proof verifier of the standard format; with `--metrics-listen` a node answers `GET /metrics` in the Prometheus text format, and with `--api-listen` serves the JSON-RPC API, and a `run` process with a data directory serves the mining calls' port on localhost (`--mining-listen` moves it), with its credentials from the command line or a cookie file it writes, and answers `createauxblock` and `submitauxblock` there; `scripts/devnet.sh` runs several producers, a miner on each one's mining calls and the transaction simulator on localhost. It links none of the transaction simulator (CI checks). |
| `crates/starknet-pq-tx-simulator/` | The `spq-tx-simulator` binary, the network's transaction simulator, on the devnet's run loop: it sends fabricated payments, signed with keys anyone can derive or, given its source account's key in a file, with keys derived from that one, from its wallet on a node that produces no blocks (the `wallet` and `wallet_loop` modules: it reads balances, nonces and policies in force from the node's state, signs one transaction per account at a time with the keys the policy in force asks for, sends nothing from an account whose policy has a pending change, has an account's guardian recover it, and announces a transaction again until it is included). Also the flow tests that run the simulator beside nodes, and those of the Kubernetes entrypoint, which parse the command lines of both. |
| `crates/starknet-pq-devnet-accounts/` | The accounts a devnet funds at genesis: their key seeds, which anyone can derive from the chain ID and the index, and their policies; and where the transaction simulator's own accounts get their key seeds, from the same public values or from a secret (`SeedSource`). The devnet and the demo wallet's signer share them, so it depends on little beside `starknet-pq-ledger-core`. |
| `crates/starknet-pq-faucet/` | The `spq-faucet` binary, a faucet for a test network, which is no node: it serves a web page to ask on, takes requests over JSON-RPC, behind the HTTP layer of `starknet-pq-api`, and pays them through a node's JSON-RPC API from the account of a key file. The queue decides who gets a payout, at most one per address per day, and one client can queue 50 in a day; the payer signs one transaction per block for up to 16 of them, resends it unchanged after a reorg or a lost answer, and tells the payout loop what to ask the node next. A restart forgets the queue, so one instance runs. The node links none of it (CI checks). |
| `crates/starknet-pq-key-file/` | An account's private key as a file of one line (the scheme's name, a space, the seed in hex), and the `spq-keygen` binary, which makes one to pipe into a secret store and prints its address. The node links none of it (CI checks). |
| `crates/starknet-pq-api/` | The node's JSON-RPC API for wallets and explorers, on a node's handle: account and chain reads at the head, the submission of a transaction and where the node holds it, over HTTP (`POST /v0`, `POST /v0/submit`, `GET /health`), with one error code per reason for a refusal; its design is the "RPC API" part of the implementation design, and `docs/API.md` lists its methods. Beside it, on a port of its own, the listener of the mining calls (design section 6.8): `POST /` behind HTTP basic authentication, read and answered as pool software does, with `createauxblock` and `submitauxblock`. |
| `prover/` | The nightly workspace (`prover/Cargo.toml`, `prover/rust-toolchain.toml`): its crates build against the stwo circuit library from the proving repo, on that repo's pinned nightly, so they live in their own workspace. Run every cargo command for it from `prover/`. |
| `prover/crates/starknet-pq-circuit-proofs/` | Authorization proofs, which attest of every entry of an ordered `(tx_hash, key_hash)` list that a key with that hash signed that transaction. Each entry carries the scheme of its key. They are recursive, on the proving repo's multiverifier: per scheme, leaf proofs (a leaf circuit per scheme: SLH-DSA-SHA2-128s, 65 signatures, and -128f, 21, on the circuits crate's SHA-256 gates; SLH-BLAKE2s-128s, 99, and -128f, 33, on its BLAKE2s gates) folded two by two by the scheme's leaf fold, which the two leaves of a suite share, and then by the fold, and the schemes' roots folded into one root proof of fixed size, every fold padded to one layout and each leaf to a larger one of its own (`AuthorizationProofConfig::standard`). Also its prover (of a list of signatures, all at once or as they arrive), the keys of a config's circuits, which the stable workspace pins, and the hash suites of SLH-DSA on BLAKE2s and on SHA2 in the circuit; the verifier is the stable workspace's `starknet-pq-proof-verifier`. |
| `prover/crates/starknet-pq-prover/` | The `spq-prover` binary: `prove` is a prover, a devnet node that does not mine with the loop that follows its chain, closes ranges, has them proven, folds each range's proof onto one chain proof and gives its node the result to verify, keep and serve; `work` is a proving worker, a process without a node, one per machine, that proves the ranges a prover gives it and folds proofs; beside them the prover's side of the workers (the worker pool and protocol), where a range closes, and the chain proofs it keeps to resume from after a reorg. |
| `seeder/` | The `spq-seeder` binary, a DNS seeder, which is no node: it crawls a network from the nodes it is given, with the node's own transport and messages, and answers DNS queries for one name with the addresses of nodes that are up. A Cargo workspace of its own, on the root's toolchain, so that its DNS library stays out of the node's lockfile; run every cargo command for it from `seeder/`. CI runs its checks (`.github/workflows/seeder.yml`) when it, or a crate it builds by path, changes. `seeder/Dockerfile` builds its image. Its design is `docs/agents/DNS_SEEDER_DESIGN.md`. |
| `docs/` | `API.md` documents the node and mining RPCs. `DEVNET.md`: how to run a development network, its log lines and its metrics. `WALLET_KEY_DERIVATION.md`: how a wallet derives an account's signing key from a mnemonic, with its test vectors (`wallet_key_derivation_vectors.json`); a convention between wallets, which its reference implementation in the demo wallet's signer is tested against. `transaction_vectors.json`: bodies of transactions with their canonical encodings and hashes, and encodings that must not decode, for another implementation to match; `transaction_vectors.py` writes it, apart from `starknet-pq-ledger-core`, whose tests are held to it. `signed_transaction_vectors.json`: signed transactions as a node takes them, with the seeds of their keys, and encodings that must not decode; `signed_transaction_vectors.py` writes it with keys and signatures from OpenSSL, and `starknet-pq-ledger-core`'s tests are held to it. `agents/`: the working documents agents and review bots use, none of them official. `agents/WORKING_DESIGN.md`: the protocol as the code implements it; update it when a change contradicts it. `agents/RELIABILITY_CHECKLIST.md` lists checks to run on a change, chosen by what its diff touches. `agents/DNS_SEEDER_DESIGN.md`: the design and plan of the DNS seeder, what it takes from other chains' seeders, and its open decisions. `agents/ACCOUNT_TX_DESIGN.md`: the account model, transaction format, delayed transfer queue, policy changes, recovery, tests and open questions. |
| `deploy/` | How to run a devnet outside a developer's machine. `k8s/`: the Kubernetes manifests (a producer StatefulSet with a headless Service, whose producers also serve the API, with an Ingress for GKE, and whose pods each run a miner, which is no node, beside the producer on its mining calls, a transaction simulator pod, the shared network parameters; in `k8s/prover/` the prover and its proving workers, from the image `prover/Dockerfile` builds, and a node that syncs from genesis, from the node's image), the pod entrypoint that the root `Dockerfile` and `prover/Dockerfile` put in their images, the script that starts a devnet over on the current commit (`start-devnet-over.sh`: image, deletion of the chain, apply, and the wait for the chain to grow) and the one that replaces a devnet by a new one in another namespace, beside it, and deletes the old one last (`move-devnet-to-namespace.sh`), the scrape configuration for Google Managed Prometheus, a Cloud Monitoring dashboard over the metrics, and the runbook. `helm/starknet-l1/`: a Helm chart that deploys one cluster's part of a devnet spread over several clusters (its producer with its miner beside it and the API, optionally the simulator, the prover, a faucet and the DNS seeder), every address and name of a cloud resource from the operator's values. |
| `devtools/` | Tools for the team's developers and testers, never part of a node. `demo-wallet/`: a web wallet for testing transactions on a devnet by hand (Next.js, deployed on Vercel), whose signer is `starknet-pq-ledger-core` compiled to WebAssembly in a Cargo workspace of its own (`demo-wallet/signer/`, outside the root workspace like `prover/`); its README says how to run, test and deploy it. It signs with devnet keys anyone can derive, so it must never touch anything of value. CI runs its checks (`.github/workflows/demo-wallet.yml`) only when it changes. |
| `rust-toolchain.toml` | Pinned toolchain; CI installs from it. |
| `deny.toml` | Supply-chain policy (advisories, licenses, sources). |
| `.claude/rules/` | Testing and code-style rules. |
| `scripts/` | `pre-push.sh`: the shared Claude Code and Codex push checks, `push_command.py` for the push destination and `push_base.py` for its comparison base. |
| `.claude/skills/` | `ship`: the steps from a finished diff to a pushed branch and its PR. `verify`: how to smoke-test a change on a running network (`scripts/verify-devnet.sh`). `simplicity-review`: what an author, and a reviewer of a PR, checks for unnecessary complexity. `reliability-review`: what a reviewer, person or bot, checks on a change to this repository. |
| `.cursor/BUGBOT.md` | What the review bot prioritises. |
