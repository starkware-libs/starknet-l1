# Running a development network

How to run a network of this repository's binaries on one machine, and how to read what its
processes print and export. The [README](../README.md) has the short version.

## A network on localhost

`scripts/devnet.sh 3` starts three block producers on localhost. Each runs
`spq-devnet` with a miner (`spq-miner`) that requests candidates over the mining
RPC. Only miners do the proof of work. The producers adjust difficulty every
60 blocks to target `BLOCK_INTERVAL_SECS`.

A node, the transaction simulator's and the prover's included, joins the testnet unless it is
given `--devnet`. Only with `--devnet` does it take the flags that set the network's rules:
`--network`, `--scheme`, `--difficulty`, `--fixed-difficulty`, `--block-interval-secs`,
`--min-price` and `--max-price`. Without overrides, a devnet shares testnet's genesis
and can peer with it. Choose a distinct `--network` ID to isolate a devnet.
`scripts/devnet.sh` passes `--devnet`.

Testnet nodes using the previous gas limits need fresh data directories. The block
limits and price bounds are part of genesis.

Genesis funds a demo faucet and a simulator source. The transaction simulator
(`spq-tx-simulator`, its own binary in its own crate, which the node does not link) funds its
own workers from that source, signs their payments and tracks their balances and nonces. It
produces no blocks.

The script also starts a late joiner and writes logs in `devnet-logs/`.
Set `DATA_DIR=<dir>` to retain node state between runs. The node checks the
storage format and network settings when opening its database. Start each new
chain with a fresh directory on every node.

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
replaces `/data`. The network's flags, which need `--devnet` (`--network`, `--scheme`, `--difficulty`,
...) must match its peers'. `-p 9000:9000` reaches the node, which listens on `0.0.0.0:9000` unless
`--listen` says otherwise. The image runs as user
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
`--metrics-listen ADDR` it answers `GET /metrics` with the same figures ("Metrics", below). A
producer with a data directory or a mining flag serves the two calls (below).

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

A node with a proof verifier drops the 7.9 KB signature of each transaction its proven chain
covers and keeps the body and a record of a byte or two (design section 8.7), unless it is given
`--keep-signatures`, as a node that others sync by signatures from is. It does so a range at a
time, about 8,000 transactions a second, also for the blocks proven while it kept them, so a node
restarted without the flag drops them. The prover's node keeps every signature, to prove from. The newest blocks, which no
proof covers yet, keep their signatures.

Such a node cannot serve the signatures it dropped, so a node that syncs by signatures
needs a peer that kept them: give `--keep-signatures` to at least one producer. `spq-prover
prove` keeps them whatever its flags say. The database file does not shrink; later rows reuse the space.

## Keeping only the last checkpoints

A node with a proof verifier makes a checkpoint, a chain proof of about 1.2 MB, per interval of
up to 262,144 proven signatures. It keeps the last 5: each time it makes one more it drops its
oldest (design section 8.7). `--keep-checkpoints N`, N from 2, sets another number, and
`--keep-checkpoints all` keeps every one, without end. Whatever it keeps, its blocks, its state
and its proven chain are the same; a node that already holds more than it is set to keep drops
them at its next checkpoint. `spq-prover prove` takes the flag too, for its node.

