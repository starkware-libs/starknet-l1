# Running a development network

How to run a network of this repository's binaries on one machine, and how to read what its
processes print and export. The [README](../README.md) has the short version.

## A network on localhost

`scripts/devnet.sh 3` starts three block producers on localhost. Each runs
`spq-devnet` with a miner (`spq-miner`) that requests candidates over the mining
RPC. Only miners do the proof of work. Every block's difficulty follows how far the
chain is from one block per `BLOCK_INTERVAL_SECS` since genesis.

A node, the transaction simulator's and the prover's included, joins the testnet unless it is
given `--devnet`. Only with `--devnet` does it take the flags that set the network's rules:
`--chain-id`, `--genesis-timestamp`, `--difficulty`, `--fixed-difficulty`,
`--block-interval-secs`, `--min-price` and `--max-price`. Testnet uses `SNL1_TESTNET`. A devnet defaults
to `SNL1_DEVNET`. Give each independent devnet a distinct `--chain-id` of 1–32 uppercase ASCII
letters, digits or underscores so signatures are specific to that chain. `SNL1_MAINNET` and
`SNL1_TESTNET` are reserved.
`scripts/devnet.sh` passes `--devnet` and accepts the ID through `CHAIN_ID`.

A devnet's genesis funds the demo faucet (account 0) and simulator source (account 1) with 10
billion STRK each. The testnet's funds a faucet, a simulator source and the bridge's treasury with 1
billion each, whose keys were made in secret. The [transaction simulator](#simulator-workload)
(`spq-tx-simulator`) funds its workers from that source, signs their payments and tracks their
balances and nonces. It produces no blocks.

The script also starts a late joiner and writes logs in `devnet-logs/`.
Set `DATA_DIR=<dir>` to retain node state between runs. The node checks the
storage format and network settings when opening its database. Start each new
chain with a fresh directory on every node. The run that starts a chain stamps the genesis
block with its own time (`--genesis-timestamp`), which `DATA_DIR` keeps in the file
`genesis-timestamp` for the runs that continue it.
Use matching node and wallet builds. Genesis binds the block limits, price bounds, issuance
schedule and difficulty rule. Changing the ASERT interval or half-life starts a different chain.
With `--fixed-difficulty`, the interval only affects local policy, including timeouts and pruning.

If startup reports `inconsistent stored chain`, stop the affected node and preserve its
data directory for diagnosis. Restart only that node with an empty `--data-dir`, the same
network settings and healthy peers that can serve the chain from genesis. Wait for it to
catch up and compare the hash from `spq_getBlock` at a shared height with a healthy peer
before restoring traffic. If the history is unavailable, restore a verified backup into
a separate directory. Leave the other nodes running.

Set `MIN_PRICE` and `MAX_PRICE` for `scripts/devnet.sh`, or pass `--devnet` with
`--min-price` and `--max-price` to every node and simulator. The defaults are 100,000,000,000 and
1,300,000,000,000,000 STRK base units per gas. Both are positive `u128` values and the
maximum must cover the minimum. Changing either creates a different chain and
requires fresh data directories. The demo wallet and simulator bid the minimum by default.

Inclusion pays `gas × price` to the block's reward address. The simulator checks that
each worker can afford its first cycle at the network minimum. The check uses the
worker's signing schemes and a conservative fee bound for each order, including
policy setup, cancellation and recovery. Delayed payments also need their principal.
The intentional overdraft needs only its fee. Each distributor gets 1,000,000 STRK and funds
each worker once with 1,000 STRK. Spent balances are left alone to preserve low-balance
and overdraft scenarios.
High prices can exhaust that allocation quickly and reduce the number of
workers able to send.
This check applies only to the simulator. Set `TXS_PER_BLOCK=0` in
`scripts/devnet.sh` to start only the nodes and miners.

To run a network on Kubernetes, one producer with its miner, or the transaction simulator, per pod, see
[`deploy/k8s`](../deploy/k8s/README.md).

## A node in Docker

The node image (the root `Dockerfile`, built with no `--target`) runs
`spq-devnet run --data-dir /data` and adds the arguments after the image's name as further
flags. A node that keeps its chain on the named volume `snl1` and dials one peer:

```bash
docker run -d -v snl1:/data -p 9000:9000 <registry>/spq-devnet:<tag> --peer <host>:9000
```

Any flag of `spq-devnet run` goes after the image's name the same way; a `--data-dir` there
replaces `/data`. The network's flags, which need `--devnet` (`--chain-id`, `--genesis-timestamp`,
`--difficulty`, ...) must match its peers'. `-p 9000:9000` reaches the node, which
listens on `0.0.0.0:9000` unless `--listen` says otherwise. The image runs as user
10001, which owns `/data`: a new named volume takes that owner, and a host directory mounted
there must be writable by it. The Kubernetes pods run the same image with
`deploy/k8s/entrypoint.sh` as their command.

## A miner on a producer's mining RPC

`spq-miner --reward-address HEX --mining-cookie-file DIR/.cookie` runs a miner that is no node,
beside a node started with `--data-dir DIR` on the same machine. It calls `createauxblock` at the
mining RPC of one node every second, hashes the work it is answered on `--threads` threads
(default: one per core of the machine), and hands in each proof with `submitauxblock` (design
section 6.8). Its blocks pay `--reward-address`. The mining RPC is `--mining-rpc URL`, by default
`http://127.0.0.1:9550/`, where a node with a data directory serves it. The miner authenticates
with `--mining-user` and `--mining-password`, or with a cookie file, one line of `user:password`
(`--mining-cookie-file`, read again for every call), or not at all on a node started with
`--mining-no-auth`. A call that fails
is logged and the next one is made a second later; no proof is handed in twice. So a miner on a
cookie may start before its node has written the file, and takes up the new cookie the node
writes when it restarts; until then its calls fail.

