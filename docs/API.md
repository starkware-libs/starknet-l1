# Node API

| Endpoint | Request |
|---|---|
| `POST /v0` | One JSON-RPC 2.0 read or a batch of up to 50 reads |
| `POST /v0/submit` | One `spq_submitTransaction` call, outside a batch |
| `GET /health` | [Node readiness](#health) |
| `POST /` on the mining port | One [mining RPC](#mining-rpc) call, authenticated by default |

## Wallet and explorer RPC

Send named parameters and `Content-Type: application/json`. No authentication is required.
To read the head of a [local node](DEVNET.md#the-json-rpc-api), run

```sh
curl -s http://127.0.0.1:9545/v0 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"spq_getHead"}'
```

| Method | Required parameters | Optional parameters |
|---|---|---|
| [`spq_getNetwork`](#spq_getnetwork) | — | — |
| [`spq_getHead`](#spq_gethead) | — | — |
| [`spq_getAccount`](#spq_getaccount) | `address` | `at`, `include_watcher_delay_level` |
| [`spq_submitTransaction`](#spq_submittransaction) | `transaction` | — |
| [`spq_getTransactionStatus`](#spq_gettransactionstatus) | `hash` | `at` |
| [`spq_getBlock`](#spq_getblock) | `block_id` | `bodies`, `releases`, `raw` |
| [`spq_getForks`](#spq_getforks) | — | `from_height` and `to_height` together |

For `spq_getNetwork` and `spq_getHead`, omit `params` or send `{}` or `[]`. Boolean flags default
to `false`. Error 34 names the correct path. Error 35 rejects even a one-item submission batch.
The default size limits are 1 MiB per request and 32 MiB per response, including the entire batch.
An oversized request returns HTTP 413. Split a batch on `-32011` or request fewer fields on `-32008`.
A request's body has 15 seconds to arrive, counted from the end of its head. A later one returns
HTTP 408 and, over HTTP/1.1, closes the connection. The node works on 256 calls or batches at
once, counted together for all clients, and returns HTTP 429 beyond them.

The node also limits the wallet API to 512 open connections, including idle connections and
health checks. It closes excess connections without an HTTP response. The first request headers
must arrive within 30 seconds. By default the node closes a connection after 30 seconds with
no request in progress and no data written. Each successful write restarts the idle timer so
a large response can take longer. See [deployment settings](DEVNET.md#the-json-rpc-api).

| Value | JSON encoding |
|---|---|
| Hash or address | `0x` followed by 64 lowercase hex digits |
| Bytes | `0x` followed by lowercase hex pairs |
| Amount, price, gas, height, depth, nonce, time, duration | Unsigned decimal string without leading zeros. Timestamps use Unix seconds. One STRK is 10¹⁸ base units. |
| Transaction version, token ID, threshold, position, index, delay level | JSON integer. Positions and indices start at zero. |

### spq_getNetwork

Use `chain_id` when signing. Check `genesis_hash` to identify the expected genesis block.

| Fields | Meaning |
|---|---|
| `chain_id` | String of 1–32 uppercase ASCII letters, digits or underscores, e.g. `"SNL1_TESTNET"` |
| `genesis_hash` | Hash of the genesis block |
| `api_version`, `node_commit` | API version string and build commit (null if unavailable) |
| `tx_versions` | Accepted transaction versions (`[1]`) |
| `unsafe_schemes` | Signature schemes that should no longer sign, in the block after the head. Usually empty. Read it again at each new head. |
| `block_interval_seconds`, `max_future_timestamp_seconds` | Target block interval and maximum timestamp lead over the node's clock |
| `funded_accounts` | Count of a devnet's funded genesis accounts, whose keys anyone can derive, as a decimal string. Null on the testnet |
| `fee_params.min_price`, `fee_params.max_price` | Inclusive bounds in base units per gas. Alerts have no upper bound. |
| `delay_params.block_release_gas_limit` | Separate gas budget for processing delayed transfers in each block |

Sign with a key's first slot whose scheme is not in `unsafe_schemes`, or with its first slot if
all are. The node refuses a signature by another slot with `WRONG_SIGNATURE_SCHEME`.

Scheme order is `slh_dsa_sha2_128s`, `slh_blake2s_128s`, `slh_blake2s_128f`, `slh_dsa_sha2_128f`.
A devnet's funded accounts take the schemes in turn: index `i` of scheme `j` in this order, both from 0,
is funded when `4 * i + j < funded_accounts`. See [gas pricing](agents/GAS_PRICING.md) for block
limits and fees.

### spq_getHead

Returns the current block's `hash`, `height` and `timestamp`. To read several accounts or
transaction statuses at one head, pass its hash as `at` on each call. These reads return
`head` with `hash` and `height`. On `HEAD_MOVED` (28), restart the reads at the new head.

### spq_getAccount

Returns `head`, `address`, `exists`, `balance`, `nonce`, `waiting_fees`, `policy_state` and `alert`.
An address without a record has `exists: false` and zero for all three numbers.

| Field | Meaning |
|---|---|
| `waiting_fees` | Fees that the account's waiting transfers paid at inclusion, without the canceled ones, in base units. The active policy's `delayed_fee_cap` limits them when a transfer is taken. They can be above it after a policy change whose `stop_actions` is false lowered the cap. |
| `policy_state.in_force` | Active policy, or null for the initial policy. The initial key can transfer, change policy and act as a guardian immediately. It cannot publish alerts. |
| `policy_state.pending_change` | Null or a proposal with `triplet_index`, `stop_actions`, `proposed_policy`, `requested_at`, `own_due_at` and `expected_activation_at`. `own_due_at` uses the selected row's delay. `expected_activation_at` includes eligible watcher increases. A pending change whose `stop_actions` is true blocks outgoing transfers; under one whose `stop_actions` is false they go on under `in_force`. |
| `policy_state.history_watchers` | All watchers of the authorizing policy in order, including idle ones, when a change requires history. Otherwise `[]`. These can differ from the active watchers. |
| `alert` | This account's own alert, `{level, level_set_at}`, or null when inactive. |

A policy has `keys`, `transfer_triplets`, `change_policy_triplets`, `guardian`, up to six `watchers`,
`threshold_as_guardian`, `threshold_as_watcher` and `delayed_fee_cap`. Each key is a pair of public keys
(`scheme` and `public_key`) with a nullable second entry. Each triplet specifies
`guardian_required`, `owner_threshold` and `delay_level`. A null role threshold disables that role.
`delayed_fee_cap` is above zero if a transfer triplet has a delay or the policy has a watcher.

A transfer that will wait is refused with `DELAYED_FEE_CAP_EXCEEDED` (36) if its fee plus
`waiting_fees` is above `delayed_fee_cap`. A release or a drop for insufficient funds frees that
transfer's fee, and an included policy change whose `stop_actions` is true frees them all. The
node checks a submission at its head, so a transfer that needs a fee the next block will free is
refused until that block.

Set `include_watcher_delay_level` to `true` for two extra fields at the same head.
By default the node omits both and skips these watcher reads.

| Field | Example | Meaning |
|---|---|---|
| `watcher_alert_levels` | `[0, 4, 3]` | One level per `in_force.watchers` entry in policy order, including idle watchers. Empty without watchers. |
| `watcher_delay_level` | `4` | Highest of these levels, or 0 for an empty list. Here the minimum wait is six hours. |

The account's own alert counts only if it watches itself. For a transfer, use the higher
of the selected triplet's `delay_level` and `watcher_delay_level` to estimate the wait at inclusion.

For [watcher gas](agents/GAS_PRICING.md#inclusion-gas), count distinct addresses across
the sender's `history_watchers`, the signing guardian's `history_watchers` and, for transfers
and policy changes, the sender's active `watchers`. Include idle watchers.

#### Delay levels

| Level | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Wait | None | 10 min | 30 min | 2 h | 6 h | 1 d | 2 d | 4 d | 1 wk | 2 wk | 4 wk | 8 wk |

Transfers allow levels 0–8 and policy changes 0–11. Set an alert with `level` 3–9 or clear
it with 0. Increases apply immediately. Lowering or clearing requires the current level's
duration to have elapsed since `level_set_at`. Alerts persist until changed.

### spq_submitTransaction

Send `transaction` as the [encoded transaction](agents/ACCOUNT_TX_DESIGN.md#policy-transaction-encoding)
in hex, including both authorization lists. The signing hash covers the ASCII chain ID
padded on the right with zeros to 32 bytes, followed by the encoded body under `SNPQ/TX/v0`. The same hash identifies
the transaction across different authorizations.

The byte after the transaction version holds reserved flags and must be zero.
The signing hash covers this byte. Decoded JSON omits it.

Every transaction body ends with a little-endian two-byte metadata length, either
0 or 32, followed by that many bytes. A transfer encodes one little-endian two-byte
`token_id` after the triplet index and before the recipient count. Only 0 (STRK) is valid.

A transfer accepts 0–16 recipients. Combine payments by address, exclude the sender and
sort by ascending address bytes. Amounts must be positive. An empty transfer advances
the nonce, pays the fee and follows the same delay rules.

Returns `hash` and `status`. `included` means the transaction is on the current chain.
`pool` means local admission. Keep the signed bytes until inclusion, replacement or nonce
consumption. A node that already holds the same bytes returns `pool` and announces them
again at its next head change, if they are still in its pool. You can retry through another
node.

A replacement can reuse only its sender's pool slot and bytes. A `POOL_FULL` refusal leaves
the original in place. If an accepted replacement later fails, resubmit the original
if needed. An updated authorization for the same hash must pass verification and fit.

### spq_getTransactionStatus

Returns `head`, `txs_kept_from_height` and `inclusion`. `txs_kept_from_height` is the lowest
height from which the node still holds the transactions of the current chain: `"1"` on a node that
pruned none of them, since genesis has no transactions, and higher on one that did
([pruning by depth](DEVNET.md#pruning-by-depth)).

A null `inclusion` means the transaction is in no block of the current chain from
`txs_kept_from_height` up. It may be in an older block of that chain, which a node that keeps every
body of it can tell. Pool membership is unknown and `delayed` is omitted. While the node is in the
middle of pruning a block, some of that block's transactions are still reported as included, below
`txs_kept_from_height`.

An inclusion contains the block's `hash`, `height`, `depth` and the transaction's `position`.
For an included transaction, `delayed` is null unless the transfer entered the queue.
A queued transfer reports `release_at` (the latest scheduled timestamp) and these fields.

| State | `outcome` | `reason` | `release_block` |
|---|---|---|---|
| Waiting | null | null | null |
| Paid | `released` | null | `hash`, `height`, `depth` |
| Dropped | `dropped` | `canceled` or `insufficient_funds` | `hash`, `height`, `depth` |

Depth counts blocks from the named block through the returned head, inclusive.
A policy change whose `stop_actions` is true prevents payment immediately. Cancellation
appears when a release block processes the transfer.

### spq_getBlock

Pass a block hash, decimal height string or `"latest"` as `block_id`. An unknown block
returns null. The result contains `hash`, `height`, `upgrade_id` (`0x` and eight hex digits, the ID of the
upgrade whose rules the block follows), `parent_hash`, `timestamp`, `gas_used`, `reward_address`,
`difficulty_target` (`0x` and eight hex digits), `tx_list_commitment`, `release_commitment` and
`tx_entries`. `gas_used` excludes releases.
A block whose transactions the node pruned ([pruning by depth](DEVNET.md#pruning-by-depth)) returns
`BLOCK_PRUNED` (37): its header is still stored, and a node that kept the block serves it.
Any other known block with a missing transaction list returns `-32603`.

Each entry has `tx_hash` and `signer_keys_hash`. Either `bodies` or `raw` replaces
`signer_keys_hash` with ordered `sender_signers` and `guardian_signers` arrays of public keys.

| Flag | Additional fields |
|---|---|
| `bodies` | Each entry gets `body` (null if unavailable). A canonical transfer also has `effect` of `paid` or `delayed` at inclusion, even after release. |
| `releases` | Final `tx_hash` and `outcome` pairs in [commitment order](agents/ACCOUNT_TX_DESIGN.md#43-the-header-and-the-block-hash). Excludes reschedules. Empty at genesis and null off the current chain. |
| `raw` | `raw_header`, ordered `raw_bodies` with null slots for unavailable bodies, and `raw_aux_pow` (null at genesis). |

To verify `release_commitment`, use the transaction tree shape with
`SNPQ/RELEASE-LIST/{LEAF,NODE,EMPTY}/v0` tags. Each leaf contains the original 32-byte
`tx_hash` followed by `0x00` for `released` or `0x01` for `dropped`.

A decoded body has `version`, `sender`, `nonce`, `price`, nullable `metadata` and `action`.
A `transfer` adds `triplet_index`, `token_id` (0 for STRK) and `transfers` (each with `recipient` and `amount`).
A `change_policy` adds `triplet_index`, `stop_actions` (whether it cancels the sender's waiting transfers
and blocks new ones until the proposed policy is in force) and `proposed_policy`. An `alert` adds `level`.
A change that replaces a pending one whose `stop_actions` is true must set it too, and is refused with
`STOP_ACTIONS_REQUIRED` (38) if it does not.

### spq_getForks

Omit both bounds for the latest 20 heights, including taller competing branches.
An explicit inclusive range covers 1–256 heights on all branches and may extend above the head.

Returns `head`, the current chain in ascending order (`current`) and up to 64 competing
blocks sorted by height then hash (`blocks`). Both lists contain `height`, `hash` and
`parent_hash`. Known-invalid blocks are excluded. Competitors may still await validation
and can change at the same head.

A missing bound, reversed range or range above 256 heights returns `-32602` with the
reason in `error.data`. `truncated` indicates more matches. `older_height` and `newer_height`
give the nearest competing heights outside the interval, or null on either side with none.

## RPC errors

Use `error.code` to handle failures. `error.message` names the error. A blank cell
means `error.data` is absent. Signature indices start at zero within each `role`
(`owner`, `guardian` or `watcher`). Retry timestamps are inclusive.

Malformed or oversized transaction hex returns `-32602` without `data`. Invalid transaction
bytes return 1, 3, 4 or 18. After decoding, the API checks the body and price, then verifies
each supplied signature before consulting the pool or account state. This also applies to
retries and already included bodies. For example, an ordinary payment with a future nonce
returns `INVALID_SIGNATURE` (2) if its signature fails. With a valid signature the same
payment returns `NONCE_TOO_HIGH` (11).

Code 19 compares base delays. Codes 26 and 27 identify the competing transaction in the
local pool. After `-32603` (internal error) on submission, check inclusion before retrying.

| Code | Message | `data` |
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
| 36 | `DELAYED_FEE_CAP_EXCEEDED` |  |
| 37 | `BLOCK_PRUNED` |  |
| 38 | `STOP_ACTIONS_REQUIRED` |  |

## Health

`GET /health` returns `status`, `head_height` and `peers`. HTTP 200 (`ok`) means the
node is synced, has its best stored block as head and has a peer accepting transaction
announcements. HTTP 503 reports the first unmet condition in that order as `syncing`,
`head_behind` or `no_pool_peer`. A stopped service returns only `{"status":"stopped"}`
with HTTP 503. A standalone node can still serve reads.

## Mining RPC

Send one HTTP/1.1 `POST /` to the [mining port](DEVNET.md#the-mining-calls-port) with
positional `params` and an `id`. The response has `id`, `result` and `error`. Calls with
`"jsonrpc":"2.0"` echo it and return HTTP 200 even for RPC errors.

By default the node requires HTTP Basic authentication and returns 401 for missing or
invalid credentials. `--mining-no-auth` disables this check. For cookie authentication,
set `DATA_DIR` to the node's data directory.

```sh
curl -s --user "$(cat "$DATA_DIR/.cookie")" http://127.0.0.1:9550/ \
  -d '{"id":1,"method":"getnetworkinfo","params":[]}'
```

| Method | Result |
|---|---|
| `createauxblock(address)` | A candidate paying the supplied address (`0x` and 64 lowercase hex digits). |
| `submitauxblock(hash, auxpow)` | `true` if the candidate becomes the new head. `false` if verification fails or the block does not become the head. |
| `getnetworkinfo()` | `version`, `subversion`, `protocolversion`, `connections`, `connections_in` and `connections_out`. Counts include handshakes in progress. `version` is `10000 × major + 100 × minor + patch`. |
| `help([command])` | Usage for one command or a list of methods. An unknown command returns help text. |

While the head is stable, `createauxblock` rebuilds the template on request after a quarter
of the block interval (at least one second), or sooner if a selected transaction leaves the
pool. A payout address keeps its previous candidate while the transactions stay the same.

After a start both calls answer -10 while the first sync is under way, unless the head is
recent (within 144 block intervals of the clock). Later only a sync from proofs does so.

`createauxblock` returns numeric `chainid` (39 on every network), numeric `height`, `bits` (eight hex digits),
`hash` and `previousblockhash` (reversed bytes, unprefixed hex), and the full
little-endian `target` (or `_target` with `--mining-target-name _target`).
`coinbasevalue` is rounded down in units of 10⁻⁸ STRK. Use the decimal string
`coinbasevaluebaseunits` for the exact amount in base units.

Pass the returned `hash` unchanged to `submitauxblock`. A head change invalidates
the candidate. Supply `auxpow` as unprefixed hex of a serialized `CAuxPow`, at most
32,768 bytes, with coinbase index zero. Coinbase witness data is optional.

| Code | Meaning |
|---|---|
| -1, -3 | Wrong parameter count or type, respectively |
| -5 | Invalid payout address |
| -8 | Candidate hash is malformed (expected 64 hex digits) or unknown to this node |
| -10 | No candidate available, or block production waits for a sync |
| -22 | Invalid proof encoding or size |
| -32601, -32603 | Unknown method or internal failure, respectively |

Without `"jsonrpc":"2.0"`, RPC errors use HTTP 404 for an unknown method and 500
for other method errors. Batches and invalid request objects return 400.
Bodies over 256 KiB return 413.