A new node still syncs from genesis by proofs through a node that dropped checkpoints. For the
blocks before the checkpoints it kept, the node gives the 32-byte digest of each proven range up
to its oldest checkpoint with that checkpoint's proof; the new node verifies that one proof
first and then takes the ranges under it, a reply at a time (design section 8.5, "A proof
ahead"). One reply holds the digests of 1,048,576 ranges, so a chain with more ranges than that
before a node's oldest checkpoint needs a peer that kept an older one: run a node with
`--keep-checkpoints all` on a network meant to grow that long. The database file does not shrink; later
rows reuse the space.

## The mining calls' port

A `run` process with a data directory serves the mining calls for pool software on
`127.0.0.1:9550` with no flag, as Bitcoin Core and Dogecoin Core serve their RPC on localhost,
and `--mining-listen ADDR` moves them to `ADDR`; a process without `--data-dir` serves them only
when a mining flag is given (design section 6.8). They are JSON-RPC at `POST /`, on a port of
their own, behind HTTP basic authentication. A caller presents one of:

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

The port serves the two mining calls, in Namecoin's fields, byte orders and error codes, and beside them `help` and `getnetworkinfo`. A request is one
JSON object with `method`, positional `params` and `id`; its `jsonrpc` member may be `"2.0"`,
`"1.0"`, anything else or absent, and a batch is refused. The answer always has `result`, `error` and `id`.

- `createauxblock(address)`: a block candidate that pays `address`, written `0x` and 64
  lowercase hex digits. On a stable head the producer refreshes its template on
  request after one second, or sooner if a selected transaction leaves the pool.
  A miner may still receive its previous candidate (design section 6.8).
  The result has `hash`, `chainid`, `previousblockhash`, `coinbasevalue`,
  `bits`, `height` and `target`, and `coinbasevaluebaseunits`, a field of this port's own. A
  hash is the hex of its bytes in reversed order and `target`
  the hex of the full target, least significant byte first, both without a prefix.
  `coinbasevalue` is what the candidate credits its address in units of 10^-8 STRK, rounded
  down, a whole number, which is the unit and the type pool software expects of the field;
  `coinbasevaluebaseunits` is the same credit exactly, in base units, as a string of decimal
  digits. One STRK is 10^18 base units. A block paying only the 1,000,000-base-unit
  subsidy rounds down to zero in `coinbasevalue`. Read the string for the exact credit. With
  `--mining-target-name _target` the target is answered under the name `_target` in place of
  `target`: Namecoin Core answers that name and some pool software reads no other (Dogecoin
  Core answers `target` by default, as this port does). Errors: -5
  for a string that is no address, -10 when the node has no candidate (it is syncing, produces
  no blocks or has stopped producing), -32603 for a credit that `coinbasevalue` cannot say in 64 bits, which is
  a broken invariant: it takes about 1.8 x 10^11 STRK, and a network's parameters keep its
  supply below that.
- `submitauxblock(hash, auxpow)`: the proof of work for the candidate `hash`, as the hex of
  Namecoin's `CAuxPow` serialization, read as loosely as Namecoin reads it in two things:
  whatever the parent block hash is, and with the coinbase serialized with or without its
  witness. A coinbase index other than 0 is refused, as Dogecoin refuses it, and so is a
  part over its cap. The node stores and
  relays the proof in one encoding of that layout, with the hash of the parent header there
  and the coinbase without its witness. `true` when the block joins the chain, as the
  new head; `false` when the proof fails its check, or passes and the block does not join the
  chain (the node logs why). A candidate extends the head: once the head changes its hash is unknown. Errors: -10 while
  the node is syncing, -8 for a hash that is not 64 hex digits or is of no candidate the node
  holds, -22 for a proof that is not hex, is longer than 32,768 bytes or does not decode.

- `help` or `help(command)`: the methods the port serves, as text, for pool software that asks
  a node which calls it has. Without a command (or with an empty one) the usage line of every
  method, one per line, under a `== Category ==` line as Bitcoin Core lists its own; with a
  method's name, its usage line, an empty line and a sentence on what it does; with any other
  name the text `help: unknown command: ` and the name, which is no error (Bitcoin Core's
  answer). Errors: -1 for more than one parameter, -3 for a parameter that is not a string.
- `getnetworkinfo`: the node's build and its connections, which pool software asks before it
  takes work and refuses a node with none. Six fields of Bitcoin Core's answer: `version`
  (the build's version as one number, `10000 * major + 100 * minor + patch`), `subversion`
  (`/starknet-pq-devnet:MAJOR.MINOR.PATCH/`, in the form of Bitcoin's user agent; a node sends
  it to no peer), `protocolversion` (the version of the peer protocol the node speaks),
  `connections` (the connections to peers that are open, one whose handshake is not done
  included, as Bitcoin Core counts its own), and `connections_in` and `connections_out`
  (those the peers opened and those the node opened, which add up to `connections`). The
  other fields of Bitcoin Core's answer are left out: the node has no value for them, and
  `localrelay` is not published. Errors: -1 for
  a call with a parameter, -32603 by a node that is stopping.

The two mining calls are answered -1 with their usage for another number of parameters, -3 for
a parameter that is not a string and -32603 by a node that is stopping; a method the port
does not serve is answered -32601. A request body over 256 KiB is answered 413 without a body.
The port closes connections beyond the 256 served at once without an HTTP response.
At shutdown, active calls share a 30-second grace period. Losing the response does not undo a submitted block.
A connection is closed without an answer when a request's head has not
come within 30 seconds of its opening or of the answer before, or the body within 30 seconds
of the head, so pool software that keeps a connection open and calls less often than that
connects again. The port speaks HTTP/1.1. An error's HTTP status is
Bitcoin Core's (404 for an unknown method, 400 for a batch or an object that is no call, 500 otherwise),
and 200 for the error of a call that says it is JSON-RPC 2.0, whose answer also has `"jsonrpc":"2.0"`.

```bash
curl --user "$(cat DATA_DIR/.cookie)" --data-binary \
  '{"id":1,"method":"createauxblock","params":["0x<64 hex digits>"]}' http://127.0.0.1:PORT/
```

## The JSON-RPC API

With `--api-listen ADDR` a process serves the node's API for wallets and explorers on `ADDR`
(`crates/starknet-pq-api`; its design is the "RPC API" part of the implementation design, which
is not published).
`API_PORT=9545 scripts/devnet.sh` gives it to the first producer. It is JSON-RPC 2.0 with
parameters by name on two paths. `POST /v0/submit` takes `spq_submitTransaction`, one call per
request and never in a batch (`SUBMISSION_BATCH`, 35, even for a batch of one). `POST /v0` takes
every other method, alone or in batches of up to 50 calls. A method sent on the other path is
refused with `WRONG_PATH` (34), whose `path` names the one that serves it. Submissions have a
path of their own because each costs a signature check: a load balancer in front can limit them
per client apart from the reads, and one request is one submission. The default 1 MiB HTTP limit
covers the entire request, including a batch. Larger requests receive HTTP 413. Each hex
transaction must also fit the protocol byte limit or the call returns `-32602`.

The default 4 MiB response limit also covers the entire batch. If several
`spq_getBlock` calls together exceed it (`-32011`), split the batch. If a single
response is too large (`-32008`), request fewer optional fields.

`GET /health` reports readiness for load balancers. It returns 200 (`ok`) when the node is
synced, its head is the best block it stores and at least one connected peer has opted into
transaction relay in its handshake. Otherwise it returns 503 with the first applicable
`status` in that order (`syncing`, `head_behind`, `no_pool_peer`). The response includes
`head_height` as a decimal string and `peers` counting all connections. A stopped node
returns 503 with just `{"status":"stopped"}`. A standalone node still serves `POST /v0`.

The API is not authenticated, and it answers a browser's CORS preflight for any
origin, so a web page can call it: give it a public address only behind a load balancer that
ends TLS and limits clients.

```
curl -s -H 'Content-Type: application/json' http://127.0.0.1:9545/v0 \
    -d '{"jsonrpc":"2.0","id":1,"method":"spq_getHead"}'
```

Hashes and addresses are `0x` and 64 lowercase hex digits, and byte strings are `0x` and
lowercase hex. An integer wider than 32 bits is a decimal string with no sign and no leading
zero, since a JSON number is exact only up to 2^53 in most clients: amounts and prices, which
are 128 bits, and heights, times, counts of seconds, nonces, gas and the network ID, which are
64 bits. An integer of 32 bits or fewer is a JSON number: a version, a threshold, a position
or an index. A signature scheme and a delay are names in snake case, not their wire tags. A
parameter takes the form a result gives, so a height in `block_id` is a decimal string.
For `spq_getHead` and `spq_getNetwork`, omit `params` or send `{}` or `[]`. Nonempty parameters return `-32602`.

`spq_getHead` answers the head itself. `spq_getAccount` and `spq_getTransactionStatus` name the
head they were made at, and take an optional `at`, a block hash: they fail with `HEAD_MOVED` if
the head is another block. `spq_getNetwork` and `spq_getBlock` name no head and take no `at`.

| Method | Parameters | Result |
|---|---|---|
| `spq_getNetwork` | none | `api_version`, `network_id`, `genesis_hash`, `schemes`, `tx_versions`, `block_interval_seconds`, `max_future_timestamp_seconds`, `funded_accounts`, `node_commit`, `fee_params` and `delay_params` |
| `spq_getHead` | none | `hash`, `height`, `timestamp` |
| `spq_getForks` | optional pair `from_height`, `to_height` | `head`, `current`, `blocks`, `older_height`, `newer_height`, `truncated` |
| `spq_getAccount` | `address`, optional `at` | `head`, `address`, `exists`, `balance`, `nonce`, `policy_state` and `alert` |
| `spq_submitTransaction` | `transaction`: the canonical encoding, as hex | `hash`, and `status`: `pool` or `included` |
| `spq_getTransactionStatus` | `hash`, `at` | `head` and `inclusion`. A transaction outside the current chain returns `inclusion: null` and no other fields besides `head`. An inclusion gives `hash`, `height`, zero-based `position` and `depth`. The separate `delayed` field is null unless this transaction requested a delayed transfer. Otherwise it gives `release_at`, `outcome`, `reason` and `release_block` as described below. |
| `spq_getBlock` | `block_id`, a string (hash, height in decimal or `"latest"`), optional `bodies`, `releases` and `raw` flags | `hash`, `height`, `parent_hash`, `timestamp`, `gas_used`, `reward_address`, `difficulty_target` (compact target as eight hex digits prefixed with `0x`), `tx_list_commitment`, `release_commitment` and `tx_entries`. An unknown block returns `null`. |

**Forks.** Supply both heights as decimal strings for an inclusive range of 1 to 256
heights, for example `{"from_height":"200","to_height":"300"}`. A missing bound, reversed
range or larger request returns `-32602` (`Invalid params`) with the reason in `error.data`.
Omit both for the latest 20 heights (or back to genesis), including taller competing
branches. An explicit range applies to both chains and may extend above the head.

One read returns the head hash and height, the current chain in ascending height order
(`current`) and up to 64 stored competing blocks in ascending height then hash order
(`blocks`). Both lists contain only `height`, `hash` and `parent_hash`. Known-invalid
blocks are excluded. Competing blocks may still await state validation. `truncated` is
true if more competing blocks matched. The nearest heights with competing blocks below
and above the requested interval are `older_height` and `newer_height`, each null if
there is none. These refer to the whole interval even when the result is truncated.

Match the head hash before combining reads. The competing blocks can change even at the
same head. Use `spq_getBlock` by hash for details. This snapshot covers only this node's
view and cannot establish which branch was previously current.

**Network.** `schemes` and `tx_versions` give what is enabled in ascending wire order.
Version 1 is supported. The schemes are `slh_dsa_sha2_128s`, `slh_blake2s_128s`,
`slh_blake2s_128f` and `slh_dsa_sha2_128f`, in that order. With `k` schemes, index `i` of
scheme position `j` is funded when `i * k + j < funded_accounts`. Devnet genesis
funds the demo faucet at position 0 and the simulator source at 1 with 10 billion STRK each.
`node_commit` is
null unless built with `SPQ_NODE_COMMIT`. `fee_params` gives `min_price` and `max_price`
as decimal strings in base units per gas. Both presets default to `100000000000` and
`1300000000000000` (0.0000001 and 0.0013 STRK per gas). Alerts have no maximum.
Each block has 4,096 transaction slots and 450,000,000 inclusion gas. Releases use
no slots and have a separate 450,000,000 gas budget in `delay_params.block_release_gas_limit`.
See [gas pricing](agents/GAS_PRICING.md).
Triplet `delay` and alert `level` name one of the [delays](agents/ACCOUNT_TX_DESIGN.md#triplet-encoding):
`zero`, `ten_minutes`, `thirty_minutes`, `two_hours`, `six_hours`, `one_day`, `two_days`,
`four_days`, `one_week`, `two_weeks`, `four_weeks` and `eight_weeks`. An alert sets
`two_hours` through `two_weeks`, or clears with `zero`. A cleared alert appears as `null` on
the account.

**Account.** The `policy_state` object always includes `in_force`,
`pending_change` and `history_watchers`. When resolving a change requires history,
`history_watchers` lists all watchers of this account's stored authorizing
policy in policy order, including idle ones. Otherwise it is empty. After a
change takes effect, this list can still refer to the previous policy.

To estimate gas, start with the sender's `history_watchers`. If a guardian
signs, include the guardian account's own `policy_state.history_watchers`.
For transfers and policy changes, also include the sender's `in_force.watchers`
for current delay checks. Count each address once across all these lists and apply the
[per-watcher charge](agents/GAS_PRICING.md#inclusion-gas).

`in_force` is null while the account is on the network's initial policy,
which no row stores: one key, the one whose hash is the address, signs transfers and policy
changes alone with no delay; the account has no guardian or watchers, can act as a guardian
with that key's signature, and cannot publish an alert. A stored policy contains `keys`,
`transfer_triplets`, `change_policy_triplets`, `guardian`, `watchers`,
`threshold_as_guardian` and `threshold_as_watcher`. Each logical key is a pair: its first
public key, then its second or null for none; a public key has `scheme` and `public_key`. A triplet
contains `guardian_required`, `owner_threshold` and `delay`. A null role threshold disables
that role.

A pending change blocks outgoing transfers. It has `triplet_index`, `proposed_policy`,
`requested_at`, `own_due_at` and `expected_activation_at`. The last field
includes eligible watcher raises known at this head. Once active, the proposal
appears in `in_force` and `pending_change` is null. The account's own `alert` is
null or contains `level` and `level_set_at`.

**Block.** A known block with no stored transaction list returns an internal error
(`-32603`). The header's `gas_used` sums transaction gas. Releases use a separate budget.
A block with only releases has an empty `tx_entries` list and zero `gas_used`.
Total fees depend on each transaction's gas and signed `price`. The response omits per-transaction gas.

By default each entry gives `tx_hash` and `signer_keys_hash`.
These two 32-byte values let a client reconstruct `tx_list_commitment`
([working design, item 35](agents/WORKING_DESIGN.md)). With `bodies=true` or
`raw=true`, the ordered arrays `sender_signers` and `guardian_signers` replace
`signer_keys_hash`. Both arrays appear even when one is empty or the body
is missing. Each signer has `scheme` and `public_key`. The `releases`
flag is independent.

- `bodies` adds `body` per entry. It includes `version`, `sender`, `nonce`, `price`,
  nullable `metadata` and `action`, the action's name. A `transfer` adds
  `triplet_index` and `transfers`. A `change_policy` adds `triplet_index` and
  `proposed_policy`, a policy as the account gives it. An `alert` adds `level`. An
  unavailable body is `null`.
  For a known transfer on the canonical chain, `effect` appears beside `body`.
  It is `paid` for immediate payment or `delayed` for a queued transfer, even
  after release. Other entries omit it. Only transaction status gives the schedule.
- `releases` returns final `tx_hash` and `outcome` pairs in commitment order.
  A reschedule updates status only. The list is empty at genesis and null off chain.
- `raw` adds `raw_header`, `raw_bodies` in transaction order and `raw_aux_pow`
  (null at genesis). An unavailable body has a null slot. The signing hash
  uses the little-endian network ID followed by the encoded body under
  `SNPQ/TX/v0`. Submission also needs the two authorization lists.

`pool` means local admission. A peer may disconnect before it fetches the signed bytes.
Keep those bytes until the transaction is included, you replace it or the nonce is spent.
Retry the same bytes through another healthy endpoint when possible. An exact retry on a
node that still has the transaction in its pool returns `pool` without announcing it again.
The transaction hash covers the body alone.
If the authorization changes for a pooled transaction, the node checks
the new copy and replaces a stale one when the new copy is valid and fits.
If submission completes a block that joins the current chain, it returns `included`.

A replacement may reuse its sender's pool slot and bytes. It cannot evict another
sender. The pool counts the full signed transaction and accepts an exact fit.
If the replacement exceeds the byte limit, the node returns `POOL_FULL` (24)
and keeps the original transaction. After a successful replacement, the node
does not restore the old transaction if the replacement later fails. Resubmitting
the old transaction subjects it to the usual admission and replacement rules.

A transaction refusal carries a code, a symbolic message and any details in the table below.
An invalid transaction parameter, including malformed or oversized hex, gives `-32602`
(`Invalid params`) without `data`. Decoding valid hex can identify a duplicate
signer (3), incorrect signature order (4) or an invalid account policy (18).
Other decoding failures give code 1 without `data`.
Internal failures, including shutdowns and inconsistent node
state, give `-32603` (`Internal error`) without `data`. The node logs the cause. A wallet
should check for inclusion after a submission returns an internal error.

| Code | Name | `data` |
|---|---|---|
| 1 | `MALFORMED_TRANSACTION` |  |
| 2 | `INVALID_SIGNATURE` | `role`, `signature_index` |
| 3 | `DUPLICATE_SIGNER` | `role`, `signature_index` |
| 4 | `INVALID_SIGNATURE_ORDER` | `role`, `signature_index` |
| 5 | `SIGNATURE_COUNT_MISMATCH` | `role`, `expected`, `actual` |
| 6 | `UNAUTHORIZED_KEY` | `role`, `signature_index` |
| 7 | `WRONG_SIGNATURE_SCHEME` | `role`, `signature_index` |
| 8 | `ROLE_DISABLED` | `role` |
| 9 | `INVALID_TRIPLET_INDEX` |  |
| 10 | `NONCE_TOO_LOW` | `expected_nonce` |
| 11 | `NONCE_TOO_HIGH` | `expected_nonce` |
| 12 | `INSUFFICIENT_FUNDS` |  |
| 13 | `PRICE_ABOVE_MAXIMUM` |  |
| 14 | `ARITHMETIC_OVERFLOW` |  |
| 16 | `ZERO_TRANSFER_AMOUNT` |  |
| 17 | `TRANSFER_BLOCKED` |  |
| 18 | `INVALID_ACCOUNT_POLICY` |  |
| 19 | `CHANGE_DELAY_LONGER_THAN_PENDING` |  |
| 20 | `CHANGE_REPLACEMENT_TOO_EARLY` | `replacement_allowed_at` |
| 21 | `INVALID_ALERT_LEVEL` |  |
| 22 | `ALERT_LEVEL_UNCHANGED` |  |
| 23 | `ALERT_LOWERING_TOO_EARLY` | `lowering_allowed_at` |
| 24 | `POOL_FULL` |  |
| 26 | `REPLACEMENT_UNDERPRICED` | `pool_tx_hash` |
| 27 | `REPLACEMENT_NOT_ALLOWED` | `pool_tx_hash` |
| 28 | `HEAD_MOVED` | `head` |
| 29 | `SELF_TRANSFER` |  |
| 30 | `DUPLICATE_RECIPIENT` |  |
| 31 | `INVALID_RECIPIENT_ORDER` |  |
| 33 | `PRICE_BELOW_MINIMUM` |  |
| 34 | `WRONG_PATH` | `path` |
| 35 | `SUBMISSION_BATCH` |  |

A transfer accepts zero to 16 recipients. Sign an empty list to advance the nonce
without paying anyone. Inclusion still charges the fee and a delayed transfer still
enters the queue. For payments, combine amounts for the same address and sort by
address bytes before signing. The node checks for zero amounts (16), then the sender
anywhere in the list (29), then the first adjacent pair that is equal (30) or descending (31).

An empty data column means the error omits `data`. Roles are `owner`, `guardian`
or `watcher`. Signature indices are zero-based within a role. Both
`replacement_allowed_at` and `lowering_allowed_at` are inclusive Unix timestamps.
Code 19 compares base delays on chain. Codes 26 and 27 always include
`pool_tx_hash`, the hash of the sender's transaction in the local pool at refusal.

All bids must meet the minimum. Transfers and policy changes must also stay at or below the maximum. Either price error (13 or 33) takes
precedence over signature and replacement errors. A disabled scheme takes
precedence over an invalid signature. Signing for a different network
changes the hash and fails signature verification.

Submission reports placement at that moment. An absent inclusion cannot
tell a client whether the node still holds the transaction.

For delayed transfers, `release_at` is the last scheduled time in Unix seconds. While pending,
`outcome`, `reason` and `release_block` are null. After processing, `outcome` is `released`
for payment or `dropped` with reason `canceled` or `insufficient_funds`. Only a dropped
transfer has a non-null reason. The final `release_block` contains `hash`, `height` and
`depth`. Both depths count from the named block through the same head, inclusive.

To reconstruct `release_commitment`, use the ordered `releases` array. Each leaf payload
is the original 32-byte `tx_hash` followed by one byte, `0x00` for `released` or `0x01`
for `dropped`. Both drop reasons have the same tag. Use the transaction tree shape
with the `SNPQ/RELEASE-LIST/{LEAF,NODE,EMPTY}/v0` tags. With no final outcome, including
a block that only reschedules payments, the root is the empty-list hash.

The local `block_releases` row keeps every examined hash and its effect so a disconnect
can undo status changes. Each entry takes 33 bytes, or 41 with a rescheduled deadline.
The queue holds the sender and cancel count while a transfer waits. The
`transfer_status` request uses nine bytes for the tag and initial deadline.
A policy change prevents payment immediately. The delayed outcome stays
`null` until a release block records the cancellation. Then `outcome` is
`dropped`, `reason` is `canceled` and `release_block` identifies that block.

**Use fresh data directories on all nodes.** The unreleased storage format stays at
version 1. An older database can pass the startup check and then fail when
reading release or status entries or disconnecting a block. Start with a fresh
development chain for this layout.

Genesis funds addresses derived from the original public keys. The initial
policy permits immediate owner-only transfers and changes. Its guardian
threshold is one and watcher authority starts disabled. All deadlines use
exact seconds. An account may opt into issuing alerts, follow up to six
watchers and set separate triplets for transfers and changes.
The node accepts transaction version 1, speaks peer protocol 1 and uses storage
format 1. Run matching builds of the nodes and wallets.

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
account's current policy again. This increments the cancel count and the next
examination of the transfer drops it (`spq_releases_total{effect="dropped_canceled"}`).
The simulator waits for the change to activate before issuing another payment.

The same accounts then send a payment of 1 STRK. Once a block includes it, the simulator
requests a second delayed payment for more than the entire devnet supply. The account
can cover its inclusion fee. At release, the first payment settles and the overdraft
fails for insufficient funds (`spq_releases_total{effect="dropped_insufficient_funds"}`).
The simulator resumes sending from the account once both requests leave the queue.

To issue an alert, install a policy with a positive `threshold_as_watcher`.
A follower must name this address in its own `watchers`. Upload an alert
with a level from 3 through 9. It persists until the watcher changes it.
A decrease or clear (level 0) requires waiting the current level's duration
from `level_set_at`. Any strict increase takes effect immediately.

### Configure a simulator

Give each concurrent simulator on a network a unique, stable `--simulator-id`
(`SIMULATOR_ID`, default 0). A restart with the same worker settings and the
same source key, or none, reuses the same addresses. The
shared genesis source pays 16 distributors per instance 1,000,000 STRK each. Each
funds up to 16 missing workers per batch with 1,000 STRK per worker. Workers start at nonce zero. They never
spend from the demo faucet. Use a fresh chain when switching to this genesis.

Anyone can derive the keys of the source, the distributors and the workers from public values.
With `--source-key-file FILE` the simulator reads the source's private key from a file, as
[`spq-keygen`](#making-an-account-key) writes it, and derives all its other keys from that key's
seed, so only a holder of the key can derive them. Its distributors and workers are then other
accounts than without the flag. It reads the file once, at startup, and refuses to start with the
key of any account but the one the genesis funds for it, naming the two addresses. For now anyone
can derive the source's key too, on a devnet and on the testnet, so the accounts are no safer until
a genesis funds the address of a key that was made in secret.

The default is 256 workers. Set `--tx-simulator-accounts` or `TX_SIMULATOR_ACCOUNTS`
for a fixed count. For live control pass `--simulator-settings FILE` or set
`SIMULATOR_SETTINGS` when running `scripts/devnet.sh`. Replace the file with a
complete JSON object such as
`{"active_accounts":500,"target_tps":2,"signing_workers":4}`.

Set `single_key` to `true` for payment-only workers. The optional `scheme_probabilities`
map assigns whole percentages to enabled signature schemes, totaling 100. Both settings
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

`--scheme NAME` picks another scheme than SLH-BLAKE2s-128s. For tests only,
`spq-keygen devnet --network N --scheme-index I` writes the key of a devnet's account, which anyone
can derive. `I` counts only the accounts of the chosen scheme. A devnet funds two accounts, of its
schemes in turn, and the command does not check that this is one of them.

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
| `block production paused: no template` / `block production resumed` | the producer has no template to serve (for example, during sync), then has one again |
| `block production started: a mining call came` / `block production stopped: no mining call` | a pool called a node that was not producing, which builds templates from then on; no call came for 10 block intervals, and the node builds none until the next |
| `peer connected` / `peer disconnected … peers=N` | a connection opened or closed, with the count after it |
| `configured peer unreachable … attempts=N` (warning) | a `--peer` address refuses connections; it is dialed again every 5 s |
| `no peer: payments paused` (warning) / `connected: payments running` | the transaction simulator lost or regained its producers |
| `discarding signing result: …` | The simulator paused, the node was not ready, too few accounts were ready, the sender became inactive, or the refreshed wallet no longer accepted the order or its signing keys. |
| `the transaction simulator recovers this account by its guardian account=5 address=… recovery_key_hash=… nonce=1` | at the transaction simulator's start: the account it has recovered, the hash of the key the recovery installs and the nonce it is sent at (above) |

`--verbose` adds the per-transaction and per-connection detail.

## Metrics

With `--metrics-listen ADDR` a process answers `GET /metrics` on `ADDR` with its figures in the
Prometheus text format, read at the moment of the scrape. A miner, which runs no node, has only
`spq_info`, `spq_process_start_time_seconds` and the rows marked (miner). The endpoint is not authenticated.
Names ending in `_total` are counters since the process started. The four marked as histograms
count since the process started too, as `_bucket{le}`, `_sum` and `_count` series in seconds.
The others are gauges.

| Metric | Meaning |
|---|---|
| `spq_info{network, scheme, role}` | always 1; `scheme` is the names of the network's schemes joined by commas; `role` is `node` (every `spq-devnet run` node), `tx-simulator`, `prover` or `miner`. A miner's has `role` alone: it runs no node and knows no network id or scheme |
| `spq_process_start_time_seconds` | when the process started |
| `spq_difficulty_hashes`, `spq_block_interval_target_seconds` | expected hashes per block at the head's target; the network's block interval, which the difficulty adjustment holds and the timeouts are multiples of |
| `spq_chain_height`, `spq_chain_head_hash_prefix` | the head: its height, and the first six bytes of its hash as a number, equal on processes with the same head |
| `spq_chain_head_timestamp_seconds`, `spq_chain_head_gas_used` | the head's header |
| `spq_chain_gas`, `spq_chain_blocks_with_txs`, `spq_chain_own_blocks` | the main chain above genesis: its gas, its blocks with transactions, its blocks this node stored from proofs a miner handed in to it with `submitauxblock` since it started, whatever address they pay (those from before a restart are not among them) |
| `spq_chain_reorgs_total`, `spq_chain_blocks_dropped_total`, `spq_chain_reorg_max_depth` | observed reorgs, blocks they removed and the deepest observed reorg. After missed notifications the monitor catches up to the current head. Intermediate switches can go uncounted. |
| `spq_proven_height` | the height of the last block of the node's proven chain (design section 8.4), 0 while it has none: a chain proof the node verified attests which keys signed the transactions of the blocks up to it, and nothing of their headers, state or execution |
| `spq_peers` | connected peers |
| `spq_pool_txs` | transactions in the pool |
| `spq_pending_held_bytes` | bytes of the transactions held in memory for pending blocks alone |
| `spq_txs_pooled_total`, `spq_txs_refused_total` | transactions admitted to the pool and transactions refused |
| `spq_txs_dropped_in_template_total` | pool transactions dropped because they failed in a block the producer built for a template |
| `spq_signatures_verified_total`, `spq_signatures_invalid_total` | transaction signatures verified; those that did not verify |
| `spq_blocks_invalid_total{validation}` | blocks that failed `stateless` or `state` validation |
| `spq_chain_blocks_connected_total`, `spq_chain_blocks_disconnected_total` | blocks that joined the chain, a block again each time it joins, and blocks reverted off it |
| `spq_chain_txs_connected_total`, `spq_chain_txs_disconnected_total` | the transactions of those blocks; their difference is what the chain gained |
| `spq_releases_total{effect}` | delayed transfers the release phases of those blocks examined, by what they did with each: `released`, `rescheduled` (a watcher alert moved it later), `dropped_canceled` (a policy change of the sender canceled it) or `dropped_insufficient_funds` |
| `spq_block_interval_seconds` | histogram: the time between the timestamps of a block that joined the chain and of its parent, to the second; the first block after genesis is not measured |
| `spq_messages_total{message, direction}`, `spq_message_bytes_total{message, direction}` | protocol messages `received` and `sent`, and the bytes they took on the wire, by kind of message (`Txs`, `BlockAnnounce`, …) |
| `spq_message_handling_seconds_total{message}` | time the node took to handle the messages it received, by kind: for `Txs` it is mostly signature verification, for `BlockAnnounce` and `BlockTxHashes` validation and execution |
| `spq_message_send_wait_seconds{message}` | histogram: the time a message written to a peer took from being queued to it to being written to its connection, by kind. It is the wait behind the messages queued to that peer before, so a `BlockAnnounce` in the buckets of 100 ms and more means announcements wait behind replies (P2P design 1.4) |
| `spq_interval_syncs_total{outcome}` | syncs of an interval of blocks from proofs (design section 8.5), by how each ended: `committed` (its blocks were written without their signatures), `declined` (its peer listed nothing, not in time, or an interval the node does not take; the next peer is asked), `faulted` (its peer sent what no honest peer sends, or stopped answering, and is disconnected if still connected) or `abandoned` (its peer left before the interval was fetched). Each sync started is counted once. A node that syncs by signatures although its peers hold proofs shows declines and faults here |
| `spq_proofs_verified_total`, `spq_proofs_rejected_total`, `spq_proof_verification_seconds_total` | authorization proofs of listings that verified and that did not, and the time spent verifying them. A proof is verified on a thread of its own, so this time is not in `spq_message_handling_seconds_total` |
| `spq_storage_file_bytes` | (with `--data-dir`) size of the database file |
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