It prints what it mines on, then a status line every `--status-secs`:
`miner: hashes … | proofs accepted … refused … failed … | polls failed …`. With
`--metrics-listen ADDR` it answers `GET /metrics` with the same figures ("Metrics", below). See
[the mining RPC reference](API.md#mining-rpc) for request and response formats.

`scripts/devnet.sh 3` runs the network with such miners: every producer serves the mining calls
on a port of its own (`BASE_PORT+40+i`) and writes its cookie to
`devnet-logs/producer-<i>.cookie`, and miner `i` of `MINERS` (default: as many as producers) is
given the port and the cookie of producer `i` modulo the number of producers, hashes on
`MINER_THREADS` threads (default 1) and is paid at that producer's reward address. The producer
a miner hands its proofs in to counts the blocks it stores from them as its own, in its status
line and metrics. A producer nobody
mines on makes no block of its own and follows the others. A proof for a block another miner's
block came before is counted under `failed`. `scripts/verify-devnet.sh` is the
smoke test on the same setup, with one such miner on the first producer. On Kubernetes each
producer's pod runs a miner beside it, on its cookie ([`deploy/k8s`](../deploy/k8s/README.md),
"The miner").

## Replacing signatures with proofs

A node drops the signatures (7.9 KB each at the 128s parameters, 17 KB at 128f) of each
transaction its proven chain covers and keeps the body (design section 8.7), unless it is given
`--keep-signatures`, as a node that others sync by signatures from is. It does so a range at a
time, about 8,000 transactions a second, also for the blocks proven while it kept them, so a node
restarted without the flag drops them. The prover's node keeps every signature, to prove from.
The newest blocks, which no proof covers yet (those of twice the time finality takes, at the
prover's defaults), keep their signatures.

Such a node cannot serve the signatures it dropped, so a node that syncs by signatures
needs a peer that kept them: give `--keep-signatures` to at least one producer that keeps every body,
as a producer does by default, since a node that deletes a body deletes its signature with it. `spq-prover
prove` keeps them whatever its flags say.

## The database

With `--data-dir DIR` a node keeps its chain in a RocksDB directory, `DIR/chain.rocksdb`. RocksDB
gives back the space of what the node deletes as it merges its files.

Each write of a node is whole or absent after a crash, and a block that it has stored survives a
crash and a power cut (on macOS a crash alone: RocksDB does not flush the drive's cache there). If
the disk later damages or loses the log of the last writes, the node usually starts at an earlier
block and syncs the rest again, and at most `chain.rocksdb/LOG` tells. After other damage it refuses
to start, or stops when it reads the damaged place: start it on an empty directory. It then syncs
the chain from its peers, but not the signatures they dropped, so do not do this on the only node
that keeps them.

Beside the chain, a node keeps its address book in `DIR/address_book`: it writes the file every
15 minutes and when it stops, and reads it when it starts. A node records only addresses the
internet routes, so on a devnet whose nodes have none (one machine, a cluster's private
network) the nodes dial only the peers they are given and the file holds little but the book's
key. Nodes on public addresses record what their peers tell them and dial it. A node does not
start on a file it cannot read: move the file away. `DIR/anchors`, the peers a node was
connected to for blocks alone when it stopped, is read and removed at the next start; nodes
that dial only the peers they are given have no such peer and write none.

A node given `--dns-seed HOST:PORT` (or `IP:PORT`, which stands for itself) asks the DNS for
that name's addresses when its address book is empty, or when, 11 seconds after it started, it
has fewer than 2 outbound peers at addresses of its book whose handshake it took; a node that
starts with 1,000 addresses or more in its book waits 5 minutes, not 11 seconds. It
records them as it records what peers tell it: so the addresses must be ones the internet
routes. A seed is not dialed for being named; give a node `--peer` for that.

To test peer discovery on a devnet, whose loopback or private addresses a node otherwise
refuses, start every node with `--devnet --address-policy private`: a node then keeps every
address that can be dialed, tells its peers of them and dials them into its free outbound
slots. A book written under `private` may hold addresses that `internet` refuses, and a node
does not start on one that does: move `address_book` away when changing the policy.
`--address-forward-secs`, `--self-announcement-secs` and `--feeler-secs` shorten the waits of
discovery (30 seconds, a day and two minutes by default), so that a test
sees in minutes what otherwise takes a day. A node opens feelers only while its outbound slots
are all taken, 8 that carry everything and 2 for blocks alone, so on a devnet of a few nodes
`--feeler-secs` changes nothing. A node takes none of the four without `--devnet`:
the testnet's nodes run discovery as it ships. Two nodes on one host that hear of each other
may each dial the other and hold two connections.

## Pruning by depth

A node is an archive node unless told otherwise: it keeps every body of its chain, so that other
nodes sync from it, verifies proofs, and deletes a signature once its block is 7,440 seconds of
blocks deep and a proof covers it.
Without a prover on the network it therefore keeps every signature. A prover's node keeps
everything. An archive node does not start on a data directory that a pruned node deleted bodies
from, since it could not serve them: give it `--pruned` again, or start it on an empty directory.
Nor does a full archive on one that a node deleted undo records from: give it `--archive`, or an
empty directory. Signatures an earlier run deleted are not checked.

What a node keeps of the blocks behind its head is three times: for how long it keeps
signatures, undo records, and bodies with the indexes that point to them. Undo records go by
their time alone. Signatures and bodies also wait until a proof covers their block. A preset sets
all three times, at most one of:

| Flag | Signatures | Undo records | Bodies and indexes |
|---|---|---|---|
| `--pruned` | 7,440 seconds, and until proven | 7,440 seconds | 7,440 seconds, and until proven |
| `--archive` | 7,440 seconds, and until proven | 30 days | all |
| `--full-archive` | all | all | all |

7,440 seconds are twice the time the finality windows take, a depth at which a block is normally
final. The windows' lengths are constants of the network, and no flag changes them.
`--keep-signature-secs N|all`, `--keep-undo-secs N|all` and `--keep-body-secs N|all` each
replace one time of the preset, `--archive`'s where the command line names none. The flags come
in any order. An archive node keeps undo records
far longer than finality takes, so that it can still follow a deep reorg if a fault of finality
ever forces one. They take an estimated 60 GB at 100 transactions a second; `--keep-undo-secs`
keeps fewer.

A block that lost to another at its height goes with the undo records of its height, without waiting
for a proof: an archive node keeps it for 30 days, a full archive for ever. Its header stays, and so
do the transactions that a block the node still holds lists too.

The node turns each time into blocks once, when it starts: the time over the network's block
interval, rounded up, so 7,440 seconds are 372 blocks of 20 seconds. From then on it counts blocks
under its head and reads no clock, so a node whose chain stopped keeps what it has. It refuses
times that do not go together and names the rule, which it checks on the blocks: undo records and
signatures are kept for at least the finality depth, the blocks of 7,440 seconds, and bodies for
at least as long as undo records and signatures.

Whatever the times are, the node deletes nothing of a block that came since it last started and
that its finality windows have not decided, nor of any block above it: where blocks come fast it
keeps more, and a local run deletes nothing it mined before the windows decide it. A decided block
is one the node never leaves, and it need not be final: it may still be pending, which a start
prolongs, or be locked instead ([WORKING_DESIGN.md](agents/WORKING_DESIGN.md), 4.10). The node
deletes the data of such a block as of a final one. Blocks synced from peers, and those the node
held when it started, go by their number alone: those below the first undecided block that came
since, or all of them while there is none.

A proof covers a range of blocks, and a node checks later proofs, and replaces
signatures, from the lists of a whole range. So the bodies of a range go together, with their
signatures, once every block of it is past the bodies' time. Where no prover ever worked, a pruned
node keeps every signature and every body of its chain, and deletes only undo records and the blocks
that lost.

A signature goes in one of two ways. Where its body goes, it goes with it. Where the body stays,
it goes when the node replaces it with its proof (see "Replacing signatures with proofs"), once
its block is past the signatures' time, and with `--keep-signatures` never.

A pruned node cannot be a prover's: after a reorg a prover may prove any block again, so
`spq-prover prove` refuses a retention that deletes bodies.

The node deletes on its one-second tick, in a write of its own: one batch of at most
`--prune-batch-txs N` transactions, which may stop inside a block and go on at the next tick.
One batch a tick, so N is both the most rows one stop of the node deletes and the most
transactions a second the node can delete. Without the flag N is 384, about 5 ms a stop as
measured on a virtual machine, or what the network's full blocks add each second
where that is more (blocks of 4,096 transactions 20 seconds apart add 205). The node refuses an N
below that number, 0 included, since it could never keep up with full blocks. It checks the flag
on every node, and a node that deletes nothing by depth (`--full-archive`) does not use it.

A block is pruned from its first batch on: its list of transactions goes then, and the node
answers for the block as for one whose bodies are gone, while the transactions the batch did not
get to go in the batches after it. A node stopped between two batches of a block goes on from
there when it starts again. A node that starts to prune a chain it kept whole catches up a batch
a tick, and `spq_prune_lag_blocks` says how far it has to go.

A node no longer serves what it deleted: of a block whose transactions are gone it keeps the header,
its API answers `spq_getBlock` with `BLOCK_PRUNED` (37), and it reports the block's
transactions as not included. `spq_getTransactionStatus` returns, as `txs_kept_from_height`, the
lowest height from which the node still holds the transactions of the current chain, so a client can
tell that a transaction reported as not included may be in an older block of it. A peer that asks it
for such a block is told it does not hold it, and one that asks for proven ranges over such blocks
is told it has none, so a node cannot sync from genesis through pruned peers alone. It stays
connected to them, logs the first block none of them kept (`no peer that listed this block kept its
transactions`), and syncs on once it has a peer that did.
A node cannot revert a block whose undo record or transactions it deleted, so it stays
on its chain when one with more work forks off below them, and logs an error that names the branch.
It happens where the node synced from peers on a chain the rest of the network left: start such a
node on an empty data directory. A faucet follows each payout for 100 blocks and takes one the node
reports as not included for unpaid, so its node must keep bodies for 100 blocks at least, as the
preset `--pruned` does at 20-second blocks, or it pays again a payout whose block was pruned.

In a pod (`deploy/k8s/entrypoint.sh`) the producer's node takes them from `RETENTION` (`pruned`,
`archive` or `full-archive`) and `PRUNE_BATCH_TXS`; a value the node would not
take stops the pod, and no other role reads them. The transaction simulator's node is always
`--pruned`.

## The mining calls' port

With `--data-dir`, a node serves mining RPC on `127.0.0.1:9550` by default.
Set `--mining-listen ADDR` to change the address. Without a data directory, supply a
mining flag to enable the port. HTTP Basic authentication supports three options.

- the cookie: the process writes `__cookie__:PASSWORD` to a file readable by its owner alone,
  with a password new at every start, and removes the file when it stops. Pool software on the
  same machine reads the file and presents the line as it is. The file is at
  `--mining-cookie-file PATH` when that is given, beside any other credential; otherwise it is
  `.cookie` in the data directory, and only when there is no other credential. The path is one
  process's own: two processes given the same path replace each other's cookie;
- a user with a salted hash of its password, `--mining-auth 'user:salt$hash'`, in the format of
  Bitcoin Core's `rpcauth` (its `share/rpcauth/rpcauth.py` writes the entry); the flag may be
  repeated;
- `--mining-user USER --mining-password PW`. The password is on the command line, where other
  users of the machine can read it, so prefer one of the two above.

A caller without a credential is answered 401, and one with a wrong one is answered 401 after
250 ms. `--mining-no-auth` serves every caller. A process with the port on, authentication on,
no credential, no cookie path and no data directory does not start. `spq-prover prove` passes
these flags on to its node, which then serves the port as well; with none of them its node serves
no mining calls, even with a data directory.

See the [mining RPC reference](API.md#mining-rpc) for requests, responses and errors.
The server accepts 256 connections at once. It closes excess connections and connections
that take over 30 seconds to send the next request headers or another 30 seconds to send
the body. Active calls share a 30-second shutdown grace period. A submitted block can
take effect even if the connection closes before the response arrives.

## The JSON-RPC API

Run `API_PORT=9545 scripts/devnet.sh` to serve the [node API](API.md) on the first
producer at `http://127.0.0.1:9545/v0`. For a single node, use `--api-listen ADDR`.
Check [readiness](API.md#health) at `GET /health`.

The API accepts unauthenticated requests and allows browser requests from any origin.
For public access, terminate TLS at a load balancer and rate-limit reads and submissions
separately. Set `--api-idle-timeout-secs` (1 to 3600, default 30) above the load balancer's
backend keepalive timeout so the balancer closes an idle connection first. The Kubernetes
entrypoint sets 620 seconds for Google's 600-second timeout. The limit of 512 open connections
includes idle ones in either case. The first request headers still have at most 30 seconds
to arrive.

## Simulator workload

Worker indices are local to each simulator. In the default mixed workload, even workers pay immediately.
The simulator installs a policy on odd workers
at nonce zero. The change takes effect immediately. Account 0 co-signs their
payments. The transfer and owner-only change rows wait ten minutes for an
index of 1 modulo 4 and thirty minutes for 3 modulo 4.

Account 5 adds a second change row. Account 0 can sign it alone to install
a recovery key. At nonce 1 the simulator submits this replacement and waits
for activation. The pending proposal has `triplet_index` 1. After activation,
the new key in `in_force` signs transfers together with account 0. Simulators
with fewer than six active workers skip this case.

For accounts at index 3 modulo 4 the simulator exercises cancellation. Once
a block includes a transfer, the simulator sends the
account's current policy again, with `stop_actions` set as in every change
it sends. This increments the cancel count and the next
examination of the transfer drops it (`spq_releases_total{effect="dropped_canceled"}`).
The simulator waits for the change to activate before issuing another payment.

The same accounts then send a payment of 1 STRK. Once a block includes it, the simulator
requests a second delayed payment for more than the entire devnet supply. The account
can cover its inclusion fee. At release, the first payment settles and the overdraft
fails for insufficient funds (`spq_releases_total{effect="dropped_insufficient_funds"}`).
The simulator resumes sending from the account once both requests leave the queue.

### Configure a simulator

Give each concurrent simulator on a network a unique, stable `--simulator-id`
(`SIMULATOR_ID`, default 0). A restart with the same worker settings and the
same source key, or none, reuses the same addresses. The
shared genesis source pays 16 distributors per instance 1,000,000 STRK each. Each
funds up to 16 missing workers per batch with 1,000 STRK per worker. Workers start at nonce zero. They never
spend from the demo faucet.

On a devnet anyone can derive the keys of the source, the distributors and the workers from public
values. With `--source-key-file FILE`, which the testnet's simulator requires, it reads the source's
private key from a file, as [`spq-keygen`](#genesis-account-keys) writes it, and derives all its
other keys from that key's seed, so only a holder of the key can derive them. Its distributors and
workers are then other accounts than without the flag. It reads the file once, at startup, and
refuses to start with the key of any account but the one the genesis funds for it, naming the two
addresses. On a devnet anyone can derive the source's key too, so the flag makes its accounts no
safer there.

The default is 256 workers. Set `--tx-simulator-accounts` or `TX_SIMULATOR_ACCOUNTS`
for a fixed count. For live control pass `--simulator-settings FILE` or set
`SIMULATOR_SETTINGS` when running `scripts/devnet.sh`. Replace the file with a
complete JSON object such as
`{"active_accounts":500,"target_tps":2,"signing_workers":4}`.

Set `single_key` to `true` for payment-only workers. The optional `scheme_probabilities`
map assigns whole percentages to signature schemes, totaling 100. Both settings
require a simulator restart. See the [example settings](../crates/starknet-pq-tx-simulator/load.example.json).

The optional `signing_workers` setting limits concurrent workload signatures
to 1 through 64 orders (default 1). The target is shared across all signers.
The simulator reserves a different sender for each job and checks the order
and signing keys again before submission. Orders can finish out of order.
Reducing the limit lets existing jobs finish before filling free slots.
A paused simulator discards results it collects while paused. Funding and
worker key generation are separate from this limit.

The file overrides both startup settings. Use 2 to 8,192 accounts and set
`target_tps` to a whole number of transactions per second. Use 2 TPS for routine
runs. The configuration accepts up to 100 for separate stress tests. Set either
value to zero to pause new orders. Replace fractional rates before upgrading.
For multiple instances on one network, set the same `target_tps` and
`simulator_count` (1 to 60, default 1) in each load file. Each instance waits
`simulator_count / target_tps` seconds between orders, rounded up to whole
nanoseconds. With three instances sharing 2 TPS, each starts one order every
1.5 seconds. The simulator does not discover other instances.
Before adding instances, wait for the existing ones to pick up the higher count.
Stop departing instances before lowering the count.
An invalid initial file stops startup. After startup the simulator checks for
changes once a second and keeps the last valid settings on read or parse errors.

Shrinking the active set leaves earlier orders under observation. Growing it
reactivates those accounts and funds new ones. The target paces new signing jobs.
After missing a full interval, the simulator resumes at the target rate without
starting extra jobs to catch up.
Signing speed, available senders and block capacity limit actual throughput.

## Making an account key

`spq-keygen` makes the private key of an account that is to hold funds: one line, the signature
scheme's name, a space and the seed in lowercase hex, from the operating system's random number generator.
The key goes to stdout and its address to stderr, and it refuses to write a key to a terminal.
Pipe it into the secret store's command that reads a secret from stdin, so it is never on a screen,
in the shell's history or in a file:

```bash
cargo build --release -p starknet-pq-key-file
target/release/spq-keygen | <command that stores a secret read from stdin>
```

Keep the printed address, and before funding it check that the store holds its key: this prints
the address of the stored key, which must be the same.

```bash
<command that writes the stored secret to stdout> | target/release/spq-keygen address
```

`--scheme NAME` selects the signing scheme. The default is SLH-BLAKE2s-128s.

## Genesis account keys

The testnet's genesis accounts have keys [made in secret](#making-an-account-key), which no command
derives. The rest of this section is about a devnet's.

Anyone can derive these keys. Use them only for testing. For the simulator source or the
genesis faucet, pipe the output of
`spq-keygen devnet --chain-id ID --scheme NAME --scheme-index I` into the secret store.
Use the chain's actual ID.

The funded accounts take the schemes in turn, in the order `SLH-DSA-SHA2-128s`,
`SLH-BLAKE2s-128s`, `SLH-BLAKE2s-128f` and `SLH-DSA-SHA2-128f`. The index counts accounts within
a scheme. The command does not check whether genesis funds the account.

| Account | Scheme | Index |
| --- | --- | --- |
| Faucet | `SLH-DSA-SHA2-128s` | 0 |
| Simulator source | `SLH-BLAKE2s-128s` | 0 |

## A faucet

`spq-faucet` pays 10 STRK to each address that asks, once a day. It is no node: it submits its
transactions to a node's JSON-RPC API, and serves a web page (`GET /`) and its own methods as that
API does (`POST /v0`, `GET /health`, CORS for any origin). To run it beside a devnet on localhost,
with the key of the account the devnet funds as its faucet, account 0:

```bash
API_PORT=9545 scripts/devnet.sh    # In another terminal, using the default SNL1_DEVNET.
cargo build --release -p starknet-pq-key-file -p starknet-pq-faucet
(umask 077 && target/release/spq-keygen devnet --chain-id SNL1_DEVNET --scheme SLH-DSA-SHA2-128s \
    --scheme-index 0 > faucet-key)
target/release/spq-faucet --key-file faucet-key --node-url http://127.0.0.1:9545/v0 \
    --listen 127.0.0.1:9600
curl -s -H 'Content-Type: application/json' http://127.0.0.1:9600/v0 \
    -d '{"jsonrpc":"2.0","id":1,"method":"faucet_requestPayout","params":{"address":"0x<64 lowercase hex digits>"}}'
```

Its `faucet started` log line must show the address
`0x379644af45a091c91af86d962cfd8cd593f2508a1c96f4ee7f27adff6f7f985d`. Without `--scheme` the key is
another account's, the one the transaction simulator pays from. The demo wallet's Mint pays from
account 0 too, so do not use both on one devnet: two senders would take each other's nonces. Set the
wallet's `NEXT_PUBLIC_SPQ_FAUCET_URL` to this faucet's URL (`http://127.0.0.1:9600/v0`), and Mint
asks the faucet instead.

Open `http://127.0.0.1:9600/` for the page. It asks for a payout and shows how far it is, with a
request every 5 seconds until a block has it. With `--wallet-url URL` it links to a wallet, for a
visitor who has no address yet: an `https` URL, or an `http` one of localhost. The page's
`Content-Security-Policy` allows its own style and script and calls to the faucet, nothing else.

| Method | Parameters | Result |
|---|---|---|
| `faucet_getInfo` | none | `address`, the faucet's account; `payout` in base units and `payout_interval_seconds`, decimal strings |
| `faucet_requestPayout` | `address` | the payout's `state`, `hash` and `nonce`: the new payout, or the one the address already has |
| `faucet_getPayout` | `address` | the same, or `null` if the address has no payout |

`state` is `queued`, `sent` or `included`. `hash` and `nonce` are those of the transaction that
carries the payout, and null while it is queued. A payout is forgotten a day after its request,
once it is included, and its address can then ask again.

| Code | Name | Meaning |
|---|---|---|
| -32602 | `Invalid params` | the address is missing or malformed |
| 1 | `FAUCET_ADDRESS` | the address is the faucet's own |
| 2 | `QUEUE_FULL` | 1,000 payouts wait; ask again later |
| 3 | `CLIENT_LIMIT` | the client queued 50 payouts in the last day |
| 4 | `CLIENT_UNKNOWN` | with `--behind-load-balancer`: the request does not name its client as below |

A client is the IPv4 address, or the /64 of the IPv6 address, that the connection comes from.
Only a request that queues a new payout counts toward its 50. Behind a load balancer every
connection comes from it, so give `--behind-load-balancer`: the client is then the second entry from
the end of `X-Forwarded-For`, where Google's load balancer writes it. Give that flag only if the load
balancer alone reaches the port, since another client could claim any address.

A client can have 16 `POST` requests in progress at once, unfinished uploads included, and all
clients 256; one more is answered with HTTP status 429. A batch is one request, and a body has at
most 16 KiB. Requests that name no client count as one client's. The faucet keeps 500 connections
open at most, and without a load balancer 64 per client; it closes one more. Everyone behind one NAT
or proxy is one client: they share the 16 requests and, without `--behind-load-balancer`, the 64
connections. Without a load balancer, a client that never reads its answers can hold its connections
for as long as it likes.

`GET /health` returns 200 (`ok`) if a call to the node gave a result, not an error, within the last
three block intervals, and 503 (`node_silent`) otherwise. Run the faucet close to its node: until a
transaction is 100 blocks deep, the faucet asks the node about it at every head, one call after
another.

The faucet sends one transaction per block, for up to 16 payouts, and bids twice the network's
minimum price. It holds the queue, the limits and its transactions in memory, so run one instance
per key, and use the key for nothing else. A restart forgets them: an address can ask again within
the day, and must if its payout was `queued`. One that was `sent` is usually still with the node,
which pays it, so an address that asks again can get two payouts. If it does not arrive, ask again.
After a restart or another use of the key, a reorg can also pay a batch twice, delay it or lose it.
A test network accepts all this.

If the node refuses a transaction, no payout is sent until it takes one: the log has a warning with
the transaction's hash and the node's [error code](API.md#rpc-errors), once per head. Code 12
(`INSUFFICIENT_FUNDS`) means the faucet's account needs funds. A balance under 10,000 STRK is logged
before that. The faucet exits if the node reports a different chain ID or genesis hash.
With a fresh data directory, `scripts/devnet.sh` uses the current time for genesis. A different
timestamp changes the hash. Restart the faucet on every reset, even if you reuse the exact
genesis block, so it forgets payouts from the old chain.

## Reading the logs

Each process prints a status line every few seconds (`h=… head=… peers=… pool=…`, and `proven=…`, the
height where its proven chain ends; for the transaction simulator also `sent`, `confirmed`,
`pending`, and `waiting`, `released`, `dropped` for the payments of accounts whose transfers wait)
and logs these events; a miner, which is no node, prints the status line of "A miner on a producer's
mining RPC" above:

| Line | Meaning |
|---|---|
| `block producer started … height=H` | the process is up; `H` > 0 means it continued from its data directory |
| `new head height=H … added=N own=… reward_address=…` | the chain grew by `N` blocks. `own=true` means this node stored the tip from a miner's proof. The address shows who gets paid. |
| `reorg … dropped=D added=N own=… reward_address=…` | the node replaced `D` blocks with `N` blocks. The ownership and reward fields describe the new tip. |
| `block production paused: no template` / `block production resumed` | the producer has no template to serve (for example, during its first sync), then has one again |
| `a block failed state validation height=H block_hash=… failure=…` (error) | a block that carries its proof of work breaks a rule of the state, which `failure` names. The node marks it and what descends from it invalid for good. `BrokenInvariant` in `failure` means that this node's own state is broken |
| `no block can be built on the node's state failure=…` (error, at each build that fails: one for each mining call, about one a second from `spq-miner`) | the state breaks one of its own rules, which `failure` names, and the producer has no template to serve |
| `the proven chain ends off the current chain: no listing extends it proven_end=…` (error, each time a peer's reply would extend the proven chain) | the node's proven chain ends at a block that is not on its chain, which its own writes rule out: its state is broken, and it takes no proven range while that holds |
| `block production started: a mining call came` / `block production stopped: no mining call` | a pool called a node that was not producing, which builds templates from then on; no call came for 10 block intervals, and the node builds none until the next |
| `connections: ADDR inbound, ADDR outbound full_relay, …` | with `--log-connections`, after each status line: every connection of the node in the order they were made, with the address it is with (for an inbound one, the address the peer dialed from), who opened it, and for an outbound one what it is for: `given` (a peer the node was given), `full_relay` or `blocks_only` (an address its book chose, or for `blocks_only` an anchor) or `feeler` (a test of an address); ` no-handshake` follows until the node takes the peer's handshake. `connections: none` when the node has no connection |
| `peer connected … session=S` / `peer disconnected … peers=N` | a connection opened or closed, with the count after it; a feeler connection, which only tests an address, is neither logged nor counted. The two ends of one connection log the same `S`: operators who want to be sure that nobody sits between their nodes compare it, over a channel they trust |
| `the chain's tip is stale: one more outbound connection is allowed` | the tip has been the same block for over 3 block intervals while the node held no header it checked whose block it had not stored; the node may dial one more address of its address book, if it holds one |
| `closing the outbound connection that least recently brought a block: one too many peer=…` | after a stale tip, the node has one outbound peer more than its slots and closes one of those its address book chose; no failure |
| `asking a seed for addresses seed=…` / `a seed answered … num_addresses=N num_added=M` | the node asked a `--dns-seed` name, with an empty address book or fewer than 2 peers from it; of the `N` addresses the name has, at most 32 counted, `M` went into the book |
| `seed not resolved …` / `seed not resolved in time` (warning) | a `--dns-seed` name has no address, or its lookup took over 30 s; it is not asked again until a restart |
| `most peers this node dials run a newer version: update your node` (warning, once per run) | at a handshake, more than half of the connected peers this node dialed announced a newer protocol version than its own |
| `no peer that listed this block kept its transactions: the node waits for one that did height=H block=…` (warning, when the block the node waits for changes) | every connected peer that listed block `H` as its own pruned it. If the head stays below `H`, give the node a `--peer` that is an archive node. |
| `configured peer unreachable … attempts=N` (warning) | a `--peer` address refuses connections; it is dialed again every 5 s |
| `no peer: payments paused` (warning) / `connected: payments running` | the transaction simulator lost or regained its producers |
| `discarding signing result: …` | The simulator paused, the node was not ready, too few accounts were ready, the sender became inactive, or the refreshed wallet no longer accepted the order or its signing keys. |
| `the transaction simulator recovers this account by its guardian account=5 address=… recovery_key_hash=… nonce=1` | at the transaction simulator's start: the account it has recovered, the hash of the key the recovery installs and the nonce it is sent at (above) |

`--verbose` adds the per-transaction and per-connection detail.

## Upgrading a network

A release that changes the rules carries an upgrade: a height from which the new rules hold, and
an ID that every block from that height on names. Below the height nothing changes, so nodes of the
old release and of the new one run side by side on the same chain, with their data directories.

Update every node before the height. Watch the height, not a date: blocks do not come exactly on
schedule. `new head height=H` in the log gives the current one. A node that is still outdated logs
`most peers this node dials run a newer version: update your node`, if it dials enough updated
peers. From the last block before the height on, an updated node refuses an outdated one that
connects, and it drops one that was connected before at the first block of the other rules. The
outdated nodes then stay alone on a chain of the old rules.

A new node that joins later syncs the whole chain with the new release. Give it only updated
nodes as `--peer`, and among them one that can serve the chain from genesis: one that still has
every transaction ("Pruning by depth"), each with its signatures or with a proof that the new
release verifies ("Replacing signatures with proofs"). Without such a peer the sync never ends.

A node refuses to start, with `the stored block at height H follows upgrade …, and this release
has … there`, when its stored chain missed the upgrade. Its release is older than its chain, or it
was updated after the height. What to do depends on whether any node stores a block that follows the
upgrade. An updated node whose head is at `H` or above does. One whose head is lower can hold such a
block on a side branch: start the previous release on a copy of its data directory, and it refuses
with the same message if there is one.

- **One does**, however many are late. Install the current release. If the node still refuses, it
  has to sync like a new node, from an updated node that can serve the chain from genesis (above).
  If there is none, stop here and keep the data directory: it may hold the only full copy of the
  blocks below `H`. Otherwise start the node with an empty data directory. Delete the old one only
  once the node has caught up, and keep it if this node kept signatures that the others replaced by
  proofs (the prover's node, or one with `--keep-signatures`): no other node can
  give them back.
- **None does: the whole network missed the height.** Delete nothing, since the chain exists only in
  these directories. Go back to the previous release, on which the nodes start as before, and wait
  for one that sets the upgrade at a height above every block they will store when they are updated
  to it, those on side branches included: these blocks are valid under it.

## Metrics

With `--metrics-listen ADDR` a process answers `GET /metrics` on `ADDR` with its figures in the
Prometheus text format, read at the moment of the scrape. A miner, which runs no node, has only
`spq_info`, `spq_process_start_time_seconds` and the rows marked (miner). The endpoint is not authenticated.
Names ending in `_total` are counters since the process started. The nine marked as histograms
count since the process started too, as `_bucket{le}`, `_sum` and `_count` series in seconds.
The others are gauges.

| Metric | Meaning |
|---|---|
| `spq_info{chain_id, role}` | always 1; `role` is `node` (every `spq-devnet run` node), `tx-simulator`, `prover` or `miner`. A miner's has `role` alone: it runs no node and knows no chain ID |
| `spq_process_start_time_seconds` | when the process started |
| `spq_difficulty_hashes`, `spq_block_interval_target_seconds` | expected hashes per block at the head's target; the network's block interval, which the difficulty adjustment holds and the timeouts are multiples of |
| `spq_chain_height`, `spq_chain_head_hash_prefix` | the head: its height, and the first six bytes of its hash as a number, equal on processes with the same head |
| `spq_chain_head_timestamp_seconds`, `spq_chain_head_gas_used` | the head's header |
| `spq_chain_gas`, `spq_chain_blocks_with_txs`, `spq_chain_own_blocks` | the main chain above genesis: its gas, its blocks with transactions, its blocks this node stored from proofs a miner handed in to it with `submitauxblock` since it started, whatever address they pay (those from before a restart are not among them) |
| `spq_chain_reorgs_total`, `spq_chain_blocks_dropped_total`, `spq_chain_reorg_max_depth` | observed reorgs, blocks they removed and the deepest observed reorg. After missed notifications the monitor catches up to the current head. Intermediate switches can go uncounted. |
| `spq_proven_height` | the height of the last block of the node's proven chain (design section 8.4), 0 while it has none: a chain proof the node verified attests which keys signed the transactions of the blocks up to it, and nothing of their headers, state or execution |
| `spq_peers` | connected peers |
| `spq_connections{kind}` | connections by kind, as of the node's last tick: `inbound` (accepted, those whose preamble is not read yet included), and those the node dialed, `full_relay` (blocks, transactions and addresses) and `blocks_only`; a feeler connection is none of them |
| `spq_inbound_refused_total` | connections refused when they were accepted: from a banned address, or past a cap on inbound connections |
| `spq_address_book_addresses{table}`, `spq_address_book_waiting_addresses` | addresses in the node's address book, `new` (heard of) and `tried` (connected to), and those that wait for the occupant of a tried slot to be tested; nodes whose addresses the internet does not route record none from each other, so without a `--dns-seed` all three stay 0 there unless they run with `--address-policy private` |
| `spq_dials_started_total{kind}`, `spq_dials_ended_total{kind, result}` | dials by what they are for: `given` (a peer the node was given), `full_relay` and `blocks_only` (an address the book chose, or for `blocks_only` an anchor, into a slot of that kind) and `feeler` (a test of an address); and how they ended, `answered` (the peer's handshake was taken) or `failed` (no connection, or the peer left before that). A dial under way is in neither result |
| `spq_addresses_received_total`, `spq_addresses_taken_total`, `spq_addresses_added_total` | addresses in the `Addr` messages of peers; those within the peer's allowance, which the node reported to its book; and those the book did not hold and added |
| `spq_addresses_sent_total`, `spq_self_announcements_total` | addresses the node told peers (in answers to `GetAddr`, forwarded, and its own), and announcements of its own address queued to a peer |
| `spq_pool_txs` | transactions in the pool. A sender has at most one there, so this is also its number of senders |
| `spq_pool_bytes`, `spq_pool_limit_bytes` | bytes of the transactions in the pool, as encoded, and the most it holds (`--max-pool-mib`): not the memory the process uses |
| `spq_pending_held_bytes` | bytes of the transactions held in memory for pending blocks alone |
| `spq_txs_pooled_total`, `spq_txs_refused_total{reason}` | transactions admitted to the pool and transactions refused, by reason: `nonce_too_low`, `nonce_too_high`, `insufficient_funds`, `pool_full`, `replacement_underpriced`, `replacement_not_allowed`, and `rule_not_met` for every other rule of execution. One refused for breaking a rule of the network at any state, or for a signature that does not verify, is not counted here |
| `spq_txs_dropped_in_template_total` | pool transactions dropped because they failed in a block the producer built for a template |
| `spq_signatures_verified_total`, `spq_signatures_invalid_total` | transaction signatures verified; those that did not verify |
| `spq_blocks_invalid_total{validation}` | blocks that failed `stateless` or `state` validation |
| `spq_chain_blocks_connected_total`, `spq_chain_blocks_disconnected_total` | blocks that joined the chain, a block again each time it joins, and blocks reverted off it |
| `spq_chain_txs_connected_total`, `spq_chain_txs_disconnected_total` | the transactions of those blocks; their difference is what the chain gained |
| `spq_chain_signature_type_txs_total{signature_type}`, `spq_chain_signature_type_gas_total{signature_type}`, `spq_chain_signature_type_fees_total{signature_type}` | the transactions of the blocks that joined the chain, their gas and their fees (in base units, 10^-18 STRK), by the scheme of their signatures: a scheme's name, or `mixed` for a transaction signed under more than one scheme. What a reorg reverts is not taken off, so a mean per block divides by the blocks connected: `increase(spq_chain_signature_type_gas_total[10m]) / ignoring(signature_type) group_left increase(spq_chain_blocks_connected_total[10m])` |
| `spq_block_gas_limit` | the most gas the transactions of a block use; delayed releases have a budget of their own |
| `spq_releases_total{effect}` | delayed transfers the release phases of those blocks examined, by what they did with each: `released`, `rescheduled` (a watcher alert moved it later), `dropped_canceled` (a policy change of the sender canceled it) or `dropped_insufficient_funds` |
| `spq_block_interval_seconds` | histogram: the time between the timestamps of a block that joined the chain and of its parent, to the second; the first block after genesis is not measured |
| `spq_messages_total{message, direction}`, `spq_message_bytes_total{message, direction}` | protocol messages `received` and `sent`, and the bytes of their frames, before encryption, by kind of message (`Txs`, `BlockAnnounce`, …) |
| `spq_message_handling_seconds_total{message}` | time the node took to handle the messages it received, by kind: for `Txs` it is mostly signature verification, for `BlockAnnounce` and `BlockTxHashes` validation and execution |
| `spq_scheme_signatures_verified_total{scheme}`, `spq_scheme_message_handling_seconds_total{scheme}` | signatures verified that came in `Txs` messages whose signatures are all of one scheme, and the time the node took to handle those messages: the second over the first is about what verifying a signature of the scheme takes. Messages of several schemes, those with an invalid signature, those whose time may also be that of validating and writing blocks (received while syncing, or bringing the last transaction a block waited for), those whose signatures the node had verified before, and signatures the API verifies are in neither |
| `spq_message_send_wait_seconds{message}` | histogram: the time a message written to a peer took from being queued to it to being written to its connection, by kind. It is the wait behind the messages queued to that peer before, so a `BlockAnnounce` in the buckets of 100 ms and more means announcements wait behind replies (P2P design 1.4) |
| `spq_interval_syncs_total{outcome}` | syncs of an interval of blocks from proofs (design section 8.5), by how each ended: `committed` (its blocks were written without their signatures), `declined` (its peer listed nothing, not in time, or an interval the node does not take; the next peer is asked), `faulted` (its peer sent what no honest peer sends, or stopped answering, and is disconnected if still connected) or `abandoned` (its peer left before the interval was fetched). Each sync started is counted once. A node that syncs by signatures although its peers hold proofs shows declines and faults here |
| `spq_proofs_verified_total`, `spq_proofs_rejected_total`, `spq_proof_verification_seconds_total` | authorization proofs of listings that verified and that did not, and the time spent verifying them. A proof is verified on a thread of its own, so this time is not in `spq_message_handling_seconds_total` |
| `spq_storage_file_bytes` | (with `--data-dir`) size of the database on disk: all files of its directory, RocksDB's logs included |
| `spq_storage_connect_write_seconds` | (with `--data-dir`) histogram: the time of each write of the database that connected a block, from the start of the write to the end of its commit |
| `spq_prune_batches_total`, `spq_prune_blocks_total`, `spq_prune_txs_total` | pruning batches that deleted something ("Pruning by depth"), the blocks they started to prune of anything, and the transactions whose body they deleted |
| `spq_prune_lag_blocks` | blocks past a depth of the node's retention that its last batch left for the next, the one it stopped inside included: 0 on a node that deletes nothing by depth; on one that keeps up, 0, or 1 between the batches of a block it stopped inside |
| `spq_prune_batch_seconds` | histogram: the time of each pruning batch that deleted something, its reads and its write |
| `spq_block_connect_seconds` | histogram: the time the node took to connect a block: its reads of the block's list and bodies, its execution, its write and taking the block's transactions out of the pool |
| `spq_tick_seconds` | histogram: the time of each one-second tick of the node, pruning included |
| `spq_api_call_seconds{method}` | (with the API) a histogram of the time from a method being called to its answer; its count is the number of calls. A call of a batch counts like any other. A call answered before a method runs (an unknown method, the wrong path) and one whose caller hangs up first are not counted |
| `spq_api_submissions_total{outcome}` | (with the API) answered calls of `spq_submitTransaction` by outcome: `pool` and `included`, where the node holds the transaction, or the kind of the error: `malformed`, `authorization` (the signers or a signature), `nonce`, `insufficient_funds`, `price`, `pool_full`, `replacement`, `rule_not_met` (any other rule, and an account policy that is not valid, also where that is why the bytes do not decode) and `internal` |
| `spq_api_recent_senders` | (with the API) distinct senders whose submissions returned `pool` in the last hour, at most 100,000. A verified retry refreshes the sender's hour. A wallet that uses two nodes counts on both, so the values of several nodes do not add up |
| `spq_mining_calls_total{method}` | (with the mining port) calls on the mining port that reached a method: `createauxblock`, `submitauxblock`, `help`, `getnetworkinfo`, and `other` for every method the port does not serve |
| `spq_mining_submissions_total{outcome}` | (with the mining port) calls of `submitauxblock` that were answered (one whose caller hangs up first is counted by its method alone), by what became of them: `stored` (answered `true`, the block joined the chain); `proof_fails`, `transaction_gone` and `not_connected` (answered `false`: the proof fails, or passes and a transaction of the block is gone, or its state validation fails); and by error code `wrong_params` (-1), `wrong_type` (-3), `unknown_block` (-8), `syncing` (-10), `undecodable_proof` (-22) and `internal` (-32603) |
| `spq_mining_requests_refused_total{reason}` | (with the mining port) requests the mining port refused before it read a method: `authentication` (401), `malformed` (what is not an HTTP request, another path or HTTP method, a body that broke off, or a body that is not one call), `too_large` (413), `timed_out` (a body that did not arrive in time, or a connection closed before its first request's head did) and `over_capacity` (one per excess connection) |
| `spq_miner_threads`, `spq_miner_hashes_total` | (miner) threads that hash, and the SHA-256d hashes they computed: its rate is the miner's hash rate |
| `spq_miner_proofs_total{outcome}` | (miner) proofs of work it found: `accepted` and `refused` (the producer answered `submitauxblock` with `true` and with `false`), and `failed` (the call failed or timed out, or the miner dropped the proof without calling: its work was no longer among the last `createauxblock` answers it remembers) |
| `spq_miner_polls_failed_total` | (miner) calls of `createauxblock` that gave no work: the call failed, timed out or answered what is not work |
| `spq_tx_simulator_accounts`, `spq_tx_simulator_balance` | (tx-simulator) requested active workers and total balance of all workers retained in the wallet |
| `spq_tx_simulator_txs_sent_total`, `spq_tx_simulator_txs_confirmed`, `spq_tx_simulator_txs_pending` | (tx-simulator) payments sent, included now, and waiting for a block |
| `spq_tx_simulator_rebroadcasts_total`, `spq_tx_simulator_txs_reverted_total` | (tx-simulator) announcements repeated; confirmed payments a reorg took out |
| `spq_tx_simulator_transfers_waiting`, `spq_tx_simulator_transfers_released`, `spq_tx_simulator_transfers_dropped` | (tx-simulator) payments of accounts with a transfer delay that the chain includes: those no block has released or dropped yet (a policy change's cancel included, until a release phase drops it), those released, and those dropped, as the node's status index tells (a reorg can lower the last two) |
| `spq_tx_simulator_payment_interval_seconds`, `spq_tx_simulator_payment_gas` | Target interval between orders (zero when paused) and reference gas for an immediate BLAKE2s-128s payment to a funded worker. A live `target_tps` shares the rate across `simulator_count` instances and overrides `--txs-per-block`. |
| `spq_tx_simulator_inclusion_seconds` | (tx-simulator) histogram: from sending a payment to first seeing it included, to the second and no finer than the transaction simulator reads its accounts |
| `spq_tx_simulator_signing_seconds` | (tx-simulator) histogram: time to sign a payment |

