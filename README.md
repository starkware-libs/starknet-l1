# Starknet L1

Node software for Starknet L1, a post-quantum base layer for STRK.

**Disclaimer: this is a working repository.** Starknet L1 is in early, active development. The
design, scope, protocol and data formats will change, and parts described here are not built yet.
The code has not been audited and runs only on development networks. Do not use it to hold
anything of value.

## Overview

This repository contains the node software for Starknet L1 (SN L1), a post-quantum base layer
for holding and moving STRK. The background and motivation for the network are at
[starknet.io/l1](https://starknet.io/l1).

**The current scope of Starknet L1 is deliberately minimal:**

- **One token, no smart contracts.** One token (STRK), one account type and a few transaction
  types. Applications run on the layers above, such as Starknet L2, which keeps the base layer
  lightweight.
- **Post-quantum cryptography.** SN L1's signatures, hash and proofs are all hash-based: SLH-DSA
  signatures, a post-quantum hash and STARK proofs.

**Accounts designed to recover from a stolen key:**

- **Multisig.** Each account can configure up to twelve logical keys and select
  different owner counts and guardian requirements for transfers and policy changes.
- **Delayed transfers.** An account can make every outgoing transfer, and every change to its own
  rules, wait in public for a delay it sets, so the owner has time to cancel what they did not
  authorize.
- **Watchers.** Accounts can follow up to six watchers. A watcher opts into
  publishing alerts, which can extend its followers' delays. Only the watcher
  can lower or clear its alert after the required wait.

Blocks are mined by proof of work. Nodes check signatures as transactions arrive, and STARK proofs
then cover the signatures of whole ranges of blocks. A node that joins later verifies those proofs
instead of the signatures they cover, so it does not download those signatures (fast sync, in
section 8 of the [design notes](docs/agents/WORKING_DESIGN.md)).

## Status

A development network runs end to end. Even-numbered funded accounts transfer immediately.
The simulator sets up odd-numbered accounts to require a guardian and wait 10 or 30 minutes
for transfers. Account 5 also supports guardian recovery.

| Area | Built | Not yet |
|---|---|---|
| Consensus | Proof-of-work chain with difficulty adjustment. Blocks are mined with a Bitcoin-format header and coinbase, verified as AuxPoW. | Real mining pools (the miner uses a simulated Bitcoin job). A limit on how deep a reorg can go (an open question). |
| Networking | Transaction and block relay, header sync, transaction pool. One TCP connection per peer, encrypted with a hybrid post-quantum key exchange. Peer discovery after Bitcoin's on the internet: nodes exchange addresses and dial those their address book chooses (a devnet's nodes are given their peers). A node whose inbound slots are full closes one unprotected connection for a new one. | Seed nodes. |
| Transactions and fees | First-price bids per gas. The reward address receives the subsidy and all fees. | Price and capacity calibration. |
| Signatures | Four hash-based schemes: SLH-DSA-SHA2 and SLH-BLAKE2s, each at the 128s and 128f parameters (SLH-BLAKE2s is our FIPS 205 implementation, checked against the official SHAKE vectors for both parameter sets, then instantiated with BLAKE2s, which has no official vectors and is not a NIST parameter set). A network accepts all four, and an account's keys may be of any of them. | Final choice of scheme. |
| Accounts | Configurable owner and guardian thresholds, delayed transfers, policy replacement, guardian recovery, persistent watcher alerts and cancellation on the node. | Proof coverage for larger signer lists and more schemes. |
| Authorization proofs | Recursive STARK proofs that a range of blocks is correctly signed, a prover that follows the chain, and proving workers that spread the work across machines. Fast sync from the prover's chain proof. | Proofs of state. |
| STRK bridge | — | Not started. |
| Operations | On-disk storage (RocksDB), devnet scripts, Kubernetes manifests, Prometheus metrics and a monitoring dashboard. | A user wallet and a block explorer. |

## Quickstart

