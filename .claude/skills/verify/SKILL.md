---
name: verify
description: "Smoke-test a change on the real binary before committing. Use after any change to the crates a running node is made of (starknet-pq-primitives, -ledger-core, -p2p, -net, -producer, -pow, -miner, -storage, -metrics, -devnet, -devnet-accounts, -tx-simulator) or to scripts/, and whenever asked to verify, run or try the node."
---

# Verify a change on a running network

Tests passing does not show that the node still works. Before committing a change to anything a
running node is made of, run the real binary:

```bash
scripts/verify-devnet.sh
```

It builds `spq-devnet`, `spq-miner` and `spq-tx-simulator`, starts two block producers, a miner on the first one's mining calls and the transaction simulator on localhost, and prints one line
per step. It takes 10 to 20 seconds after the build, most of it waiting for ten blocks at about
one a second. A devnet's delays are minutes, so the run sees delayed payments and a recovery
requested, not released or in force: the executor's tests cover those. A pass looks like this:

```
ok    every process answers on its metrics endpoint (...)
ok    the chain reaches height 10 on every process (...)
ok    the second producer's API passes its health check and names the head (...)
ok    the miner's proofs were accepted for the chain's blocks, which pay its producer (...)
ok    the transaction simulator's payments are included in blocks (...)
ok    the transaction simulator's delayed payments wait for their release (...)
ok    the transaction simulator's recovery is pending, signed by the guardian, and its key not yet in force (...)
ok    both producers are on the same head (...)
ok    no signature or block was judged invalid (...)
PASS
```

## Reading a failure

A `FAIL` line names the step and what the script last saw, followed by the last lines of every
process's log and the directory where the full logs are kept.

| Failed step | Look first at |
|---|---|
| any step, ending in `(<name> exited)` | That process's log, which ends with the error. `Address already in use` means another run holds the ports; set `BASE_PORT`. |
| every process answers | A process that started but does not serve its metrics endpoint. |
| the chain reaches height | The miner's status lines in its log (see the miner's step below), block relay or validation. `new head` lines in the producers' logs show whose block each is; `spq_blocks_invalid_total` shows a rejected block. |
| the second producer's API | The second producer's log. The step's line shows the HTTP status of `/health` and the answer to `spq_getHead`: status `000` and `no answer` mean nothing answered on the API port. |
| the miner's proofs were accepted | The miner's status lines in its log: `polls failed` rising means the first producer's mining port is not reached or refuses the cookie; `refused` means a proof the producer judged wrong. `own blocks` in the step's own line, below the height, means blocks that pay another address than the first producer's, which the miner names. |
| payments are included | The transaction simulator, transaction relay or the pool. The simulator's status line reports `sent`, `confirmed` and `pending`. |
| delayed payments wait | The transaction simulator's co-signed transfers of the accounts with a guardian, or its following of them through the node's status index (`spq_tx_simulator_transfers_waiting`). `docs/DEVNET.md` says which accounts wait and for how long. |
| recovery is pending | The transaction simulator's recovery of account 5, signed by its guardian alone; the step's line shows what `spq_getAccount` returned for the account. |
| both producers are on the same head | Block relay or fork choice. Compare the `new head` lines of the two producers. |
| no signature or block was judged invalid | Signature verification or the validation rules. An honest network never produces either. |

Fix the cause and run it again. Do not raise `STEP_TIMEOUT_SECS` to get a pass: on a development
machine the whole run takes 10 to 20 seconds.

## What it does not cover

Reorganizations, restarts from disk, a late joiner and the difficulty adjustment have tests of
their own in `crates/starknet-pq-devnet/tests` and `crates/starknet-pq-tx-simulator/tests`,
which CI runs. When a change touches one of those, run that test by name as well, for example:

```bash
cargo nextest run -p starknet-pq-tx-simulator --test partition_reorg
```

To look at a longer run by hand, `scripts/devnet.sh` runs a network until interrupted and writes
logs to `devnet-logs/`.

## Keeping this check useful

This is a smoke test: one happy path, fast, never flaky. It is not part of CI and should not
grow into a second test suite. A flow that would make the run longer or needs another process belongs
in `crates/starknet-pq-devnet/tests`. If the script fails without a real defect, fix the script
in the same change.