**Prerequisites:** [rustup](https://rustup.rs/), [cargo-nextest](https://nexte.st/), and, to
compile RocksDB, a C++ compiler and libclang (`apt-get install g++ libclang-dev` on Debian and
Ubuntu, the Xcode command line tools on macOS). The
toolchains are pinned (`rust-toolchain.toml`, plus a nightly in `prover/rust-toolchain.toml`) and
installed on the first build.

Run the tests:

```bash
cargo nextest run --workspace --all-targets --locked
```

Start a local development network (three block producers, a miner on each, the transaction
simulator and a late-joining node). Logs go to `devnet-logs/`; stop it with Ctrl-C:

```bash
scripts/devnet.sh 3
```

Run an end-to-end check on a small network (under a minute after the build):

```bash
scripts/verify-devnet.sh
```

The full local prover suite is optional. The command below includes ignored tests that
can take several minutes or use about 26 GiB of memory.

```bash
cd prover && cargo nextest run --workspace --all-targets --locked --run-ignored all
```

See the [devnet guide](docs/DEVNET.md) for setup and the [node API reference](docs/API.md)
for wallet, explorer and mining calls.

## Repository layout

| Path | Contents |
|---|---|
| `crates/starknet-pq-primitives` | Canonical encoding, ledger hash, addresses, block hashes and heights. |
| `crates/starknet-pq-ledger-core` | Transactions, accounts, signature schemes, authorization, gas and fees. |
| `crates/starknet-pq-p2p` | Peer protocol logic without I/O: pool, relay, sync, validation, execution and state. |
| `crates/starknet-pq-net` | The peer protocol over TCP, encrypted with a hybrid post-quantum key exchange. |
| `crates/starknet-pq-producer`, `-miner`, `-wallet` | Block producer, miner and wallet, as libraries. |
| `crates/starknet-pq-faucet` | The `spq-faucet` binary: a test network's faucet, which takes requests over JSON-RPC and pays them through a node's API. |
| `crates/starknet-pq-json-rpc-client` | One JSON-RPC request over HTTP and its bounded answer, as the miner calls a producer and the faucet a node. |
| `crates/starknet-pq-storage` | Chain and state storage on disk. |
| `crates/starknet-pq-api` | JSON-RPC API for wallets and explorers. |
| `crates/starknet-pq-pow` | Proof of work: the merge-mined AuxPoW and its check, targets and work, a simulated mining job. |
| `crates/starknet-pq-authorization-proof` | Authorization proof values and the verifier trait, shared by the protocol, the prover and the verifier. |
| `crates/starknet-pq-proof-verifier` | Verifier for authorization proofs. |
| `crates/starknet-pq-discovery` | Peer addresses, their network groups and the address book, for peer discovery. |
| `crates/starknet-pq-devnet` | The `spq-devnet` binary, a node, and the `spq-miner` binary, a miner. |
| `crates/starknet-pq-tx-simulator` | The `spq-tx-simulator` binary, the transaction simulator, which the node does not link. |
| `crates/starknet-pq-devnet-accounts` | The accounts a devnet funds at genesis, shared with the demo wallet's signer. |
| `crates/starknet-pq-key-file` | An account's private key file, and the `spq-keygen` binary that makes one. The node does not link it. |
| `crates/starknet-pq-test-utils`, `crates/starknet-pq-metrics` | Test fixtures and shared metric types. |
| `prover/` | Separate workspace (nightly toolchain): authorization proofs and the `spq-prover` binary. |
| `docs/` | Devnet guide, wallet key derivation, transaction vectors and design notes. |
| `deploy/` | Kubernetes manifests, dashboard and runbook. |
| `devtools/demo-wallet` | A web wallet for testing transactions on a devnet by hand. Devnet keys only. |
| `scripts/` | Devnet and verification scripts. |

## Design

[`docs/agents/WORKING_DESIGN.md`](docs/agents/WORKING_DESIGN.md) describes the protocol as the code
implements it today. It is a working document, not a specification, and it changes with the code.

## Community

Questions and discussion: [community forum](https://community.starknet.io/c/l1/29).

We are not accepting outside pull requests at this stage.

## Security

See [`SECURITY.md`](SECURITY.md) to report a vulnerability privately.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
